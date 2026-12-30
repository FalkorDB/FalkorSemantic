//! SPARQL Query Parser
//!
//! Main parser implementation that wraps spargebra.

use std::collections::{HashMap, HashSet};

use oxiri::Iri;

use super::ast::{
    AskQuery, ConstructQuery, DescribeQuery, Expression, GraphPattern, LiteralPattern, NamedNode,
    OrderCondition, Query, QueryDataset, SelectQuery, TermPattern, TriplePattern, Variable,
};
use super::booleans::lower_booleans;
use super::error::{SparqlError, SparqlResult};
use super::limits;
use super::prefixes::PrefixMap;
use super::service::{dataset_of, has_operation};
use super::triple_terms;
use super::update::{convert_update, UpdateOperation};
use super::validation::QueryValidator;

/// SPARQL query parser
///
/// Parses SPARQL query strings into structured Query objects.
#[derive(Debug, Default)]
pub struct SparqlParser {
    /// Base IRI for resolving relative references
    base_iri: Option<String>,
    /// Whether to validate queries after parsing
    validate: bool,
    /// Custom validator
    validator: Option<QueryValidator>,
}

impl SparqlParser {
    /// Create a new SPARQL parser
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the base IRI for resolving relative references
    pub fn with_base_iri(mut self, base: impl Into<String>) -> Self {
        self.base_iri = Some(base.into());
        self
    }

    /// Enable query validation after parsing
    #[must_use]
    pub const fn with_validation(mut self, validate: bool) -> Self {
        self.validate = validate;
        self
    }

    /// Set a custom validator
    #[must_use]
    pub const fn with_validator(mut self, validator: QueryValidator) -> Self {
        self.validator = Some(validator);
        self.validate = true;
        self
    }

    /// Parse a SPARQL query string
    pub fn parse(&self, query: &str) -> SparqlResult<Query> {
        let base = self.base_iri.as_deref();
        self.parse_impl(query, base)
    }

    /// Parse a SPARQL Update request, which is a sequence of operations
    pub fn parse_update(&self, update: &str) -> SparqlResult<Vec<UpdateOperation>> {
        self.parse_update_with(update, None)
    }

    /// Parse an update whose patterns match these graphs, as if each operation had `USING` and
    /// `USING NAMED` for them. The operations cannot have a dataset of their own.
    pub fn parse_update_using(
        &self,
        update: &str,
        default: &[String],
        named: &[String],
    ) -> SparqlResult<Vec<UpdateOperation>> {
        // The parser turns these into patterns, for which the dataset must not be used.
        if has_operation(update, &["ADD", "COPY", "MOVE"]) {
            return Err(SparqlError::unsupported(
                "ADD, COPY and MOVE cannot be used in a request that selects graphs",
            ));
        }
        self.parse_update_with(update, Some(dataset_of(default, named)?))
    }

    fn parse_update_with(
        &self,
        update: &str,
        dataset: Option<spargebra::algebra::QueryDataset>,
    ) -> SparqlResult<Vec<UpdateOperation>> {
        let links = limits::scan(update, self.base_iri.as_deref())?;
        limits::with_stack_for(links, || {
            let mut parser = spargebra::SparqlParser::new();
            if let Some(base) = &self.base_iri {
                parser = parser
                    .with_base_iri(base.as_str())
                    .map_err(|e| SparqlError::parse(format!("Invalid base IRI: {e}")))?;
            }
            let update = parser.clone().parse_update(update).or_else(|error| {
                lower_booleans(update).map_or(Err(error), |update| parser.parse_update(&update))
            });
            let mut update = update.map_err(SparqlError::from)?;
            let mut graph_bytes = 0;
            for operation in &mut update.operations {
                if let (
                    spargebra::GraphUpdateOperation::DeleteInsert { using, .. },
                    Some(dataset),
                ) = (operation, &dataset)
                {
                    limits::count_graphs(dataset, 1, &mut graph_bytes)?;
                    // `WITH` is stored as a dataset too.
                    if using.replace(dataset.clone()).is_some() {
                        return Err(SparqlError::validation(
                            "USING and WITH cannot be used in a request that selects graphs",
                        ));
                    }
                }
            }
            convert_update(update)
        })
    }

    /// Parse a SPARQL query with an explicit base IRI
    pub fn parse_with_base(&self, query: &str, base: &str) -> SparqlResult<Query> {
        self.parse_impl(query, Some(base))
    }

