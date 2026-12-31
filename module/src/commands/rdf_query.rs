//! RDF.QUERY Command Implementation
//!
//! Executes SPARQL queries against a `FalkorDB` graph and returns results
//! as SPARQL results or an RDF graph, depending on the query type.

use std::collections::HashMap;
use std::io::{self, Write};
use std::time::{Duration, Instant, SystemTime};

use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use falkorsemantic_mapper::query::{
    CypherExecutor, CypherQuery, CypherResult, CypherValue, QueryConfig, QueryError, QueryExecutor,
    QueryResult, SparqlToCypher, MAX_CONSTRUCT_BYTES,
};
use falkorsemantic_parser::rdf::Skolemizer;
use falkorsemantic_parser::results::{
    ask_to_csv, ask_to_json, ask_to_tsv, ask_to_xml, select_to_csv, select_to_json, select_to_tsv,
    select_to_xml, RdfJsonResultsWriter, RdfResultsWriter, RdfXmlResultsWriter, ResultsError, Term,
    TurtleResultsWriter,
};
use falkorsemantic_parser::sparql::{Query, ServiceCall, ServiceResults, MAX_SERVICES};
use falkorsemantic_parser::SparqlParser;

use super::rdf_insert::parse_skolem_base;
use super::scheduling::{
    can_run_in_parallel, run_queries, run_query, run_remote, GraphQuery, GraphReader, Task,
};
use super::service::{check_endpoint, too_many_endpoints, Endpoints};
use super::utils::is_falkordb_timeout;

/// Supported output formats for SPARQL results
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    /// SPARQL JSON Results Format (default)
    #[default]
    Json,
    /// SPARQL XML Results Format
    Xml,
    /// CSV Results Format
    Csv,
    /// TSV Results Format
    Tsv,
    /// Turtle (text/turtle) — for CONSTRUCT results
    Turtle,
    /// RDF/JSON (application/rdf+json) — for CONSTRUCT results
    RdfJson,
    /// RDF/XML (application/rdf+xml) — for CONSTRUCT results
    RdfXml,
}

impl OutputFormat {
    /// Parse format from string
    pub(super) fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "json" => Some(Self::Json),
            "xml" => Some(Self::Xml),
            "csv" => Some(Self::Csv),
            "tsv" => Some(Self::Tsv),
            "turtle" | "ttl" => Some(Self::Turtle),
            "rdf+json" | "rdfjson" => Some(Self::RdfJson),
            "rdf+xml" | "rdfxml" => Some(Self::RdfXml),
            _ => None,
        }
    }
}

/// Parsed arguments for RDF.QUERY command
struct QueryArgs {
    /// Graph key
    graph_key: String,
    /// SPARQL query string
    query: String,
    /// Output format
    format: Option<OutputFormat>,
    /// Query timeout in milliseconds
    timeout_ms: Option<u64>,
    /// The IRIs to return as blank nodes
    skolemizer: Option<Skolemizer>,
    /// The graphs that replace the `FROM` clauses of the query
    from: Vec<String>,
    /// The graphs that replace the `FROM NAMED` clauses of the query
    from_named: Vec<String>,
}

