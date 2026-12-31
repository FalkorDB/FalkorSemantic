//! RDF.INSERT Command Implementation
//!
//! Inserts RDF data into a `FalkorDB` graph with support for multiple formats,
//! batch processing, and atomic transactions.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::Path;
use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use super::indexes::{ensure_indexes, wait_for_indexes};
use super::jsonld_contexts::{Contexts, FETCH_TIMEOUT};
use super::rdf_delete::{reply_rows, statistic};
use super::rdf_graph::{check_registration_permissions, is_registered, register_graph};
use super::remote::{Document, Downloads};
use super::scheduling::{can_block, run_in_thread, run_remote, MainThread, Slot, Task};
use super::utils::{check_command_permissions, falkordb_version, validate_graph_key};

use falkorsemantic_mapper::graph::GroupedQuery;
use falkorsemantic_mapper::Mapper;
use falkorsemantic_parser::formats::{
    parse_jsonld, parse_n3, parse_rdfa, parse_rdfxml, NQuadsReader, NTriplesReader, TriGReader,
    EXPANSION_ADVICE,
};
use falkorsemantic_parser::rdf::{BlankNode, GraphName, Iri, Quad, Skolemizer, Subject, Triple};
use falkorsemantic_parser::TurtleParser;

/// Supported RDF formats
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RdfFormat {
    /// Turtle format
    Turtle,
    /// N-Triples format
    NTriples,
    /// N-Quads format
    NQuads,
    /// TriG format (Turtle with named graphs)
    TriG,
    /// RDF/XML format
    RdfXml,
    /// HTML with RDFa attributes
    Rdfa,
    /// JSON-LD format
    JsonLd,
    /// Notation3, of which only what RDF can represent is read
    N3,
}

impl RdfFormat {
    /// Parse format from string
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "turtle" | "ttl" => Some(Self::Turtle),
            "ntriples" | "nt" => Some(Self::NTriples),
            "nquads" | "nq" => Some(Self::NQuads),
            "trig" => Some(Self::TriG),
            "rdfxml" | "rdf+xml" => Some(Self::RdfXml),
            "n3" | "notation3" => Some(Self::N3),
            "rdfa" | "html" => Some(Self::Rdfa),
            "jsonld" | "json-ld" => Some(Self::JsonLd),
            _ => None,
        }
    }

    fn from_extension(extension: &str) -> Option<Self> {
        // Only FORMAT accepts json-ld; only path detection accepts json.
        if extension.eq_ignore_ascii_case("json") {
            Some(Self::JsonLd)
        } else if ["rdf", "owl"]
            .iter()
            .any(|e| extension.eq_ignore_ascii_case(e))
        {
            Some(Self::RdfXml)
        } else if ["htm", "xhtml"]
            .iter()
            .any(|e| extension.eq_ignore_ascii_case(e))
        {
            Some(Self::Rdfa)
        } else if extension.eq_ignore_ascii_case("json-ld") {
            None
        } else {
            Self::from_str(extension)
        }
    }

    /// The format of a document from another server. Many servers have no type for RDF files, so the
    /// extension counts if the type is not one for RDF.
    fn of_document(document: &Document) -> Option<Self> {
        match document.media_type.as_str() {
            "text/turtle" | "application/x-turtle" => Some(Self::Turtle),
            "application/n-triples" => Some(Self::NTriples),
            "application/n-quads" => Some(Self::NQuads),
            "application/trig" => Some(Self::TriG),
            "application/rdf+xml" => Some(Self::RdfXml),
            "application/ld+json" => Some(Self::JsonLd),
            "text/n3" | "text/rdf+n3" => Some(Self::N3),
            "text/html" | "application/xhtml+xml" => Some(Self::Rdfa),
            _ => {
                let end = document.iri.find(['?', '#']);
                let path = &document.iri[..end.unwrap_or(document.iri.len())];
                detect_format_from_path(Path::new(path))
            }
        }
    }

    /// Detect format from content
    pub(super) fn detect(content: &str) -> Self {
        let trimmed = content.trim_start_matches('\u{FEFF}').trim();
        if looks_like_jsonld(trimmed) {
            return Self::JsonLd;
        }
        if looks_like_html(trimmed) {
            return Self::Rdfa;
        }
        if looks_like_xml(trimmed) {
            return Self::RdfXml;
        }

        let mut format = Self::NTriples;
        for line in trimmed.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if starts_with_graph_keyword(line) {
                return Self::TriG;
            }
            // A later GRAPH keyword takes precedence over any Turtle syntax.
            if format == Self::NTriples && has_turtle_syntax(line) {
                format = Self::Turtle;
            }
        }

        format
    }
}

pub(super) fn detect_format_from_path(path: &Path) -> Option<RdfFormat> {
    path.extension()
        .and_then(|ext| ext.to_str())
        .and_then(RdfFormat::from_extension)
}

fn looks_like_jsonld(content: &str) -> bool {
    content.starts_with(['{', '['])
}

/// Other elements, such as `<p>`, could also be relative IRIs.
fn looks_like_html(content: &str) -> bool {
    ["<!DOCTYPE html", "<html"].iter().any(|start| {
        content
            .get(..start.len())
            .is_some_and(|text| text.eq_ignore_ascii_case(start))
            && {
                let rest = &content[start.len()..];
                rest.starts_with(['>', ' ', '\t', '\n', '\r', '\u{c}']) || rest.starts_with("/>")
            }
    })
}

/// Whether data that looks like HTML can start with the relative IRI `<html>` of Turtle
fn can_be_turtle(html: &str) -> bool {
    let html = html.trim_start_matches('\u{FEFF}').trim_start();
    ["<html>", "<html/>"].iter().any(|start| {
        html.get(..start.len())
            .is_some_and(|text| text.eq_ignore_ascii_case(start))
    })
}