    /// Internal parse implementation
    fn parse_impl(&self, query: &str, base: Option<&str>) -> SparqlResult<Query> {
        let base = base
            .map(|base| {
                Iri::parse(base).map_err(|e| SparqlError::parse(format!("Invalid base IRI: {e}")))
            })
            .transpose()?;
        let links = limits::scan(query, base.as_ref().map(Iri::as_str))?;
        let query = limits::with_stack_for(links, || {
            let mut parser = spargebra::SparqlParser::new();
            if let Some(base) = base {
                parser = parser
                    .with_base_iri(base.as_str())
                    .map_err(|e| SparqlError::parse(format!("Invalid base IRI: {e}")))?;
            }
            let parsed = parser.clone().parse_query(query).or_else(|error| {
                lower_booleans(query).map_or(Err(error), |query| parser.parse_query(&query))
            });
            let mut parsed = parsed.map_err(SparqlError::from)?;
            triple_terms::expand(&mut parsed, Some(query));
            limits::check_size(&parsed, &mut 0)?;
            // Convert to our AST
            convert_query(query, parsed)
        })?;

        // Validate if enabled
        if self.validate {
            let validator = self.validator.clone().unwrap_or_default();
            validator.validate(&query)?;
        }

        Ok(query)
    }

    /// Parse and extract prefixes from query prologue
    pub fn parse_with_prefixes(&self, query: &str) -> SparqlResult<(Query, PrefixMap)> {
        let parsed_query = self.parse(query)?;
        let prefixes = extract_prefixes_from_query(query);
        Ok((parsed_query, prefixes))
    }

    /// Check if a query string is syntactically valid
    #[must_use]
    pub fn is_valid(&self, query: &str) -> bool {
        self.parse(query).is_ok()
    }

    /// Get the query type without full parsing
    #[must_use]
    pub fn query_type(query: &str) -> Option<QueryType> {
        let trimmed = query.trim_start();

        // Skip prefixes and base declarations
        let mut pos = 0;
        let lower = trimmed.to_lowercase();
        let chars: Vec<char> = lower.chars().collect();

        while pos < chars.len() {
            // Skip whitespace
            while pos < chars.len() && chars[pos].is_whitespace() {
                pos += 1;
            }

            // Check for PREFIX or BASE
            let remaining = &lower[pos..];
            if remaining.starts_with("prefix") || remaining.starts_with("base") {
                // Skip to end of line or next declaration
                while pos < chars.len() && chars[pos] != '\n' {
                    if chars[pos] == '>' {
                        pos += 1;
                        break;
                    }
                    pos += 1;
                }
            } else {
                break;
            }
        }

        let remaining = &lower[pos..];
        if remaining.starts_with("select") {
            Some(QueryType::Select)
        } else if remaining.starts_with("construct") {
            Some(QueryType::Construct)
        } else if remaining.starts_with("ask") {
            Some(QueryType::Ask)
        } else if remaining.starts_with("describe") {
            Some(QueryType::Describe)
        } else {
            None
        }
    }
}

/// Query type for quick identification
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryType {
    Select,
    Construct,
    Ask,
    Describe,
}

