//! RDF.VALIDATE Command Implementation
//!
//! Validates the default graph with SHACL shapes from the same graph or from a named graph.

use std::time::{Duration, Instant};

use falkorsemantic_mapper::graph::{escape_cypher_literal, NAMED_STATEMENT_TYPE};
use falkorsemantic_mapper::query::{
    CypherExecutor, CypherValue, QueryConfig, QueryExecutor, QueryResult,
};
use falkorsemantic_parser::rdf::{Iri, Object, Subject, Triple};
use falkorsemantic_parser::results::{ConstructResults, Term};
use falkorsemantic_parser::shacl::{validate, ValidationError, MAX_REPORT};
use falkorsemantic_parser::SparqlParser;
use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use super::rdf_query::{format_construct_results, translate, OutputFormat, RedisCypherExecutor};
use super::utils::validate_graph_key;

/// The statements to read, which are all kept in memory
const MAX_STATEMENTS: usize = 500_000;

/// The most characters that the terms of these statements can have. Each statement has its own copy
/// of its terms, so a few long terms could otherwise use any amount of memory.
const MAX_CHARACTERS: usize = 64 * 1024 * 1024;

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

/// Cypher for the number of statements, up to one more than the limit, and the size of their terms
fn size_query(graph: Option<&str>) -> String {
    let filter = graph.map_or_else(
        || format!("type(e) <> '{NAMED_STATEMENT_TYPE}'"),
        |graph| {
            let graph = escape_cypher_literal(graph);
            format!("type(e) = '{NAMED_STATEMENT_TYPE}' AND e.graph = '{graph}'")
        },
    );
    let sizes = [
        "s.uri",
        "e.predicate",
        "o.uri",
        "o.value",
        "o.datatype",
        "o.language",
    ];
    let sizes = sizes.map(|text| format!("size(coalesce(toString({text}), ''))"));
    format!(
        "MATCH (s)-[e]->(o) WHERE e.predicate IS NOT NULL AND {filter} \
         WITH s, e, o LIMIT {} RETURN count(*), sum({})",
        MAX_STATEMENTS + 1,
        sizes.join(" + ")
    )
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
    let query = SparqlParser::new()
        .parse(&format!("SELECT ?s ?p ?o {{ {pattern} }}"))
        .map_err(|_| invalid)?;
    let time_left = || {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(timed_out())
        } else {
            // The executor counts in milliseconds, and 0 is no limit.
            Ok(left.max(Duration::from_millis(1)))
        }
    };
    let query_error = |error| ValkeyError::String(format!("Query error: {error}"));

    // Look at the sizes before the statements are copied.
    let executor = RedisCypherExecutor::new(ctx, key);
    let sizes = executor
        .execute_with_timeout(&size_query(graph), time_left()?)
        .map_err(|error| query_error(error.to_string()))?;
    let size = |value: &CypherValue| match value {
        CypherValue::Integer(size) => usize::try_from(*size).ok(),
        CypherValue::Float(size) => Some(*size as usize),
        _ => None,
    };
    let sizes: Vec<_> = sizes.rows.iter().flatten().map(size).collect();
    let [Some(count), Some(characters)] = sizes[..] else {
        return Err(ValkeyError::Str("The size of the graph is unknown"));
    };
    if count > MAX_STATEMENTS {
        return Err(ValkeyError::String(format!(
            "The graph has more than {MAX_STATEMENTS} statements, which is the limit for a validation"
        )));
    }
    if characters > MAX_CHARACTERS {
        return Err(ValkeyError::String(format!(
            "The terms of all statements have more than {MAX_CHARACTERS} characters, which is the \
             limit for a validation"
        )));
    }
    let config = QueryConfig::default().with_timeout(time_left()?);
    let rows = match QueryExecutor::with_config(executor, config).execute(&translate(&query)?) {
        QueryResult::Select(results) => results.bindings,
        QueryResult::Error(error) => return Err(query_error(error.to_string())),
        _ => return Err(ValkeyError::Str("Unexpected result of a query")),
    };
    let statement = |row: &falkorsemantic_parser::results::Binding| {
        let subject = match row.get("s")? {
            Term::Iri(iri) => Subject::Iri(iri.clone()),
            Term::BlankNode(node) => Subject::BlankNode(node.clone()),
            Term::Literal(_) | Term::Triple(_) => return None,
        };
        let Term::Iri(predicate) = row.get("p")? else {
            return None;
        };
        let object = match row.get("o")? {
            Term::Iri(iri) => Object::Iri(iri.clone()),
            Term::BlankNode(node) => Object::BlankNode(node.clone()),
            Term::Literal(literal) => Object::Literal(literal.clone()),
            Term::Triple(triple) => Object::Triple(triple.clone()),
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
