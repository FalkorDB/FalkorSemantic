//! `SERVICE` clauses, which other SPARQL endpoints answer
//!
//! [`Query::services`] says what to ask, and [`Query::with_service_results`] puts the answers into
//! the query as `VALUES` tables. This module does not contact anything.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;

use oxrdf::BaseDirection;
use serde::de::{self, SeqAccess};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use serde_json::Value;
use spargebra::algebra::{
    AggregateExpression, Expression, GraphPattern, OrderExpression, QueryDataset,
};
use spargebra::term::{GroundTerm, GroundTriple, Literal, NamedNode, NamedNodePattern, Variable};

use super::booleans::{lower_booleans, next_token};
use super::correlated::{check_exists, depends_on};
use super::parser::convert_query;
use super::text_calls::{has_random_value, parts, parts_mut};
use super::{Query, SparqlError, SparqlResult};
use crate::rdf;
use crate::results::Term;

/// Maximum number of `SERVICE` clauses in a query, and of its requests. The endpoints are asked one after
/// the other.
pub const MAX_SERVICES: usize = 8;

/// Maximum number of rows that an endpoint can return for one `SERVICE`
pub const MAX_SERVICE_ROWS: usize = 10_000;

/// Maximum number of values, bound or not, in the answers for one query
pub const MAX_SERVICE_CELLS: usize = 100_000;

/// A `SERVICE` clause of a query
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceCall {
    /// The IRI of the endpoint. If it is in a variable, this is empty, except after [`Self::at`].
    pub endpoint: String,
    /// The variable with the endpoint, and its value after [`Self::at`]
    variable: Option<(Variable, Option<GroundTerm>)>,
    /// The `SELECT` query for the endpoint
    pub query: String,
    /// Whether to continue without results if the endpoint fails
    pub silent: bool,
    variables: Vec<Variable>,
}

/// The solutions of a `SERVICE` clause
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceResults {
    variables: Vec<Variable>,
    rows: Vec<Vec<Option<GroundTerm>>>,
}

impl ServiceCall {
    /// The variable that has the endpoint. [`Query::service_endpoints`] finds its values.
    #[must_use]
    pub fn variable(&self) -> Option<&str> {
        let (variable, _) = self.variable.as_ref()?;
        Some(variable.as_str())
    }

    /// The call for one value of the variable with the endpoint. The endpoint stays empty if the value is
    /// no IRI. Triple terms have no call.
    #[must_use]
    pub fn at(&self, value: &Term) -> Option<Self> {
        let (variable, _) = self.variable.as_ref()?;
        let node = |text: String| GroundTerm::from(NamedNode::new_unchecked(text));
        let (endpoint, value) = match value {
            Term::Iri(iri) => (iri.as_str(), node(iri.as_str().into())),
            Term::BlankNode(blank) => ("", node(format!("_:{}", blank.label()))),
            Term::Literal(literal) => ("", ground_literal(literal)?.into()),
            Term::Triple(_) => return None,
        };
        Some(Self {
            endpoint: endpoint.to_owned(),
            variable: Some((variable.clone(), Some(value))),
            ..self.clone()
        })
    }

    /// The value of a variable that each solution has
    fn fixed(&self, variable: &Variable) -> Option<GroundTerm> {
        let (name, value) = self.variable.as_ref()?;
        value.clone().filter(|_| name == variable)
    }

    /// One solution without any variable, except one with the endpoint. `SILENT` requires it for an
    /// endpoint that fails.
    #[must_use]
    pub fn empty_solution(&self) -> ServiceResults {
        let row = self.variables.iter().map(|name| self.fixed(name)).collect();
        ServiceResults {
            rows: vec![row],
            variables: self.variables.clone(),
        }
    }

    /// The solutions of a clause from all its endpoints
    #[must_use]
    pub fn all_solutions(&self, results: Vec<ServiceResults>) -> ServiceResults {
        ServiceResults {
            rows: results.into_iter().flat_map(|part| part.rows).collect(),
            variables: self.variables.clone(),
        }
    }

    /// Read an answer in the SPARQL JSON results format.
    ///
    /// The labels of blank nodes start with `scope`, so each answer must have its own.
    ///
    /// `free_cells` is the number of values that the tables of the query can still have, bound or
    /// not. A short answer can stand for many of them.
    pub fn read_results(
        &self,
        json: &[u8],
        scope: &str,
        free_cells: &mut usize,
    ) -> Result<ServiceResults, String> {
        let answer: Answer<'_> = serde_json::from_slice(json)
            .map_err(|error| format!("the answer is not a table in SPARQL JSON: {error}"))?;
        let Rows(rows) = answer.results.bindings;
        *free_cells = rows
            .len()
            .checked_mul(self.variables.len())
            .and_then(|cells| free_cells.checked_sub(cells))
            .ok_or_else(|| {
                format!("the answers have more than {MAX_SERVICE_CELLS} values, bound or not")
            })?;
        let mut blank_nodes = BlankNodes {
            scope,
            numbers: HashMap::new(),
        };
        let read_row = |row: &&RawValue| {
            let row: HashMap<Cow<'_, str>, &RawValue> = serde_json::from_str(row.get())
                .map_err(|error| format!("a solution is not valid: {error}"))?;
            let mut term = |variable: &Variable| {
                let term = row.get(variable.as_str())?;
                Some(serde_json::from_str(term.get()).map_or_else(
                    |error| Err(format!("a term is not valid: {error}")),
                    |term| read_term(&term, &mut blank_nodes),
                ))
            };
            let mut solution = Vec::with_capacity(self.variables.len());
            for variable in &self.variables {
                let value = term(variable).transpose()?;
                let fixed = self.fixed(variable);
                if fixed.is_some() && value.is_some() && value != fixed {
                    // The solution is not for this endpoint.
                    return Ok(None);
                }
                solution.push(fixed.or(value));
            }
            Ok(Some(solution))
        };
        let rows = rows.iter().map(read_row).filter_map(Result::transpose);
        Ok(ServiceResults {
            rows: rows.collect::<Result<_, String>>()?,
            variables: self.variables.clone(),
        })
    }
}

fn ground_literal(literal: &rdf::Literal) -> Option<Literal> {
    let value = literal.value();
    Some(match (literal.language(), literal.direction()) {
        (None, _) => {
            let datatype = NamedNode::new_unchecked(literal.datatype().as_str());
            Literal::new_typed_literal(value, datatype)
        }
        (Some(language), None) => Literal::new_language_tagged_literal(value, language).ok()?,
        (Some(language), Some(direction)) => {
            let direction = match direction {
                "ltr" => BaseDirection::Ltr,
                _ => BaseDirection::Rtl,
            };
            Literal::new_directional_language_tagged_literal(value, language, direction).ok()?
        }
    })
}

#[derive(Deserialize)]
struct Answer<'a> {
    #[serde(borrow)]
    results: Results<'a>,
}

#[derive(Deserialize)]
struct Results<'a> {
    #[serde(borrow)]
    bindings: Rows<'a>,
}

/// The text of each row. Reading stops when there are too many.
struct Rows<'a>(Vec<&'a RawValue>);

impl<'de: 'a, 'a> Deserialize<'de> for Rows<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> de::Visitor<'de> for Visitor {
            type Value = Rows<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list of solutions")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut rows = Vec::new();
                while let Some(row) = seq.next_element()? {
                    if rows.len() == MAX_SERVICE_ROWS {
                        return Err(de::Error::custom(format!(
                            "it has more than {MAX_SERVICE_ROWS} solutions"
                        )));
                    }
                    rows.push(row);
                }
                Ok(Rows(rows))
            }
        }
        deserializer.deserialize_seq(Visitor)
    }
}

/// The blank nodes of an answer
struct BlankNodes<'a> {
    scope: &'a str,
    numbers: HashMap<String, usize>,
}

impl BlankNodes<'_> {
    /// The node for a label. A table can only have IRIs, so this has the form that blank nodes have in the
    /// graph. No IRI starts like that.
    fn node(&mut self, label: &str) -> NamedNode {
        let next = self.numbers.len();
        let number = *self.numbers.entry(label.to_owned()).or_insert(next);
        NamedNode::new_unchecked(format!("_:{}_{number}", self.scope))
    }
}