impl QueryArgs {
    /// Parse arguments from Redis command
    fn parse(args: &[ValkeyString]) -> Result<Self, ValkeyError> {
        if args.len() < 3 {
            return Err(ValkeyError::WrongArity);
        }

        let graph_key = args[1].to_string_lossy();
        let query = args[2].to_string_lossy();
        let mut format = None;
        let mut timeout_ms = None;
        let mut skolemizer = None;
        let mut from = Vec::new();
        let mut from_named = Vec::new();

        // Parse optional arguments
        let mut i = 3;
        while i < args.len() {
            let arg = args[i].to_string_lossy().to_uppercase();
            match arg.as_str() {
                "FORMAT" => {
                    i += 1;
                    if i >= args.len() {
                        return Err(ValkeyError::String("FORMAT requires a value".into()));
                    }
                    let fmt_str = args[i].to_string_lossy();
                    format = Some(OutputFormat::from_str(&fmt_str).ok_or_else(|| {
                        ValkeyError::String(format!(
                            "Unknown format '{fmt_str}'. Use: json, xml, csv, tsv, turtle, rdf+json"
                        ))
                    })?);
                }
                "TIMEOUT" => {
                    i += 1;
                    if i >= args.len() {
                        return Err(ValkeyError::String("TIMEOUT requires a value".into()));
                    }
                    let timeout_str = args[i].to_string_lossy();
                    timeout_ms = Some(timeout_str.parse::<u64>().map_err(|_| {
                        ValkeyError::String(format!(
                            "Invalid timeout value '{timeout_str}'. Must be integer milliseconds"
                        ))
                    })?);
                }
                "DESKOLEMIZE" => {
                    i += 1;
                    skolemizer = Some(parse_skolem_base(&arg, args.get(i))?);
                }
                "FROM" | "FROM_NAMED" => {
                    i += 1;
                    let graph = args.get(i).and_then(|iri| iri.try_as_str().ok());
                    let graph = graph
                        .ok_or_else(|| ValkeyError::String(format!("{arg} requires an IRI")))?
                        .to_owned();
                    if arg == "FROM" {
                        from.push(graph);
                    } else {
                        from_named.push(graph);
                    }
                }
                _ => {
                    return Err(ValkeyError::String(format!("Unknown argument: {arg}")));
                }
            }
            i += 1;
        }

        Ok(Self {
            graph_key,
            query,
            format,
            timeout_ms,
            skolemizer,
            from,
            from_named,
        })
    }
}

/// Redis-backed Cypher executor
pub(super) struct RedisCypherExecutor<'a> {
    ctx: &'a Context,
    graph_key: &'a str,
}

impl<'a> RedisCypherExecutor<'a> {
    /// Run queries as the user of the client.
    pub(super) const fn new(ctx: &'a Context, graph_key: &'a str) -> Self {
        Self { ctx, graph_key }
    }
}

/// FalkorDB's compact reply uses tagged values so strings, booleans and
/// numbers keep their types. Verbose replies render those values as strings.
fn parse_result(result: &ValkeyValue) -> Result<CypherResult, String> {
    let ValkeyValue::Array(parts) = result else {
        return Err("Expected an array from FalkorDB".into());
    };
    let [ValkeyValue::Array(headers), ValkeyValue::Array(rows), ValkeyValue::Array(_)] =
        parts.as_slice()
    else {
        return Err("Expected FalkorDB headers, rows and statistics".into());
    };
    let columns: Vec<_> = headers
        .iter()
        .map(|header| {
            if let ValkeyValue::Array(fields) = header {
                if let [ValkeyValue::Integer(1), name] = fields.as_slice() {
                    if let Some(name) = text(name) {
                        return Ok(name.to_owned());
                    }
                }
            }
            Err("Invalid FalkorDB column header".to_string())
        })
        .collect::<Result<_, _>>()?;
    let rows = rows
        .iter()
        .enumerate()
        .map(|(row_num, row)| {
            let ValkeyValue::Array(values) = row else {
                return Err(format!("FalkorDB row {row_num} is not an array"));
            };
            if values.len() != columns.len() {
                return Err(format!(
                    "FalkorDB row {row_num} has {} values for {} columns",
                    values.len(),
                    columns.len()
                ));
            }
            values
                .iter()
                .zip(&columns)
                .map(|(value, name)| {
                    parse_compact_value(value)
                        .map_err(|error| format!("FalkorDB row {row_num}, column {name}: {error}"))
                })
                .collect::<Result<_, _>>()
        })
        .collect::<Result<_, _>>()?;
    Ok(CypherResult {
        columns,
        rows,
        stats: None,
    })
}

fn text(value: &ValkeyValue) -> Option<&str> {
    match value {
        ValkeyValue::SimpleString(s) | ValkeyValue::BulkString(s) => Some(s),
        _ => None,
    }
}