/// `<rdf:RDF>` alone could also be an IRI. The element needs an attribute to declare `rdf`.
fn looks_like_xml(content: &str) -> bool {
    ["<?xml", "<!--", "<!DOCTYPE"]
        .iter()
        .any(|start| content.starts_with(start))
        || content
            .strip_prefix("<rdf:RDF")
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

fn starts_with_graph_keyword(line: &str) -> bool {
    line.get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("GRAPH"))
        && matches!(line.as_bytes().get(5), Some(b' ' | b'\t'))
}

fn has_turtle_syntax(line: &str) -> bool {
    line.starts_with("@prefix")
        || line.starts_with("@base")
        || line.starts_with("PREFIX")
        || line.starts_with("BASE")
        || line.contains(';')
        || (line.contains(',') && !line.starts_with('<'))
        || (!line.starts_with(['<', '_'])
            && line.split_whitespace().any(|word| {
                word.contains(':')
                    && !word.starts_with(['<', '"'])
                    && !word.starts_with("_:")
                    && !word.starts_with("^^")
            }))
}

pub(super) fn parse_format_option(value: Option<&ValkeyString>) -> Result<RdfFormat, ValkeyError> {
    let format = value
        .ok_or(ValkeyError::Str(
            "FORMAT requires a value (turtle, ntriples, nquads, trig, rdfxml, jsonld, n3, rdfa)",
        ))?
        .try_as_str()
        .map_err(|_| ValkeyError::Str("Invalid format value"))?;
    RdfFormat::from_str(format).ok_or_else(|| {
        ValkeyError::String(format!(
            "Unknown format '{format}'. Use: turtle, ntriples, nquads, trig, rdfxml, \
             jsonld, n3, rdfa"
        ))
    })
}

/// The value of `BASE`
pub(super) fn parse_base_option(value: Option<&ValkeyString>) -> Result<&str, ValkeyError> {
    value
        .and_then(|base| base.try_as_str().ok())
        .filter(|base| Iri::is_absolute(base))
        .ok_or(ValkeyError::Str("BASE requires an absolute IRI"))
}

/// The base IRI after `SKOLEMIZE` or `DESKOLEMIZE`
pub(super) fn parse_skolem_base(
    option: &str,
    value: Option<&ValkeyString>,
) -> Result<Skolemizer, ValkeyError> {
    let base = value
        .and_then(|base| base.try_as_str().ok())
        .ok_or_else(|| {
            ValkeyError::String(format!("{} requires a base IRI", option.to_uppercase()))
        })?;
    Skolemizer::new(base).map_err(ValkeyError::String)
}

/// What happened to a list of statements sent to `FalkorDB`
#[derive(Debug, Default)]
pub(super) struct Execution {
    /// Number of statements executed successfully
    pub(super) executed: usize,
    /// Number of statements that failed
    pub(super) errors: usize,
    /// Message of the first failure
    pub(super) first_error: Option<String>,
}

/// Parse command arguments
struct InsertArgs<'a> {
    graph_key: &'a str,
    data: &'a str,
    format: Option<RdfFormat>,
    atomic: bool,
    base: Option<&'a str>,
    skolemizer: Option<Skolemizer>,
}

impl<'a> InsertArgs<'a> {
    fn parse(args: &'a [ValkeyString]) -> Result<Self, ValkeyError> {
        // args[0] is the command name
        if args.len() < 3 {
            return Err(ValkeyError::WrongArity);
        }

        let graph_key = args[1]
            .try_as_str()
            .map_err(|_| ValkeyError::String("Invalid graph key".into()))?;
        let data = args[2]
            .try_as_str()
            .map_err(|_| ValkeyError::String("Invalid data".into()))?;

        let mut format = None;
        let mut atomic = false;
        let mut base = None;
        let mut skolemizer = None;

        // Parse optional arguments
        let mut options = args[3..].iter();
        while let Some(arg) = options.next() {
            let arg = arg
                .try_as_str()
                .map_err(|_| ValkeyError::String("Invalid argument".into()))?;

            match arg.to_uppercase().as_str() {
                "FORMAT" => {
                    format = Some(parse_format_option(options.next())?);
                }
                "ATOMIC" => {
                    atomic = true;
                }
                "BASE" => {
                    base = Some(parse_base_option(options.next())?);
                }
                "SKOLEMIZE" => {
                    skolemizer = Some(parse_skolem_base(arg, options.next())?);
                }
                _ => {
                    return Err(ValkeyError::String(format!("Unknown argument: {arg}")));
                }
            }
        }

        Ok(InsertArgs {
            graph_key,
            data,
            format,
            atomic,
            base,
            skolemizer,
        })
    }
}

/// Parse RDF data into triples
pub(super) fn parse_rdf(
    data: &str,
    format: RdfFormat,
    base: Option<&str>,
) -> Result<Vec<Triple>, String> {
    match format {
        RdfFormat::Turtle => {
            let base = base.map(Iri::new).transpose().map_err(|e| e.to_string())?;
            let mut parser = base.map_or_else(TurtleParser::new, TurtleParser::with_base);
            parser.parse(data).map_err(|e| e.to_string())
        }
        RdfFormat::NTriples => {
            let reader = NTriplesReader::new();
            reader.parse_all_str(data).map_err(|e| e.to_string())
        }
        RdfFormat::RdfXml => parse_rdfxml(data, base).map_err(|e| e.to_string()),
        RdfFormat::Rdfa => parse_rdfa(data, base).map_err(|e| e.to_string()),
        RdfFormat::NQuads | RdfFormat::TriG | RdfFormat::JsonLd | RdfFormat::N3 => {
            Err("Quad format requires dataset parsing".into())
        }
    }
}

pub(super) fn blank_node_scope() -> Result<String, String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| format!("Cannot scope RDF blank nodes: {e}"))?;
    Ok(format!("b{:032x}", u128::from_ne_bytes(bytes)))
}

