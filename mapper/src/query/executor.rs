//! Query Executor
//!
//! Executes Cypher queries and converts results to SPARQL result format.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use falkorsemantic_parser::rdf::{BlankNode, Iri, Literal, Object, Subject, Triple};
use falkorsemantic_parser::results::{AskResult, Binding, ConstructResults, SelectResults, Term};

use super::translator::{CypherQuery, CypherQueryType, TemplateTerm, IRI_COLUMN_PREFIX};

pub(super) const MAX_CONSTRUCT_OPERATIONS: usize = 100_000;
/// Maximum CONSTRUCT data bytes prepared for output or serialized in a reply.
pub const MAX_CONSTRUCT_BYTES: usize = 16 * 1024 * 1024;

/// Configuration for query execution
#[derive(Debug, Clone)]
pub struct QueryConfig {
    /// Query timeout
    pub timeout: Option<Duration>,
    /// Maximum number of results
    pub max_results: Option<usize>,
    /// Whether to include metadata in results
    pub include_metadata: bool,
}

impl Default for QueryConfig {
    fn default() -> Self {
        Self {
            timeout: Some(Duration::from_secs(30)),
            max_results: None,
            include_metadata: false,
        }
    }
}

impl QueryConfig {
    /// Create a new config with default values
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set query timeout
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Set no timeout
    #[must_use]
    pub const fn without_timeout(mut self) -> Self {
        self.timeout = None;
        self
    }

    /// Set maximum results
    #[must_use]
    pub const fn with_max_results(mut self, max: usize) -> Self {
        self.max_results = Some(max);
        self
    }
}

/// Result of query execution
#[derive(Debug)]
pub enum QueryResult {
    /// SELECT query results
    Select(SelectResults),
    /// ASK query result
    Ask(AskResult),
    /// CONSTRUCT query results (RDF triples)
    Construct(ConstructResults),
    /// Error during execution
    Error(QueryError),
}

/// Query execution error
#[derive(Debug, Clone)]
pub struct QueryError {
    /// Error message
    pub message: String,
    /// Error code (if available)
    pub code: Option<String>,
    /// Query that caused the error
    pub query: Option<String>,
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Query error: {}", self.message)
    }
}

impl std::error::Error for QueryError {}

/// Trait for executing Cypher queries
pub trait CypherExecutor {
    /// Execute a Cypher query and return raw results
    fn execute(&self, query: &str) -> Result<CypherResult, QueryError>;

    /// Execute with timeout
    fn execute_with_timeout(
        &self,
        query: &str,
        timeout: Duration,
    ) -> Result<CypherResult, QueryError>;
}

/// Raw Cypher query result
#[derive(Debug, Clone)]
pub struct CypherResult {
    /// Column headers
    pub columns: Vec<String>,
    /// Result rows
    pub rows: Vec<Vec<CypherValue>>,
    /// Execution statistics
    pub stats: Option<ExecutionStats>,
}

/// A value from Cypher results
#[derive(Debug, Clone)]
pub enum CypherValue {
    /// Null value
    Null,
    /// Boolean value
    Bool(bool),
    /// Integer value
    Integer(i64),
    /// Float value
    Float(f64),
    /// String value
    String(String),
    /// Node (with properties)
    Node(HashMap<String, Self>),
    /// Relationship (with properties)
    Relationship(HashMap<String, Self>),
    /// List of values
    List(Vec<Self>),
    /// Map of values
    Map(HashMap<String, Self>),
}