/// Convert a spargebra Query to our Query type. Only `DESCRIBE` needs the text it was parsed from.
pub(super) fn convert_query(text: &str, query: spargebra::Query) -> SparqlResult<Query> {
    match &query {
        spargebra::Query::Select {
            pattern,
            dataset,
            base_iri: _,
        } => {
            let (modifiers, pattern) = extract_select_modifiers(pattern);
            let pattern = GraphPattern {
                inner: pattern.clone(),
            };
            let dataset = convert_dataset(dataset);

            Ok(Query::Select(SelectQuery {
                inner: query,
                projection: modifiers.projection,
                distinct: modifiers.distinct,
                reduced: modifiers.reduced,
                pattern,
                dataset,
                order_by: modifiers.order_by,
                limit: modifiers.limit,
                offset: modifiers.offset,
                group_by: modifiers.group_by,
                having: None,
            }))
        }
        spargebra::Query::Construct {
            template,
            pattern,
            dataset,
            base_iri: _,
        } => {
            use spargebra::algebra::GraphPattern as GP;

            let (pattern, limit, offset) = match pattern {
                GP::Slice {
                    inner,
                    start,
                    length,
                } => (
                    inner.as_ref(),
                    *length,
                    Some(*start).filter(|start| *start > 0),
                ),
                _ => (pattern, None, None),
            };
            // Spargebra wraps the CONSTRUCT solutions in an implicit SELECT * projection.
            let pattern = match pattern {
                GP::Project { inner, .. } => inner.as_ref(),
                _ => pattern,
            };
            let (pattern, order_by) = match pattern {
                GP::OrderBy { inner, expression } => (inner.as_ref(), convert_order(expression)),
                _ => (pattern, Vec::new()),
            };
            let pattern = GraphPattern {
                inner: pattern.clone(),
            };
            let dataset = convert_dataset(dataset);
            let template = convert_template(template);
            Ok(Query::Construct(ConstructQuery {
                inner: query,
                template,
                pattern,
                dataset,
                order_by,
                limit,
                offset,
            }))
        }
        spargebra::Query::Ask {
            pattern,
            dataset,
            base_iri: _,
        } => {
            let pattern = GraphPattern {
                inner: pattern.clone(),
            };
            let dataset = convert_dataset(dataset);
            Ok(Query::Ask(AskQuery {
                inner: query,
                pattern,
                dataset,
            }))
        }
        spargebra::Query::Describe {
            pattern,
            dataset,
            base_iri: _,
        } => {
            let (resources, pattern) = extract_describe_resources(text, pattern);
            let dataset = convert_dataset(dataset);
            Ok(Query::Describe(DescribeQuery {
                inner: query,
                resources,
                pattern: GraphPattern { inner: pattern },
                dataset,
            }))
        }
    }
}

/// Return type for extracted SELECT modifiers
#[derive(Default)]
struct SelectModifiers {
    projection: Option<Vec<Variable>>,
    distinct: bool,
    reduced: bool,
    order_by: Option<Vec<OrderCondition>>,
    limit: Option<usize>,
    offset: Option<usize>,
    group_by: Option<Vec<Variable>>,
}

fn convert_order(expression: &[spargebra::algebra::OrderExpression]) -> Vec<OrderCondition> {
    use spargebra::algebra::OrderExpression::{Asc, Desc};
    expression
        .iter()
        .map(|condition| {
            let (expr, descending) = match condition {
                Asc(expr) => (expr, false),
                Desc(expr) => (expr, true),
            };
            OrderCondition {
                expression: Expression {
                    inner: expr.clone(),
                },
                descending,
            }
        })
        .collect()
}

/// Extract the modifiers of the outermost SELECT. Those of a nested one, and a group
/// with its aggregates, stay in the returned pattern.
fn extract_select_modifiers(
    mut pattern: &spargebra::algebra::GraphPattern,
) -> (SelectModifiers, &spargebra::algebra::GraphPattern) {
    use spargebra::algebra::GraphPattern as GP;

    let mut modifiers = SelectModifiers::default();
    if let GP::Slice {
        inner,
        start,
        length,
    } = pattern
    {
        modifiers.offset = Some(*start).filter(|start| *start > 0);
        modifiers.limit = *length;
        pattern = inner;
    }
    if let GP::Distinct { inner } = pattern {
        modifiers.distinct = true;
        pattern = inner;
    } else if let GP::Reduced { inner } = pattern {
        modifiers.reduced = true;
        pattern = inner;
    }
    if let GP::Project { inner, variables } = pattern {
        modifiers.projection = Some(
            variables
                .iter()
                .map(|v| Variable::new(v.as_str()))
                .collect(),
        );
        pattern = inner;
    }
    if let GP::OrderBy { inner, expression } = pattern {
        modifiers.order_by = Some(convert_order(expression));
        pattern = inner;
    }

    let mut grouped = pattern;
    while let GP::Extend { inner, .. } | GP::Filter { inner, .. } = grouped {
        grouped = inner;
    }
    if let GP::Group { variables, .. } = grouped {
        modifiers.group_by = Some(
            variables
                .iter()
                .map(|v| Variable::new(v.as_str()))
                .collect(),
        );
    }
    (modifiers, pattern)
}