fn read_term(term: &Value, blank_nodes: &mut BlankNodes<'_>) -> Result<GroundTerm, String> {
    let text = |key: &str| term[key].as_str();
    if text("type") == Some("triple") {
        let mut part = |name: &str| read_term(&term["value"][name], blank_nodes);
        let GroundTerm::NamedNode(subject) = part("subject")? else {
            return Err("a triple term has a subject that is no node".into());
        };
        let predicate = match part("predicate")? {
            GroundTerm::NamedNode(node) if !node.as_str().starts_with("_:") => node,
            _ => return Err("a triple term has a predicate that is no IRI".into()),
        };
        return Ok(GroundTerm::Triple(Box::new(GroundTriple {
            subject,
            predicate,
            object: part("object")?,
        })));
    }
    let value = text("value").ok_or("a term has no value")?;
    if value.contains('\0') {
        return Err("a term contains a NUL character, which is not supported".into());
    }
    let iri = |iri: &str| {
        NamedNode::new(iri).map_err(|error| format!("a term has an invalid IRI: {error}"))
    };
    match text("type") {
        Some("uri") => Ok(iri(value)?.into()),
        // Some old endpoints use the second name.
        Some("literal" | "typed-literal") => {
            let literal = if let Some(language) = text("xml:lang") {
                let invalid = |error| format!("a term has an invalid language: {error}");
                match text("its:dir") {
                    None => Literal::new_language_tagged_literal(value, language),
                    Some("ltr") => Literal::new_directional_language_tagged_literal(
                        value,
                        language,
                        BaseDirection::Ltr,
                    ),
                    Some("rtl") => Literal::new_directional_language_tagged_literal(
                        value,
                        language,
                        BaseDirection::Rtl,
                    ),
                    Some(_) => return Err("a term has an invalid base direction".into()),
                }
                .map_err(invalid)?
            } else if let Some(datatype) = text("datatype") {
                Literal::new_typed_literal(value, iri(datatype)?)
            } else {
                Literal::new_simple_literal(value)
            };
            Ok(literal.into())
        }
        Some("bnode") => Ok(blank_nodes.node(value).into()),
        _ => Err("a term has an unknown type".into()),
    }
}

impl Query {
    /// The `SERVICE` clauses, in the order for [`Self::with_service_results`].
    ///
    /// `text` is the query that this was parsed from. An endpoint gets its part of it, because
    /// `spargebra` can write a filter of a nested group into the group around it.
    pub fn services(&self, text: &str) -> SparqlResult<Vec<ServiceCall>> {
        let (prologue, bodies) = split_services(text);
        if bodies.is_empty() {
            return Ok(Vec::new());
        }
        // The parser can have a base IRI that is not in the text.
        let base = self
            .base_iri()
            .filter(|_| !has_base(prologue))
            .map_or_else(String::new, |base| format!("BASE <{base}>\n"));
        // Each text has a copy of the prologue. Equal ones are the same query.
        let bodies: BTreeSet<_> = bodies.into_iter().collect();
        if bodies.len() > MAX_SERVICES {
            return Err(too_many_services());
        }
        let names = long_names(text);
        let mut texts: Vec<_> = bodies
            .into_iter()
            // The prologue can end with a comment.
            .map(|body| ServiceText::new(format!("{base}{prologue}\nSELECT * {body}"), &names))
            .collect();
        let mut query = self.inner();
        let mut calls = Vec::new();
        for_each_service(pattern_mut(&mut query), &mut |service| {
            if calls.len() == MAX_SERVICES {
                return Err(too_many_services());
            }
            calls.push(read_service(service, &names, &mut texts)?);
            Ok(())
        })?;
        // The parser keeps one of several equal aggregates, so a clause can have more than one text.
        let is_known = |text: &ServiceText| {
            let mut used = texts.iter().filter(|other| other.is_used);
            used.any(|other| other.meaning == text.meaning)
        };
        if !texts.iter().all(is_known) {
            return Err(unknown_text());
        }
        let pattern = pattern_mut(&mut query);
        check_exists(pattern)?;
        for (index, call) in calls.iter().enumerate() {
            if let Some((variable, _)) = &call.variable {
                find_endpoints(pattern, variable, &mut { index }).pattern(variable)?;
            }
        }
        Ok(calls)
    }

    /// The same query with the results of each `SERVICE` in its place.
    ///
    /// `text` is the query that this was parsed from.
    pub fn with_service_results(
        &self,
        text: &str,
        results: Vec<ServiceResults>,
    ) -> SparqlResult<Self> {
        let mut query = self.inner();
        let mut results = results.into_iter();
        for_each_service(pattern_mut(&mut query), &mut |service| {
            let results = results
                .next()
                .ok_or_else(|| SparqlError::validation("A SERVICE clause has no results"))?;
            *service = results.into_table();
            Ok(())
        })?;
        convert_query(text, query)
    }

    /// The query for the values of the variable that has the endpoint of a `SERVICE` clause. `results` are
    /// those of all clauses before it. More than [`MAX_SERVICES`] values are too many, so the query gives
    /// at most one more.
    pub fn service_endpoints(
        &self,
        text: &str,
        call: &ServiceCall,
        results: Vec<ServiceResults>,
    ) -> SparqlResult<Self> {
        let (variable, _) = call.variable.as_ref().ok_or_else(unknown_text)?;
        let mut query = self.inner();
        let mut results = results.into_iter();
        let mut pattern = std::mem::replace(
            pattern_mut(&mut query),
            GraphPattern::Bgp { patterns: vec![] },
        );
        for_each_service(&mut pattern, &mut |service| {
            if let Some(results) = results.next() {
                *service = results.into_table();
            }
            Ok(())
        })?;
        // The clauses before this one are tables now.
        let mut pattern = find_endpoints(&pattern, variable, &mut 0).pattern(variable)?;
        for_each_service(&mut pattern, &mut |_| {
            Err(SparqlError::unsupported(format!(
                "{variable} of a SERVICE clause cannot have its value from a later one"
            )))
        })?;
        if has_random_value(&pattern) {
            // The query itself would have other values than this one.
            return Err(SparqlError::unsupported(format!(
                "The pattern for {variable} of a SERVICE clause cannot have a function with a random value"
            )));
        }
        let (spargebra::Query::Select {
            dataset, base_iri, ..
        }
        | spargebra::Query::Construct {
            dataset, base_iri, ..
        }
        | spargebra::Query::Describe {
            dataset, base_iri, ..
        }
        | spargebra::Query::Ask {
            dataset, base_iri, ..
        }) = query;
        let pattern = GraphPattern::Slice {
            inner: Box::new(GraphPattern::Distinct {
                inner: Box::new(GraphPattern::Project {
                    inner: Box::new(pattern),
                    variables: vec![variable.clone()],
                }),
            }),
            start: 0,
            length: Some(MAX_SERVICES + 1),
        };
        convert_query(
            text,
            spargebra::Query::Select {
                dataset,
                pattern,
                base_iri,
            },
        )
    }

    /// The same query with the given graphs in place of all its `FROM` and `FROM NAMED` clauses.
    ///
    /// `text` is the query that this was parsed from.
    pub fn with_dataset(
        &self,
        text: &str,
        default: &[String],
        named: &[String],
    ) -> SparqlResult<Self> {
        let mut query = self.inner();
        let (spargebra::Query::Select { dataset, .. }
        | spargebra::Query::Construct { dataset, .. }
        | spargebra::Query::Describe { dataset, .. }
        | spargebra::Query::Ask { dataset, .. }) = &mut query;
        *dataset = Some(dataset_of(default, named)?);
        super::limits::check_size(&query, &mut 0)?;
        convert_query(text, query)
    }
}

fn pattern_mut(query: &mut spargebra::Query) -> &mut GraphPattern {
    let (spargebra::Query::Select { pattern, .. }
    | spargebra::Query::Construct { pattern, .. }
    | spargebra::Query::Describe { pattern, .. }
    | spargebra::Query::Ask { pattern, .. }) = query;
    pattern
}

impl ServiceResults {
    fn into_table(self) -> GraphPattern {
        GraphPattern::Values {
            variables: self.variables,
            bindings: self.rows,
        }
    }
}