impl CypherValue {
    /// Convert to SPARQL Term
    #[must_use]
    pub fn to_term(&self) -> Option<Term> {
        match self {
            Self::Null => None,
            Self::Bool(b) => Some(Term::typed_literal(
                b.to_string(),
                "http://www.w3.org/2001/XMLSchema#boolean",
            )),
            Self::Integer(i) => Some(Term::typed_literal(
                i.to_string(),
                "http://www.w3.org/2001/XMLSchema#integer",
            )),
            Self::Float(f) => Some(Term::typed_literal(
                f.to_string(),
                "http://www.w3.org/2001/XMLSchema#double",
            )),
            Self::String(s) => {
                // Check if it's a URI
                if s.starts_with("http://") || s.starts_with("https://") || s.starts_with("urn:") {
                    Some(Term::iri(s.clone()))
                } else if let Some(stripped) = s.strip_prefix("_:") {
                    Some(Term::blank_node(stripped))
                } else {
                    Some(Term::literal(s.clone()))
                }
            }
            Self::Node(props) | Self::Map(props) => {
                // Extract URI from node properties
                if let Some(Self::String(uri)) = props.get("uri") {
                    Some(resource_term(uri))
                } else if let Some(Self::String(value)) = props.get("value") {
                    // Literal node
                    let datatype = props.get("datatype").and_then(|d| match d {
                        Self::String(s) => Some(s.clone()),
                        _ => None,
                    });
                    let language = props.get("language").and_then(|l| match l {
                        Self::String(s) => Some(s.clone()),
                        _ => None,
                    });
                    if let Some(lang) = language {
                        Some(Term::lang_literal(value.clone(), lang))
                    } else if let Some(dt) = datatype {
                        Some(Term::typed_literal(value.clone(), dt))
                    } else {
                        Some(Term::literal(value.clone()))
                    }
                } else {
                    None
                }
            }
            Self::Relationship(props) => {
                // Extract predicate from relationship properties
                if let Some(Self::String(pred)) = props.get("predicate") {
                    Some(Term::iri(pred.clone()))
                } else {
                    None
                }
            }
            Self::List(_) => None, // Lists not directly representable
        }
    }
}

/// The term with this `uri` in the graph. No IRI starts like a blank node or a triple term.
fn resource_term(uri: &str) -> Term {
    if let Some(label) = uri.strip_prefix("_:") {
        return Term::blank_node(label);
    }
    Triple::from_term_key(uri).map_or_else(|| Term::iri(uri), |triple| Term::Triple(triple.into()))
}

/// Execution statistics
#[derive(Debug, Clone, Default)]
pub struct ExecutionStats {
    /// Query execution time
    pub execution_time: Duration,
    /// Number of nodes read
    pub nodes_read: usize,
    /// Number of relationships read
    pub relationships_read: usize,
}

/// Converts Cypher results to SPARQL results
pub struct ResultConverter;

impl ResultConverter {
    /// Whether a term cannot be read because a query put very many triple terms into each other
    fn has_too_deep_term(result: &CypherResult) -> bool {
        let is_iri: Vec<_> = result
            .columns
            .iter()
            .map(|column| column.starts_with(IRI_COLUMN_PREFIX))
            .collect();
        result.rows.iter().any(|row| {
            row.iter().enumerate().any(|(column, value)| {
                let uri = match value {
                    CypherValue::String(_) if is_iri.get(column) == Some(&true) => Some(value),
                    CypherValue::Node(terms) | CypherValue::Map(terms) => terms.get("uri"),
                    _ => None,
                };
                matches!(uri, Some(CypherValue::String(uri)) if Triple::is_too_deep_key(uri))
            })
        })
    }

    /// Convert Cypher result to SELECT results
    #[must_use]
    pub fn to_select_results(
        cypher_query: &CypherQuery,
        cypher_result: CypherResult,
    ) -> SelectResults {
        let variables = cypher_query.variables.clone();
        let iri_columns = Self::iri_columns(&cypher_result.columns, variables.len());
        let mut results = SelectResults::with_variables(variables.clone());

        for row in cypher_result.rows {
            results.add_binding(Self::decode_binding(&variables, &iri_columns, row));
        }

        results
    }

    fn iri_columns(columns: &[String], variable_count: usize) -> Vec<(usize, &str)> {
        columns
            .iter()
            .enumerate()
            .skip(variable_count)
            .filter_map(|(i, column)| column.strip_prefix(IRI_COLUMN_PREFIX).map(|name| (i, name)))
            .collect()
    }

    fn decode_binding(
        variables: &[String],
        iri_columns: &[(usize, &str)],
        row: Vec<CypherValue>,
    ) -> Binding {
        let mut binding = Binding::new();
        for &(index, name) in iri_columns {
            if let Some(CypherValue::String(iri)) = row.get(index) {
                binding.insert(name.to_string(), resource_term(iri));
            }
        }
        for (variable, value) in variables.iter().zip(row) {
            let term = match value {
                // The translator projects IRIs separately from scalar strings.
                CypherValue::String(value) => Some(Term::literal(value)),
                value => value.to_term(),
            };
            if let Some(term) = term {
                binding.insert(variable.clone(), term);
            }
        }
        binding
    }