fn parse_compact_value(value: &ValkeyValue) -> Result<CypherValue, String> {
    const NULL: i64 = 1;
    const STRING: i64 = 2;
    const INTEGER: i64 = 3;
    const BOOLEAN: i64 = 4;
    const DOUBLE: i64 = 5;
    const ARRAY: i64 = 6;
    const MAP: i64 = 10;

    let ValkeyValue::Array(pair) = value else {
        return Err("Expected a tagged compact value".into());
    };
    let [ValkeyValue::Integer(tag), value] = pair.as_slice() else {
        return Err("Expected a compact value type and payload".into());
    };
    let parsed = match (*tag, value) {
        (NULL, ValkeyValue::Null) => Some(CypherValue::Null),
        (STRING, value) => text(value).map(|s| CypherValue::String(s.to_owned())),
        (INTEGER, ValkeyValue::Integer(value)) => Some(CypherValue::Integer(*value)),
        (BOOLEAN, value) => text(value)
            .and_then(|s| s.parse().ok())
            .map(CypherValue::Bool),
        (DOUBLE, value) => text(value)
            .and_then(|s| s.parse().ok())
            .map(CypherValue::Float),
        // Sort keys are lists.
        (ARRAY, ValkeyValue::Array(values)) => {
            return values
                .iter()
                .map(parse_compact_value)
                .collect::<Result<_, _>>()
                .map(CypherValue::List)
        }
        (MAP, ValkeyValue::Array(entries)) => return parse_rdf_map(entries),
        _ => None,
    };
    parsed.ok_or_else(|| format!("Unsupported or malformed compact value type {tag}"))
}

fn parse_rdf_map(entries: &[ValkeyValue]) -> Result<CypherValue, String> {
    let mut props = HashMap::new();
    for entry in entries.chunks(2) {
        let [key, value] = entry else {
            return Err("Incomplete entry in RDF term map".into());
        };
        let name = text(key).ok_or("Expected a string key in the RDF term map")?;
        let value = parse_compact_value(value)?;
        if props.insert(name.to_owned(), value).is_some() {
            return Err(format!("Duplicate RDF term property {name}"));
        }
    }
    let is_bound_term = ["uri", "value"]
        .iter()
        .any(|key| matches!(props.get(*key), Some(CypherValue::String(_))));
    if !is_bound_term {
        return Err("Expected a URI or literal value in the RDF term map".into());
    }
    for key in ["uri", "value", "datatype", "language"] {
        if !matches!(
            props.get(key),
            None | Some(CypherValue::Null | CypherValue::String(_))
        ) {
            return Err(format!("Expected a string or null RDF term property {key}"));
        }
    }
    Ok(CypherValue::Map(props))
}

fn cypher_result(result: ValkeyResult, query: &str) -> Result<CypherResult, QueryError> {
    let error = |message, code: &str| QueryError {
        message,
        code: Some(code.into()),
        query: Some(query.to_string()),
    };
    match result {
        Ok(value) => parse_result(&value).map_err(|message| error(message, "PARSE_ERROR")),
        Err(e) if is_falkordb_timeout(&e) => Err(error(e.to_string(), "TIMEOUT")),
        Err(e) => Err(error(format!("FalkorDB error: {e:?}"), "EXECUTE_ERROR")),
    }
}

/// `TIMEOUT` is a parameter of `GRAPH.RO_QUERY` in milliseconds.
pub(super) fn graph_query_args(graph: &str, query: &str, timeout: Option<Duration>) -> Vec<String> {
    let mut args = vec![graph.to_owned(), query.to_owned()];
    if let Some(timeout) = timeout {
        let milliseconds = timeout.as_millis().min(u128::from(u64::MAX));
        args.extend(["TIMEOUT".to_owned(), milliseconds.to_string()]);
    }
    args.push("--compact".to_owned());
    args
}

impl RedisCypherExecutor<'_> {
    fn run(&self, query: &str, timeout: Option<Duration>) -> Result<CypherResult, QueryError> {
        let args = graph_query_args(self.graph_key, query, timeout);
        cypher_result(
            super::utils::call(self.ctx, "GRAPH.RO_QUERY", &super::utils::texts(&args)),
            query,
        )
    }
}

impl CypherExecutor for &GraphReader {
    fn execute(&self, query: &str) -> Result<CypherResult, QueryError> {
        cypher_result(self.read(query, None), query)
    }

    fn execute_with_timeout(
        &self,
        query: &str,
        timeout: Duration,
    ) -> Result<CypherResult, QueryError> {
        cypher_result(self.read(query, Some(timeout)), query)
    }
}

impl CypherExecutor for RedisCypherExecutor<'_> {
    fn execute(&self, query: &str) -> Result<CypherResult, QueryError> {
        self.run(query, None)
    }

    fn execute_with_timeout(
        &self,
        query: &str,
        timeout: Duration,
    ) -> Result<CypherResult, QueryError> {
        self.run(query, Some(timeout))
    }
}