/// The search for the pattern that gives the endpoint of a clause
enum Endpoints {
    /// The clause is not here.
    NotHere,
    /// The clause is here, but nothing has the variable yet.
    Unknown,
    /// The clause is here, and nothing around this gives a value to its variable.
    Unbound,
    /// Only a pattern with another clause has the variable yet. That clause can be a later one.
    WithService(GraphPattern),
    Found(GraphPattern),
    /// The pattern is in an `EXISTS`, and needs values from around it.
    Dependent,
}

impl Endpoints {
    fn pattern(self, variable: &Variable) -> SparqlResult<GraphPattern> {
        match self {
            Self::Found(pattern) | Self::WithService(pattern) => Ok(pattern),
            Self::Dependent => Err(SparqlError::unsupported(format!(
                "The pattern for {variable} of a SERVICE clause in EXISTS cannot use values from around the EXISTS"
            ))),
            _ => Err(SparqlError::unsupported(format!(
                "SERVICE {variable} needs a pattern for {variable} in the same group"
            ))),
        }
    }

    /// Look for the variable in a pattern that is joined with the clause.
    fn or_in(self, pattern: &GraphPattern, variable: &Variable) -> Self {
        match self {
            Self::Unknown | Self::WithService(_) if variables_of(pattern).contains(variable) => {
                if !has_clause(pattern) {
                    Self::Found(pattern.clone())
                } else if let Self::Unknown = self {
                    Self::WithService(pattern.clone())
                } else {
                    self
                }
            }
            other => other,
        }
    }

    fn if_independent_of(self, outer: &[&GraphPattern]) -> Self {
        match self {
            Self::Found(pattern) | Self::WithService(pattern) if depends_on(&pattern, outer) => {
                Self::Dependent
            }
            other => other,
        }
    }

    fn or_unbound(self) -> Self {
        match self {
            Self::Unknown => Self::Unbound,
            Self::WithService(pattern) => Self::Found(pattern),
            other => other,
        }
    }

    fn or_else(self, other: impl FnOnce() -> Self) -> Self {
        match self {
            Self::NotHere => other(),
            found => found,
        }
    }
}

fn has_clause(pattern: &GraphPattern) -> bool {
    for_each_service(&mut pattern.clone(), &mut |_| Err(unknown_text())).is_err()
}

/// Find the pattern that is joined with a clause and has its variable, as near as possible. It can give more
/// values than the query needs. `index` is the place of the clause in the order of [`for_each_service`].
fn find_endpoints(pattern: &GraphPattern, variable: &Variable, index: &mut usize) -> Endpoints {
    use GraphPattern as GP;
    match pattern {
        GP::Service { .. } => {
            if *index == 0 {
                return Endpoints::Unknown;
            }
            *index -= 1;
            Endpoints::NotHere
        }
        GP::Bgp { .. } | GP::Path { .. } | GP::Values { .. } => Endpoints::NotHere,
        GP::Join { left, right } => find_endpoints(left, variable, index)
            .or_in(right, variable)
            .or_else(|| find_endpoints(right, variable, index).or_in(left, variable)),
        GP::LeftJoin {
            left,
            right,
            expression,
        } => find_endpoints(left, variable, index)
            .or_else(|| find_endpoints(right, variable, index).or_in(left, variable))
            .or_else(|| {
                let expressions = expression.iter();
                find_in_expressions(expressions, &[left, right], variable, index)
                    .or_in(right, variable)
                    .or_in(left, variable)
            }),
        GP::Union { left, right } => {
            find_endpoints(left, variable, index).or_else(|| find_endpoints(right, variable, index))
        }
        // The variables in the right part are not those of the left part.
        GP::Minus { left, right } => find_endpoints(left, variable, index)
            .or_else(|| find_endpoints(right, variable, index).or_unbound()),
        GP::Filter { inner, expr }
        | GP::Extend {
            inner,
            expression: expr,
            ..
        } => find_endpoints(inner, variable, index).or_else(|| {
            find_in_expressions(std::iter::once(expr), &[inner], variable, index)
                .or_in(inner, variable)
        }),
        GP::OrderBy { inner, expression } => find_endpoints(inner, variable, index).or_else(|| {
            let keys = expression.iter().map(|order| {
                let (OrderExpression::Asc(key) | OrderExpression::Desc(key)) = order;
                key
            });
            find_in_expressions(keys, &[inner], variable, index).or_in(inner, variable)
        }),
        GP::Group {
            inner, aggregates, ..
        } => find_endpoints(inner, variable, index)
            .or_unbound()
            .or_else(|| {
                let expressions = aggregates.iter().filter_map(|(_, call)| match call {
                    AggregateExpression::CountSolutions { .. } => None,
                    AggregateExpression::FunctionCall { expr, .. } => Some(expr),
                });
                find_in_expressions(expressions, &[inner], variable, index).or_in(inner, variable)
            }),
        GP::Graph { inner, name } => match find_endpoints(inner, variable, index) {
            Endpoints::Found(inner) => Endpoints::Found(GP::Graph {
                inner: Box::new(inner),
                name: name.clone(),
            }),
            Endpoints::WithService(inner) => Endpoints::WithService(GP::Graph {
                inner: Box::new(inner),
                name: name.clone(),
            }),
            other => other,
        },
        GP::Distinct { inner } | GP::Reduced { inner } => find_endpoints(inner, variable, index),
        // Values from around a subquery could change what it gives.
        GP::Project { inner, .. } | GP::Slice { inner, .. } => {
            find_endpoints(inner, variable, index).or_unbound()
        }
    }
}

fn find_in_expressions<'a>(
    expressions: impl IntoIterator<Item = &'a Expression>,
    outer: &[&GraphPattern],
    variable: &Variable,
    index: &mut usize,
) -> Endpoints {
    for expression in expressions {
        let found = if let Expression::Exists(pattern) = expression {
            find_endpoints(pattern, variable, index).if_independent_of(outer)
        } else {
            find_in_expressions(parts(expression), outer, variable, index)
        };
        if !matches!(found, Endpoints::NotHere) {
            return found;
        }
    }
    Endpoints::NotHere
}

/// Call `visit` with each outermost `SERVICE`. An endpoint handles those within its pattern.
fn for_each_service(
    pattern: &mut GraphPattern,
    visit: &mut impl FnMut(&mut GraphPattern) -> SparqlResult<()>,
) -> SparqlResult<()> {
    use GraphPattern as GP;
    match pattern {
        GP::Service { .. } => visit(pattern),
        GP::Bgp { .. } | GP::Path { .. } | GP::Values { .. } => Ok(()),
        GP::Join { left, right } | GP::Union { left, right } | GP::Minus { left, right } => {
            for_each_service(left, visit)?;
            for_each_service(right, visit)
        }
        GP::LeftJoin {
            left,
            right,
            expression,
        } => {
            for_each_service(left, visit)?;
            for_each_service(right, visit)?;
            let mut expressions = expression.iter_mut();
            expressions.try_for_each(|part| for_each_in_expression(part, visit))
        }
        GP::Filter { inner, expr }
        | GP::Extend {
            inner,
            expression: expr,
            ..
        } => {
            for_each_service(inner, visit)?;
            for_each_in_expression(expr, visit)
        }
        GP::OrderBy { inner, expression } => {
            for_each_service(inner, visit)?;
            expression.iter_mut().try_for_each(|order| {
                let (OrderExpression::Asc(key) | OrderExpression::Desc(key)) = order;
                for_each_in_expression(key, visit)
            })
        }
        GP::Group {
            inner, aggregates, ..
        } => {
            for_each_service(inner, visit)?;
            aggregates.iter_mut().try_for_each(|(_, call)| match call {
                AggregateExpression::CountSolutions { .. } => Ok(()),
                AggregateExpression::FunctionCall { expr, .. } => {
                    for_each_in_expression(expr, visit)
                }
            })
        }
        GP::Graph { inner, .. }
        | GP::Project { inner, .. }
        | GP::Distinct { inner }
        | GP::Reduced { inner }
        | GP::Slice { inner, .. } => for_each_service(inner, visit),
    }
}

fn for_each_in_expression(
    expression: &mut Expression,
    visit: &mut impl FnMut(&mut GraphPattern) -> SparqlResult<()>,
) -> SparqlResult<()> {
    if let Expression::Exists(pattern) = expression {
        return for_each_service(pattern, visit);
    }
    let mut parts = parts_mut(expression).into_iter();
    parts.try_for_each(|part| for_each_in_expression(part, visit))
}