/// Parse a dataset. Also returns how many statements of N3 are left out.
pub(super) fn parse_dataset(
    data: &str,
    format: RdfFormat,
    base: Option<&str>,
    scope: &str,
    contexts: &Contexts,
) -> Result<(Vec<Quad>, Option<usize>), String> {
    if format != RdfFormat::N3 {
        return Ok((parse_quads(data, format, base, scope, contexts)?, None));
    }
    let document = parse_n3(data, base, Some(scope)).map_err(|e| e.to_string())?;
    if document.left_out > 0 {
        log::warn!(
            "{} statements of an N3 document are not stored: RDF cannot represent them",
            document.left_out
        );
    }
    Ok((document.quads, Some(document.left_out)))
}

/// Parse a document from another server. All of its blank nodes get the scope. The statements can
/// have at most `max_bytes`. Also returns how many statements of N3 are left out.
pub(super) fn parse_document(
    document: &Document,
    scope: &str,
    contexts: &Contexts,
    max_bytes: usize,
) -> Result<(Vec<Quad>, usize), String> {
    let format = RdfFormat::of_document(document).ok_or_else(|| {
        format!(
            "neither its type '{}' nor its extension is one for RDF",
            document.media_type
        )
    })?;
    let (data, base) = (document.text.as_str(), Some(document.iri.as_str()));
    if matches!(
        format,
        RdfFormat::NQuads | RdfFormat::TriG | RdfFormat::JsonLd | RdfFormat::N3
    ) {
        let (quads, left_out) = parse_dataset(data, format, base, scope, contexts)?;
        return Ok((quads, left_out.unwrap_or(0)));
    }
    let triples = parse_rdf(data, format, base)?;
    let mut bytes = 0;
    let quads = triples.into_iter().map(|mut triple| {
        triple.for_each_blank_node(&mut |node| {
            *node = BlankNode::new(format!("{scope}_{}", node.label()));
        });
        bytes += triple.text_len();
        if bytes > max_bytes {
            return Err("the document has too much text with the labels of its blank nodes".into());
        }
        Ok(Quad::in_default_graph(triple))
    });
    Ok((quads.collect::<Result<_, String>>()?, 0))
}

pub(super) fn parse_quads(
    data: &str,
    format: RdfFormat,
    base: Option<&str>,
    scope: &str,
    contexts: &Contexts,
) -> Result<Vec<Quad>, String> {
    match format {
        RdfFormat::NQuads => NQuadsReader::new()
            .with_blank_node_prefix(scope)
            .parse_all_str(data),
        RdfFormat::TriG => {
            let mut reader = TriGReader::new().with_blank_node_prefix(scope);
            if let Some(base) = base {
                let base = base.parse();
                let base = base.map_err(|e| format!("Invalid base IRI: {e}"))?;
                reader = reader.with_base_iri(base);
            }
            reader.parse_all_str(data)
        }
        RdfFormat::JsonLd => parse_jsonld(data, base, Some(scope), |iri| contexts.load(iri)),
        _ => return Err(format!("Not a quad format: {format:?}")),
    }
    .map_err(|e| e.to_string())
}

const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";

/// Map quads to statements. Default-graph triples keep the per-subject mapping, including
/// collection arrays; named statements are mapped one by one and never touch node properties.
/// Lists reaching a blank node in `keep` (`_:label`) or one a named statement uses stay triples.
pub(super) fn map_quads(
    mapper: &Mapper,
    quads: &[Quad],
    keep: &HashSet<String>,
) -> Result<Vec<String>, String> {
    let (defaults, kept) = default_triples(quads, keep);
    let mut statements = if defaults.is_empty() {
        Vec::new()
    } else {
        mapper
            .map_triples_keeping_lists(&defaults, &kept)
            .map_err(|e| e.to_string())?
    };
    for quad in quads.iter().filter(|quad| !quad.is_default_graph()) {
        statements.extend(mapper.map_quad(quad).map_err(|e| e.to_string())?);
    }
    Ok(statements)
}

/// The triples of the default graph, and the list nodes among them that must stay triples because
/// a named graph uses them or they are in `keep`
pub(super) fn default_triples(
    quads: &[Quad],
    keep: &HashSet<String>,
) -> (Vec<Triple>, HashSet<String>) {
    let defaults: Vec<Triple> = quads
        .iter()
        .filter(|quad| quad.is_default_graph())
        .map(|quad| quad.triple.clone())
        .collect();
    let mut named: HashSet<&str> = HashSet::new();
    for quad in quads.iter().filter(|quad| !quad.is_default_graph()) {
        let nodes = quad.triple.blank_nodes().into_iter();
        named.extend(nodes.map(BlankNode::label));
        if let Some(GraphName::BlankNode(node)) = &quad.graph {
            named.insert(node.label());
        }
    }
    // Only this batch's list nodes matter, so the set stays proportional to the batch.
    let mut kept: HashSet<String> = HashSet::new();
    for triple in &defaults {
        let predicate = triple.predicate.as_str();
        if let (Subject::BlankNode(node), true) = (
            &triple.subject,
            predicate == RDF_FIRST || predicate == RDF_REST,
        ) {
            let id = format!("_:{}", node.label());
            if named.contains(node.label()) || keep.contains(&id) {
                kept.insert(id);
            }
        }
    }
    (defaults, kept)
}

/// Two ways to write the same data
#[derive(Debug)]
pub(super) struct Writes {
    /// The statements in Cypher
    pub(super) statements: Vec<String>,
    /// The steps for [`execute_grouped`]
    grouped: Option<Vec<GroupedQuery>>,
}

impl Writes {
    /// See [`map_quads`].
    pub(super) fn of_quads(
        mapper: &Mapper,
        quads: &[Quad],
        keep: &HashSet<String>,
    ) -> Result<Self, String> {
        let statements =
            map_quads(mapper, quads, keep).map_err(|e| format!("Mapping error: {e}"))?;
        let (defaults, kept) = default_triples(quads, keep);
        let grouped = mapper.map_grouped(&defaults, &kept, quads);
        Ok(Self {
            statements,
            grouped,
        })
    }
}

/// What an insert writes
#[derive(Debug)]
pub(super) struct PreparedInsert {
    /// The number of statements in RDF
    count: usize,
    writes: Writes,
    /// How many statements of N3 are left out
    left_out: Option<usize>,
}