/// Format SELECT results to string
fn format_select_results(
    results: &falkorsemantic_parser::results::SelectResults,
    format: OutputFormat,
) -> Result<String, ValkeyError> {
    match format {
        OutputFormat::Json => select_to_json(results)
            .map_err(|e| ValkeyError::String(format!("JSON serialization error: {e}"))),
        OutputFormat::Xml => select_to_xml(results)
            .map_err(|e| ValkeyError::String(format!("XML serialization error: {e}"))),
        OutputFormat::Csv => select_to_csv(results)
            .map_err(|e| ValkeyError::String(format!("CSV serialization error: {e}"))),
        OutputFormat::Tsv => select_to_tsv(results)
            .map_err(|e| ValkeyError::String(format!("TSV serialization error: {e}"))),
        OutputFormat::Turtle | OutputFormat::RdfJson | OutputFormat::RdfXml => {
            Err(graph_format_error())
        }
    }
}

/// Format ASK results to string
fn format_ask_results(
    result: &falkorsemantic_parser::results::AskResult,
    format: OutputFormat,
) -> Result<String, ValkeyError> {
    match format {
        OutputFormat::Json => ask_to_json(result)
            .map_err(|e| ValkeyError::String(format!("JSON serialization error: {e}"))),
        OutputFormat::Xml => ask_to_xml(result)
            .map_err(|e| ValkeyError::String(format!("XML serialization error: {e}"))),
        OutputFormat::Csv => ask_to_csv(result)
            .map_err(|e| ValkeyError::String(format!("CSV serialization error: {e}"))),
        OutputFormat::Tsv => ask_to_tsv(result)
            .map_err(|e| ValkeyError::String(format!("TSV serialization error: {e}"))),
        OutputFormat::Turtle | OutputFormat::RdfJson | OutputFormat::RdfXml => {
            Err(graph_format_error())
        }
    }
}

/// Format CONSTRUCT results to string
pub(super) fn format_construct_results(
    results: &falkorsemantic_parser::results::ConstructResults,
    format: OutputFormat,
    start: Instant,
    timeout: Option<Duration>,
    max_bytes: usize,
) -> Result<String, ValkeyError> {
    let mut output = ConstructOutput {
        bytes: Vec::new(),
        max_bytes,
        start,
        timeout,
    };
    match format {
        OutputFormat::Turtle => TurtleResultsWriter::new().write_rdf(results, &mut output),
        OutputFormat::RdfJson => RdfJsonResultsWriter::new().write_rdf(results, &mut output),
        OutputFormat::RdfXml => RdfXmlResultsWriter.write_rdf(results, &mut output),
        _ => return Err(construct_format_error()),
    }
    .and_then(|()| output.check_timeout().map_err(Into::into))
    .map_err(|e| match e {
        ResultsError::Io(e) if e.kind() == io::ErrorKind::TimedOut => {
            ValkeyError::String(format!("TIMEOUT {e}"))
        }
        e => ValkeyError::String(format!("ERR CONSTRUCT serialization: {e}")),
    })?;
    String::from_utf8(output.bytes)
        .map_err(|e| ValkeyError::String(format!("ERR Invalid UTF-8 in CONSTRUCT output: {e}")))
}

struct ConstructOutput {
    bytes: Vec<u8>,
    max_bytes: usize,
    start: Instant,
    timeout: Option<Duration>,
}

impl ConstructOutput {
    fn check_timeout(&self) -> io::Result<()> {
        if self
            .timeout
            .is_some_and(|timeout| self.start.elapsed() >= timeout)
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Query timeout during CONSTRUCT serialization",
            ));
        }
        Ok(())
    }
}

impl Write for ConstructOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.check_timeout()?;
        if bytes.len() > self.max_bytes - self.bytes.len() {
            return Err(io::Error::other(format!(
                "CONSTRUCT response exceeds the {} MiB limit",
                self.max_bytes >> 20
            )));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check_timeout()
    }
}

fn graph_format_error() -> ValkeyError {
    ValkeyError::String(
        "ERR FORMAT turtle/rdf+json/rdf+xml is only supported for CONSTRUCT and DESCRIBE queries"
            .into(),
    )
}