    fn to_construct_results(
        cypher_query: &CypherQuery,
        cypher_result: CypherResult,
        start: Instant,
        timeout: Option<Duration>,
    ) -> Result<ConstructResults, QueryError> {
        let template = match &cypher_query.construct_template {
            Some(t) if !t.is_empty() => t,
            _ => return Ok(ConstructResults::new()),
        };
        if cypher_result.rows.len().saturating_mul(template.len()) > MAX_CONSTRUCT_OPERATIONS {
            return Err(QueryError {
                message: format!("CONSTRUCT exceeds {MAX_CONSTRUCT_OPERATIONS} template instantiations; limit the WHERE results or template size"),
                code: Some("RESULT_LIMIT".into()),
                query: None,
            });
        }

        let variables = &cypher_query.variables;
        let iri_columns = Self::iri_columns(&cypher_result.columns, variables.len());
        let mut triples = HashSet::new();
        let mut data_blanks = HashMap::new();
        let mut bytes = 0_usize;

        for (row_idx, row) in cypher_result.rows.into_iter().enumerate() {
            let mut binding = Self::decode_binding(variables, &iri_columns, row);
            // Do not serialize arbitrary labels from the backing graph.
            let mut rename = |node: &mut BlankNode| {
                let next = data_blanks.len();
                *node = data_blanks
                    .entry(node.clone())
                    .or_insert_with(|| BlankNode::new(format!("bound_{next}")))
                    .clone();
            };
            for term in binding.values_mut() {
                match term {
                    Term::BlankNode(node) => rename(node),
                    Term::Triple(triple) => triple.for_each_blank_node(&mut rename),
                    Term::Literal(literal)
                        if literal.explicit_datatype().is_some_and(|datatype| {
                            datatype.as_str() == "http://www.w3.org/2001/XMLSchema#string"
                        }) =>
                    {
                        *literal = Literal::new(literal.value());
                    }
                    _ => {}
                }
            }

            for tmpl in template {
                if timeout.is_some_and(|timeout| start.elapsed() >= timeout) {
                    return Err(QueryError {
                        message: "Query timeout during CONSTRUCT expansion".into(),
                        code: Some("TIMEOUT".into()),
                        query: None,
                    });
                }
                for term in [&tmpl.subject, &tmpl.predicate, &tmpl.object] {
                    bytes = bytes.saturating_add(Self::template_term_bytes(term, &binding));
                }
                if bytes > MAX_CONSTRUCT_BYTES {
                    return Err(QueryError {
                        message: "CONSTRUCT exceeds 16 MiB of instantiated RDF terms; limit the WHERE results or template size".into(),
                        code: Some("RESULT_LIMIT".into()),
                        query: None,
                    });
                }
                let subj = Self::instantiate_subject(&tmpl.subject, &binding, row_idx);
                let pred = Self::instantiate_predicate(&tmpl.predicate, &binding);
                let obj = Self::instantiate_object(&tmpl.object, &binding, row_idx);

                if let (Some(s), Some(p), Some(o)) = (subj, pred, obj) {
                    triples.insert(Triple::new(s, p, o));
                }
            }
        }

        Ok(ConstructResults::with_triples(
            triples.into_iter().collect(),
        ))
    }

    fn template_term_bytes(term: &TemplateTerm, binding: &Binding) -> usize {
        fn literal_bytes(literal: &Literal) -> usize {
            literal.value().len()
                + literal
                    .explicit_datatype()
                    .map_or(0, |iri| iri.as_str().len())
                + literal.language_tag().map_or(0, str::len)
        }

        match term {
            TemplateTerm::Bound(name) => match binding.get(name) {
                Some(Term::Iri(iri)) => iri.as_str().len(),
                Some(Term::BlankNode(node)) => node.label().len(),
                Some(Term::Literal(literal)) => literal_bytes(literal),
                Some(Term::Triple(triple)) => size_of::<Triple>() + triple.text_len(),
                None => 0,
            },
            TemplateTerm::Triple(triple) => {
                let terms = [&triple.subject, &triple.predicate, &triple.object];
                let sizes = terms.map(|term| Self::template_term_bytes(term, binding));
                size_of::<Triple>() + sizes.into_iter().sum::<usize>()
            }
            TemplateTerm::ConstantIri(iri) => iri.len(),
            TemplateTerm::ConstantLiteral(literal) => literal_bytes(literal),
            // At most six digits in the row ID, plus the generated label prefix.
            TemplateTerm::BlankNode(label) => label.len() + "template_000000_".len(),
        }
    }