/// Read and map the data. This is everything that an insert does before it writes.
pub(super) fn prepare_insert(
    data: &str,
    format: RdfFormat,
    auto_detected: bool,
    base: Option<&str>,
    skolemizer: Option<&Skolemizer>,
    contexts: &Contexts,
) -> Result<PreparedInsert, String> {
    let (statements, left_out) = read_statements(data, format, auto_detected, base, contexts)?;
    let mapper = Mapper::new();
    let (count, writes) = match (statements, skolemizer) {
        (Statements::Triples(triples), None) => (
            triples.len(),
            Writes {
                statements: mapper
                    .map_triples(&triples)
                    .map_err(|e| format!("Mapping error: {e}"))?,
                grouped: mapper.map_grouped(&triples, &HashSet::new(), []),
            },
        ),
        (statements, skolemizer) => {
            let mut quads = match statements {
                Statements::Quads(quads) => quads,
                Statements::Triples(triples) => {
                    triples.into_iter().map(Quad::in_default_graph).collect()
                }
            };
            // Skolemizing removes repeated statements.
            let count = quads.len();
            if let Some(skolemizer) = skolemizer {
                skolemizer.skolemize(&mut quads)?;
            }
            (count, Writes::of_quads(&mapper, &quads, &HashSet::new())?)
        }
    };
    Ok(PreparedInsert {
        count,
        writes,
        left_out,
    })
}

/// The statements of the data for an insert
pub(super) enum Statements {
    Triples(Vec<Triple>),
    Quads(Vec<Quad>),
}

/// Read the data. Also returns how many statements of N3 are left out.
pub(super) fn read_statements(
    data: &str,
    mut format: RdfFormat,
    auto_detected: bool,
    base: Option<&str>,
    contexts: &Contexts,
) -> Result<(Statements, Option<usize>), String> {
    let parse_quads = |format, base, scope: &str| parse_quads(data, format, base, scope, contexts);
    if auto_detected && format == RdfFormat::Rdfa && can_be_turtle(data) {
        // HTML is never valid Turtle. Problems with the base IRI are found when the document is
        // read again.
        let any_base = Some("http://e.org/");
        let is_valid = |result: Result<(), String>| match result {
            Err(error) if error.ends_with(EXPANSION_ADVICE) => Err(format!(
                "The data can be HTML or Turtle. Set FORMAT to rdfa or turtle. As Turtle: {error}"
            )),
            result => Ok(result.is_ok()),
        };
        if is_valid(parse_rdf(data, RdfFormat::Turtle, any_base).map(drop))? {
            format = RdfFormat::Turtle;
        } else {
            let scope = blank_node_scope()?;
            if is_valid(parse_quads(RdfFormat::TriG, any_base, &scope).map(drop))? {
                format = RdfFormat::TriG;
            }
        }
    }
    match format {
        RdfFormat::N3 => parse_dataset(data, format, base, &blank_node_scope()?, contexts)
            .map(|(quads, left_out)| (Statements::Quads(quads), left_out))
            .map_err(|e| format!("Parse error: {e}")),
        RdfFormat::NQuads | RdfFormat::TriG | RdfFormat::JsonLd => {
            let scope = blank_node_scope()?;
            parse_quads(format, base, &scope)
                .or_else(|error| {
                    // Turtle and TriG can also start with `[` or `{`.
                    let other = (auto_detected && format == RdfFormat::JsonLd)
                        .then(|| parse_quads(RdfFormat::TriG, base, &scope).ok());
                    other.flatten().ok_or(error)
                })
                .map(|quads| (Statements::Quads(quads), None))
                .map_err(|e| format!("Parse error: {e}"))
        }
        _ => match parse_rdf(data, format, base) {
            Ok(triples) => Ok((Statements::Triples(triples), None)),
            Err(error) => {
                if auto_detected {
                    // Mixed datasets can start with default triples or Turtle directives.
                    let scope = blank_node_scope()?;
                    for candidate in [RdfFormat::NQuads, RdfFormat::TriG] {
                        if let Ok(quads) = parse_quads(candidate, base, &scope) {
                            return Ok((Statements::Quads(quads), None));
                        }
                    }
                }
                Err(format!("Parse error: {error}"))
            }
        },
    }
}

/// Inserts with fewer statements do not wait for new indexes.
const WAIT_STATEMENTS: usize = 20;

/// Inserts with fewer statements do not group them.
const GROUPED_STATEMENTS: usize = 2;

/// Run each statement as its own `GRAPH.QUERY`, carrying on after a failure
pub(super) fn execute_statements(
    ctx: &Context,
    graph_key: &str,
    statements: &[String],
) -> Execution {
    let mut execution = Execution::default();

    if !statements.is_empty() {
        if let Err(error) = ensure_indexes(ctx, graph_key) {
            execution.errors = statements.len();
            execution.first_error = Some(format!("Creating the indexes failed: {error}"));
        }
    }
    // Without the indexes and keys, the statements could add nodes that the graph already has.
    let runnable = if execution.errors == 0 {
        statements
    } else {
        &[]
    };
    for statement in runnable {
        match super::utils::call_replicated(ctx, "GRAPH.QUERY", &[graph_key, statement.as_str()]) {
            Ok(_) => execution.executed += 1,
            Err(e) => {
                execution.errors += 1;
                execution
                    .first_error
                    .get_or_insert_with(|| format!("Query error: {e:?}"));
            }
        }
    }

    if let Some(message) = &execution.first_error {
        log::error!(
            "{} of {} statements failed on graph {graph_key}; first: {message}",
            execution.errors,
            statements.len()
        );
    }

    execution
}