fn construct_format_error() -> ValkeyError {
    ValkeyError::String(
        "ERR Unsupported CONSTRUCT FORMAT or DESCRIBE FORMAT. Use FORMAT turtle, rdf+json or rdf+xml."
            .into(),
    )
}

fn resolve_format(
    query: &Query,
    format: Option<OutputFormat>,
) -> Result<OutputFormat, ValkeyError> {
    match (query, format) {
        (Query::Construct(_) | Query::Describe(_), None) => Ok(OutputFormat::Turtle),
        (
            Query::Construct(_) | Query::Describe(_),
            Some(format @ (OutputFormat::Turtle | OutputFormat::RdfJson | OutputFormat::RdfXml)),
        ) => Ok(format),
        (Query::Construct(_) | Query::Describe(_), Some(_)) => Err(construct_format_error()),
        (_, Some(OutputFormat::Turtle | OutputFormat::RdfJson | OutputFormat::RdfXml)) => {
            Err(graph_format_error())
        }
        (_, format) => Ok(format.unwrap_or_default()),
    }
}

/// RDF.QUERY command handler
///
/// Syntax: RDF.QUERY <`graph_key`> <`sparql_query`> [FORMAT format] [TIMEOUT ms] [DESKOLEMIZE base]
/// [FROM iri ...] [`FROM_NAMED` iri ...]
///
/// Executes a SPARQL query against the specified graph and returns results
/// in the requested format.
///
/// # Arguments
/// * `graph_key` - The `FalkorDB` graph key
/// * `sparql_query` - The SPARQL query string
/// * `FORMAT` - JSON (default), XML, CSV, or TSV for SELECT/ASK;
///   Turtle (default) or RDF/JSON for CONSTRUCT.
/// * `TIMEOUT` - Optional timeout in milliseconds
/// * `FROM`, `FROM_NAMED` - The dataset, in place of all such clauses in the query
///
/// # Returns
/// * The query results in the specified format
///
/// # Example
/// ```
/// RDF.QUERY mygraph "SELECT ?s ?p ?o WHERE { ?s ?p ?o } LIMIT 10"
/// RDF.QUERY mygraph "SELECT * WHERE { ?s a <http://example.org/Person> }" FORMAT xml
/// RDF.QUERY mygraph "ASK { ?s ?p ?o }" FORMAT json TIMEOUT 5000
/// ```
pub fn rdf_query(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    // Parse arguments
    let query_args = QueryArgs::parse(&args)?;
    super::utils::validate_graph_key(&query_args.graph_key)?;

    // Parse SPARQL query
    let parser = SparqlParser::new();
    let mut sparql_query = parser
        .parse(&query_args.query)
        .map_err(|e| ValkeyError::String(format!("SPARQL parse error: {e}")))?;
    if !query_args.from.is_empty() || !query_args.from_named.is_empty() {
        sparql_query = sparql_query
            .with_dataset(&query_args.query, &query_args.from, &query_args.from_named)
            .map_err(translation_error)?;
    }
    let format = resolve_format(&sparql_query, query_args.format)?;
    if query_args.skolemizer.is_some()
        && !matches!(sparql_query, Query::Construct(_) | Query::Describe(_))
    {
        return Err(ValkeyError::Str(
            "DESKOLEMIZE is only supported for CONSTRUCT and DESCRIBE queries",
        ));
    }

    let timeout = query_args
        .timeout_ms
        .map_or(QueryConfig::default().timeout, |timeout_ms| {
            Some(Duration::from_millis(timeout_ms))
        });
    let text = query_args.query;
    let services = sparql_query.services(&text).map_err(translation_error)?;
    let query = RunnableQuery {
        graph_key: query_args.graph_key,
        format,
        timeout,
        start: Instant::now(),
        skolemizer: query_args.skolemizer,
    };
    if services.is_empty() {
        let cypher_query = translate(&sparql_query)?;
        if !can_run_in_parallel(ctx) {
            return query.format(query.execute(ctx, &cypher_query));
        }
        if !cypher_query.lookups.is_empty() || !cypher_query.paths.is_empty() {
            return run_queries(ctx, query.graph_key.clone(), move |reader| {
                // The time before the start does not count.
                let query = RunnableQuery {
                    start: Instant::now(),
                    ..query
                };
                // The reader keeps the place of the query until the end. This limits the threads, and the
                // results in memory.
                let result = query.execute_with(&reader, &cypher_query);
                if !reader.is_interrupted() {
                    return query.format(result);
                }
                let (query, result) = reader.run_here(move |ctx| {
                    let result = query.execute(ctx, &cypher_query);
                    (query, result)
                })?;
                query.format(result)
            });
        }
        let graph_query = GraphQuery {
            graph: query.graph_key.clone(),
            text: cypher_query.query.clone(),
            timeout,
        };
        return run_query(ctx, graph_query, move |start, result| {
            let result = cypher_result(result, &cypher_query.query).and_then(|result| {
                if timeout.is_some_and(|timeout| start.elapsed() > timeout) {
                    return Err(QueryError {
                        message: "Query timeout during execution".into(),
                        code: Some("TIMEOUT".into()),
                        query: None,
                    });
                }
                Ok(result)
            });
            let result = QueryResult::new(&cypher_query, result, start, timeout);
            // The time before the start does not count.
            RunnableQuery { start, ..query }.format(result)
        });
    }

    // Find errors before an endpoint has work.
    let is_fixed = |service: &&ServiceCall| !service.silent && service.variable().is_none();
    for service in services.iter().filter(is_fixed) {
        check_endpoint(service).map_err(translation_error)?;
    }
    // All queries need the same time.
    let now = SystemTime::now();
    let translate = move |query: &Query| {
        let translator = SparqlToCypher::with_time(now);
        translator.translate(query).map_err(translation_error)
    };
    let query_for_endpoints = {
        let (query, text) = (sparql_query.clone(), text.clone());
        move |service: &ServiceCall, results: &[ServiceResults]| {
            let query = query.service_endpoints(&text, service, results.to_vec());
            translate(&query.map_err(translation_error)?)
        }
    };
    let with_results = move |results| {
        let query = sparql_query.with_service_results(&text, results);
        translate(&query.map_err(translation_error)?)
    };
    let empty: Vec<_> = services.iter().map(ServiceCall::empty_solution).collect();
    for (index, service) in services.iter().enumerate() {
        if service.variable().is_some() {
            query_for_endpoints(service, &empty[..index])?;
        }
    }
    with_results(empty)?;
    super::utils::check_command_permissions(ctx, "GRAPH.RO_QUERY", &[&query.graph_key, ""])?;

    let deadline = timeout.and_then(|timeout| query.start.checked_add(timeout));
    let task = Task {
        name: "SERVICE",
        writes: false,
    };
    let fixed = services
        .iter()
        .filter(|service| service.variable().is_none());
    let fixed = fixed.count();
    run_remote(ctx, &task, move |main| {
        let mut endpoints = Endpoints::new(deadline, fixed)?;
        let mut results = Vec::new();
        let mut searches = Vec::new();
        for service in &services {
            results.push(if let Some(variable) = service.variable() {
                let search = query_for_endpoints(service, &results)?;
                let found = main.read(|ctx| query.execute(ctx, &search))?;
                let values = endpoint_values(found, variable)?;
                let results = endpoints.ask_each(service, &values)?;
                searches.push((variable, search, values));
                results
            } else {
                endpoints.ask(service)?
            });
        }
        let cypher_query = with_results(results)?;
        let result = main.read(|ctx| {
            // The graph can have changed since then. A solution with another endpoint has no answer, which
            // `OPTIONAL` and `NOT EXISTS` would take for an empty one.
            for (variable, search, asked) in &searches {
                let values = endpoint_values(query.execute(ctx, search), variable)?;
                if values.iter().any(|value| !asked.contains(value)) {
                    return Err(ValkeyError::String(format!(
                        "SERVICE error: ?{variable} got another endpoint while the server asked the others"
                    )));
                }
            }
            Ok::<_, ValkeyError>(query.execute(ctx, &cypher_query))
        })?;
        query.format(result?)
    })
}