    /// Instantiate a subject term from a result binding
    fn instantiate_subject(
        term: &TemplateTerm,
        binding: &HashMap<String, Term>,
        row_id: usize,
    ) -> Option<Subject> {
        match term {
            TemplateTerm::Bound(col) => match binding.get(col)? {
                Term::Iri(iri) => Some(Subject::Iri(iri.clone())),
                Term::BlankNode(bn) => Some(Subject::BlankNode(bn.clone())),
                // Literals and triple terms cannot be subjects.
                Term::Literal(_) | Term::Triple(_) => None,
            },
            TemplateTerm::ConstantIri(iri) => Some(Subject::Iri(Iri::new_unchecked(iri.clone()))),
            TemplateTerm::BlankNode(label) => Some(Subject::BlankNode(BlankNode::new(format!(
                "template_{row_id}_{label}"
            )))),
            TemplateTerm::ConstantLiteral(_) | TemplateTerm::Triple(_) => None,
        }
    }

    /// Instantiate a predicate term from a result binding (must resolve to an IRI)
    fn instantiate_predicate(term: &TemplateTerm, binding: &HashMap<String, Term>) -> Option<Iri> {
        match term {
            TemplateTerm::Bound(col) => match binding.get(col)? {
                Term::Iri(iri) => Some(iri.clone()),
                _ => None, // predicates must be IRIs
            },
            TemplateTerm::ConstantIri(iri) => Some(Iri::new_unchecked(iri.clone())),
            _ => None,
        }
    }

    /// Instantiate an object term from a result binding
    fn instantiate_object(
        term: &TemplateTerm,
        binding: &HashMap<String, Term>,
        row_id: usize,
    ) -> Option<Object> {
        match term {
            TemplateTerm::Bound(col) => Some(binding.get(col)?.clone().into()),
            TemplateTerm::Triple(triple) => Some(Object::from(Triple::new(
                Self::instantiate_subject(&triple.subject, binding, row_id)?,
                Self::instantiate_predicate(&triple.predicate, binding)?,
                Self::instantiate_object(&triple.object, binding, row_id)?,
            ))),
            TemplateTerm::ConstantIri(iri) => Some(Object::Iri(Iri::new_unchecked(iri.clone()))),
            TemplateTerm::ConstantLiteral(literal) => Some(Object::Literal(literal.clone())),
            TemplateTerm::BlankNode(label) => Some(Object::BlankNode(BlankNode::new(format!(
                "template_{row_id}_{label}"
            )))),
        }
    }

    /// Convert Cypher result to ASK result
    #[must_use]
    pub fn to_ask_result(cypher_result: CypherResult) -> AskResult {
        // Look for the boolean result in first row, first column
        let result = cypher_result
            .rows
            .first()
            .and_then(|row| row.first())
            .is_some_and(|val| match val {
                CypherValue::Bool(b) => *b,
                CypherValue::Integer(i) => *i > 0,
                CypherValue::String(s) => s == "true" || s == "1",
                _ => false,
            });

        AskResult::new(result)
    }
}

/// Query executor that handles the full execution pipeline
pub struct QueryExecutor<E: CypherExecutor> {
    /// Cypher executor
    executor: E,
    /// Configuration
    config: QueryConfig,
}

impl<E: CypherExecutor> QueryExecutor<E> {
    /// Create a new query executor
    pub fn new(executor: E) -> Self {
        Self {
            executor,
            config: QueryConfig::default(),
        }
    }

    /// Create with custom configuration
    pub const fn with_config(executor: E, config: QueryConfig) -> Self {
        Self { executor, config }
    }