/// The query for the text of a `SERVICE` clause
struct ServiceText {
    query: String,
    /// What the text means, to find its clause. The parser moves filters to the end of their group.
    meaning: Option<(String, Vec<Variable>)>,
    /// Whether a clause has this text
    is_used: bool,
}

impl ServiceText {
    /// `names` are the [`long_names`] of the whole query.
    fn new(query: String, names: &HashSet<&str>) -> Self {
        let parsed = spargebra::SparqlParser::new()
            .parse_query(&query)
            .or_else(|error| {
                let query = lower_booleans(&query).ok_or(error)?;
                spargebra::SparqlParser::new().parse_query(&query)
            });
        let meaning = match parsed {
            Ok(spargebra::Query::Select {
                pattern: GraphPattern::Project { inner, .. },
                ..
            }) => Some(meaning(&inner, names)),
            _ => None,
        };
        Self {
            query,
            meaning,
            is_used: false,
        }
    }
}

fn meaning(pattern: &GraphPattern, names: &HashSet<&str>) -> (String, Vec<Variable>) {
    (
        without_generated_names(pattern, names),
        variables_of(pattern),
    )
}

/// Read a clause, and mark its text as used.
fn read_service(
    service: &GraphPattern,
    names: &HashSet<&str>,
    texts: &mut [ServiceText],
) -> SparqlResult<ServiceCall> {
    let GraphPattern::Service {
        name,
        inner,
        silent,
    } = service
    else {
        return Err(SparqlError::validation("Not a SERVICE clause"));
    };
    let mut variables = variables_of(inner);
    let (endpoint, variable) = match name {
        NamedNodePattern::NamedNode(endpoint) => (endpoint.as_str(), None),
        NamedNodePattern::Variable(variable) => {
            if !variables.contains(variable) {
                variables.push(variable.clone());
            }
            ("", Some((variable.clone(), None)))
        }
    };
    let wanted = Some(meaning(inner, names));
    // Texts with the same meaning are the same query.
    let text = texts
        .iter_mut()
        .find(|text| text.meaning == wanted)
        .ok_or_else(unknown_text)?;
    text.is_used = true;
    Ok(ServiceCall {
        endpoint: endpoint.to_owned(),
        variable,
        query: text.query.clone(),
        silent: *silent,
        variables,
    })
}

fn unknown_text() -> SparqlError {
    SparqlError::unsupported("The text of a SERVICE clause could not be read")
}

/// The variables that a pattern gives to the patterns around it
fn variables_of(pattern: &GraphPattern) -> Vec<Variable> {
    let mut variables = Vec::new();
    pattern.on_in_scope_variable(|variable| variables.push(variable.clone()));
    variables.sort_unstable();
    variables.dedup();
    variables
}

fn too_many_services() -> SparqlError {
    SparqlError::unsupported(format!(
        "A query can have at most {MAX_SERVICES} SERVICE clauses"
    ))
}