/// The values of the variable that has the endpoint of a `SERVICE` clause
fn endpoint_values(result: QueryResult, variable: &str) -> Result<Vec<Term>, ValkeyError> {
    let QueryResult::Select(found) = result else {
        return Err(match result {
            QueryResult::Error(error) => query_error(&error),
            _ => ValkeyError::Str("SERVICE error: unexpected result for the endpoints"),
        });
    };
    if found.bindings.len() > MAX_SERVICES {
        return Err(too_many_endpoints());
    }
    let values = found.bindings.iter().map(|row| row.get(variable).cloned());
    values.collect::<Option<_>>().ok_or_else(|| {
        // It would get the answers of all other endpoints.
        ValkeyError::String(format!(
            "SERVICE error: ?{variable} has no value in a solution"
        ))
    })
}

/// The reply for a query that failed. Its first word is a code that clients can rely on, if there is
/// one for the error.
pub(super) fn query_error(error: &QueryError) -> ValkeyError {
    if error.code.as_deref() == Some("TIMEOUT") {
        return ValkeyError::String(format!("TIMEOUT {}", error.message));
    }
    ValkeyError::String(format!("Query error: {error}"))
}

fn translation_error(error: impl std::fmt::Display) -> ValkeyError {
    ValkeyError::String(format!("Translation error: {error}"))
}