/// The described IRIs and variables, and the pattern that gives values to the variables.
fn extract_describe_resources(
    text: &str,
    pattern: &spargebra::algebra::GraphPattern,
) -> (Vec<TermPattern>, spargebra::algebra::GraphPattern) {
    use spargebra::algebra::{Expression, GraphPattern as GP};

    let (GP::Project { inner, variables }, is_slice) = (match pattern {
        GP::Slice { inner, .. } => (inner.as_ref(), true),
        _ => (pattern, false),
    }) else {
        return (vec![], pattern.clone());
    };
    // `spargebra` binds each named IRI to a variable with a random 128-bit name, which the
    // query does not contain. The new names of `triple_terms::expand` have a space, but can be in
    // a comment or text of the query.
    let mut iris = HashMap::new();
    let mut binds = inner.as_ref();
    while let GP::OrderBy { inner, .. } | GP::Extend { inner, .. } = binds {
        if let GP::Extend {
            variable,
            expression: Expression::NamedNode(iri),
            ..
        } = binds
        {
            let name = variable.as_str();
            if name.contains(' ') || !text.contains(name) {
                iris.insert(name, iri);
            }
        }
        binds = inner;
    }
    let resources = variables
        .iter()
        .map(|variable| {
            iris.get(variable.as_str()).map_or_else(
                || TermPattern::Variable(Variable::new(variable.as_str())),
                |iri| TermPattern::NamedNode(NamedNode::new(iri.as_str())),
            )
        })
        .collect();
    let pattern = if is_slice { pattern } else { inner };
    (resources, pattern.clone())
}

/// Convert spargebra dataset to our type. A graph that is named twice counts once.
fn convert_dataset(dataset: &Option<spargebra::algebra::QueryDataset>) -> Option<QueryDataset> {
    let graphs = |iris: &[spargebra::term::NamedNode]| {
        let mut seen = HashSet::new();
        iris.iter()
            .filter(|iri| seen.insert(iri.as_str()))
            .map(|iri| NamedNode::new(iri.as_str()))
            .collect()
    };
    dataset.as_ref().map(|dataset| QueryDataset {
        default_graphs: graphs(&dataset.default),
        named_graphs: graphs(dataset.named.as_deref().unwrap_or_default()),
        all_named: false,
    })
}

/// Convert CONSTRUCT template
fn convert_template(template: &[spargebra::term::TriplePattern]) -> Vec<TriplePattern> {
    template.iter().map(convert_triple_pattern).collect()
}

fn convert_triple_pattern(triple: &spargebra::term::TriplePattern) -> TriplePattern {
    TriplePattern {
        subject: convert_term_pattern(&triple.subject),
        predicate: convert_named_node_pattern(&triple.predicate),
        object: convert_term_pattern(&triple.object),
    }
}

/// Convert a term pattern
pub(super) fn convert_term_pattern(tp: &spargebra::term::TermPattern) -> TermPattern {
    match tp {
        spargebra::term::TermPattern::Variable(v) => {
            TermPattern::Variable(Variable::new(v.as_str()))
        }
        spargebra::term::TermPattern::NamedNode(n) => {
            TermPattern::NamedNode(NamedNode::new(n.as_str()))
        }
        spargebra::term::TermPattern::BlankNode(b) => {
            TermPattern::BlankNode(b.as_str().to_string())
        }
        spargebra::term::TermPattern::Triple(triple) => {
            TermPattern::Triple(Box::new(convert_triple_pattern(triple)))
        }
        spargebra::term::TermPattern::Literal(l) => {
            let lexical = l.value().to_string();
            let language = crate::rdf::language_tag_of(l.as_ref());
            let datatype = if language.is_none()
                && l.datatype().as_str() != "http://www.w3.org/2001/XMLSchema#string"
            {
                Some(l.datatype().as_str().to_string())
            } else {
                None
            };
            TermPattern::Literal(LiteralPattern {
                value: lexical,
                datatype,
                language,
            })
        }
    }
}

/// Convert a named node pattern
pub(super) fn convert_named_node_pattern(np: &spargebra::term::NamedNodePattern) -> TermPattern {
    match np {
        spargebra::term::NamedNodePattern::Variable(v) => {
            TermPattern::Variable(Variable::new(v.as_str()))
        }
        spargebra::term::NamedNodePattern::NamedNode(n) => {
            TermPattern::NamedNode(NamedNode::new(n.as_str()))
        }
    }
}

/// Read the prologue of a query already validated by spargebra, keeping the declared IRIs.
fn extract_prefixes_from_query(mut input: &str) -> PrefixMap {
    let mut prefixes = PrefixMap::new();
    loop {
        input = skip_prologue_trivia(input);
        let (prefix, iri_input) = if let Some(rest) = strip_keyword(input, "PREFIX") {
            let Some((prefix, iri_input)) = skip_prologue_trivia(rest).split_once(':') else {
                break;
            };
            (Some(prefix), iri_input)
        } else if let Some(rest) = strip_keyword(input, "BASE") {
            (None, rest)
        } else {
            break;
        };

        let Some((iri, rest)) = skip_prologue_trivia(iri_input)
            .strip_prefix('<')
            .and_then(|iri| iri.split_once('>'))
        else {
            break;
        };
        if let Some(prefix) = prefix {
            prefixes.add(prefix, iri);
        } else {
            prefixes.set_base(iri);
        }
        input = rest;
    }
    prefixes
}