    /// Execute a translated Cypher query
    pub fn execute(&self, cypher_query: &CypherQuery) -> QueryResult {
        let start = Instant::now();
        let mut values = String::new();
        let mut bytes = 0;
        for lookup in &cypher_query.lookups {
            let query = lookup.texts_after(bytes);
            let solved = self
                .run_with_paths(&values, &query, start)
                .map(|texts| ResultConverter::to_select_results(&query, texts))
                .and_then(|texts| {
                    lookup.solve(&texts, &mut bytes, &|| {
                        self.check_time(start, "Query timeout in a function", &lookup.texts.query)
                    })
                });
            match solved {
                Ok(solved) => values.push_str(&solved),
                Err(error) => return QueryResult::Error(error),
            }
        }

        let result = self.run_with_paths(&values, cypher_query, start);
        QueryResult::new(cypher_query, result, start, self.config.timeout)
    }

    /// Solve the property paths of a query, and execute it with these and other `parameters`.
    fn run_with_paths(
        &self,
        parameters: &str,
        query: &CypherQuery,
        start: Instant,
    ) -> Result<CypherResult, QueryError> {
        let mut parameters = parameters.to_owned();
        let mut pairs = 0;
        for path in &query.paths {
            let solved = path.solve(
                |more, query| self.run(&format!("{parameters}{more}"), query, start),
                || self.check_time(start, "Query timeout in a property path", &path.steps),
                &mut pairs,
            )?;
            parameters.push_str(&solved);
        }
        self.run(&parameters, &query.query, start)
    }

    fn check_time(&self, start: Instant, message: &str, query: &str) -> Result<(), QueryError> {
        match self.config.timeout {
            Some(timeout) if start.elapsed() > timeout => Err(QueryError {
                message: message.into(),
                code: Some("TIMEOUT".into()),
                query: Some(query.into()),
            }),
            _ => Ok(()),
        }
    }

    /// Execute one Cypher query in the time that is left. `parameters` holds the solved
    /// property paths and computed values that the query can use.
    fn run(
        &self,
        parameters: &str,
        query: &str,
        start: Instant,
    ) -> Result<CypherResult, QueryError> {
        let text = if parameters.is_empty() {
            query.to_string()
        } else {
            format!("CYPHER {parameters}{query}")
        };
        let result = if let Some(timeout) = self.config.timeout {
            self.check_time(start, "Query timeout before execution", query)?;
            // FalkorDB takes a timeout of 0 as none.
            let left = timeout.saturating_sub(start.elapsed());
            let left = left.max(Duration::from_millis(1));
            self.executor.execute_with_timeout(&text, left)?
        } else {
            self.executor.execute(&text)?
        };
        self.check_time(start, "Query timeout during execution", query)?;
        Ok(result)
    }
}