pub(super) fn translate(query: &Query) -> Result<CypherQuery, ValkeyError> {
    SparqlToCypher::new()
        .translate(query)
        .map_err(translation_error)
}

/// What is needed to run a translated query and to return its result
struct RunnableQuery {
    graph_key: String,
    format: OutputFormat,
    timeout: Option<Duration>,
    start: Instant,
    skolemizer: Option<Skolemizer>,
}

impl RunnableQuery {
    fn execute(&self, ctx: &Context, query: &CypherQuery) -> QueryResult {
        self.execute_with(RedisCypherExecutor::new(ctx, &self.graph_key), query)
    }

    fn execute_with(&self, executor: impl CypherExecutor, query: &CypherQuery) -> QueryResult {
        let config = QueryConfig {
            timeout: self
                .timeout
                .map(|timeout| timeout.saturating_sub(self.start.elapsed())),
            ..QueryConfig::default()
        };
        QueryExecutor::with_config(executor, config).execute(query)
    }

    fn format(&self, result: QueryResult) -> ValkeyResult {
        let format = self.format;
        let text = match result {
            QueryResult::Select(results) => format_select_results(&results, format)?,
            QueryResult::Ask(result) => format_ask_results(&result, format)?,
            QueryResult::Construct(mut results) => {
                if let Some(skolemizer) = &self.skolemizer {
                    skolemizer.deskolemize(&mut results.triples);
                }
                format_construct_results(
                    &results,
                    format,
                    self.start,
                    self.timeout,
                    MAX_CONSTRUCT_BYTES,
                )?
            }
            QueryResult::Error(error) => return Err(query_error(&error)),
        };
        Ok(ValkeyValue::BulkString(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_construct_output_rejects_oversized_writes_and_expired_deadlines() {
        let mut output = ConstructOutput {
            bytes: vec![0; MAX_CONSTRUCT_BYTES - 1],
            max_bytes: MAX_CONSTRUCT_BYTES,
            start: Instant::now(),
            timeout: None,
        };
        assert!(output.write_all(b"ab").is_err());
        output.write_all(b"a").unwrap();
        assert!(output.write_all(b"b").is_err());

        output.bytes.clear();
        output.timeout = Some(Duration::ZERO);
        assert_eq!(
            output.write_all(b"a").unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(output.bytes.is_empty());
    }

    #[test]
    fn all_timeouts_have_the_same_code() {
        let start = Instant::now();
        let results = falkorsemantic_parser::results::ConstructResults::with_triples(Vec::new());
        for format in [
            OutputFormat::Turtle,
            OutputFormat::RdfJson,
            OutputFormat::RdfXml,
        ] {
            let error = format_construct_results(&results, format, start, Some(Duration::ZERO), 9);
            let error = error.unwrap_err().to_string();
            assert!(error.starts_with("TIMEOUT "), "{format:?}: {error}");
        }
        let too_large = format_construct_results(&results, OutputFormat::RdfXml, start, None, 9);
        let error = too_large.unwrap_err().to_string();
        assert!(
            error.starts_with("ERR CONSTRUCT serialization: "),
            "{error}"
        );

        let reply = |text: &str| {
            let result = Err(ValkeyError::String(text.into()));
            query_error(&cypher_result(result, "RETURN 1").unwrap_err()).to_string()
        };
        assert_eq!(reply("Query timed out"), "TIMEOUT Query timed out");
        // Other errors can quote a query.
        let other = reply("'Query timed out' not defined");
        assert!(other.starts_with("Query error: "), "{other}");
    }

    fn compact(tag: i64, payload: ValkeyValue) -> ValkeyValue {
        ValkeyValue::Array(vec![ValkeyValue::Integer(tag), payload])
    }

    #[test]
    fn test_decode_compact_falkordb_projection() {
        // Captured reply shape for a much smaller variant of
        // RETURN {uri: s.uri} AS s, true AS b, 'true' AS text, null AS missing.
        let headers = ["s", "b", "text", "missing"]
            .into_iter()
            .map(|name| compact(1, name.into()))
            .collect();
        let map = compact(
            10,
            ValkeyValue::Array(vec!["uri".into(), compact(2, "urn:a".into())]),
        );
        let rows = ValkeyValue::Array(vec![ValkeyValue::Array(vec![
            map,
            compact(4, "true".into()),
            compact(2, "true".into()),
            compact(1, ValkeyValue::Null),
        ])]);
        let reply = ValkeyValue::Array(vec![
            ValkeyValue::Array(headers),
            rows,
            ValkeyValue::Array(vec![]),
        ]);

        let result = parse_result(&reply).unwrap();
        assert_eq!(result.columns, ["s", "b", "text", "missing"]);
        assert!(matches!(
            result.rows[0].as_slice(),
            [CypherValue::Map(properties), CypherValue::Bool(true), CypherValue::String(string), CypherValue::Null]
                if matches!(properties.get("uri"), Some(CypherValue::String(uri)) if uri == "urn:a")
                    && string == "true"
        ));
    }

    #[test]
    fn test_decode_reports_the_column_with_an_invalid_term_map() {
        let headers = ValkeyValue::Array(vec![compact(1, "s".into())]);
        let map = compact(10, ValkeyValue::Array(vec!["uri".into()]));
        let rows = ValkeyValue::Array(vec![ValkeyValue::Array(vec![map])]);
        let reply = ValkeyValue::Array(vec![headers, rows, ValkeyValue::Array(vec![])]);

        let error = parse_result(&reply).unwrap_err();
        assert_eq!(
            error,
            "FalkorDB row 0, column s: Incomplete entry in RDF term map"
        );
    }

    #[test]
    fn test_output_format_from_str() {
        assert_eq!(OutputFormat::from_str("json"), Some(OutputFormat::Json));
        assert_eq!(OutputFormat::from_str("JSON"), Some(OutputFormat::Json));
        assert_eq!(OutputFormat::from_str("xml"), Some(OutputFormat::Xml));
        assert_eq!(OutputFormat::from_str("csv"), Some(OutputFormat::Csv));
        assert_eq!(OutputFormat::from_str("tsv"), Some(OutputFormat::Tsv));
        assert_eq!(OutputFormat::from_str("turtle"), Some(OutputFormat::Turtle));
        assert_eq!(OutputFormat::from_str("ttl"), Some(OutputFormat::Turtle));
        assert_eq!(
            OutputFormat::from_str("rdf+json"),
            Some(OutputFormat::RdfJson)
        );
        assert_eq!(
            OutputFormat::from_str("rdfjson"),
            Some(OutputFormat::RdfJson)
        );
        assert_eq!(OutputFormat::from_str("invalid"), None);
    }

    #[test]
    fn test_output_format_default() {
        assert_eq!(OutputFormat::default(), OutputFormat::Json);
    }

    #[test]
    fn test_construct_format_default_is_distinct_from_explicit_json() {
        let query = SparqlParser::new()
            .parse("CONSTRUCT WHERE { ?s ?p ?o }")
            .unwrap();
        assert_eq!(resolve_format(&query, None).unwrap(), OutputFormat::Turtle);
        assert!(resolve_format(&query, Some(OutputFormat::Json)).is_err());
        assert_eq!(
            resolve_format(&query, Some(OutputFormat::RdfJson)).unwrap(),
            OutputFormat::RdfJson
        );
    }
}