/// Write a batch with the `grouped` queries, which leave the same graph as the `statements`.
///
/// The statements run instead if there are no more of them than queries, or if the graph has
/// constraints, so that `FalkorDB` rejects or stores each subject as a whole. They also run after a
/// grouped query failed, to store all other subjects and to count the errors.
pub(super) fn execute_grouped(
    ctx: &Context,
    graph_key: &str,
    grouped: Option<&[GroupedQuery]>,
    statements: &[String],
) -> Execution {
    let grouped =
        grouped.filter(|steps| needs_fewer_queries(falkordb_version(), steps, statements.len()));
    match grouped.map_or(Ok(None), |steps| write_grouped(ctx, graph_key, steps)) {
        Ok(Some(_)) => {
            return Execution {
                executed: statements.len(),
                ..Execution::default()
            }
        }
        Ok(None) => {}
        Err(error) => log::error!("A grouped write failed on graph {graph_key}: {error}"),
    }
    execute_statements(ctx, graph_key, statements)
}

/// Whether one query can write all steps. Older versions of `FalkorDB` lose nodes without an error if
/// a query has `UNWIND … MERGE` for two labels.
const fn can_join(version: i64, steps: &[GroupedQuery]) -> bool {
    version >= 60401 && GroupedQuery::can_join(steps)
}

/// Whether the steps need fewer queries than the statements. Data can need a step for each value.
const fn needs_fewer_queries(version: i64, steps: &[GroupedQuery], statements: usize) -> bool {
    can_join(version, steps) || steps.len() < statements
}

/// The steps with which an insert replaces its statements. More than one query would not write each
/// subject in one transaction.
fn insert_steps(version: i64, writes: &Writes) -> Option<&[GroupedQuery]> {
    let steps = writes.grouped.as_deref()?;
    (writes.statements.len() >= GROUPED_STATEMENTS && can_join(version, steps)).then_some(steps)
}

/// Write all data with one query, and return the number of new relationships. Returns nothing if
/// the statements must run instead.
pub(super) fn write_joined(ctx: &Context, graph_key: &str, writes: &Writes) -> Option<i64> {
    let steps = insert_steps(falkordb_version(), writes)?;
    write_grouped(ctx, graph_key, steps).unwrap_or_else(|error| {
        log::error!("A grouped write failed on graph {graph_key}: {error}");
        None
    })
}

/// Returns the number of new relationships, or nothing if the graph has constraints.
fn write_grouped(
    ctx: &Context,
    graph_key: &str,
    grouped: &[GroupedQuery],
) -> Result<Option<i64>, ValkeyError> {
    let count = |reply| -> Result<i64, ValkeyError> {
        let rows = reply_rows(reply, |row| match row {
            [ValkeyValue::Integer(count)] => Some(*count),
            _ => None,
        })?;
        Ok(rows.first().copied().unwrap_or_default())
    };
    ensure_indexes(ctx, graph_key)?;
    let constraints = "CALL db.constraints() YIELD type RETURN count(type)";
    if count(super::utils::call(
        ctx,
        "GRAPH.QUERY",
        &[graph_key, constraints],
    )?)? > 0
    {
        return Ok(None);
    }
    let mut created = 0;
    for (query, rows) in GroupedQuery::queries(grouped, can_join(falkordb_version(), grouped)) {
        let reply = super::utils::call_replicated(ctx, "GRAPH.QUERY", &[graph_key, &query])?;
        created += statistic(&reply, "Relationships created:");
        let written = count(reply)?;
        // A missing node would drop its row without an error.
        if usize::try_from(written).map_or(true, |written| written < rows) {
            return Err(ValkeyError::String(format!(
                "{written} of {rows} rows were written"
            )));
        }
    }
    Ok(Some(created))
}

fn execute_atomic(
    ctx: &Context,
    graph_key: &str,
    statements: &[String],
) -> Result<Execution, ValkeyError> {
    let query = Mapper::new()
        .compose_atomic(statements)
        .map_err(|e| ValkeyError::String(e.to_string()))?;
    let mut execution = execute_statements(ctx, graph_key, &[query]);
    // The one query holds every statement, so they all ran or none did.
    execution.executed *= statements.len();
    Ok(execution)
}

fn write_insert(
    ctx: &Context,
    graph_key: &str,
    writes: &Writes,
    atomic: bool,
) -> Result<Execution, ValkeyError> {
    let statements = &writes.statements;
    let needs_registration = !statements.is_empty() && !is_registered(ctx, graph_key)?;
    if needs_registration {
        check_registration_permissions(ctx, graph_key)?;
    }

    let execution = if atomic && !statements.is_empty() {
        execute_atomic(ctx, graph_key, statements)?
    } else {
        let steps = insert_steps(falkordb_version(), writes);
        execute_grouped(ctx, graph_key, steps, statements)
    };

    if needs_registration && execution.executed > 0 {
        register_graph(ctx, graph_key).map_err(|error| {
            ValkeyError::String(format!(
                "Graph data was written but registration failed: {error}"
            ))
        })?;
    }
    Ok(execution)
}

/// RDF.INSERT command handler
///
/// Syntax: RDF.INSERT <`graph_key`> <data> [FORMAT turtle|ntriples|nquads|trig|rdfxml|jsonld|n3|rdfa]
///         [ATOMIC] [BASE iri] [SKOLEMIZE base]
///
/// Arguments:
/// - `graph_key`: The `FalkorDB` graph name to insert into
/// - data: RDF data as a string
/// - FORMAT: Optional format specifier (auto-detected if not provided)
/// - ATOMIC: Optional flag to execute all inserts as a single transaction. Input too large for one
///   transaction is refused before anything is written.
/// - BASE: Optional IRI of the document, for its relative IRIs
/// - SKOLEMIZE: Optional base IRI. Blank nodes become IRIs that depend on their statements only.
///
/// Returns: Array with [`triples_parsed`, `statements_executed`, errors]
pub fn rdf_insert(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    // Parse arguments
    let parsed_args = InsertArgs::parse(&args)?;
    validate_graph_key(parsed_args.graph_key)?;

    log::debug!(
        "RDF.INSERT graph={} format={:?} atomic={}",
        parsed_args.graph_key,
        parsed_args.format,
        parsed_args.atomic
    );

    // Detect or use specified format
    let format = parsed_args
        .format
        .unwrap_or_else(|| RdfFormat::detect(parsed_args.data));

    log::trace!("Using format: {format:?}");

    // Parse RDF data
    let contexts = Contexts::available();
    let prepared = prepare_insert(
        parsed_args.data,
        format,
        parsed_args.format.is_none(),
        parsed_args.base,
        parsed_args.skolemizer.as_ref(),
        &contexts,
    );
    if prepared.is_err() && contexts.needs_download() {
        return insert_with_downloads(ctx, parsed_args, format);
    }
    let prepared = prepared.map_err(ValkeyError::String)?;
    if can_block(ctx) && needs_indexes(&prepared, parsed_args.atomic) {
        // Without a place, the insert is slow, but correct.
        if let Some(slot) = Slot::for_import() {
            if create_indexes(ctx, parsed_args.graph_key)? {
                let key = parsed_args.graph_key.to_owned();
                return run_in_thread(ctx, "RDF.INSERT", slot, move |main| {
                    wait_for_indexes(main, &key)?;
                    main.run(move |ctx| finish_insert(ctx, &key, prepared, false))?
                });
            }
        }
    }
    finish_insert(ctx, parsed_args.graph_key, prepared, parsed_args.atomic)
}