impl QueryResult {
    /// Convert what the graph returned for a query that started at `start`.
    pub fn new(
        cypher_query: &CypherQuery,
        result: Result<CypherResult, QueryError>,
        start: Instant,
        timeout: Option<Duration>,
    ) -> Self {
        match result {
            Ok(cypher_result) if ResultConverter::has_too_deep_term(&cypher_result) => {
                Self::Error(QueryError {
                    message: "A result has a triple term that is nested too deep".into(),
                    code: Some("RESULT_LIMIT".into()),
                    query: None,
                })
            }
            Ok(cypher_result) => {
                // Convert based on query type
                match cypher_query.query_type {
                    CypherQueryType::Select => {
                        let select_results =
                            ResultConverter::to_select_results(cypher_query, cypher_result);
                        Self::Select(select_results)
                    }
                    CypherQueryType::Ask => {
                        let ask_result = ResultConverter::to_ask_result(cypher_result);
                        Self::Ask(ask_result)
                    }
                    CypherQueryType::Construct => ResultConverter::to_construct_results(
                        cypher_query,
                        cypher_result,
                        start,
                        timeout,
                    )
                    .map_or_else(Self::Error, Self::Construct),
                }
            }
            Err(e) => Self::Error(e),
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    struct MockExecutor {
        result: CypherResult,
    }

    impl CypherExecutor for MockExecutor {
        fn execute(&self, _query: &str) -> Result<CypherResult, QueryError> {
            Ok(self.result.clone())
        }

        fn execute_with_timeout(
            &self,
            query: &str,
            _timeout: Duration,
        ) -> Result<CypherResult, QueryError> {
            self.execute(query)
        }
    }

    /// Answers the queries for the starts and steps of a path, and records the last query.
    struct PathExecutor(std::cell::RefCell<String>);

    impl CypherExecutor for PathExecutor {
        fn execute(&self, query: &str) -> Result<CypherResult, QueryError> {
            let ids: &[&[i64]] = match query.lines().next() {
                Some("starts") => &[&[4]],
                Some("steps") => &[&[4, 5], &[5, 6]],
                _ => &[],
            };
            self.0.replace(query.to_string());
            let row = |ids: &&[i64]| {
                let ids = ids.iter().map(|id| CypherValue::Integer(*id));
                std::iter::once(CypherValue::Null).chain(ids).collect()
            };
            Ok(CypherResult {
                columns: vec![],
                rows: ids.iter().map(row).collect(),
                stats: None,
            })
        }

        fn execute_with_timeout(
            &self,
            query: &str,
            timeout: Duration,
        ) -> Result<CypherResult, QueryError> {
            assert!(!timeout.is_zero());
            self.execute(query)
        }
    }

    #[test]
    fn paths_are_solved_before_the_query() {
        let query = CypherQuery {
            query: "RETURN $path_0".into(),
            variables: vec![],
            query_type: CypherQueryType::Select,
            construct_template: None,
            lookups: Vec::new(),
            paths: vec![crate::query::PathClosure {
                parameter: "path_0".into(),
                steps: "steps".into(),
                steps_from: None,
                graphs: None,
                starts: crate::query::PathStarts::Constant("starts".into()),
                repeat: true,
                reflexive: false,
                by_graph: false,
            }],
        };
        let expected = "CYPHER path_0=[5,6] RETURN $path_0";
        for config in [QueryConfig::new(), QueryConfig::new().without_timeout()] {
            let executor = QueryExecutor::with_config(PathExecutor(String::new().into()), config);
            assert!(matches!(executor.execute(&query), QueryResult::Select(_)));
            assert_eq!(*executor.executor.0.borrow(), expected);
        }
        let late = QueryConfig::new().with_timeout(Duration::ZERO);
        let executor = QueryExecutor::with_config(PathExecutor(String::new().into()), late);
        let QueryResult::Error(error) = executor.execute(&query) else {
            panic!("no time was left");
        };
        assert_eq!(error.code.as_deref(), Some("TIMEOUT"));
    }

    #[test]
    fn test_cypher_value_to_term() {
        let uri = CypherValue::String("http://example.org/test".to_string());
        let term = uri.to_term().unwrap();
        assert!(term.is_iri());

        let blank = CypherValue::String("_:b1".to_string());
        let term = blank.to_term().unwrap();
        assert!(term.is_blank_node());

        let literal = CypherValue::String("hello".to_string());
        let term = literal.to_term().unwrap();
        assert!(term.is_literal());

        let int = CypherValue::Integer(42);
        let term = int.to_term().unwrap();
        assert!(term.is_literal());
        assert_eq!(term.value(), "42");
    }

    #[test]
    fn test_node_to_term() {
        let mut props = HashMap::new();
        props.insert(
            "uri".to_string(),
            CypherValue::String("http://example.org/Alice".to_string()),
        );
        let node = CypherValue::Node(props);

        let term = node.to_term().unwrap();
        assert!(term.is_iri());
        assert_eq!(term.value(), "http://example.org/Alice");
    }

    #[test]
    fn test_select_result_conversion() {
        let cypher_query = CypherQuery {
            query: "MATCH ...".to_string(),
            variables: vec!["s".to_string(), "p".to_string(), "o".to_string()],
            query_type: CypherQueryType::Select,
            construct_template: None,
            paths: Vec::new(),
            lookups: Vec::new(),
        };

        let cypher_result = CypherResult {
            columns: vec!["s".to_string(), "p".to_string(), "o".to_string()],
            rows: vec![vec![
                CypherValue::String("http://example.org/Alice".to_string()),
                CypherValue::String("http://example.org/knows".to_string()),
                CypherValue::String("http://example.org/Bob".to_string()),
            ]],
            stats: None,
        };

        let results = ResultConverter::to_select_results(&cypher_query, cypher_result);
        assert_eq!(results.bindings.len(), 1);
    }

    #[test]
    fn test_ask_result_conversion() {
        let cypher_result = CypherResult {
            columns: vec!["result".to_string()],
            rows: vec![vec![CypherValue::Bool(true)]],
            stats: None,
        };

        let result = ResultConverter::to_ask_result(cypher_result);
        assert!(result.result);
    }

    #[test]
    fn test_query_executor() {
        let mock_result = CypherResult {
            columns: vec!["s".to_string()],
            rows: vec![vec![CypherValue::String(
                "http://example.org/Alice".to_string(),
            )]],
            stats: None,
        };

        let executor = MockExecutor {
            result: mock_result,
        };
        let query_executor = QueryExecutor::new(executor);

        let cypher_query = CypherQuery {
            query: "MATCH (s) RETURN s".to_string(),
            variables: vec!["s".to_string()],
            query_type: CypherQueryType::Select,
            construct_template: None,
            paths: Vec::new(),
            lookups: Vec::new(),
        };

        let result = query_executor.execute(&cypher_query);
        assert!(matches!(result, QueryResult::Select(_)));
    }

    #[test]
    fn test_query_config() {
        let config = QueryConfig::new()
            .with_timeout(Duration::from_secs(60))
            .with_max_results(100);

        assert_eq!(config.timeout, Some(Duration::from_secs(60)));
        assert_eq!(config.max_results, Some(100));
    }

    #[test]
    fn test_construct_results_with_constant_literal_datatype_and_blank_node() {
        let cypher_query = CypherQuery {
            query: "MATCH ...".to_string(),
            variables: vec![],
            query_type: CypherQueryType::Construct,
            construct_template: Some(vec![crate::query::translator::TemplateTriple {
                subject: TemplateTerm::BlankNode("b".to_string()),
                predicate: TemplateTerm::ConstantIri("http://example.org/p".to_string()),
                object: TemplateTerm::ConstantLiteral(Literal::with_datatype(
                    "42",
                    Iri::new_unchecked("http://www.w3.org/2001/XMLSchema#integer"),
                )),
            }]),
            paths: Vec::new(),
            lookups: Vec::new(),
        };

        let cypher_result = CypherResult {
            columns: vec![],
            rows: vec![vec![]],
            stats: None,
        };

        let results = ResultConverter::to_construct_results(
            &cypher_query,
            cypher_result,
            Instant::now(),
            None,
        )
        .unwrap();
        assert_eq!(results.triples.len(), 1);
        let triple = &results.triples[0];

        match &triple.subject {
            Subject::BlankNode(bn) => assert_eq!(bn.label(), "template_0_b"),
            other => panic!("expected blank node subject, got: {other:?}"),
        }
        match &triple.object {
            Object::Literal(lit) => {
                assert_eq!(lit.value(), "42");
                assert_eq!(
                    lit.explicit_datatype().map(Iri::as_str),
                    Some("http://www.w3.org/2001/XMLSchema#integer")
                );
            }
            other => panic!("expected literal object, got: {other:?}"),
        }
    }

    #[test]
    fn test_construct_results_deduplicate_identical_triples() {
        let cypher_query = CypherQuery {
            query: "MATCH ...".to_string(),
            variables: vec![],
            query_type: CypherQueryType::Construct,
            construct_template: Some(vec![crate::query::translator::TemplateTriple {
                subject: TemplateTerm::ConstantIri("http://example.org/s".to_string()),
                predicate: TemplateTerm::ConstantIri("http://example.org/p".to_string()),
                object: TemplateTerm::ConstantLiteral(Literal::new("hello")),
            }]),
            paths: Vec::new(),
            lookups: Vec::new(),
        };

        let cypher_result = CypherResult {
            columns: vec![],
            rows: vec![vec![], vec![]],
            stats: None,
        };

        let results = ResultConverter::to_construct_results(
            &cypher_query,
            cypher_result,
            Instant::now(),
            None,
        )
        .unwrap();
        assert_eq!(results.triples.len(), 1);
        let triple = &results.triples[0];

        match &triple.object {
            Object::Literal(lit) => {
                assert_eq!(lit.value(), "hello");
                assert!(lit.is_plain());
            }
            other => panic!("expected literal object, got: {other:?}"),
        }
    }

    #[test]
    fn test_construct_rejects_excessive_template_work() {
        let query = crate::query::SparqlToCypher::new()
            .translate(
                &falkorsemantic_parser::SparqlParser::new()
                    .parse("CONSTRUCT { _:fresh <urn:p> <urn:o> } WHERE { ?s ?p ?o }")
                    .unwrap(),
            )
            .unwrap();
        let result = CypherResult {
            columns: vec![],
            rows: vec![vec![]; MAX_CONSTRUCT_OPERATIONS + 1],
            stats: None,
        };
        let error = ResultConverter::to_construct_results(&query, result, Instant::now(), None)
            .unwrap_err();
        assert_eq!(error.code.as_deref(), Some("RESULT_LIMIT"));
        assert!(error.message.contains("template instantiations"));
    }

    #[test]
    fn test_construct_checks_term_volume_and_expansion_timeout() {
        let query = CypherQuery {
            query: String::new(),
            variables: vec![],
            query_type: CypherQueryType::Construct,
            construct_template: Some(vec![crate::query::translator::TemplateTriple {
                subject: TemplateTerm::BlankNode("fresh".into()),
                predicate: TemplateTerm::ConstantIri("urn:p".into()),
                object: TemplateTerm::ConstantLiteral(Literal::new("a".repeat(1024))),
            }]),
            paths: Vec::new(),
            lookups: Vec::new(),
        };
        let result = CypherResult {
            columns: vec![],
            rows: vec![vec![]; MAX_CONSTRUCT_BYTES / 1024],
            stats: None,
        };
        let error = ResultConverter::to_construct_results(
            &query,
            result.clone(),
            Instant::now(),
            Some(Duration::ZERO),
        )
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some("TIMEOUT"));
        let error = ResultConverter::to_construct_results(&query, result, Instant::now(), None)
            .unwrap_err();
        assert_eq!(error.code.as_deref(), Some("RESULT_LIMIT"));
        assert!(error.message.contains("instantiated RDF terms"));
    }

    #[test]
    fn test_construct_results_language_literal_and_bound_variable_paths() {
        let cypher_query = CypherQuery {
            query: "MATCH ...".to_string(),
            variables: vec!["s".to_string(), "lit".to_string()],
            query_type: CypherQueryType::Construct,
            construct_template: Some(vec![
                crate::query::translator::TemplateTriple {
                    subject: TemplateTerm::Bound("s".to_string()),
                    predicate: TemplateTerm::ConstantIri("http://example.org/p".to_string()),
                    object: TemplateTerm::ConstantLiteral(
                        Literal::with_language("bonjour", "fr").unwrap(),
                    ),
                },
                // Invalid subject type (literal bound to subject) should be skipped.
                crate::query::translator::TemplateTriple {
                    subject: TemplateTerm::Bound("lit".to_string()),
                    predicate: TemplateTerm::ConstantIri("http://example.org/p".to_string()),
                    object: TemplateTerm::ConstantIri("http://example.org/o".to_string()),
                },
            ]),
            paths: Vec::new(),
            lookups: Vec::new(),
        };

        let cypher_result = CypherResult {
            columns: vec!["s".to_string(), "lit".to_string(), "rdf:iri:s".to_string()],
            rows: vec![vec![
                CypherValue::Null,
                CypherValue::String("http://example.org/is-still-a-literal".to_string()),
                CypherValue::String("did:example:s1".to_string()),
            ]],
            stats: None,
        };

        let results = ResultConverter::to_construct_results(
            &cypher_query,
            cypher_result,
            Instant::now(),
            None,
        )
        .unwrap();
        assert_eq!(results.triples.len(), 1);

        match &results.triples[0].object {
            Object::Literal(lit) => {
                assert_eq!(lit.value(), "bonjour");
                assert_eq!(lit.language().as_deref(), Some("fr"));
            }
            other => panic!("expected literal object, got: {other:?}"),
        }
    }
}