/// Whether a name can be one that `spargebra` generates, which are up to 32 hexadecimal digits
fn is_long_hexadecimal(name: &str) -> bool {
    name.len() >= 24 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The names in a query that look like generated ones
fn long_names(text: &str) -> HashSet<&str> {
    let words = text.split(|letter: char| !letter.is_ascii_hexdigit());
    words.filter(|word| is_long_hexadecimal(word)).collect()
}

/// The S-expression of a pattern with numbers in place of the random names that `spargebra` gives to blank nodes and
/// aggregates. The `names` of the query stay as they are, as do strings and IRIs.
///
/// As SPARQL, two patterns with filters in different groups can have the same text.
fn without_generated_names(pattern: &GraphPattern, names: &HashSet<&str>) -> String {
    let query = spargebra::Query::Ask {
        dataset: None,
        pattern: pattern.clone(),
        base_iri: None,
    };
    let text = query.to_sse();
    let mut result = String::with_capacity(text.len());
    let mut numbers = HashMap::new();
    let mut position = 0;
    while position < text.len() {
        let (end, _) = next_token(text.as_bytes(), position);
        let token = &text[position..end];
        let name = token.strip_prefix("_:").or_else(|| token.strip_prefix('?'));
        let is_generated = |name: &&str| is_long_hexadecimal(name) && !names.contains(name);
        if let Some(name) = name.filter(is_generated) {
            let next = numbers.len();
            let number = *numbers.entry(name.to_owned()).or_insert(next);
            // No name of a query looks like this.
            result.push_str(&format!("?#{number}"));
        } else {
            result.push_str(token);
        }
        position = end;
    }
    result
}

/// Whether a query has a `SERVICE` clause, which can be in an `EXISTS` or inside of another one.
#[must_use]
pub fn has_service(text: &str) -> bool {
    !split_services(text).1.is_empty()
}

/// Whether an update has a `LOAD`.
#[must_use]
pub fn has_load(text: &str) -> bool {
    has_operation(text, &["LOAD"])
}

fn has_base(prologue: &str) -> bool {
    has_operation(prologue, &["BASE"])
}

/// Whether the words that [`next_token`] found have this keyword. Words can be joined, such as in
/// `true.SERVICE`, `1SERVICE` and `LOADSILENT`. Use this only for keywords that are not a part of
/// another one.
fn is_keyword_in(words: &str, keyword: &str) -> bool {
    let mut parts = words.as_bytes().windows(keyword.len());
    parts.any(|part| part.eq_ignore_ascii_case(keyword.as_bytes()))
}

/// Whether an operation of an update, or a declaration before it, starts with one of these keywords.
/// They need no space after them: the parser accepts `LOADSILENT<urn:x>`, and also `LOADe:x`, which
/// looks like a name in other places.
pub(super) fn has_operation(text: &str, keywords: &[&str]) -> bool {
    let bytes = text.as_bytes();
    let (mut position, mut depth, mut is_start) = (0, 0_usize, true);
    while position < bytes.len() {
        let (end, _) = next_token(bytes, position);
        let token = &bytes[position..end];
        position = end;
        if token[0].is_ascii_whitespace() || token[0] == b'#' {
            continue;
        }
        let is_first = |keyword: &&str| {
            let start = token.get(..keyword.len());
            start.is_some_and(|start| start.eq_ignore_ascii_case(keyword.as_bytes()))
        };
        if is_start && keywords.iter().any(is_first) {
            return true;
        }
        match token[0] {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        // A declaration ends with an IRI, or a string for `VERSION`.
        let is_iri = token[0] == b'<' && token.len() > 1;
        let is_string = matches!(token[0], b'"' | b'\'');
        is_start = depth == 0 && (token == b";" || is_iri || is_string);
    }
    false
}

/// The dataset of these graphs, which must be absolute IRIs
pub(super) fn dataset_of(default: &[String], named: &[String]) -> SparqlResult<QueryDataset> {
    let graphs = |iris: &[String]| -> SparqlResult<Vec<NamedNode>> {
        iris.iter()
            .map(|iri| {
                NamedNode::new(iri).map_err(|error| {
                    SparqlError::validation(format!("Invalid graph IRI {iri:?}: {error}"))
                })
            })
            .collect()
    };
    Ok(QueryDataset {
        default: graphs(default)?,
        named: Some(graphs(named)?),
    })
}

/// The prologue of a query, and the group of each outermost `SERVICE` with its braces
fn split_services(text: &str) -> (&str, Vec<&str>) {
    let bytes = text.as_bytes();
    let mut prologue = None;
    let mut bodies = Vec::new();
    // Where the last search for a group ended without one
    let mut searched = 0;
    let mut position = 0;
    while position < bytes.len() {
        let (end, has_words) = next_token(bytes, position);
        if has_words {
            let words = &text[position..end];
            let is_form = ["SELECT", "ASK", "CONSTRUCT", "DESCRIBE"]
                .iter()
                .any(|form| is_keyword_in(words, form));
            if is_form && prologue.is_none() {
                prologue = Some(&text[..position]);
            } else if end > searched && is_keyword_in(words, "SERVICE") {
                match next_group(bytes, end) {
                    Ok(group) => {
                        bodies.push(&text[group.clone()]);
                        position = group.end;
                        continue;
                    }
                    Err(end) => searched = end,
                }
            }
        }
        position = end;
    }
    (prologue.unwrap_or(""), bodies)
}

/// The first group in braces from `start`, or where the search ended without one
fn next_group(bytes: &[u8], start: usize) -> Result<std::ops::Range<usize>, usize> {
    let mut depth = 0;
    let mut first = None;
    let mut position = start;
    while position < bytes.len() {
        let (end, _) = next_token(bytes, position);
        match bytes[position] {
            b'{' => {
                first.get_or_insert(position);
                depth += 1;
            }
            b'}' if depth == 1 => return Ok(first.unwrap_or(position)..end),
            b'}' => depth = usize::checked_sub(depth, 1).ok_or(end)?,
            _ => {}
        }
        position = end;
    }
    Err(position)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::rdf::{Iri, Object, Triple};
    use crate::SparqlParser;

    fn calls(text: &str) -> Result<Vec<ServiceCall>, String> {
        let query = SparqlParser::new().parse(text).map_err(|e| e.to_string())?;
        query.services(text).map_err(|e| e.message)
    }

    #[test]
    fn test_a_dataset_replaces_all_clauses_of_the_query() {
        let iris = |graphs: &[crate::sparql::NamedNode]| -> Vec<String> {
            graphs.iter().map(|graph| graph.iri.clone()).collect()
        };
        for form in ["SELECT *", "CONSTRUCT { ?s ?p ?o }", "ASK", "DESCRIBE ?s"] {
            for clauses in ["", "FROM <urn:a>", "FROM <urn:a> FROM NAMED <urn:b>"] {
                let text = format!("{form} {clauses} WHERE {{ ?s ?p ?o }}");
                let query = SparqlParser::new().parse(&text).unwrap();
                let node = |iri: &str| vec![iri.to_string()];
                assert!(query.with_dataset(&text, &node("c"), &[]).is_err());
                assert!(query.with_dataset(&text, &[], &node("urn:<")).is_err());
                for (default, named) in [
                    (node("urn:c"), node("urn:d")),
                    (node("urn:c"), vec![]),
                    (vec![], node("urn:d")),
                ] {
                    let expected = (default.len(), named.len());
                    let query = query.with_dataset(&text, &default, &named).unwrap();
                    let dataset = query.dataset().unwrap();
                    assert_eq!(
                        iris(&dataset.default_graphs),
                        ["urn:c"][..expected.0],
                        "{text}"
                    );
                    assert_eq!(
                        iris(&dataset.named_graphs),
                        ["urn:d"][..expected.1],
                        "{text}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_keywords_need_no_spaces() {
        let parser = SparqlParser::new();
        for text in [
            "ADDDEFAULTTO<urn:a>",
            "CLEARALL;COPYDEFAULTTO<urn:a>",
            "PREFIX:<urn:b>moveSilentGraph<urn:a>TODEFAULT",
            "BASE <urn:b> VERSION \"1.2\" COPY <urn:a> TO <urn:b>",
            "VERSION'1.2'ADD<urn:a>TO<urn:b>",
            "PREFIX e:<urn:b>COPYe:a TO e:b",
            "PREFIX e:<urn:b>INSERT DATA { <urn:s> <urn:p> '}' };# x\n ADDe:a TO DEFAULT",
        ] {
            assert!(parser.parse_update(text).is_ok(), "{text}");
            let error = parser.parse_update_using(text, &["urn:c".into()], &[]);
            let error = error.unwrap_err().to_string();
            assert!(error.contains("ADD, COPY and MOVE"), "{text}: {error}");
        }
        for text in [
            "PREFIX:<urn:b>SELECTDISTINCT*{SERVICESILENT<urn:a>{?s :p ?o}}",
            "PREFIX:<urn:b>SELECT*{?s ?p 1SERVICE<urn:a>{?s :p ?o}}",
            "PREFIX:<urn:b>SELECT*{?s ?p trueserviceSilent<urn:a>{?s :p ?o}}",
        ] {
            assert!(has_service(text), "{text}");
            let calls = calls(text).unwrap();
            assert_eq!(calls.len(), 1, "{text}");
        }
    }

    #[test]
    fn test_load_is_only_found_as_a_keyword() {
        for text in [
            "LOAD <urn:a>",
            "INSERT DATA { <urn:s> <urn:p> 1.};load silent <urn:a>",
            "PREFIX load: <urn:load> # x\nLoad<urn:a>",
            "CLEARALL;loadSilent<urn:a>INTOGRAPH<urn:b>",
            "VERSION \"1.2\" LOAD <urn:a>",
        ] {
            assert!(has_load(text), "{text}");
        }
        for text in [
            "INSERT DATA { <LOAD> load:LOAD 'LOAD' } # LOAD",
            "DELETE WHERE { ?LOAD :load _:LOAD, 'x'@load }",
            "INSERT DATA { <urn:a> load:a <urn:b> ; loade:b 1 }",
        ] {
            assert!(!has_load(text), "{text}");
        }
    }

    #[test]
    fn test_an_endpoint_gets_the_text_of_its_group() {
        for group in [
            "{}",
            "{ ?s ?p ?o }",
            "{ ?s <urn:p> [ <urn:q> ?o ], (1 2) }",
            "{ ?s e:p ?o FILTER(?o > 1) OPTIONAL { ?o e:q ?z FILTER(?z != ?s) } }",
            // The filter has no value for ?x, so it must stay in its group.
            "{ { ?s e:p ?o FILTER(?o > ?x) } { ?s e:q ?x } }",
            "{ { ?s e:p ?o } UNION { ?s e:q+ ?o } MINUS { ?s a e:T } }",
            "{ SELECT ?s (COUNT(*) AS ?n) { ?s ?p ?o } GROUP BY ?s HAVING(COUNT(*) > 1) LIMIT 3 }",
            "{ ?s ?p '}', \"\"\"{ \" }\"\"\", '\\'}', <urn:%7D> # }\n }",
            "{ ?s ?p ?o FILTER(?o<?s && ?s>?o) FILTER EXISTS { ?o ?q TRUE } }",
            "{ ?s e:service ?service SERVICE SILENT ?s { ?s ?p2 ?o2 } }",
        ] {
            let text = format!(
                "PREFIX e: <urn:e:> # SELECT\nPREFIX service: <http://e.org/>\n\
                 SELECT * {{ ?s service:service true.serVice silent service:a#{{\n{group} \
                 ?z ?y 'SERVICE' . SERVICE<http://b/>{{ ?b ?p ?o }} }}"
            );
            let calls = calls(&text).unwrap();
            assert_eq!(calls.len(), 2, "{group}");
            assert_eq!(calls[0].endpoint, "http://e.org/a");
            assert!(calls[0].silent);
            let query = format!(
                "PREFIX e: <urn:e:> # SELECT\nPREFIX service: <http://e.org/>\n\nSELECT * {group}"
            );
            assert_eq!(calls[0].query, query);
            assert_eq!(calls[1].endpoint, "http://b/");
            assert!(!calls[1].silent);
            assert!(calls[1].query.ends_with("SELECT * { ?b ?p ?o }"));
        }
        assert_eq!(calls("SELECT * { ?service ?p 'SERVICE' }"), Ok(vec![]));
    }

    #[test]
    fn test_malformed_services_are_read_once() {
        for (start, end) in [("", ""), ("", "}"), ("{", ""), ("SERVICE {", "")] {
            let text = format!("{start}{}{end}", "SERVICE ".repeat(200_000));
            let time = std::time::Instant::now();
            assert!(!has_service(&text));
            assert!(time.elapsed().as_secs() < 10, "{start} {end}");
        }
    }

    #[test]
    fn test_only_clauses_are_services() {
        for text in [
            "BASE <http://service.org/> ASK { ?service e:service 'SERVICE {' } # SERVICE {}",
            "PREFIX service: <urn:SERVICE> ASK { service:a <SERVICE> _:service }",
        ] {
            assert!(!has_service(text), "{text}");
        }
        for text in [
            "ASK { service<http://e/>{} }",
            "ASK { FILTER EXISTS { SERVICE SILENT ?s { ?s ?p ?o } } }",
        ] {
            assert!(has_service(text), "{text}");
        }
    }

    #[test]
    fn test_unsupported_services_are_errors() {
        for (text, message) in [
            // Nothing gives a value to the variable.
            ("ASK { SERVICE ?e { ?s ?p ?o } }", "?e needs a pattern"),
            ("ASK { SERVICE ?e { ?e ?p ?o } }", "?e needs a pattern"),
            (
                "ASK { ?s ?p ?o SERVICE ?e { ?s ?p ?o } }",
                "?e needs a pattern",
            ),
            // These have no value from around them.
            (
                "ASK { ?s ?p ?e MINUS { SERVICE ?e { ?s ?p ?o } } }",
                "?e needs a pattern",
            ),
            (
                "ASK { ?s ?p ?e { SELECT ?s { SERVICE ?e { ?s ?p ?o } } } }",
                "?e needs a pattern",
            ),
        ] {
            let error = calls(text).unwrap_err();
            assert!(error.contains(message), "{error}");
        }
        let service = "SERVICE <http://e/> { ?s ?p ?o } ";
        assert_eq!(
            calls(&format!("ASK {{ {} }}", service.repeat(8)))
                .unwrap()
                .len(),
            8
        );
        let error = calls(&format!("ASK {{ {} }}", service.repeat(9))).unwrap_err();
        assert!(error.contains("at most 8"), "{error}");
    }

    /// The parser moves filters to the end of their group, so the order is not that of the text.
    #[test]
    fn test_services_can_be_in_expressions() {
        let exists =
            |name: &str| format!("EXISTS {{ SERVICE <http://{name}/> {{ ?s <urn:{name}> 1 }} }}");
        let (a, b, c, d) = (exists("a"), exists("b"), exists("c"), exists("d"));
        for text in [
            format!(
                "SELECT * {{ FILTER {a} FILTER(!{b} || ?s IN (1, {c})) SERVICE <http://d/> {{ ?s <urn:d> 1 }} }}"
            ),
            format!("SELECT * {{ OPTIONAL {{ FILTER({a} && {b}) ?s ?p ?o }} BIND(IF({c}, 1, {d}) AS ?x) }}"),
            format!("SELECT (COUNT({a}) AS ?n) {{ ?s ?p ?o FILTER EXISTS {{ ?s ?q ?z FILTER {b} }} }} GROUP BY ({c}) ORDER BY {d}"),
        ] {
            let calls = calls(&text).unwrap();
            assert_eq!(calls.len(), 4, "{text}");
            for call in &calls {
                let name = &call.endpoint["http://".len()..][..1];
                assert_eq!(call.query.trim(), format!("SELECT * {{ ?s <urn:{name}> 1 }}"));
            }
            let query = SparqlParser::new().parse(&text).unwrap();
            let results = calls.iter().map(ServiceCall::empty_solution).collect();
            let query = query.with_service_results(&text, results).unwrap();
            assert!(!query.to_string().contains("SERVICE"), "{query}");
        }
    }

    #[test]
    fn test_clauses_with_similar_texts_keep_their_own() {
        let (first, second) = ("a".repeat(32), "b".repeat(32));
        for (left, right) in [
            (
                format!("?s <urn:{first}> ?o"),
                format!("?s <urn:{second}> ?o"),
            ),
            (format!("?s ?p '{first}'"), format!("?s ?p '{second}'")),
            (
                format!("?s ?p '_:{first} '"),
                format!("?s ?p '_:{second} '"),
            ),
            (
                format!("?{first} ?p ?{second}"),
                format!("?{second} ?p ?{first}"),
            ),
            (
                format!("_:{first} ?p ?s . ?s ?q _:{first}"),
                format!("_:{second} ?p ?s . ?s ?q []"),
            ),
            (
                "?s ?p _:a . _:a ?q _:a".into(),
                "?s ?p _:b . _:b ?q _:c".into(),
            ),
            ("?s ?p [ ?q [] ] , []".into(), "?s ?p [] , [ ?q [] ]".into()),
        ] {
            // The parser puts the filter after the second clause.
            let text = format!(
                "ASK {{ FILTER EXISTS {{ SERVICE <http://a/> {{ {left} }} }} \
                 SERVICE <http://b/> {{ {right} }} }}"
            );
            let queries: Vec<_> = calls(&text)
                .unwrap()
                .into_iter()
                .map(|call| (call.endpoint, call.query.trim().to_owned()))
                .collect();
            let expected = [("http://b/", &right), ("http://a/", &left)]
                .map(|(iri, body)| (iri.to_owned(), format!("SELECT * {{ {body} }}")));
            assert_eq!(queries, expected);
        }
    }

    /// The pattern for the endpoints of the last clause, if the others have no solution
    fn endpoints(text: &str) -> Result<String, String> {
        let query = SparqlParser::new().parse(text).map_err(|e| e.to_string())?;
        let calls = query.services(text).map_err(|e| e.message)?;
        let (last, others) = calls.split_last().unwrap();
        let results = others.iter().map(|call| call.all_solutions(vec![]));
        let query = query.service_endpoints(text, last, results.collect());
        Ok(query.map_err(|e| e.message)?.to_string())
    }

    #[test]
    fn test_patterns_around_a_service_give_its_endpoint() {
        let service = "SERVICE ?e { ?s ?q ?o }";
        for (pattern, expected) in [
            (format!("?x <urn:e> ?e {service}"), "?x <urn:e> ?e ."),
            (format!("{service} ?x <urn:e> ?e"), "?x <urn:e> ?e ."),
            (
                format!("VALUES ?e {{ <urn:a> }} {{ {service} }}"),
                "VALUES ( ?e ) { ( <urn:a> ) }",
            ),
            (
                format!("?x <urn:e> ?e . ?y ?z ?w OPTIONAL {{ {service} }}"),
                "?x <urn:e> ?e .?y ?z ?w .",
            ),
            (
                format!("?x <urn:e> ?e {{ ?s ?p ?o }} UNION {{ {service} }}"),
                "?x <urn:e> ?e .",
            ),
            (
                format!("?x <urn:e> ?e FILTER EXISTS {{ {service} }}"),
                "?x <urn:e> ?e .",
            ),
            // The nearest pattern has the fewest values.
            (
                format!("?x <urn:e> ?e {{ ?s <urn:f> ?e {service} }}"),
                "?s <urn:f> ?e .",
            ),
            (
                format!("GRAPH ?g {{ ?x <urn:e> ?e {service} }}"),
                "GRAPH ?g { ?x <urn:e> ?e .",
            ),
            (
                format!("?x <urn:e> ?e GRAPH ?g {{ {service} }}"),
                "{ ?x <urn:e> ?e .",
            ),
            (
                format!("SERVICE <http://a/> {{ ?x <urn:e> ?e }} {service}"),
                "VALUES ( ?e ?x ) { }",
            ),
        ] {
            let text = format!("SELECT * FROM <urn:g> {{ {pattern} }}");
            let query = endpoints(&text).unwrap();
            let query = query.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(query.starts_with("SELECT DISTINCT ?e"), "{query}");
            assert!(query.contains("FROM <urn:g>"), "{query}");
            assert!(query.contains(expected), "{pattern}: {query}");
            assert!(query.ends_with("LIMIT 9"), "{query}");
        }
        // A pattern without a clause is better than the answer of a later one.
        let (first, second) = (
            "SERVICE ?e { ?s ?p ?o }",
            "SERVICE <http://a/> { ?x ?y ?e }",
        );
        for text in [
            format!("ASK {{ {first} {second} ?x <urn:e> ?e }}"),
            format!("ASK {{ {{ {first} {second} }} UNION {{}} ?x <urn:e> ?e }}"),
        ] {
            let query = SparqlParser::new().parse(&text).unwrap();
            let call = &query.services(&text).unwrap()[0];
            let query = query.service_endpoints(&text, call, vec![]).unwrap();
            assert!(query.to_string().contains("?x <urn:e> ?e ."), "{query}");
        }
        for text in [
            format!("ASK {{ GRAPH ?g {{ {first} {second} }} ?x <urn:e> ?e }}"),
            format!("ASK {{ {first} {second} {{ ?a ?b ?e {second} }} ?x <urn:e> ?e }}"),
        ] {
            let query = SparqlParser::new().parse(&text).unwrap();
            let call = &query.services(&text).unwrap()[0];
            let query = query.service_endpoints(&text, call, vec![]).unwrap();
            assert!(query.to_string().contains("?x <urn:e> ?e ."), "{query}");
        }
        // This one is not joined with the clause itself.
        let text = format!("ASK {{ {{ SELECT ?e {{ {first} {second} }} }} ?x <urn:e> ?e }}");
        let query = SparqlParser::new().parse(&text).unwrap();
        let call = &query.services(&text).unwrap()[0];
        let error = query.service_endpoints(&text, call, vec![]).unwrap_err();
        assert!(error.to_string().contains("from a later one"), "{error}");
        // The clause can be in all parts of a query.
        let exists = format!("EXISTS {{ {first} }}");
        for text in [
            format!("SELECT ?x {{ ?x <urn:e> ?e }} ORDER BY DESC({exists})"),
            format!("SELECT (COUNT(*) AS ?n) (SUM({exists}) AS ?m) {{ ?x <urn:e> ?e }}"),
            format!("SELECT DISTINCT * {{ ?x <urn:e> ?e {first} }}"),
            format!("SELECT * {{ {{ SELECT DISTINCT * {{ ?x <urn:e> ?e {first} }} }} }}"),
        ] {
            let query = endpoints(&text).unwrap();
            assert!(query.contains("?x <urn:e> ?e ."), "{text}: {query}");
        }
        let grouped = format!("SELECT (COUNT(?s) AS ?n) {{ {first} }}");
        let error = endpoints(&grouped).unwrap_err();
        assert!(error.contains("?e needs a pattern"), "{error}");
        // The query for the endpoints has no values from around an `EXISTS`.
        for (body, is_supported) in [
            ("BIND(COALESCE(?w, <urn:a>) AS ?e)", false),
            ("{ ?s <urn:e> ?e FILTER(?s = ?w) }", false),
            // Such a filter is not part of the pattern, which then has more values.
            ("?s <urn:e> ?e FILTER(?s = ?w)", true),
            ("{ ?s <urn:e> ?e FILTER EXISTS { ?s <urn:f> ?w } }", false),
            ("?s <urn:e> ?e . ?s <urn:f> ?w", true),
            ("BIND(COALESCE(?v, <urn:a>) AS ?e)", true),
        ] {
            for text in [
                format!("ASK {{ VALUES ?w {{ 1 }} FILTER EXISTS {{ {body} {first} }} }}"),
                format!("ASK {{ VALUES ?w {{ 1 }} FILTER EXISTS {{ ?a ?b ?c FILTER(!EXISTS {{ {body} {first} }}) }} }}"),
                format!("ASK {{ VALUES ?w {{ 1 }} OPTIONAL {{ ?a ?b ?c FILTER EXISTS {{ {body} {first} }} }} }}"),
            ] {
                let error = endpoints(&text).err();
                assert_eq!(error.is_none(), is_supported, "{text}: {error:?}");
                assert!(error.is_none_or(|error| error.contains("around the EXISTS")));
            }
        }
        let text = "BASE <http://a/> ASK { BIND(IRI('b') AS ?e) SERVICE ?e { ?s ?p ?o } }";
        let query = endpoints(text).unwrap();
        assert!(query.starts_with("BASE <http://a/>"), "{query}");
        for random in [
            "UUID()",
            "IRI(STRUUID())",
            "IF(RAND() < 0.5, <urn:a>, <urn:b>)",
        ] {
            let text = format!("ASK {{ BIND({random} AS ?e) SERVICE ?e {{ ?s ?p ?o }} }}");
            let error = endpoints(&text).unwrap_err();
            assert!(error.contains("random"), "{error}");
        }
        let text = "ASK { SERVICE ?e { ?s ?p ?o } SERVICE <http://a/> { ?x ?y ?e } }";
        let query = SparqlParser::new().parse(text).unwrap();
        let first = &query.services(text).unwrap()[0];
        let error = query.service_endpoints(text, first, vec![]).unwrap_err();
        assert!(error.to_string().contains("from a later one"), "{error}");
    }

    #[test]
    fn test_solutions_of_a_variable_endpoint_have_its_value() {
        let text = "SELECT * { ?s <urn:e> ?e SERVICE ?e { ?e <urn:n> ?n } }";
        let clause = calls(text).unwrap().remove(0);
        assert_eq!((clause.variable(), &*clause.endpoint), (Some("e"), ""));
        let uri = |iri: &str| format!(r#"{{"type": "uri", "value": "{iri}"}}"#);
        let (a, b) = (uri("http://a/"), uri("http://b/"));
        let answer = format!(
            r#"{{"results": {{"bindings": [{{"e": {a}, "n": {b}}}, {{"e": {b}}}, {{"n": {a}}}]}}}}"#
        );
        let call = clause.at(&Term::iri("http://a/")).unwrap();
        assert_eq!(call.endpoint, "http://a/");
        let results = call.read_results(answer.as_bytes(), "x", &mut 100).unwrap();
        let others = [
            Term::blank_node("b"),
            Term::typed_literal("x", "urn:t"),
            Term::lang_literal("x", "en"),
            Term::lang_literal("x", "en--ltr"),
            Term::lang_literal("x", "ar--rtl"),
        ];
        let empty = others.map(|value| {
            let call = clause.at(&value).unwrap();
            assert_eq!(call.endpoint, "");
            call.empty_solution()
        });
        let all = clause.all_solutions([vec![results], empty.to_vec()].concat());
        let query = SparqlParser::new().parse(text).unwrap();
        let query = query.with_service_results(text, vec![all]).unwrap();
        assert!(
            query.to_string().contains(
                "( <http://a/> <http://b/> ) ( <http://a/> <http://a/> ) ( <_:b> UNDEF ) \
                 ( \"x\"^^<urn:t> UNDEF ) ( \"x\"@en UNDEF ) ( \"x\"@en--ltr UNDEF ) \
                 ( \"x\"@ar--rtl UNDEF )"
            ),
            "{query}"
        );
        let node = Object::Iri(Iri::new_unchecked("urn:a"));
        let triple = Triple::new(
            Iri::new_unchecked("urn:a"),
            Iri::new_unchecked("urn:a"),
            node,
        );
        assert_eq!(clause.at(&Term::Triple(Box::new(triple))), None);
        assert_eq!(
            calls("ASK { SERVICE <urn:a> {} }").unwrap()[0].at(&Term::iri("urn:a")),
            None
        );
    }

    #[test]
    fn test_clauses_with_other_filter_scopes_keep_their_own() {
        let first = "{ ?s <urn:p>+ ?x . ?s <urn:q>+ ?y FILTER(?x = 1) } ?s <urn:r>+ ?z";
        let second = "?s <urn:p>+ ?x . { { ?s <urn:q>+ ?y FILTER(?x = 1) } ?s <urn:r>+ ?z }";
        let text = format!(
            "ASK {{ FILTER NOT EXISTS {{ SERVICE <http://a/> {{ {first} }} }} \
             SERVICE <http://b/> {{ {second} }} }}"
        );
        let calls = calls(&text).unwrap();
        for (call, (endpoint, body)) in calls
            .iter()
            .zip([("http://b/", second), ("http://a/", first)])
        {
            assert_eq!(call.endpoint, endpoint);
            assert!(call.query.contains(body), "{endpoint}: {}", call.query);
        }
    }

    #[test]
    fn test_texts_are_limited_before_they_are_copied() {
        // Equal aggregates have one clause, and each text can have other white space.
        let count = |index: usize| {
            let space = " ".repeat(index);
            format!("(COUNT(EXISTS {{ SERVICE <http://a/> {{{space}?s ?p ?o }} }}) AS ?v{index})")
        };
        let query = |number| {
            let counts: Vec<_> = (1..=number).map(count).collect();
            format!("SELECT {} {{}}", counts.join(" "))
        };
        assert_eq!(calls(&query(MAX_SERVICES)).unwrap().len(), 1);
        let error = calls(&query(MAX_SERVICES + 1)).unwrap_err();
        assert!(error.contains("at most 8 SERVICE"), "{error}");
        // Two endpoints can get the same text.
        let body = "{ ?s ?p ?o }";
        let text = format!("ASK {{ SERVICE <http://a/> {body} SERVICE <http://b/> {body} }}");
        let calls = calls(&text).unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].query, calls[1].query);
    }

    #[test]
    fn test_equal_aggregates_have_one_clause() {
        let count = "COUNT(EXISTS { SERVICE <http://a/> { ?s ?p ?o } })";
        let text = format!("SELECT ({count} AS ?a) ({count} AS ?b) {{}}");
        assert_eq!(calls(&text).unwrap().len(), 1);
        let other = count.replace("?o", "?x");
        let text = format!("SELECT ({count} AS ?a) ({count} AS ?b) ({other} AS ?c) {{}}");
        assert_eq!(calls(&text).unwrap().len(), 2);
    }

    #[test]
    fn test_blank_nodes_belong_to_their_answer() {
        let text = "SELECT * { SERVICE <http://e/> { ?a <urn:p> ?b } }";
        let call = calls(text).unwrap().remove(0);
        let answer = r#"{"results": {"bindings": [
            {"a": {"type": "bnode", "value": "x y"}, "b": {"type": "bnode", "value": "2"}},
            {"a": {"type": "triple", "value": {"subject": {"type": "bnode", "value": "2"},
             "predicate": {"type": "uri", "value": "urn:q"},
             "object": {"type": "bnode", "value": "x y"}}}}]}}"#;
        let results = |scope| {
            call.read_results(answer.as_bytes(), scope, &mut 100)
                .unwrap()
        };
        let rows = results("s").rows;
        let [[Some(GroundTerm::NamedNode(first)), Some(GroundTerm::NamedNode(second))], [Some(GroundTerm::Triple(triple)), None]] =
            [&rows[0][..], &rows[1][..]].map(|row| <&[_; 2]>::try_from(row).unwrap())
        else {
            panic!("{rows:?}");
        };
        assert_eq!((first.as_str(), second.as_str()), ("_:s_0", "_:s_1"));
        assert_eq!(&triple.subject, second);
        assert_eq!(triple.object, first.clone().into());
        assert_ne!(rows, results("t").rows);
    }

    #[test]
    fn test_results_replace_the_service() {
        let text = "SELECT * { SERVICE <http://e/> { ?a ?b ?c } }";
        let call = calls(text).unwrap().remove(0);
        let answer = r#"{"head": {"vars": ["a", "b", "x"]}, "results": {"bindings": [
            {"a": {"type": "uri", "value": "http://e/1"},
             "b": {"type": "literal", "value": "x'\"", "xml:lang": "en"},
             "x": {"type": "bnode", "value": "ignored"}},
            {"b": {"type": "typed-literal", "value": "1", "datatype": "urn:t"},
             "c": {"type": "literal", "value": ""}}, {}]}}"#;
        let results = call.read_results(answer.as_bytes(), "x", &mut 100).unwrap();
        let query = SparqlParser::new().parse(text).unwrap();
        let query = query.with_service_results(text, vec![results]).unwrap();
        let expected = SparqlParser::new()
            .parse(
                r#"SELECT * { VALUES (?a ?b ?c) { (<http://e/1> "x'\""@en UNDEF)
                   (UNDEF "1"^^<urn:t> "") (UNDEF UNDEF UNDEF) } }"#,
            )
            .unwrap();
        assert_eq!(query.to_string(), expected.to_string());

        let query = SparqlParser::new().parse(text).unwrap();
        let silent = query.with_service_results(text, vec![call.empty_solution()]);
        assert!(silent
            .unwrap()
            .to_string()
            .contains("( UNDEF UNDEF UNDEF )"));
    }

    #[test]
    fn test_answers_can_have_base_directions() {
        let text = "SELECT * { SERVICE <http://e/> { ?a <urn:p> ?b } }";
        let call = calls(text).unwrap().remove(0);
        let answer = r#"{"results": {"bindings": [{
            "a": {"type": "literal", "value": "x", "xml:lang": "en", "its:dir": "ltr"},
            "b": {"type": "literal", "value": "y", "xml:lang": "ar", "its:dir": "rtl"}}]}}"#;
        let results = call.read_results(answer.as_bytes(), "x", &mut 100).unwrap();
        let query = SparqlParser::new().parse(text).unwrap();
        let query = query.with_service_results(text, vec![results]).unwrap();
        let query = query.to_string();
        assert!(query.contains(r#"( "x"@en--ltr "y"@ar--rtl )"#), "{query}");
    }

    #[test]
    fn test_invalid_answers_are_errors() {
        let call = calls("ASK { SERVICE <http://e/> { ?a ?p ?o } }")
            .unwrap()
            .remove(0);
        let term = |term: &str| format!(r#"{{"results": {{"bindings": [{{"a": {term}}}]}}}}"#);
        for (answer, message) in [
            ("<html>".to_owned(), "not a table in SPARQL JSON"),
            ("[]".to_owned(), "not a table"),
            (
                r#"{"head": {}, "boolean": true}"#.to_owned(),
                "missing field `results`",
            ),
            (
                r#"{"results": {"bindings": [1]}}"#.to_owned(),
                "a solution is not valid",
            ),
            (term(r#"{"type": "bnode"}"#), "no value"),
            (term(r#"{"type": "uri", "value": "a> b"}"#), "invalid IRI"),
            (term(r#"{"type": "uri"}"#), "no value"),
            (term(r#"{"type": "path", "value": "x"}"#), "unknown type"),
            (term(r#"{"type": "triple", "value": "x"}"#), "no value"),
            (
                term(
                    r#"{"type": "triple", "value": {"subject": {"type": "literal", "value": "x"}}}"#,
                ),
                "a subject that is no node",
            ),
            (
                term(
                    r#"{"type": "triple", "value": {"subject": {"type": "bnode", "value": "x"},
                        "predicate": {"type": "bnode", "value": "x"}}}"#,
                ),
                "a predicate that is no IRI",
            ),
            (
                term(r#"{"type": "literal", "value": "x", "xml:lang": "e n"}"#),
                "invalid language",
            ),
            (
                term(r#"{"type": "literal", "value": "x", "xml:lang": "en", "its:dir": "up"}"#),
                "invalid base direction",
            ),
            (term(r#"{"type": "literal", "value": "x\u0000"}"#), "NUL"),
            (
                format!(
                    r#"{{"results": {{"bindings": [{}{{}}]}}}}"#,
                    "{},".repeat(10_000)
                ),
                "more than 10000 solutions",
            ),
        ] {
            let error = call
                .read_results(answer.as_bytes(), "x", &mut 100_000)
                .unwrap_err();
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn test_the_size_of_all_tables_is_limited() {
        let call = calls("ASK { SERVICE <http://e/> { ?a ?p ?o } }")
            .unwrap()
            .remove(0);
        let answer = br#"{"results": {"bindings": [{}, {}]}}"#;
        let mut free_cells = 11;
        assert!(call.read_results(answer, "x", &mut free_cells).is_ok());
        assert_eq!(free_cells, 5);
        let error = call.read_results(answer, "x", &mut free_cells).unwrap_err();
        assert!(error.contains("100000 values"), "{error}");
    }

    #[test]
    fn test_a_base_that_is_not_in_the_text() {
        for (start, expected) in [
            ("", "BASE <http://e.org/a/>\n\nSELECT * { <s> ?p ?o }"),
            // The original base is not known, and the text must not get another meaning.
            ("BASE <b/> ", ""),
            (
                "PREFIX base: <http://e.org/a/> # BASE\n",
                "BASE <http://e.org/a/>\nPREFIX base: <http://e.org/a/> # BASE\n\n\
                 SELECT * { <s> ?p ?o }",
            ),
            (
                "BASE <http://f.org/> ",
                "BASE <http://f.org/> \nSELECT * { <s> ?p ?o }",
            ),
        ] {
            let text = format!("{start}SELECT * {{ SERVICE <sparql> {{ <s> ?p ?o }} }}");
            let query = SparqlParser::new()
                .parse_with_base(&text, "http://e.org/a/")
                .unwrap();
            match query.services(&text) {
                Ok(calls) => assert_eq!(calls[0].query, expected),
                Err(error) => {
                    assert_eq!(expected, "");
                    assert!(error.message.contains("could not be read"), "{error}");
                }
            }
        }
    }
}