/// Whether an insert is slow without indexes. `ATOMIC` input is small, and can be refused, which must
/// leave nothing behind.
fn needs_indexes(prepared: &PreparedInsert, atomic: bool) -> bool {
    !atomic && prepared.writes.statements.len() >= WAIT_STATEMENTS
}

/// Create the indexes, and return whether to wait for them.
fn create_indexes(ctx: &Context, graph_key: &str) -> Result<bool, ValkeyError> {
    if !is_registered(ctx, graph_key)? {
        check_registration_permissions(ctx, graph_key)?;
    }
    // The insert reports an error itself.
    Ok(ensure_indexes(ctx, graph_key).unwrap_or(false))
}

fn insert_in_thread(
    main: &MainThread,
    key: String,
    prepared: PreparedInsert,
    atomic: bool,
) -> ValkeyResult {
    if needs_indexes(&prepared, atomic) {
        let graph = key.clone();
        if main.run(move |ctx| create_indexes(ctx, &graph))?? {
            wait_for_indexes(main, &key)?;
        }
    }
    main.run(move |ctx| finish_insert(ctx, &key, prepared, atomic))?
}

/// Fetch the JSON-LD contexts and insert the data, while other clients can work.
fn insert_with_downloads(ctx: &Context, args: InsertArgs, format: RdfFormat) -> ValkeyResult {
    // Only a user who can write lets the server contact another one.
    check_command_permissions(ctx, "GRAPH.QUERY", &[args.graph_key, ""])?;
    let key = args.graph_key.to_owned();
    let data = args.data.to_owned();
    let base = args.base.map(str::to_owned);
    let auto_detected = args.format.is_none();
    let (skolemizer, atomic) = (args.skolemizer, args.atomic);
    run_remote(ctx, &REMOTE_CONTEXT, move |main| {
        let downloads = RefCell::new(Downloads::new(Some(FETCH_TIMEOUT)));
        let prepared = prepare_insert(
            &data,
            format,
            auto_detected,
            base.as_deref(),
            skolemizer.as_ref(),
            &Contexts::with_downloads(&downloads),
        )
        .map_err(ValkeyError::String)?;
        insert_in_thread(main, key, prepared, atomic)
    })
}

/// An import that must fetch JSON-LD contexts
pub(super) const REMOTE_CONTEXT: Task = Task {
    name: "Fetching a JSON-LD context",
    writes: true,
};

fn finish_insert(
    ctx: &Context,
    graph_key: &str,
    prepared: PreparedInsert,
    atomic: bool,
) -> ValkeyResult {
    let PreparedInsert {
        count: triples_count,
        writes,
        left_out,
    } = prepared;

    log::trace!("Parsed {triples_count} triples");

    if triples_count == 0 {
        // Return early if no triples
        return Ok(reply(0, &Execution::default(), left_out));
    }

    let execution = write_insert(ctx, graph_key, &writes, atomic)?;

    log::debug!(
        "Insert complete: parsed={triples_count}, generated={}, executed={}, errors={}",
        writes.statements.len(),
        execution.executed,
        execution.errors
    );

    Ok(reply(triples_count, &execution, left_out))
}

