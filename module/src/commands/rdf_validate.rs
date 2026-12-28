//! RDF.VALIDATE Command Implementation
//!
//! Validates the default graph with SHACL shapes from the same graph or from a named graph.

use std::time::{Duration, Instant};

use falkorsemantic_mapper::query::{QueryConfig, QueryExecutor, QueryResult};
use falkorsemantic_parser::rdf::{Iri, Object, Subject, Triple};
use falkorsemantic_parser::results::{ConstructResults, Term};
use falkorsemantic_parser::shacl::{validate, ValidationError, MAX_REPORT};
use falkorsemantic_parser::SparqlParser;
use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use super::rdf_query::{format_construct_results, translate, OutputFormat, RedisCypherExecutor};
use super::utils::validate_graph_key;

/// The statements to read, which are all kept in memory
const MAX_STATEMENTS: usize = 500_000;

/// The time for the whole command, during which the server answers no other client
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

struct ValidateArgs<'a> {
    graph_key: &'a str,
    shapes: Option<&'a str>,
    format: OutputFormat,
    timeout: Duration,
}

impl<'a> ValidateArgs<'a> {
    fn parse(args: &'a [ValkeyString]) -> Result<Self, ValkeyError> {
        let mut parsed = Self {
            graph_key: args.get(1).ok_or(ValkeyError::WrongArity)?.try_as_str()?,
            shapes: None,
            format: OutputFormat::Turtle,
            timeout: DEFAULT_TIMEOUT,
        };
        let mut options = args[2..].iter();
        while let Some(option) = options.next() {
            let option = option.try_as_str()?;
            let value = options.next().map(ValkeyString::try_as_str).transpose()?;
            let value = value.ok_or_else(|| {
                ValkeyError::String(format!(
                    "Unknown argument, or its value is missing: {option}"
                ))
            })?;
            match option.to_ascii_uppercase().as_str() {
                "SHAPES" => parsed.shapes = Some(value),
                "FORMAT" => {
                    parsed.format = OutputFormat::from_str(value)
                        .filter(|format| {
                            use OutputFormat::{RdfJson, RdfXml, Turtle};
                            matches!(format, Turtle | RdfJson | RdfXml)
                        })
                        .ok_or(ValkeyError::Str(
                            "Unknown format. Use: turtle, rdf+json, rdf+xml",
                        ))?;
                }
                "TIMEOUT" => {
                    let millis = value.parse().map_err(|_| {
                        ValkeyError::Str("Invalid time limit. Must be integer milliseconds")
                    })?;
                    parsed.timeout = Duration::from_millis(millis);
                }
                _ => return Err(ValkeyError::String(format!("Unknown argument: {option}"))),
            }
        }
        Ok(parsed)
    }
}

fn timed_out() -> ValkeyError {
    ValkeyError::Str("TIMEOUT The validation took too long")
}

/// Read the default graph, or a named one.
fn read(
    ctx: &Context,
    key: &str,
    graph: Option<&str>,
    deadline: Instant,
) -> Result<Vec<Triple>, ValkeyError> {
    let invalid = ValkeyError::Str("SHAPES requires the IRI of a named graph");
    if graph.is_some_and(|graph| !Iri::is_absolute(graph)) {
        return Err(invalid);
    }
    let pattern = graph.map_or_else(
        || "?s ?p ?o".to_owned(),
        |graph| format!("GRAPH <{graph}> {{ ?s ?p ?o }}"),
    );
    let query = format!(
        "SELECT ?s ?p ?o {{ {pattern} }} LIMIT {}",
        MAX_STATEMENTS + 1
    );
    let query = SparqlParser::new().parse(&query).map_err(|_| invalid)?;
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(timed_out());
    }
    let config = QueryConfig::default().with_timeout(left);
    let executor = QueryExecutor::with_config(RedisCypherExecutor::new(ctx, key), config);
    let rows = match executor.execute(&translate(&query)?) {
        QueryResult::Select(results) => results.bindings,
        QueryResult::Error(error) => {
            return Err(ValkeyError::String(format!("Query error: {error}")))
        }
        _ => return Err(ValkeyError::Str("Unexpected result of a query")),
    };
    if rows.len() > MAX_STATEMENTS {
        return Err(ValkeyError::String(format!(
            "The graph has more than {MAX_STATEMENTS} statements, which is the limit for a validation"
        )));
    }
    let statement = |row: &falkorsemantic_parser::results::Binding| {
        let subject = match row.get("s")? {
            Term::Iri(iri) => Subject::Iri(iri.clone()),
            Term::BlankNode(node) => Subject::BlankNode(node.clone()),
            Term::Literal(_) => return None,
        };
        let Term::Iri(predicate) = row.get("p")? else {
            return None;
        };
        let object = match row.get("o")? {
            Term::Iri(iri) => Object::Iri(iri.clone()),
            Term::BlankNode(node) => Object::BlankNode(node.clone()),
            Term::Literal(literal) => Object::Literal(literal.clone()),
        };
        Some(Triple {
            subject,
            predicate: predicate.clone(),
            object,
        })
    };
    rows.iter()
        .map(statement)
        .collect::<Option<_>>()
        .ok_or(ValkeyError::Str("The graph has an invalid statement"))
}

/// `RDF.VALIDATE` command handler
///
/// Syntax: `RDF.VALIDATE` <`graph_key`> [SHAPES <named graph>] [FORMAT turtle|rdf+json|rdf+xml]
///         [TIMEOUT <ms>]
///
/// Returns: Array with [`conforms`, `results`, `report`], with 1 or 0 for `conforms`
pub fn rdf_validate(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    let args = ValidateArgs::parse(&args)?;
    validate_graph_key(args.graph_key)?;
    let start = Instant::now();
    let deadline = start
        .checked_add(args.timeout)
        .ok_or(ValkeyError::Str("The time limit is too large"))?;
    let data = read(ctx, args.graph_key, None, deadline)?;
    let shapes = args
        .shapes
        .map(|graph| read(ctx, args.graph_key, Some(graph), deadline))
        .transpose()?;
    let report =
        validate(&data, shapes.as_deref(), Some(deadline)).map_err(|error| match error {
            ValidationError::Invalid(message) => ValkeyError::String(message),
            ValidationError::Timeout => timed_out(),
        })?;
    let triples = ConstructResults::with_triples(report.triples);
    let text =
        format_construct_results(&triples, args.format, start, Some(args.timeout), MAX_REPORT)?;
    Ok(ValkeyValue::Array(vec![
        ValkeyValue::Integer(i64::from(report.conforms)),
        ValkeyValue::Integer(report.results as i64),
        ValkeyValue::BulkString(text),
    ]))
}