fn strip_keyword<'a>(input: &'a str, keyword: &str) -> Option<&'a str> {
    let (head, rest) = input.split_at_checked(keyword.len())?;
    head.eq_ignore_ascii_case(keyword).then_some(rest)
}

fn skip_prologue_trivia(mut input: &str) -> &str {
    loop {
        let trimmed = input.trim_start_matches([' ', '\t', '\n', '\r']);
        if !trimmed.starts_with('#') {
            return trimmed;
        }
        input = trimmed.find(['\n', '\r']).map_or("", |end| &trimmed[end..]);
    }
}

/// Convenience function to parse a SPARQL query
pub fn parse_sparql(query: &str) -> SparqlResult<Query> {
    SparqlParser::new().parse(query)
}

/// Convenience function to parse a SPARQL query with base IRI
pub fn parse_sparql_with_base(query: &str, base: &str) -> SparqlResult<Query> {
    SparqlParser::new().parse_with_base(query, base)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn dataset_clauses_keep_their_graphs() {
        let parse = |clauses: &str| {
            let query = format!("BASE <urn:x:> SELECT * {clauses} WHERE {{ ?s ?p ?o }}");
            SparqlParser::new()
                .parse(&query)
                .unwrap()
                .dataset()
                .cloned()
        };
        assert!(parse("").is_none());
        let dataset = parse("FROM <urn:a> FROM NAMED <urn:b> FROM <urn:c> FROM <urn:a>").unwrap();
        let iris = |graphs: &[NamedNode]| -> Vec<_> {
            graphs.iter().map(|graph| graph.iri.clone()).collect()
        };
        assert_eq!(iris(&dataset.default_graphs), ["urn:a", "urn:c"]);
        assert_eq!(iris(&dataset.named_graphs), ["urn:b"]);
    }

    #[test]
    fn test_parse_simple_select() {
        let query = "SELECT ?s ?p ?o WHERE { ?s ?p ?o }";
        let parsed = parse_sparql(query).unwrap();

        assert!(parsed.is_select());
        let select = parsed.as_select().unwrap();
        assert!(!select.is_select_all());

        let vars: Vec<_> = select.projected_variables();
        assert_eq!(vars.len(), 3);
    }

    #[test]
    fn test_parse_select_star() {
        let query = "SELECT * WHERE { ?s ?p ?o }";
        let parsed = parse_sparql(query).unwrap();

        let select = parsed.as_select().unwrap();
        // spargebra normalizes SELECT * to include all variables explicitly
        // so we check that all pattern variables are projected
        let vars = select.projected_variables();
        assert!(vars.len() >= 3); // At least ?s, ?p, ?o
    }

    #[test]
    fn test_parse_select_distinct() {
        let query = "SELECT DISTINCT ?s WHERE { ?s ?p ?o }";
        let parsed = parse_sparql(query).unwrap();

        let select = parsed.as_select().unwrap();
        assert!(select.distinct);
        assert!(!select.reduced);
    }

    #[test]
    fn test_parse_select_with_limit_offset() {
        let query = "SELECT ?s WHERE { ?s ?p ?o } LIMIT 10 OFFSET 5";
        let parsed = parse_sparql(query).unwrap();

        let select = parsed.as_select().unwrap();
        assert_eq!(select.limit, Some(10));
        assert_eq!(select.offset, Some(5));
    }

    #[test]
    fn test_parse_select_with_order_by() {
        let query = "SELECT ?s ?p WHERE { ?s ?p ?o } ORDER BY ?s DESC(?p)";
        let parsed = parse_sparql(query).unwrap();

        let select = parsed.as_select().unwrap();
        let order_by = select.order_by.as_ref().unwrap();
        assert_eq!(order_by.len(), 2);
        assert!(!order_by[0].descending);
        assert!(order_by[1].descending);
    }

    #[test]
    fn test_parse_construct() {
        let query = "CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }";
        let parsed = parse_sparql(query).unwrap();

        assert!(parsed.is_construct());
        let construct = parsed.as_construct().unwrap();
        assert_eq!(construct.template.len(), 1);
    }

    #[test]
    fn test_parse_construct_literal_metadata() {
        let query = r#"CONSTRUCT { ?s <http://example.org/p> "42"^^<http://www.w3.org/2001/XMLSchema#integer> ; <http://example.org/label> "hello"@en } WHERE { ?s ?p ?o }"#;
        let parsed = parse_sparql(query).unwrap();
        let construct = parsed.as_construct().unwrap();
        assert_eq!(construct.template.len(), 2);

        match &construct.template[0].object {
            TermPattern::Literal(lit) => {
                assert_eq!(lit.value, "42");
                assert_eq!(
                    lit.datatype.as_deref(),
                    Some("http://www.w3.org/2001/XMLSchema#integer")
                );
                assert!(lit.language.is_none());
            }
            other => panic!("Expected literal object in first template triple, got: {other:?}"),
        }

        match &construct.template[1].object {
            TermPattern::Literal(lit) => {
                assert_eq!(lit.value, "hello");
                assert_eq!(lit.language.as_deref(), Some("en"));
                assert!(lit.datatype.is_none());
            }
            other => panic!("Expected literal object in second template triple, got: {other:?}"),
        }
    }

    #[test]
    fn test_parse_construct_plain_string_literal_has_no_datatype_metadata() {
        let query = r#"CONSTRUCT { ?s <http://example.org/label> "plain" } WHERE { ?s ?p ?o }"#;
        let parsed = parse_sparql(query).unwrap();
        let construct = parsed.as_construct().unwrap();
        assert_eq!(construct.template.len(), 1);

        match &construct.template[0].object {
            TermPattern::Literal(lit) => {
                assert_eq!(lit.value, "plain");
                assert!(lit.datatype.is_none());
                assert!(lit.language.is_none());
            }
            other => panic!("Expected literal object, got: {other:?}"),
        }
    }

    #[test]
    fn test_parse_ask() {
        let query = "ASK { ?s ?p ?o }";
        let parsed = parse_sparql(query).unwrap();

        assert!(parsed.is_ask());
    }

    #[test]
    fn test_parse_describe() {
        let query = "DESCRIBE ?s WHERE { ?s ?p ?o }";
        let parsed = parse_sparql(query).unwrap();

        assert!(parsed.is_describe());
    }

    #[test]
    fn describe_names_iris_and_variables() {
        let resources = |query: &str| match parse_sparql(query).unwrap() {
            Query::Describe(describe) => describe.resources,
            _ => panic!("not a DESCRIBE query"),
        };
        let iri = || TermPattern::NamedNode(NamedNode::new("urn:a"));
        let variable = |name: &str| TermPattern::Variable(Variable::new(name));
        assert_eq!(resources("DESCRIBE <urn:a>"), [iri()]);
        for end in [
            "",
            " ORDER BY ?x",
            " LIMIT 1",
            " ORDER BY ?x LIMIT 1 OFFSET 2",
        ] {
            assert_eq!(
                resources(&format!("DESCRIBE ?x <urn:a> {{ ?x ?p ?o }}{end}")),
                [variable("x"), iri()]
            );
        }
        assert_eq!(
            resources("DESCRIBE * { BIND(<urn:a> AS ?x) }"),
            [variable("x")]
        );
        // The name of a variable can look like a generated one.
        let name = "a".repeat(32);
        assert_eq!(
            resources(&format!(
                "DESCRIBE ?{name} <urn:a> {{ BIND(<urn:a> AS ?{name}) }}"
            )),
            [variable(&name), iri()]
        );
        assert_eq!(resources("DESCRIBE * {}"), []);
    }

    #[test]
    fn test_parse_with_prefixes() {
        let query = r#"
            PREFIX foaf: <http://xmlns.com/foaf/0.1/>
            PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
            SELECT ?name WHERE { ?s foaf:name ?name }
        "#;

        let parser = SparqlParser::new();
        let (parsed, prefixes) = parser.parse_with_prefixes(query).unwrap();

        assert!(parsed.is_select());
        assert!(prefixes.contains("foaf"));
        assert!(prefixes.contains("rdf"));
    }

    #[test]
    fn prefix_metadata_is_limited_to_the_prologue() {
        let query = r#"
            bAsE <sub/> PREFIX : # comment before IRI
                <vocab/> PrEfIx ex: <urn:example:>
            SELECT ?s WHERE {
                ?s :p ex:o .
                BIND("""
                    PREFIX body: <urn:body:>
                """ AS ?label)
            }
        "#;
        let (parsed, prefixes) = SparqlParser::new()
            .with_base_iri("https://example.org/root/")
            .parse_with_prefixes(query)
            .unwrap();

        assert_eq!(prefixes.base(), Some("sub/"));
        assert_eq!(prefixes.get(""), Some("vocab/"));
        assert_eq!(prefixes.get("ex"), Some("urn:example:"));
        assert!(!prefixes.contains("body"));
        assert!(parsed
            .to_string()
            .contains("<https://example.org/root/sub/vocab/p>"));
    }

    #[test]
    fn outer_select_modifiers_keep_nested_select_slice() {
        use spargebra::algebra::GraphPattern as GP;

        let query = r"
            SELECT DISTINCT ?s WHERE {
                ?s <urn:outer> ?o .
                { SELECT ?s WHERE { ?s <urn:inner> ?x } LIMIT 1 }
            }
            ORDER BY DESC(?s) LIMIT 3 OFFSET 2
        ";
        let Query::Select(select) = parse_sparql(query).unwrap() else {
            panic!("expected SELECT");
        };

        assert!(select.distinct);
        assert_eq!(select.projected_variables(), vec![Variable::new("s")]);
        assert!(select.order_by.unwrap()[0].descending);
        assert_eq!((select.limit, select.offset), (Some(3), Some(2)));
        assert!(matches!(select.pattern.inner(), GP::Join { right, .. }
            if matches!(right.as_ref(), GP::Slice { start: 0, length: Some(1), .. })));
    }

    #[test]
    fn test_parse_with_base() {
        let query = "SELECT * WHERE { <subject> ?p ?o }";
        let parsed = parse_sparql_with_base(query, "http://example.org/").unwrap();

        assert!(parsed.is_select());
    }

    #[test]
    fn test_parse_error() {
        let query = "SLECT ?s WHERE { ?s ?p ?o }"; // Typo in SELECT
        let result = parse_sparql(query);

        assert!(result.is_err());
    }

    #[test]
    fn test_query_type_detection() {
        assert_eq!(
            SparqlParser::query_type("SELECT ?s WHERE { ?s ?p ?o }"),
            Some(QueryType::Select)
        );
        assert_eq!(
            SparqlParser::query_type("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }"),
            Some(QueryType::Construct)
        );
        assert_eq!(
            SparqlParser::query_type("ASK { ?s ?p ?o }"),
            Some(QueryType::Ask)
        );
        assert_eq!(
            SparqlParser::query_type("DESCRIBE ?s WHERE { ?s ?p ?o }"),
            Some(QueryType::Describe)
        );
        assert_eq!(SparqlParser::query_type("invalid query"), None);
    }

    #[test]
    fn test_query_type_with_prefixes() {
        let query = "PREFIX ex: <http://example.org/>\nSELECT ?s WHERE { ?s ?p ?o }";
        assert_eq!(SparqlParser::query_type(query), Some(QueryType::Select));
    }

    #[test]
    fn test_query_variables() {
        let query = "SELECT ?s ?p WHERE { ?s ?p ?o }";
        let parsed = parse_sparql(query).unwrap();

        let vars = parsed.variables();
        assert!(vars.iter().any(|v| v.name == "s"));
        assert!(vars.iter().any(|v| v.name == "p"));
        assert!(vars.iter().any(|v| v.name == "o"));
    }

    #[test]
    fn test_variables_in_triple_terms() {
        let names = |query: &str| {
            let mut names: Vec<_> = parse_sparql(query)
                .unwrap()
                .variables()
                .into_iter()
                .map(|variable| variable.name)
                .collect();
            names.sort();
            names
        };
        let term = "?a <urn:p> <<( ?b ?c <<( ?d <urn:q> 1 )>> )>>";
        assert_eq!(
            names(&format!("CONSTRUCT {{ {term} }} WHERE {{}}")),
            ["a", "b", "c", "d"]
        );
        let service = format!("SELECT ?d {{ SERVICE <http://e.org/> {{ {term} }} }}");
        assert!(SparqlParser::new()
            .with_validation(true)
            .parse(&service)
            .is_ok());
    }

    #[test]
    fn test_query_display() {
        let query = "SELECT ?s WHERE { ?s ?p ?o }";
        let parsed = parse_sparql(query).unwrap();

        // Should be able to serialize back
        let serialized = format!("{}", parsed);
        assert!(serialized.contains("SELECT"));
    }

    #[test]
    fn test_complex_query() {
        let query = r#"
            PREFIX foaf: <http://xmlns.com/foaf/0.1/>
            SELECT DISTINCT ?name ?age
            WHERE {
                ?person foaf:name ?name .
                ?person foaf:age ?age .
                FILTER (?age > 18)
            }
            ORDER BY ?age
            LIMIT 100
        "#;

        let parsed = parse_sparql(query).unwrap();
        let select = parsed.as_select().unwrap();

        assert!(select.distinct);
        assert_eq!(select.limit, Some(100));
        assert!(select.order_by.is_some());
    }

    #[test]
    fn test_optional_pattern() {
        let query = r#"
            SELECT ?name ?email
            WHERE {
                ?s <http://example.org/name> ?name .
                OPTIONAL { ?s <http://example.org/email> ?email }
            }
        "#;

        let parsed = parse_sparql(query).unwrap();
        assert!(parsed.is_select());
    }

    #[test]
    fn test_union_pattern() {
        let query = r#"
            SELECT ?name
            WHERE {
                { ?s <http://example.org/firstName> ?name }
                UNION
                { ?s <http://example.org/lastName> ?name }
            }
        "#;

        let parsed = parse_sparql(query).unwrap();
        assert!(parsed.is_select());
    }

    #[test]
    fn test_values_clause() {
        let query = r#"
            SELECT ?s ?name
            WHERE {
                VALUES ?s { <http://example.org/1> <http://example.org/2> }
                ?s <http://example.org/name> ?name
            }
        "#;

        let parsed = parse_sparql(query).unwrap();
        assert!(parsed.is_select());
    }

    #[test]
    fn modifiers_of_a_subquery_stay_in_the_pattern() {
        let query = parse_sparql(
            "SELECT ?s WHERE { SELECT DISTINCT ?s ?o WHERE { ?s ?p ?o } ORDER BY ?o LIMIT 2 OFFSET 1 }",
        )
        .unwrap();
        let select = query.as_select().unwrap();
        assert_eq!(select.projection.as_ref().unwrap().len(), 1);
        assert!(!select.distinct && select.order_by.is_none() && select.group_by.is_none());
        assert_eq!((select.limit, select.offset), (None, None));
        let inner = format!("{:?}", select.pattern);
        assert!(
            inner.contains("Slice") && inner.contains("OrderBy"),
            "{inner}"
        );
    }

    #[test]
    fn variables_of_users_keep_their_names() {
        let name = "0123456789abcdef0123456789abcdef";
        let query = |text: &str| format!("{:?}", parse_sparql(text).unwrap());
        let own = format!("SELECT (COUNT(*) AS ?{name}) {{ ?s ?p ?o }} ORDER BY ?{name}");
        assert_eq!(
            query(&own).replace(name, "n"),
            query(&own.replace(name, "n"))
        );
        // Otherwise, the text of the query could have the name in another form.
        assert!(parse_sparql(&own.replace("?0", "?\\u0030")).is_err());
    }

    #[test]
    fn described_iris_can_be_in_a_query_with_generated_names() {
        let query = r#"DESCRIBE <urn:a> ?x { ?x ?p "generated 1" } # generated 2"#;
        let Query::Describe(describe) = parse_sparql(query).unwrap() else {
            panic!("not a DESCRIBE query");
        };
        let expected = [
            TermPattern::NamedNode(NamedNode::new("urn:a")),
            TermPattern::Variable(Variable::new("x")),
        ];
        assert_eq!(describe.resources, expected);
    }

    #[test]
    fn aggregates_stay_in_the_pattern() {
        let query = parse_sparql(
            "SELECT ?s (COUNT(*) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?s HAVING (COUNT(*) > 1) LIMIT 3",
        )
        .unwrap();
        let select = query.as_select().unwrap();
        assert_eq!(select.group_by.as_deref(), Some(&[Variable::new("s")][..]));
        assert_eq!(select.limit, Some(3));
        assert!(format!("{:?}", select.pattern).contains("CountSolutions"));
    }

    #[test]
    fn test_subquery() {
        let query = r#"
            SELECT ?name ?count
            WHERE {
                {
                    SELECT ?person (COUNT(?friend) AS ?count)
                    WHERE { ?person <http://example.org/knows> ?friend }
                    GROUP BY ?person
                }
                ?person <http://example.org/name> ?name
            }
        "#;

        let parsed = parse_sparql(query).unwrap();
        assert!(parsed.is_select());
    }
}