/// Statistics as an array: [`triples_parsed`, `statements_executed`, errors], and for N3 also the
/// number of statements that are left out
fn reply(count: usize, execution: &Execution, left_out: Option<usize>) -> ValkeyValue {
    let numbers = [count, execution.executed, execution.errors];
    let numbers = numbers.into_iter().chain(left_out);
    ValkeyValue::Array(
        numbers
            .map(|number| ValkeyValue::Integer(number as i64))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert(data: &str, format: RdfFormat, auto_detected: bool) -> (usize, Vec<String>) {
        let contexts = Contexts::available();
        let insert = prepare_insert(data, format, auto_detected, None, None, &contexts).unwrap();
        (insert.count, insert.writes.statements)
    }

    #[test]
    fn only_new_versions_of_falkordb_get_joined_steps() {
        let writes = |data: &str| {
            let contexts = Contexts::available();
            prepare_insert(data, RdfFormat::NTriples, false, None, None, &contexts)
                .unwrap()
                .writes
        };
        let two = writes("<urn:a> <urn:p> \"1\" .\n<urn:b> <urn:p> \"2\" .\n");
        let steps = two.grouped.as_deref().unwrap();
        assert!(steps.len() > 1);
        // 0 is an unknown version.
        for (version, is_joined) in [(0, false), (60400, false), (60401, true), (60500, true)] {
            assert_eq!(can_join(version, steps), is_joined, "{version}");
            assert_eq!(
                insert_steps(version, &two).is_some(),
                is_joined,
                "{version}"
            );
        }

        let one = writes("<urn:a> <urn:p> \"1\" .\n");
        assert!(insert_steps(60401, &one).is_none());
        let many: String = (0..60)
            .map(|i| format!("<urn:s{i}> <http://e/p{i}> \"{i}\" .\n"))
            .collect();
        assert!(insert_steps(60401, &writes(&many)).is_none());

        for (version, statements, is_better) in [
            (60401, 1, true),
            (60400, steps.len(), false),
            (60400, steps.len() + 1, true),
        ] {
            let is_grouped = needs_fewer_queries(version, steps, statements);
            assert_eq!(is_grouped, is_better, "{version} {statements}");
        }
    }

    #[test]
    fn test_format_from_str() {
        assert_eq!(RdfFormat::from_str("turtle"), Some(RdfFormat::Turtle));
        assert_eq!(RdfFormat::from_str("TTL"), Some(RdfFormat::Turtle));
        assert_eq!(RdfFormat::from_str("ntriples"), Some(RdfFormat::NTriples));
        assert_eq!(RdfFormat::from_str("NT"), Some(RdfFormat::NTriples));
        assert_eq!(RdfFormat::from_str("nquads"), Some(RdfFormat::NQuads));
        assert_eq!(RdfFormat::from_str("jsonld"), Some(RdfFormat::JsonLd));
        assert_eq!(RdfFormat::from_str("json-ld"), Some(RdfFormat::JsonLd));
        assert_eq!(RdfFormat::from_str("unknown"), None);
    }

    #[test]
    fn test_format_detection_turtle() {
        let turtle = "@prefix ex: <http://example.org/> .\nex:s ex:p ex:o .";
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);

        let turtle2 = "PREFIX ex: <http://example.org/>\nex:s ex:p ex:o .";
        assert_eq!(RdfFormat::detect(turtle2), RdfFormat::Turtle);
    }

    #[test]
    fn test_format_detection_ntriples() {
        let nt = "<http://example.org/s> <http://example.org/p> <http://example.org/o> .";
        assert_eq!(RdfFormat::detect(nt), RdfFormat::NTriples);
    }

    #[test]
    fn test_format_detection_jsonld() {
        let jsonld = r#"{"@context": {}, "@id": "http://example.org/s"}"#;
        assert_eq!(RdfFormat::detect(jsonld), RdfFormat::JsonLd);

        let jsonld_array = r#"[{"@id": "http://example.org/s"}]"#;
        assert_eq!(RdfFormat::detect(jsonld_array), RdfFormat::JsonLd);
    }

    #[test]
    fn test_format_detection_precedence() {
        let turtle = "<urn:s> <urn:p> <urn:o> .\n@prefix ex: <urn:ex:> .";
        let trig = format!("{turtle}\nGrApH\t<urn:g> {{ ex:s ex:p ex:o . }}");
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);
        assert_eq!(RdfFormat::detect(&trig), RdfFormat::TriG);
        assert_eq!(
            RdfFormat::detect(&format!(" \n[\n{trig}\n]")),
            RdfFormat::JsonLd
        );
        assert_eq!(
            RdfFormat::detect("<urn:s> <urn:p> <urn:o> .\n# GRAPH <urn:g> {}\nGRAPHIC"),
            RdfFormat::NTriples
        );
    }

    #[test]
    fn test_path_and_content_format_detection() {
        let cases: &[(&[&str], &str, RdfFormat, RdfFormat)] = &[
            (
                &["ttl", "Turtle"],
                "@prefix ex: <urn:ex:> .\nex:s ex:p ex:o .",
                RdfFormat::Turtle,
                RdfFormat::Turtle,
            ),
            (
                &["nt", "NTriples"],
                "<urn:s> <urn:p> <urn:o> .",
                RdfFormat::NTriples,
                RdfFormat::NTriples,
            ),
            (
                &["nq", "NQuads"],
                "<urn:s> <urn:p> <urn:o> <urn:g> .",
                RdfFormat::NQuads,
                RdfFormat::NTriples, // Inline insertion tries N-Quads on parse failure.
            ),
            (
                &["TriG"],
                "GRAPH <urn:g> { <urn:s> <urn:p> <urn:o> . }",
                RdfFormat::TriG,
                RdfFormat::TriG,
            ),
            (
                &["rdf", "OWL", "rdfxml"],
                "<?xml version=\"1.0\"?><rdf:RDF/>",
                RdfFormat::RdfXml,
                RdfFormat::RdfXml,
            ),
            (
                &["jsonld", "JSON"],
                r#"{"@id": "urn:s"}"#,
                RdfFormat::JsonLd,
                RdfFormat::JsonLd,
            ),
        ];
        for &(extensions, content, from_path, from_content) in cases {
            for extension in extensions {
                let filename = format!("data.{extension}");
                assert_eq!(
                    detect_format_from_path(Path::new(&filename)),
                    Some(from_path)
                );
                assert_eq!(RdfFormat::detect(content), from_content, "{filename}");
            }
        }
        for filename in ["data", "data.txt", "data.JSON-LD"] {
            assert_eq!(detect_format_from_path(Path::new(filename)), None);
        }
        assert_eq!(RdfFormat::from_str("json"), None);
        let element = "<rdf:RDF\nxmlns:rdf='x'></rdf:RDF>";
        assert_eq!(RdfFormat::detect(element), RdfFormat::RdfXml);
        let with_mark = "\u{FEFF}<?xml version='1.0'?>";
        assert_eq!(RdfFormat::detect(with_mark), RdfFormat::RdfXml);
        let iri = "<rdf:RDF> <urn:p> <urn:o> .";
        assert_eq!(RdfFormat::detect(iri), RdfFormat::NTriples);
    }

    #[test]
    fn test_format_detection_turtle_with_comments() {
        // Turtle file starting with comments, @prefix comes later
        let turtle = r#"
# This is a comment
# Another comment

@prefix ex: <http://example.org/> .
ex:s ex:p ex:o .
"#;
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);
    }

    #[test]
    fn test_format_detection_turtle_with_ntriples_style_first() {
        // File starts with N-Triples style but has @prefix later
        let turtle = r#"
# Comment line
<http://example.com/emp134> <http://example.com/hireDate> "2022-11-12" .
<http://example.com/emp134> <http://example.com/familyName> "Smith" .

@prefix ex: <http://example.com/> .
ex:emp134 ex:hireDate "2022-11-12" .
"#;
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);
    }

    #[test]
    fn test_format_detection_turtle_semicolon_syntax() {
        // Turtle with semicolon syntax (predicate-object lists)
        let turtle = r#"
<http://example.org/s> <http://example.org/p1> "value1" ;
                       <http://example.org/p2> "value2" .
"#;
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);
    }

    #[test]
    fn test_format_detection_turtle_comma_syntax() {
        // Turtle with comma syntax (object lists)
        let turtle = r#"
ex:s ex:p "value1", "value2", "value3" .
"#;
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);
    }

    #[test]
    fn test_format_detection_turtle_prefixed_names() {
        // Turtle with prefixed names but no explicit @prefix in content
        let turtle = "ex:subject ex:predicate ex:object .";
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);
    }

    #[test]
    fn test_format_detection_turtle_base_directive() {
        let turtle = "@base <http://example.org/> .\n<s> <p> <o> .";
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);

        let turtle2 = "BASE <http://example.org/>\n<s> <p> <o> .";
        assert_eq!(RdfFormat::detect(turtle2), RdfFormat::Turtle);
    }

    #[test]
    fn test_auto_detect_mixed_nquads() {
        let nq = "<urn:s> <urn:p> <urn:o> .\n<urn:s> <urn:p> \"two words\" _:g .";
        let (count, statements) = insert(nq, RdfFormat::detect(nq), true);
        assert_eq!(count, 2);
        assert!(!statements[0].contains("`rdf:named`"));
        assert!(statements[1].contains("`rdf:named`"));
    }

    #[test]
    fn test_default_trig_collections_keep_array_projection() {
        let trig = "@prefix ex: <http://example.org/> .\n\
                    ex:s ex:items (\"a\" \"b\") .\n\
                    ex:g { ex:t ex:items (\"c\") . }";
        let (count, statements) = insert(trig, RdfFormat::TriG, false);
        assert_eq!(count, 8);
        let default: Vec<_> = statements
            .iter()
            .filter(|s| !s.contains("`rdf:named`"))
            .collect();
        // One statement for the subject and one for each list node.
        assert_eq!(default.len(), 3, "{statements:#?}");
        assert!(
            default[0].contains("SET s.items = ['a', 'b']"),
            "{default:?}"
        );
        // Named lists stay as statements and never project onto their subject.
        assert_eq!(statements.len(), 3 + 3);
        assert!(statements.iter().all(|s| !s.contains("'c']")));
    }

    #[test]
    fn test_format_detection_pure_ntriples() {
        // Pure N-Triples without any Turtle features
        let nt = r#"
<http://example.org/s1> <http://example.org/p> <http://example.org/o1> .
<http://example.org/s2> <http://example.org/p> <http://example.org/o2> .
<http://example.org/s3> <http://example.org/p> "literal value" .
"#;
        assert_eq!(RdfFormat::detect(nt), RdfFormat::NTriples);
    }

    #[test]
    fn test_format_detection_empty_and_comments_only() {
        // Empty content defaults to N-Triples
        assert_eq!(RdfFormat::detect(""), RdfFormat::NTriples);

        // Comments only defaults to N-Triples
        let comments = "# Just a comment\n# Another comment\n";
        assert_eq!(RdfFormat::detect(comments), RdfFormat::NTriples);
    }

    #[test]
    fn test_parse_turtle() {
        let turtle = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:predicate ex:object .
        "#;
        let triples = parse_rdf(turtle, RdfFormat::Turtle, None).unwrap();
        assert_eq!(triples.len(), 1);
    }

    #[test]
    fn test_parse_ntriples() {
        let nt = "<http://example.org/s> <http://example.org/p> <http://example.org/o> .";
        let triples = parse_rdf(nt, RdfFormat::NTriples, None).unwrap();
        assert_eq!(triples.len(), 1);
    }

    #[test]
    fn test_parse_turtle_with_late_prefix() {
        // This is the problematic case from learnrdf.ttl
        let turtle = r#"
# Comments at the start

<http://example.com/emp134> <http://example.com/hireDate> "2022-11-12" .

@prefix ex: <http://example.com/> .
ex:emp134 ex:familyName "Smith" .
"#;
        // Should detect as Turtle and parse successfully
        let format = RdfFormat::detect(turtle);
        assert_eq!(format, RdfFormat::Turtle);

        let triples = parse_rdf(turtle, format, None).unwrap();
        assert_eq!(triples.len(), 2);
    }

    #[test]
    fn test_documents_from_other_servers() {
        let document = |iri: &str, media_type: &str, text: &str| Document {
            iri: iri.into(),
            media_type: media_type.into(),
            text: text.into(),
        };
        for (iri, media_type, format) in [
            ("http://e.org/a.nt", "text/turtle", Some(RdfFormat::Turtle)),
            (
                "http://e.org/a.nt?x=.ttl#b.rdf",
                "text/plain",
                Some(RdfFormat::NTriples),
            ),
            (
                "http://e.org/a.json",
                "application/json",
                Some(RdfFormat::JsonLd),
            ),
            ("http://e.org/a", "", None),
            ("http://e.org/?a.ttl", "", None),
        ] {
            let document = document(iri, media_type, "");
            assert_eq!(RdfFormat::of_document(&document), format, "{iri}");
        }

        let text = "_:a <p> <<( _:a <urn:p> _:b )>> .";
        let document = document("http://e.org/d/a", "text/turtle", text);
        let (quads, _) =
            parse_document(&document, "x", &Contexts::available(), usize::MAX).unwrap();
        assert_eq!(quads[0].triple.predicate.as_str(), "http://e.org/d/p");
        let nodes = quads[0].triple.blank_nodes();
        assert!(nodes.iter().all(|node| node.label().starts_with("x_")));
        assert!(nodes.len() == 3 && nodes[0] == nodes[1] && nodes[0] != nodes[2]);
    }
}
