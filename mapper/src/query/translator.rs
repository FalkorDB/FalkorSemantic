//! SPARQL to Cypher Translator
//!
//! Translates SPARQL queries to Cypher queries for execution against `FalkorDB`.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::time::SystemTime;

use falkorsemantic_parser::rdf::{language_tag_of, Iri, Literal, Object, Subject, Triple};
use falkorsemantic_parser::sparql::{
    ConstructQuery, DescribeQuery, GraphPattern, NamedNode, OrderCondition, Query, QueryDataset,
    TermPattern, Variable,
};
use oxrdf::vocab::xsd;
use spargebra::algebra::{
    Expression as SparqlExpression, Function, GraphPattern as SparqlPattern, PropertyPathExpression,
};
use spargebra::term::{
    BlankNode, GroundTerm, GroundTermPattern, NamedNode as SparqlNode, NamedNodePattern,
    TermPattern as SparqlTerm, TriplePattern, Variable as SparqlVariable,
};

use super::early_exists::exists_first;
use super::equal_nodes::split_equal_nodes;
use super::executor::MAX_CONSTRUCT_OPERATIONS;
use super::expression::date_time;
use super::expression::{literal_term_map, node_term_map, same_term, Operand};
use super::joins::{self, order_joins};
use super::lookup::TextLookup;
use super::optimizer::JoinOrderOptimizer;
use super::path::{index_lookup, PathClosure, PathStarts, MISSING_NODE};
use crate::graph::{
    escape_cypher_literal, escape_cypher_string, sanitize_identifier, MAX_INDEXED_BYTES,
    NAMED_STATEMENT_TYPE,
};
use crate::MapperError;

/// The type of the default graph's relationships for a known predicate
fn relationship_type(predicate: &spargebra::term::NamedNodePattern) -> Option<String> {
    let spargebra::term::NamedNodePattern::NamedNode(predicate) = predicate else {
        return None;
    };
    let predicate = Iri::new_unchecked(predicate.as_str());
    Some(sanitize_identifier(predicate.local_name()))
}

/// Stop at the first solution, as `ASK` and `EXISTS` do not need the others
const FIRST_MATCH: &str = "WITH 1 AS `rdf:match` LIMIT 1";

/// Variables that every solution of a pattern binds.
pub(super) fn certain_variables(pattern: &SparqlPattern) -> HashSet<String> {
    use spargebra::term::{NamedNodePattern, TermPattern};
    use SparqlPattern as GP;

    let term = |term: &TermPattern| match term {
        TermPattern::Variable(variable) => Some(variable.as_str().to_string()),
        _ => None,
    };
    let name = |name: &NamedNodePattern| match name {
        NamedNodePattern::Variable(variable) => Some(variable.as_str().to_string()),
        NamedNodePattern::NamedNode(_) => None,
    };
    match pattern {
        GP::Bgp { patterns } => patterns
            .iter()
            .flat_map(|triple| {
                [
                    term(&triple.subject),
                    name(&triple.predicate),
                    term(&triple.object),
                ]
            })
            .flatten()
            .collect(),
        GP::Path {
            subject, object, ..
        } => [term(subject), term(object)]
            .into_iter()
            .flatten()
            .collect(),
        GP::Join { left, right } => {
            let mut variables = certain_variables(left);
            variables.extend(certain_variables(right));
            variables
        }
        GP::LeftJoin { left, .. } | GP::Minus { left, .. } => certain_variables(left),
        GP::Filter { inner, .. }
        | GP::Extend { inner, .. }
        | GP::OrderBy { inner, .. }
        | GP::Distinct { inner }
        | GP::Reduced { inner }
        | GP::Slice { inner, .. } => certain_variables(inner),
        GP::Project { inner, variables } => {
            let mut certain = certain_variables(inner);
            certain.retain(|name| variables.iter().any(|v| v.as_str() == name));
            certain
        }
        GP::Group {
            inner, variables, ..
        } => {
            let mut certain = certain_variables(inner);
            certain.retain(|name| variables.iter().any(|v| v.as_str() == name));
            certain
        }
        GP::Union { left, right } => {
            let mut certain = certain_variables(left);
            let right = certain_variables(right);
            certain.retain(|name| right.contains(name));
            certain
        }
        GP::Graph { name: graph, inner } => {
            let mut variables = certain_variables(inner);
            variables.extend(name(graph));
            variables
        }
        GP::Values {
            variables,
            bindings,
        } => variables
            .iter()
            .enumerate()
            .filter(|(i, _)| bindings.iter().all(|row| row[*i].is_some()))
            .map(|(_, variable)| variable.as_str().to_string())
            .collect(),
        _ => HashSet::new(),
    }
}

pub(super) const IRI_COLUMN_PREFIX: &str = "rdf:iri:";
/// Stands for all steps to blank nodes as the set of a negated path. It is not an IRI, so no
/// query can contain it.
const TO_BLANK_NODES: &str = "rdf:to blank nodes";
/// Stands for a `BIND` that makes a solution for each node among its arguments. It is
/// not an IRI either.
const EACH_NODE: &str = "rdf:each node";
/// Hidden sort keys are computed before RDF terms are projected as maps.
const ORDER_COLUMN_PREFIX: &str = "rdf:order:";
/// Each scalar BIND keeps its RDF term in a hidden alias, so later expressions
/// reference it instead of copying its projection.
const TERM_COLUMN_PREFIX: &str = "rdf:term:";
const SOLUTION_COLUMN: &str = "`rdf:solution`";
/// The same statement in another graph of a merged default graph.
const MERGED_STATEMENT: &str = "`rdf:same`";

struct SolutionPlan<'a> {
    pattern: &'a SparqlPattern,
    projection: Option<&'a [Variable]>,
    distinct: bool,
    order_by: &'a [OrderCondition],
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Clone)]
enum PatternPart {
    Match(String),
    /// Conditions on the matches before it.
    Where(Vec<String>),
    Clause(String),
}

/// The variables of a pattern that `translate_triple_pattern` generated.
fn pattern_variables(pattern: &str) -> [&str; 3] {
    let (start, rest) = pattern.split_once(")-[").unwrap_or((pattern, ""));
    let subject = start.trim_start_matches('(');
    let relationship = match rest.strip_prefix('`') {
        Some(quoted) => &rest[..quoted.find('`').map_or(0, |end| end + 2)],
        None => &rest[..rest.find([':', '{', ']']).unwrap_or(0)],
    };
    let object = rest
        .rsplit_once("->(")
        .map_or("", |(_, object)| object.trim_end_matches(')'));
    [subject, object, relationship]
}

/// The names in Cypher text that can be variables. These are none: strings, names after a dot, as
/// those of properties, names after a colon, as those of types and labels, and the keys of maps. The
/// generated text has a space after each key and its colon, but not after other colons.
fn names_in(text: &str) -> impl Iterator<Item = &str> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut rest = text;
    let mut is_property = false;
    std::iter::from_fn(move || {
        while let Some(first) = rest.chars().next() {
            let after = &rest[first.len_utf8()..];
            let (name, end) = match first {
                '`' => {
                    let length = after.find('`').unwrap_or(after.len());
                    (&after[..length], after.get(length + 1..))
                }
                '\'' | '"' => {
                    let mut is_escaped = false;
                    let end = after.find(|c| {
                        let is_end = c == first && !is_escaped;
                        is_escaped = c == '\\' && !is_escaped;
                        is_end
                    });
                    ("", end.map(|end| &after[end + 1..]))
                }
                first if is_word(first) => {
                    let length = rest.find(|c| !is_word(c)).unwrap_or(rest.len());
                    (&rest[..length], Some(&rest[length..]))
                }
                _ => ("", Some(after)),
            };
            rest = end.unwrap_or_default();
            let is_variable = !name.is_empty() && !is_property && !rest.starts_with(": ");
            is_property = matches!(first, '.' | ':');
            if is_variable {
                return Some(name);
            }
        }
        None
    })
}

/// The variables of a pattern in the form of [`names_in`]
fn variable_names(pattern: &str) -> impl Iterator<Item = &str> {
    let names = pattern_variables(pattern).map(|name| name.trim_matches('`'));
    names.into_iter().filter(|name| !name.is_empty())
}

/// Whether a pattern has a node of one of the others.
fn is_connected(patterns: &[&str], pattern: &str) -> bool {
    let [subject, object, ..] = pattern_variables(pattern);
    patterns.iter().any(|other| {
        let [start, end, ..] = pattern_variables(other);
        [start, end].contains(&subject) || [start, end].contains(&object)
    })
}

/// Whether two patterns can match the same relationship. One `MATCH` never does that,
/// but two SPARQL statements can match the same triple.
fn can_share_relationship(left: &str, right: &str) -> bool {
    let predicate = |pattern: &str| {
        let (_, rest) = pattern.split_once("{predicate: '")?;
        rest.split_once("'}]").map(|(iri, _)| iri.to_string())
    };
    match (predicate(left), predicate(right)) {
        (Some(left), Some(right)) => left == right,
        _ => true,
    }
}

#[derive(Default)]
struct PatternBody {
    match_parts: Vec<PatternPart>,
    where_parts: Vec<String>,
    bound_vars: HashSet<Variable>,
}

/// The name of a graph in a form that the index on it does not support. `FalkorDB` would search the
/// index for each row instead of following the few relationships of a node, but a graph can have
/// millions.
fn without_index(graph: &str) -> String {
    format!("({} + '')", with_index(graph))
}

/// Undo [`without_index`].
fn with_index(graph: &str) -> &str {
    let plain = graph.strip_prefix('(');
    let plain = plain.and_then(|graph| graph.strip_suffix(" + '')"));
    plain.unwrap_or(graph)
}

/// A pattern that is evaluated without the values its variables have outside.
struct Alone {
    body: PatternBody,
    /// The map of the outer solution.
    row: String,
    /// What to restore afterwards.
    bindings: Bindings,
    graph: Option<ActiveGraph>,
}

impl Alone {
    fn outer_term(&self, name: &str) -> String {
        format!("{}.`{name}`", self.row)
    }
}

/// Translates SPARQL queries to Cypher
#[derive(Debug, Default)]
pub struct SparqlToCypher {
    /// Variable counter for generating unique Cypher variables
    var_counter: Cell<usize>,
    /// The value of `NOW`, if it is not the time of the translation
    now: Option<SystemTime>,
}

impl SparqlToCypher {
    /// Create a new translator
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a translator with a value for `NOW`, for several queries that need the same one
    #[must_use]
    pub fn with_time(now: SystemTime) -> Self {
        Self {
            now: Some(now),
            ..Self::default()
        }
    }

    /// Translate a SPARQL query to Cypher
    ///
    /// The result is for one execution, because it contains the value of `NOW`.
    pub fn translate(&self, query: &Query) -> Result<CypherQuery, MapperError> {
        let mut query = query.clone();
        let calls = query
            .take_text_calls()
            .map_err(|error| MapperError::MappingError(error.to_string()))?;
        if calls.is_empty() {
            return self.translate_with_time(&query, self.now.map(date_time));
        }
        // All queries need the same time.
        let now = date_time(self.now.unwrap_or_else(SystemTime::now));
        let lookups = calls
            .into_iter()
            .enumerate()
            .map(|(index, call)| {
                Ok(TextLookup {
                    parameter: TextLookup::name(index),
                    function: call.function,
                    texts: self.translate_with_time(&call.texts, Some(now.clone()))?,
                })
            })
            .collect::<Result<_, MapperError>>()?;
        Ok(CypherQuery {
            lookups,
            ..self.translate_with_time(&query, Some(now))?
        })
    }

    fn translate_with_time(
        &self,
        query: &Query,
        now: Option<String>,
    ) -> Result<CypherQuery, MapperError> {
        let mut context = TranslationContext {
            var_counter: self.var_counter.get(),
            enclosing: Some(String::new()),
            dataset: query.dataset().map(Dataset::new),
            base: query.base_iri().map(ToString::to_string),
            now,
            ..TranslationContext::default()
        };
        let result = context.translate(query);
        self.var_counter.set(context.var_counter);
        result
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Bindings {
    /// Variables matched as nodes and the Cypher variable of each. Blank nodes of the
    /// query are variables too, under their `_:` label.
    nodes: HashMap<String, String>,
    /// Variables bound to a value and the Cypher path of its RDF term map.
    pub(super) value_vars: HashMap<String, String>,
    /// Predicate-only bindings use the IRI stored on a relationship, not its identity.
    pub(super) predicate_iris: HashMap<String, String>,
    /// Entries of `predicate_iris` holding a graph name, which can be a blank node.
    pub(super) graph_names: HashSet<String>,
    /// Variables that can be unbound in some solutions, although they have a binding.
    nullable: HashSet<String>,
    /// The Cypher variable with a list of the label and the id of each `BNODE(label)` in
    /// the expressions for the current solution.
    pub(super) blank_labels: Option<String>,
}

impl Bindings {
    fn contains(&self, name: &str) -> bool {
        self.nodes.contains_key(name)
            || self.value_vars.contains_key(name)
            || self.predicate_iris.contains_key(name)
    }

    /// The variables with a binding, and the blank nodes with `_:`
    fn names(&self) -> HashSet<String> {
        let names = self.nodes.keys().chain(self.value_vars.keys());
        names.chain(self.predicate_iris.keys()).cloned().collect()
    }

    fn remove(&mut self, name: &str) {
        self.nodes.remove(name);
        self.value_vars.remove(name);
        self.predicate_iris.remove(name);
        self.graph_names.remove(name);
        self.nullable.remove(name);
    }

    /// Add the variables of an `OPTIONAL` pattern, which are unbound without a match.
    fn add_optional(&mut self, inner: Self) {
        let outer = self.clone();
        let new = |name: &String| !outer.contains(name);
        self.nullable.extend(
            inner
                .nodes
                .keys()
                .chain(inner.value_vars.keys())
                .chain(inner.predicate_iris.keys())
                .filter(|name| new(name))
                .cloned(),
        );
        self.nodes
            .extend(inner.nodes.into_iter().filter(|(name, _)| new(name)));
        self.value_vars
            .extend(inner.value_vars.into_iter().filter(|(name, _)| new(name)));
        self.predicate_iris.extend(
            inner
                .predicate_iris
                .into_iter()
                .filter(|(name, _)| new(name)),
        );
        self.graph_names
            .extend(inner.graph_names.into_iter().filter(new));
    }

    /// The Cypher variable or path of a term with `uri` and `value` fields.
    pub(super) fn node(&self, name: &str) -> Option<&String> {
        self.nodes.get(name)
    }
}

/// The graph a `GRAPH` clause matches its pattern against.
#[derive(Clone)]
struct ActiveGraph {
    /// The variable of `GRAPH ?g`.
    variable: Option<String>,
    /// Cypher expression for the graph name. `GRAPH ?g` has none until its first
    /// statement, or an enumeration of the stored graphs, provides one.
    name: Option<String>,
    /// Whether nothing before the pattern restricts the graphs.
    every: bool,
}

/// The statements that the steps of a repeated path come from.
struct StepScope<'a> {
    backward: bool,
    by_graph: bool,
    /// The query for the names of the graphs, and the parameter with its result.
    graphs: Option<(&'a str, &'a str)>,
}

/// The start of a path whose value may not be stored, as Cypher variables.
struct DetachedStart {
    node: String,
    /// The value of the start.
    start: String,
    /// The value that the path connects to itself.
    own: String,
}

/// The graphs of `FROM` and `FROM NAMED`, each as a Cypher list. They are named graphs of
/// the queried key.
#[derive(Clone)]
struct Dataset {
    default: String,
    /// Whether the default graph is a merge, so that several graphs can have a statement.
    merged: bool,
    /// `None` if all named graphs are in the dataset.
    named: Option<String>,
}

impl Dataset {
    fn new(dataset: &QueryDataset) -> Self {
        let list = |graphs: &[NamedNode]| {
            let names: Vec<_> = graphs
                .iter()
                .map(|graph| format!("'{}'", escape_cypher_literal(&graph.iri)))
                .collect();
            format!("[{}]", names.join(", "))
        };
        Self {
            default: list(&dataset.default_graphs),
            merged: dataset.default_graphs.len() > 1,
            named: (!dataset.all_named).then(|| list(&dataset.named_graphs)),
        }
    }
}

#[derive(Default)]
pub(super) struct TranslationContext {
    var_counter: usize,
    pub(super) bindings: Bindings,
    /// Variables an expression can use. Others are unbound, even if an enclosing
    /// pattern binds them.
    pub(super) scope: HashSet<String>,
    /// Clauses an expression needs before the clause that evaluates it.
    pub(super) hoisted: Vec<String>,
    /// `None` matches the default graph.
    active_graph: Option<ActiveGraph>,
    /// `None` without `FROM` and `FROM NAMED`, for all stored graphs.
    dataset: Option<Dataset>,
    /// The base that `IRI` resolves relative text against.
    pub(super) base: Option<String>,
    /// The value of `NOW`, which is the same in the entire query.
    pub(super) now: Option<String>,
    /// The number of `BNODE(label)` in the query.
    pub(super) blank_label_calls: usize,
    /// Variables of the solution that an `EXISTS` pattern is evaluated for.
    substituted: HashSet<Variable>,
    /// Conditions for the same variables to be unbound in that solution. They also apply
    /// to the groups inside the pattern that start without variables.
    exists_values: HashMap<String, String>,
    /// Query for the names of the graphs that the steps of a path are needed for.
    path_graphs: Option<String>,
    /// Cypher names given to SPARQL variables so far.
    used_names: HashSet<String>,
    /// Subqueries for the start of the query, which collect the solutions of patterns
    /// that do not depend on the current row. Each is evaluated only once.
    prologue: Vec<String>,
    /// Property paths to solve before the query.
    paths: Vec<PathClosure>,
    /// The clauses before the current body, whose variables it can use. `None` if they
    /// are not known, so that the body cannot be evaluated separately.
    enclosing: Option<String>,
    /// The same for the pattern of an `EXISTS` in the current expression.
    before_exists: Option<String>,
    /// The Cypher expression of the node id for some values of `Bindings::value_vars`.
    node_ids: HashMap<String, String>,
    /// The node of each IRI that the current basic graph pattern has matched on its own.
    constants: HashMap<String, String>,
    /// Whether the index on the graph finds the current statement, see [`without_index`].
    by_graph_index: bool,
    /// Whether the current basic graph pattern has a known node.
    is_anchored: bool,
    /// Whether the bindings are those of the keys of the group in the current nested query.
    has_keys: bool,
}

impl TranslationContext {
    fn translate(&mut self, query: &Query) -> Result<CypherQuery, MapperError> {
        match query {
            Query::Select(select) => self.translate_solutions(&SolutionPlan {
                pattern: select.pattern.inner(),
                projection: select.projection.as_deref(),
                distinct: select.distinct,
                order_by: select.order_by.as_deref().unwrap_or_default(),
                limit: select.limit,
                offset: select.offset,
            }),
            Query::Ask(ask) => self.translate_ask(&ask.pattern),
            Query::Construct(construct) => self.translate_construct(construct),
            Query::Describe(describe) => self.translate_describe(describe),
        }
    }

    fn translate_solutions(&mut self, plan: &SolutionPlan<'_>) -> Result<CypherQuery, MapperError> {
        let pattern = exists_first(split_equal_nodes(order_joins(plan.pattern)));
        let plan = &SolutionPlan {
            pattern: &pattern,
            ..*plan
        };
        // Check if the top-level pattern is a UNION
        if let SparqlPattern::Union { .. } = plan.pattern {
            return self.translate_solution_union(plan);
        }

        let mut body = self.translate_graph_pattern(plan.pattern)?;
        let mut cypher = self.render_body(&mut body, false);

        // Build RETURN clause
        let return_vars = plan.projection.map_or_else(
            || body.bound_vars.iter().cloned().collect::<Vec<_>>(),
            <[Variable]>::to_vec,
        );

        let iri_columns = self.bindings.predicate_iris.keys().cloned().collect();
        self.append_projection(
            &mut cypher,
            plan,
            &return_vars,
            &iri_columns,
            &body.bound_vars,
            false,
        )?;
        Self::append_modifiers(&mut cypher, plan);
        self.add_prologue(&mut cypher);

        Ok(CypherQuery {
            query: cypher,
            variables: return_vars.iter().map(|v| v.name.clone()).collect(),
            query_type: CypherQueryType::Select,
            construct_template: None,
            paths: std::mem::take(&mut self.paths),
            lookups: Vec::new(),
        })
    }

    fn translate_solution_union(
        &mut self,
        plan: &SolutionPlan<'_>,
    ) -> Result<CypherQuery, MapperError> {
        // Flatten nested UNIONs into a list of branches
        let mut branches = Vec::new();
        Self::flatten_union(plan.pattern, &mut branches);

        // Single pass: process each branch once, collecting match/where parts and variables
        let mut processed_branches = Vec::with_capacity(branches.len());
        let mut all_vars = HashSet::new();
        let mut iri_columns = HashSet::new();
        for branch in branches {
            self.used_names.clear();
            let body = self.translate_graph_pattern(branch)?;
            all_vars.extend(body.bound_vars.iter().cloned());
            // Leave fresh bindings for the next branch without copying these.
            let bindings = std::mem::take(&mut self.bindings);
            iri_columns.extend(bindings.predicate_iris.keys().cloned());
            let prologue = std::mem::take(&mut self.prologue);
            processed_branches.push((body, bindings, prologue));
        }

        // Determine the return variables
        let return_vars = plan.projection.map_or_else(
            || {
                let mut vars: Vec<_> = all_vars.into_iter().collect();
                vars.sort_by(|a, b| a.name.cmp(&b.name));
                vars
            },
            <[Variable]>::to_vec,
        );

        // Build a complete Cypher query for each branch from the processed results
        let order_by = plan.order_by;
        // DISTINCT with ORDER BY groups the visible columns after the UNION, so
        // hidden sort keys never make otherwise identical bindings distinct.
        let grouped = plan.distinct && !order_by.is_empty();
        let mut branch_queries = Vec::with_capacity(processed_branches.len());
        let label_calls = self.blank_label_calls;
        for (mut body, bindings, prologue) in processed_branches {
            // Each branch has its own copy of the calls in `ORDER BY`.
            self.blank_label_calls = label_calls;
            self.bindings = bindings;
            self.prologue = prologue;
            let mut cypher = self.render_body(&mut body, false);
            self.append_projection(
                &mut cypher,
                plan,
                &return_vars,
                &iri_columns,
                &body.bound_vars,
                true,
            )?;
            self.add_prologue(&mut cypher);
            branch_queries.push(cypher);
        }

        // Use UNION (deduplicating) when DISTINCT, otherwise UNION ALL
        let union_separator = if plan.distinct && !grouped {
            "\nUNION\n"
        } else {
            "\nUNION ALL\n"
        };
        let has_modifiers = !order_by.is_empty() || plan.limit.is_some() || plan.offset.is_some();
        let union_body = branch_queries.join(union_separator);

        // Wrap in CALL { ... } subquery when ORDER BY/LIMIT/SKIP are needed,
        // since FalkorDB does not allow these directly after a UNION
        let mut cypher = if has_modifiers {
            let projection = Self::outer_projection(&return_vars, &iri_columns, order_by);
            if grouped {
                format!(
                    "CALL {{\n{union_body}\n}}\nWITH {projection}{}",
                    Self::first_sort_keys(&return_vars, &iri_columns, order_by)
                )
            } else {
                format!("CALL {{\n{union_body}\n}}\nRETURN {projection}")
            }
        } else {
            union_body
        };

        // ORDER BY, SKIP and LIMIT apply to the entire UNION result.
        Self::append_modifiers(&mut cypher, plan);

        Ok(CypherQuery {
            query: cypher,
            variables: return_vars.iter().map(|v| v.name.clone()).collect(),
            query_type: CypherQueryType::Select,
            construct_template: None,
            paths: std::mem::take(&mut self.paths),
            lookups: Vec::new(),
        })
    }

    fn append_projection(
        &mut self,
        cypher: &mut String,
        plan: &SolutionPlan<'_>,
        return_vars: &[Variable],
        iri_columns: &HashSet<String>,
        bound_vars: &HashSet<Variable>,
        union_branch: bool,
    ) -> Result<(), MapperError> {
        let order_by = plan.order_by;
        let grouped = plan.distinct && !order_by.is_empty();
        self.set_scope(bound_vars);
        self.start_solution(plan.pattern);
        self.before_exists = (!order_by.is_empty()).then(|| cypher.clone());
        let order_keys = order_by
            .iter()
            .map(|condition| self.order_key(condition.expression.inner()))
            .collect::<Result<Vec<_>, _>>();
        self.before_exists = None;
        let order_keys = order_keys?;
        for clause in std::mem::take(&mut self.hoisted) {
            write!(cypher, "\nWITH *\n{clause}").unwrap();
        }
        let clause = self.build_return_clause(
            return_vars,
            plan.distinct && !grouped,
            iri_columns,
            &order_keys,
        );
        if grouped && !union_branch {
            cypher.push_str(&clause.replacen("\nRETURN ", "\nWITH ", 1));
            cypher.push_str(&Self::first_sort_keys(return_vars, iri_columns, order_by));
        } else {
            cypher.push_str(&clause);
        }
        Ok(())
    }

    fn append_modifiers(cypher: &mut String, plan: &SolutionPlan<'_>) {
        cypher.push_str(&Self::build_order_clause(plan.order_by));
        // FalkorDB requires SKIP to precede LIMIT.
        if let Some(offset) = plan.offset {
            write!(cypher, "\nSKIP {offset}").unwrap();
        }
        if let Some(limit) = plan.limit {
            write!(cypher, "\nLIMIT {limit}").unwrap();
        }
    }

    /// Flatten nested UNION patterns into a list of non-UNION branches
    fn flatten_union<'a>(
        pattern: &'a spargebra::algebra::GraphPattern,
        branches: &mut Vec<&'a spargebra::algebra::GraphPattern>,
    ) {
        use spargebra::algebra::GraphPattern as GP;
        if let GP::Union { left, right } = pattern {
            Self::flatten_union(left, branches);
            Self::flatten_union(right, branches);
        } else {
            branches.push(pattern);
        }
    }

    /// The statements of each resource, and those of the blank nodes they lead to. This is
    /// a Concise Bounded Description without reified statements.
    fn translate_describe(&mut self, describe: &DescribeQuery) -> Result<CypherQuery, MapperError> {
        use SparqlPattern as GP;

        // No variable of a query has a colon.
        let statement = ["subject", "predicate", "object"]
            .map(|name| SparqlVariable::new_unchecked(format!("described:{name}")));
        let [subject, predicate, object] = statement.clone();
        let through_blank_nodes = PropertyPathExpression::ZeroOrMore(Box::new(
            PropertyPathExpression::NegatedPropertySet(vec![SparqlNode::new_unchecked(
                TO_BLANK_NODES,
            )]),
        ));
        let describe_from = |solutions: Option<GP>, resource: SparqlTerm| {
            let path = GP::Path {
                subject: resource,
                path: through_blank_nodes.clone(),
                object: subject.clone().into(),
            };
            let start = match solutions {
                Some(solutions) => GP::Join {
                    left: Box::new(solutions),
                    right: Box::new(path),
                },
                None => path,
            };
            GP::Join {
                left: Box::new(start),
                right: Box::new(GP::Bgp {
                    patterns: vec![TriplePattern {
                        subject: subject.clone().into(),
                        predicate: predicate.clone().into(),
                        object: object.clone().into(),
                    }],
                }),
            }
        };
        // Each IRI is one level of the parsed pattern, so the parser limits their number.
        let mut patterns = Vec::new();
        let mut variables = Vec::new();
        let mut seen = HashSet::new();
        for resource in &describe.resources {
            match resource {
                TermPattern::NamedNode(iri) => {
                    if seen.insert(&iri.iri) {
                        let iri = SparqlNode::new_unchecked(&iri.iri);
                        patterns.push(describe_from(None, iri.into()));
                    }
                }
                TermPattern::Variable(variable) => {
                    variables.push(SparqlVariable::new_unchecked(&variable.name));
                }
                _ => {
                    return Err(MapperError::MappingError(
                        "DESCRIBE needs an IRI or a variable".into(),
                    ))
                }
            }
        }
        variables.sort_unstable();
        variables.dedup();
        if !variables.is_empty() {
            // One evaluation gives the values of all variables, because it can be random.
            let resource = SparqlVariable::new_unchecked("described:resource");
            let values = variables.iter().cloned().map(SparqlExpression::Variable);
            let resources = GP::Extend {
                variable: resource.clone(),
                expression: SparqlExpression::FunctionCall(
                    Function::Custom(SparqlNode::new_unchecked(EACH_NODE)),
                    values.collect(),
                ),
                inner: Box::new(GP::Distinct {
                    inner: Box::new(GP::Project {
                        inner: Box::new(describe.pattern.inner().clone()),
                        variables,
                    }),
                }),
            };
            patterns.push(describe_from(Some(resources), resource.into()));
        }
        let pattern = patterns
            .into_iter()
            .reduce(|left, right| GP::Union {
                left: Box::new(left),
                right: Box::new(right),
            })
            // `DESCRIBE * {}` has nothing to describe.
            .unwrap_or_else(|| GP::Values {
                variables: statement.to_vec(),
                bindings: Vec::new(),
            });
        let projection = statement.map(|variable| Variable::new(variable.as_str()));
        let mut query = self.translate_solutions(&SolutionPlan {
            pattern: &pattern,
            projection: Some(&projection),
            distinct: true,
            order_by: &[],
            // One more than the largest result is enough to reject a larger one.
            limit: Some(MAX_CONSTRUCT_OPERATIONS + 1),
            offset: None,
        })?;
        let [subject, predicate, object] =
            projection.map(|variable| TemplateTerm::Bound(variable.name));
        query.query_type = CypherQueryType::Construct;
        query.construct_template = Some(vec![TemplateTriple {
            subject,
            predicate,
            object,
        }]);
        Ok(query)
    }

    /// Translate an ASK query
    fn translate_ask(&mut self, pattern: &GraphPattern) -> Result<CypherQuery, MapperError> {
        let mut body = self.translate_graph_pattern(&exists_first(split_equal_nodes(
            order_joins(pattern.inner()),
        )))?;
        let mut cypher = self.render_body(&mut body, false);
        cypher.push_str(&format!("\n{FIRST_MATCH}\nRETURN count(*) > 0 AS result"));
        self.add_prologue(&mut cypher);

        Ok(CypherQuery {
            query: cypher,
            variables: vec!["result".to_string()],
            query_type: CypherQueryType::Ask,
            construct_template: None,
            paths: std::mem::take(&mut self.paths),
            lookups: Vec::new(),
        })
    }

    /// Translate a CONSTRUCT query
    fn translate_construct(
        &mut self,
        construct: &ConstructQuery,
    ) -> Result<CypherQuery, MapperError> {
        // Collect unique variables referenced in the template (in order of first appearance)
        let mut template_vars: Vec<Variable> = Vec::new();
        let mut seen_vars: HashSet<String> = HashSet::new();

        // Build the template, recording which variables are needed
        let mut template_triples: Vec<TemplateTriple> = Vec::new();
        for triple in &construct.template {
            template_triples.push(Self::triple_to_template(
                triple,
                &mut template_vars,
                &mut seen_vars,
            )?);
        }

        // Constant templates without blank nodes produce at most one distinct graph.
        let limit = if template_vars.is_empty()
            && !template_triples.iter().any(TemplateTriple::has_blank_node)
        {
            1
        } else {
            // One row more than the largest result is enough to reject a larger one.
            MAX_CONSTRUCT_OPERATIONS / template_triples.len().max(1) + 1
        };
        let limit = Some(construct.limit.map_or(limit, |own| own.min(limit)));
        let mut query = self.translate_solutions(&SolutionPlan {
            pattern: construct.pattern.inner(),
            projection: Some(&template_vars),
            distinct: false,
            order_by: &construct.order_by,
            limit,
            offset: construct.offset,
        })?;
        query.query_type = CypherQueryType::Construct;
        query.construct_template = Some(template_triples);
        Ok(query)
    }

    fn triple_to_template(
        triple: &falkorsemantic_parser::sparql::TriplePattern,
        template_vars: &mut Vec<Variable>,
        seen_vars: &mut HashSet<String>,
    ) -> Result<TemplateTriple, MapperError> {
        let mut convert = |term| Self::term_to_template(term, template_vars, seen_vars);
        Ok(TemplateTriple {
            subject: convert(&triple.subject)?,
            predicate: convert(&triple.predicate)?,
            object: convert(&triple.object)?,
        })
    }

    /// Convert a SPARQL AST `TermPattern` to a `TemplateTerm`, recording any
    /// new variable names into `template_vars`.
    fn term_to_template(
        term: &TermPattern,
        template_vars: &mut Vec<Variable>,
        seen_vars: &mut HashSet<String>,
    ) -> Result<TemplateTerm, MapperError> {
        Ok(match term {
            TermPattern::Variable(v) => {
                if seen_vars.insert(v.name.clone()) {
                    template_vars.push(v.clone());
                }
                TemplateTerm::Bound(v.name.clone())
            }
            TermPattern::NamedNode(n) => TemplateTerm::ConstantIri(n.iri.clone()),
            TermPattern::Literal(lit) => {
                let literal = if let Some(language) = &lit.language {
                    Literal::with_language(lit.value.clone(), language.clone())
                } else if let Some(datatype) = &lit.datatype {
                    Iri::new(datatype.clone())
                        .map(|datatype| Literal::with_datatype(lit.value.clone(), datatype))
                } else {
                    Ok(Literal::new(lit.value.clone()))
                };
                TemplateTerm::ConstantLiteral(literal.map_err(|err| {
                    MapperError::MappingError(format!("Invalid CONSTRUCT template literal: {err}"))
                })?)
            }
            TermPattern::BlankNode(b) => TemplateTerm::BlankNode(b.clone()),
            TermPattern::Triple(triple) => TemplateTerm::Triple(Box::new(
                Self::triple_to_template(triple, template_vars, seen_vars)?,
            )),
        })
    }

    fn translate_graph_pattern(
        &mut self,
        pattern: &SparqlPattern,
    ) -> Result<PatternBody, MapperError> {
        let mut body = PatternBody::default();
        let substituted = std::mem::take(&mut self.substituted);
        let result = self.process_pattern(
            pattern,
            &mut body.match_parts,
            &mut body.where_parts,
            &mut body.bound_vars,
        );
        self.substituted = substituted;
        result.map(|()| body)
    }

    /// Render a pattern. `in_row` tells whether it continues an earlier row, such as the
    /// one that a subquery imports.
    fn render_body(&mut self, body: &mut PatternBody, in_row: bool) -> String {
        self.ensure_row(&mut body.match_parts);
        if !body.where_parts.is_empty() {
            let conditions = std::mem::take(&mut body.where_parts);
            body.match_parts.push(PatternPart::Where(conditions));
        }
        Self::build_match_clause(&body.match_parts, in_row)
    }

    /// An empty pattern has one solution, so give it one row to extend and filter.
    fn ensure_row(&mut self, match_parts: &mut Vec<PatternPart>) {
        if match_parts.is_empty() {
            let unit = self.next_var("unit");
            match_parts.push(PatternPart::Clause(format!("UNWIND [0] AS `rdf:{unit}`")));
            match_parts.push(PatternPart::Clause("WITH *".into()));
        }
    }

    /// End the current clause with the conditions collected so far.
    fn flush_conditions(
        &mut self,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
    ) {
        if !where_parts.is_empty() {
            self.ensure_row(match_parts);
            match_parts.push(PatternPart::Where(std::mem::take(where_parts)));
        }
    }

    /// Place the clauses of the expression just translated before its own clause.
    fn flush_hoisted(&mut self, match_parts: &mut Vec<PatternPart>, where_parts: &mut Vec<String>) {
        if self.hoisted.is_empty() {
            return;
        }
        self.flush_conditions(match_parts, where_parts);
        self.ensure_row(match_parts);
        match_parts.push(PatternPart::Clause("WITH *".into()));
        for clause in std::mem::take(&mut self.hoisted) {
            match_parts.push(PatternPart::Clause(clause));
            match_parts.push(PatternPart::Clause("WITH *".into()));
        }
    }

    fn set_scope(&mut self, bound_vars: &HashSet<Variable>) {
        self.scope = bound_vars.iter().map(|var| var.name.clone()).collect();
    }

    fn process_filter(
        &mut self,
        expr: &SparqlExpression,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &HashSet<Variable>,
    ) -> Result<(), MapperError> {
        self.set_scope(bound_vars);
        self.before_exists = self.clauses_so_far(match_parts, where_parts);
        let condition = self.filter_condition(expr);
        self.before_exists = None;
        let condition = condition?;
        self.flush_hoisted(match_parts, where_parts);
        self.ensure_row(match_parts);
        where_parts.extend(self.same_texts(expr));
        where_parts.push(condition);
        Ok(())
    }

    /// The condition of a filter, for use in a `WHERE`
    fn filter_condition(&mut self, expr: &SparqlExpression) -> Result<String, MapperError> {
        use SparqlExpression as E;
        let found = match expr {
            E::And(left, right) => {
                let (left, right) = (self.filter_condition(left)?, self.filter_condition(right)?);
                return Ok(format!("({left} AND {right})"));
            }
            E::Exists(pattern) => self.pattern_condition(pattern),
            E::Not(inner) => match inner.as_ref() {
                E::Exists(pattern) => self
                    .pattern_condition(pattern)
                    .map(|found| format!("NOT {found}")),
                _ => None,
            },
            _ => None,
        };
        found.map_or_else(|| self.condition(expr), Ok)
    }

    /// A pattern that a `WHERE` can test for each row, which takes far less time than a subquery.
    /// `FalkorDB` supports it only as a condition of its own, and without new variables.
    ///
    /// This is for a single statement of the default graph with a variable whose node is known.
    /// The other end is a node that is also known, any node, or a class. Another constant is left
    /// to the subquery, which finds it with the index: a node can have many such statements.
    fn pattern_condition(&self, pattern: &SparqlPattern) -> Option<String> {
        use spargebra::term::TermPattern as TP;
        let SparqlPattern::Bgp { patterns } = pattern else {
            return None;
        };
        let [triple] = patterns.as_slice() else {
            return None;
        };
        if self.active_graph.is_some() || self.dataset.is_some() || triple.subject == triple.object
        {
            return None;
        }
        let edge_type = relationship_type(&triple.predicate)?;
        let predicate = self.predicate_to_cypher(&triple.predicate).ok()?;
        let is_new =
            |term: &TP| Self::term_name(term).is_some_and(|name| !self.bindings.contains(&name));
        let known = |term: &TP| {
            let name = Self::term_name(term)?;
            let node = self.bindings.node(&name)?;
            (!self.bindings.nullable.contains(&name)).then(|| node.clone())
        };
        let end = |term: &TP| {
            if is_new(term) {
                Some(String::new())
            } else {
                known(term)
            }
        };
        let (subject, object) = match &triple.object {
            TP::NamedNode(class) if Self::is_type(&triple.predicate) => {
                let class = escape_cypher_string(class.as_str());
                (known(&triple.subject)?, format!("{{uri: '{class}'}}"))
            }
            object => (end(&triple.subject)?, end(object)?),
        };
        if subject.is_empty() && object.is_empty() {
            return None;
        }
        Some(format!("({subject})-[:{edge_type}{predicate}]->({object})"))
    }

    fn is_type(predicate: &spargebra::term::NamedNodePattern) -> bool {
        matches!(predicate, spargebra::term::NamedNodePattern::NamedNode(node)
            if node.as_ref() == oxrdf::vocab::rdf::TYPE)
    }

    /// Conditions that a filter needs and that are faster than the filter itself: a term that is
    /// equal to a string has the same text.
    fn same_texts(&self, expr: &SparqlExpression) -> Vec<String> {
        let mut conditions = Vec::new();
        joins::conjuncts(expr, &mut conditions);
        let text_of = |condition: &SparqlExpression| {
            use SparqlExpression as E;
            let E::Equal(left, right) = condition else {
                return None;
            };
            let (variable, literal) = match (left.as_ref(), right.as_ref()) {
                (E::Variable(variable), E::Literal(literal))
                | (E::Literal(literal), E::Variable(variable)) => (variable, literal),
                _ => return None,
            };
            let Operand::Term { path, .. } = self.variable_operand(variable.as_str()) else {
                return None;
            };
            (literal.datatype() == xsd::STRING || literal.language().is_some()).then(|| {
                format!(
                    "{path}.value = '{}'",
                    escape_cypher_literal(literal.value())
                )
            })
        };
        conditions.into_iter().filter_map(text_of).collect()
    }

    /// Forget the labels of `BNODE` before an expression over the solutions of a pattern.
    /// `BIND` and `FILTER` keep a solution, and every other pattern makes new ones.
    fn start_solution(&mut self, pattern: &SparqlPattern) {
        if !matches!(
            pattern,
            SparqlPattern::Extend { .. } | SparqlPattern::Filter { .. }
        ) {
            self.bindings.blank_labels = None;
        }
    }

    /// Build a MATCH clause from parts, properly separating OPTIONAL MATCH and
    /// WITH clauses from regular MATCH patterns.
    fn build_match_clause(match_parts: &[PatternPart], in_row: bool) -> String {
        let mut cypher = String::new();
        let mut patterns: Vec<&str> = Vec::new();
        for part in match_parts {
            match part {
                PatternPart::Match(pattern) => patterns.push(pattern),
                PatternPart::Where(conditions) => {
                    Self::write_matches(&mut cypher, &mut patterns, conditions, in_row);
                }
                PatternPart::Clause(clause) => {
                    Self::write_matches(&mut cypher, &mut patterns, &[], in_row);
                    Self::write_line(&mut cypher, clause);
                }
            }
        }
        Self::write_matches(&mut cypher, &mut patterns, &[], in_row);
        cypher
    }

    fn write_line(cypher: &mut String, line: &str) {
        if !cypher.is_empty() {
            cypher.push('\n');
        }
        cypher.push_str(line);
    }

    /// Write patterns with their conditions.
    ///
    /// FalkorDB 6.2.0 gives wrong values to a condition on an earlier row if patterns
    /// that share no node match for that row together. So each such pattern gets a row
    /// of its own, with the conditions that can already be evaluated.
    fn write_matches(
        cypher: &mut String,
        patterns: &mut Vec<&str>,
        conditions: &[String],
        in_row: bool,
    ) {
        let in_row = in_row || !cypher.is_empty();
        let mut groups: Vec<Vec<&str>> = Vec::new();
        for pattern in patterns.drain(..) {
            match groups.last_mut() {
                Some(group) if !in_row || is_connected(group, pattern) => group.push(pattern),
                _ => groups.push(vec![pattern]),
            }
        }
        // The last group with each variable, and with a variable of each condition
        let last_uses: HashMap<&str, usize> = groups
            .iter()
            .enumerate()
            .flat_map(|(i, group)| {
                let names = group.iter().flat_map(|pattern| variable_names(pattern));
                names.map(move |name| (name, i))
            })
            .collect();
        let last_use = |condition: &String| {
            let uses = names_in(condition).filter_map(|name| last_uses.get(name));
            uses.max().copied()
        };
        let mut conditions: Vec<(&String, Option<usize>)> = conditions
            .iter()
            .map(|condition| (condition, last_use(condition)))
            .collect();
        let count = groups.len();
        for (i, group) in groups.iter().enumerate() {
            let mut together: Vec<&str> = Vec::new();
            for pattern in group {
                if together
                    .iter()
                    .any(|other| can_share_relationship(other, pattern))
                {
                    Self::write_line(cypher, &format!("MATCH {}", together.join(", ")));
                    together.clear();
                }
                together.push(pattern);
            }
            Self::write_line(cypher, &format!("MATCH {}", together.join(", ")));
            if i + 1 == count {
                break;
            }
            let (waiting, ready): (Vec<_>, Vec<_>) = conditions
                .into_iter()
                .partition(|(_, last_use)| *last_use > Some(i));
            conditions = waiting;
            Self::write_conditions(cypher, &ready);
            Self::write_line(cypher, "WITH *");
        }
        // FalkorDB 6.2.0 also loses the variables of a MATCH if a condition on it uses
        // none of them.
        if in_row && count > 0 {
            let (own, other): (Vec<_>, Vec<_>) = conditions
                .into_iter()
                .partition(|(_, last_use)| last_use.is_some());
            Self::write_conditions(cypher, &own);
            if other.is_empty() {
                return;
            }
            Self::write_line(cypher, "WITH *");
            conditions = other;
        }
        Self::write_conditions(cypher, &conditions);
    }

    fn write_conditions(cypher: &mut String, conditions: &[(&String, Option<usize>)]) {
        // FalkorDB 6.2.0 fails on two conditions with a pattern in one WHERE.
        let (merges, conditions): (Vec<&str>, Vec<&str>) = conditions
            .iter()
            .map(|(text, _)| text.as_str())
            .partition(|text| text.contains(MERGED_STATEMENT));
        if !conditions.is_empty() {
            Self::write_line(cypher, &format!("WHERE {}", conditions.join(" AND ")));
        }
        for merge in merges {
            Self::write_line(cypher, &format!("WITH *\nWHERE {merge}"));
        }
    }

    /// Process a spargebra graph pattern recursively
    fn process_pattern(
        &mut self,
        pattern: &SparqlPattern,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        use SparqlPattern as GP;

        match pattern {
            GP::Bgp { patterns } => {
                let known = self.bindings.names();
                for triple in patterns {
                    self.place_known(&triple.subject, match_parts, where_parts);
                    self.place_known(&triple.object, match_parts, where_parts);
                }
                let constants = std::mem::take(&mut self.constants);
                for triple in patterns {
                    self.place_constant(&triple.subject, match_parts, where_parts);
                    self.place_constant(&triple.object, match_parts, where_parts);
                }
                let places = patterns
                    .iter()
                    .enumerate()
                    .map(|(place, triple)| (triple, place));
                let order = JoinOrderOptimizer::order_bgp(places.collect(), &known);
                self.is_anchored = patterns.iter().any(|triple| self.has_known_end(triple));
                let first = order.first().copied().filter(|_| {
                    match_parts.is_empty()
                        && self.has_known_graphs()
                        && !self.is_anchored
                        && Self::follow_each_other(order.iter().map(|place| &patterns[*place]))
                });
                // Lower in input order: variable-predicate bindings depend on what is already bound.
                let mut matches = Vec::with_capacity(patterns.len());
                for (place, triple) in patterns.iter().enumerate() {
                    self.by_graph_index = first == Some(place);
                    let (match_part, conditions, vars) = self.translate_triple_pattern(triple)?;
                    self.by_graph_index = false;
                    matches.push(match_part);
                    where_parts.extend(conditions);
                    bound_vars.extend(vars);
                }
                self.is_anchored = false;
                self.constants = constants;
                let mut order = order.into_iter();
                if let Some(first) = first.filter(|_| patterns.len() > 1) {
                    // `FalkorDB` only uses the index for a pattern on its own. The others follow
                    // the relationships of its nodes.
                    order.next();
                    let own: HashSet<&str> = variable_names(&matches[first]).collect();
                    let later: HashSet<&str> = matches
                        .iter()
                        .flat_map(|pattern| variable_names(pattern))
                        .filter(|name| !own.contains(name))
                        .collect();
                    let is_later =
                        |condition: &String| names_in(condition).any(|name| later.contains(name));
                    let (later, ready) =
                        std::mem::take(where_parts).into_iter().partition(is_later);
                    *where_parts = ready;
                    match_parts.push(PatternPart::Match(matches[first].clone()));
                    self.flush_conditions(match_parts, where_parts);
                    Self::separate(match_parts);
                    *where_parts = later;
                }
                match_parts.extend(
                    order.map(|place| PatternPart::Match(std::mem::take(&mut matches[place]))),
                );
            }
            GP::Join { left, right } => {
                let (first, second) = if matches!(left.as_ref(), GP::Values { .. })
                    && matches!(right.as_ref(), GP::Bgp { .. } | GP::Graph { .. })
                {
                    (right, left)
                } else {
                    (left, right)
                };
                self.process_pattern(first, match_parts, where_parts, bound_vars)?;
                if let Some(keys) = self.shared_group_keys(first, second) {
                    self.join_by_keys(second, &keys, match_parts, where_parts, bound_vars)?;
                } else {
                    self.process_joined(second, match_parts, where_parts, bound_vars)?;
                }
            }
            GP::LeftJoin {
                left,
                right,
                expression,
            } => {
                self.process_pattern(left, match_parts, where_parts, bound_vars)?;
                self.process_optional(
                    right,
                    expression.as_ref(),
                    match_parts,
                    where_parts,
                    bound_vars,
                )?;
            }
            GP::Filter { inner, expr } => {
                self.process_pattern(inner, match_parts, where_parts, bound_vars)?;
                self.start_solution(inner);
                self.process_filter(expr, match_parts, where_parts, bound_vars)?;
            }
            GP::Extend {
                inner,
                variable,
                expression,
            } => {
                self.process_pattern(inner, match_parts, where_parts, bound_vars)?;
                self.start_solution(inner);
                if let SparqlExpression::FunctionCall(Function::Custom(name), values) = expression {
                    if name.as_str() == EACH_NODE {
                        self.process_each_node(variable.as_str(), values, match_parts);
                        bound_vars.insert(Variable::from(variable.clone()));
                        return Ok(());
                    }
                }
                self.process_bind(
                    variable.as_str(),
                    expression,
                    match_parts,
                    where_parts,
                    bound_vars,
                )?;
                bound_vars.insert(Variable::from(variable.clone()));
            }
            GP::Union { .. } => {
                self.process_union(pattern, match_parts, where_parts, bound_vars)?;
            }
            GP::Group { .. }
            | GP::OrderBy { .. }
            | GP::Distinct { .. }
            | GP::Reduced { .. }
            | GP::Project { .. }
            | GP::Slice { .. } => {
                if !self.has_keys
                    && (!match_parts.is_empty() || self.bindings != Bindings::default())
                {
                    // The variables of a nested query start unbound.
                    return self.join_alone(pattern, match_parts, where_parts, bound_vars);
                }
                self.ensure_row(match_parts);
                match pattern {
                    GP::Group {
                        inner,
                        variables,
                        aggregates,
                    } => {
                        self.has_keys = false;
                        self.process_group(inner, variables, aggregates, match_parts, bound_vars)?;
                    }
                    _ => self.process_nested_select(pattern, match_parts, bound_vars)?,
                }
            }
            GP::Graph { name, inner } => {
                self.process_graph(name, inner, match_parts, where_parts, bound_vars)?;
            }
            GP::Values {
                variables,
                bindings,
            } => {
                self.process_values(variables, bindings, match_parts, where_parts, bound_vars)?;
            }
            GP::Service { .. } => {
                return Err(MapperError::MappingError(
                    "SERVICE is only supported in RDF.QUERY".into(),
                ));
            }
            GP::Path {
                subject,
                path,
                object,
            } => {
                self.process_path(subject, path, object, match_parts, where_parts, bound_vars)?;
            }
            GP::Minus { left, right } => {
                self.process_pattern(left, match_parts, where_parts, bound_vars)?;
                self.process_minus(right, match_parts, where_parts, bound_vars)?;
            }
        }

        Ok(())
    }

    /// The query up to the end of the given clauses, to evaluate them separately.
    fn clauses_so_far(
        &mut self,
        match_parts: &[PatternPart],
        where_parts: &[String],
    ) -> Option<String> {
        let before = self.enclosing.clone()?;
        let mut parts = match_parts.to_vec();
        if !where_parts.is_empty() {
            self.ensure_row(&mut parts);
            parts.push(PatternPart::Where(where_parts.to_vec()));
        }
        let clauses = Self::build_match_clause(&parts, !before.is_empty());
        Some(match (before.is_empty(), clauses.is_empty()) {
            (true, _) => clauses,
            (_, true) => before,
            _ => format!("{before}\nWITH *\n{clauses}"),
        })
    }

    /// The same, for a query that has to get the values that the main query gets. `None`
    /// if they are random.
    fn repeatable_clauses(
        &mut self,
        match_parts: &[PatternPart],
        where_parts: &[String],
    ) -> Option<String> {
        self.clauses_so_far(match_parts, where_parts)
            .filter(|clauses| {
                !has_random_call(clauses) && !self.prologue.iter().any(|text| has_random_call(text))
            })
    }

    /// Lower a property path to patterns that keep the number of its matches, except for
    /// `*`, `+` and `?`, which connect each pair of nodes once.
    fn process_path(
        &mut self,
        subject: &SparqlTerm,
        path: &PropertyPathExpression,
        object: &SparqlTerm,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        use PropertyPathExpression as Path;
        use SparqlPattern as GP;

        let part = |subject: &SparqlTerm, path: &Path, object: &SparqlTerm| {
            Box::new(GP::Path {
                subject: subject.clone(),
                path: path.clone(),
                object: object.clone(),
            })
        };
        let lowered = match path {
            Path::NamedNode(predicate) => GP::Bgp {
                patterns: vec![TriplePattern {
                    subject: subject.clone(),
                    predicate: predicate.clone().into(),
                    object: object.clone(),
                }],
            },
            Path::Reverse(path) => {
                return self.process_path(
                    object,
                    path,
                    subject,
                    match_parts,
                    where_parts,
                    bound_vars,
                )
            }
            Path::Sequence(first, second) => {
                // No label of a query has a colon.
                let label = format!("rdf:{}", self.next_var("path"));
                let middle = SparqlTerm::BlankNode(BlankNode::new_unchecked(label));
                let left = part(subject, first, &middle);
                let right = part(&middle, second, object);
                // Start where fewer nodes match.
                if self.is_given(object) && !self.is_given(subject) {
                    GP::Join {
                        left: right,
                        right: left,
                    }
                } else {
                    GP::Join { left, right }
                }
            }
            Path::Alternative(first, second) => GP::Union {
                left: part(subject, first, object),
                right: part(subject, second, object),
            },
            Path::NegatedPropertySet(predicates) => {
                self.place_known(subject, match_parts, where_parts);
                self.place_known(object, match_parts, where_parts);
                let name = format!("rdf:{}", self.next_var("predicate"));
                let triple = TriplePattern {
                    subject: subject.clone(),
                    predicate: NamedNodePattern::Variable(SparqlVariable::new_unchecked(&name)),
                    object: object.clone(),
                };
                self.is_anchored = self.has_known_end(&triple);
                self.by_graph_index = match_parts.is_empty() && !self.is_anchored;
                let (pattern, conditions, mut vars) = self.translate_triple_pattern(&triple)?;
                (self.by_graph_index, self.is_anchored) = (false, false);
                match_parts.push(PatternPart::Match(pattern));
                where_parts.extend(conditions);
                if predicates.iter().any(|iri| iri.as_str() == TO_BLANK_NODES) {
                    if let Some(node) = Self::term_name(object).and_then(|x| self.bindings.node(&x))
                    {
                        where_parts.push(format!("{node}.isBlank"));
                    }
                } else if let Some(predicate) = self.predicate_iri(&name) {
                    let excluded: Vec<_> = predicates
                        .iter()
                        .map(|iri| format!("'{}'", escape_cypher_string(iri.as_str())))
                        .collect();
                    where_parts.push(format!("NOT {predicate} IN [{}]", excluded.join(", ")));
                }
                self.bindings.remove(&name);
                vars.retain(|var| var.name != name);
                bound_vars.extend(vars);
                return Ok(());
            }
            Path::ZeroOrMore(_) | Path::OneOrMore(_) | Path::ZeroOrOne(_) => {
                return self.process_closure(
                    subject,
                    path,
                    object,
                    match_parts,
                    where_parts,
                    bound_vars,
                )
            }
        };
        self.process_pattern(&lowered, match_parts, where_parts, bound_vars)
    }

    /// Whether a term has a value before the pattern that uses it.
    fn is_given(&self, term: &SparqlTerm) -> bool {
        Self::term_name(term).is_none_or(|name| self.bindings.contains(&name))
    }

    /// The name a variable or blank node has in the bindings.
    fn term_name(term: &SparqlTerm) -> Option<String> {
        match term {
            SparqlTerm::Variable(variable) => Some(variable.as_str().to_string()),
            SparqlTerm::BlankNode(node) => Some(format!("_:{}", node.as_str())),
            _ => None,
        }
    }

    /// Whether a path connects each term to itself, even one that is not in the graph. A
    /// sequence does not: its parts meet in a variable, which has only nodes of the graph.
    fn is_reflexive(path: &PropertyPathExpression) -> bool {
        use PropertyPathExpression as Path;
        match path {
            Path::NamedNode(_) | Path::NegatedPropertySet(_) | Path::Sequence(..) => false,
            Path::Reverse(path) | Path::OneOrMore(path) => Self::is_reflexive(path),
            Path::Alternative(first, second) => {
                Self::is_reflexive(first) || Self::is_reflexive(second)
            }
            Path::ZeroOrMore(_) | Path::ZeroOrOne(_) => true,
        }
    }

    /// The variable of a term that an `EXISTS` pattern has a value for.
    fn exists_value(&self, term: &SparqlTerm) -> Option<String> {
        Self::term_name(term)
            .filter(|name| self.exists_values.contains_key(name) && self.bindings.contains(name))
    }

    /// Whether a variable always has a value that is the term of a stored node.
    fn is_stored(&self, name: &str) -> bool {
        self.bindings.node(name).is_some() && !self.bindings.nullable.contains(name)
    }

    /// The rank of a term as the start of a path: the lower, the fewer nodes to start at.
    fn start_rank(&self, term: &SparqlTerm) -> u8 {
        if Self::term_name(term).is_none() {
            return 0;
        }
        match self.exists_value(term) {
            Some(name) if self.is_stored(&name) => 1,
            Some(name) if !self.bindings.nullable.contains(&name) => 2,
            Some(_) => 3,
            None if self.is_given(term) => 4,
            None => 5,
        }
    }

    /// `*`, `+` and `?`. The executor finds the nodes that are connected.
    fn process_closure(
        &mut self,
        subject: &SparqlTerm,
        path: &PropertyPathExpression,
        object: &SparqlTerm,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        use PropertyPathExpression as Path;

        let reflexive = Self::is_reflexive(path);
        let repeat = !matches!(path, Path::ZeroOrOne(_));
        let mut step = path;
        while let Path::ZeroOrMore(inner) | Path::OneOrMore(inner) | Path::ZeroOrOne(inner) = step {
            step = inner;
            if !repeat {
                break;
            }
        }
        self.add_term_variable(subject, bound_vars);
        self.add_term_variable(object, bound_vars);
        let constants = [subject, object].map(|term| Self::term_name(term).is_none());
        if reflexive && constants == [true, true] && subject == object {
            self.ensure_row(match_parts);
            return Ok(());
        }

        // Start at the end with fewer nodes.
        let backward = self.start_rank(object) < self.start_rank(subject);
        let (start, end) = if backward {
            (object, subject)
        } else {
            (subject, object)
        };
        let every = self.active_graph.as_ref().is_some_and(|graph| graph.every);
        let graph = self
            .active_graph
            .as_ref()
            .map(|graph| {
                graph.name.clone().ok_or_else(|| {
                    MapperError::MappingError(
                        "Property path in a GRAPH clause has no graph to match".into(),
                    )
                })
            })
            .transpose()?;
        let by_graph = graph.as_ref().is_some_and(|name| !name.starts_with('\''));
        let parameter = self.next_var("path");
        let mut place = format!("${parameter}");
        let mut sources = format!("${parameter}_starts");
        if let Some(name) = graph.as_ref().filter(|_| by_graph) {
            write!(place, "[{name}]").unwrap();
            write!(sources, "[{name}]").unwrap();
        }
        let mut graphs = self.path_graphs.clone();
        if let Some(name) = graph.as_ref().filter(|_| by_graph && !every) {
            if let Some(mut query) = self.repeatable_clauses(match_parts, where_parts) {
                self.add_copied_prologue(&mut query);
                write!(query, "\nRETURN DISTINCT {name}").unwrap();
                graphs = Some(query);
            }
        }
        let graphs = graphs.filter(|_| by_graph);
        let within = graphs.as_ref().map(|_| format!("${parameter}_graphs"));

        let is_constant = Self::term_name(start).is_none();
        // `EXISTS` replaces a variable by its value, which a path without a step connects to
        // itself even if it is not in the graph.
        let values = [start, end].map(|term| self.exists_value(term).filter(|_| reflexive));
        let detached = !is_constant
            && values.iter().any(Option::is_some)
            && !values.iter().flatten().any(|name| self.is_stored(name))
            && values
                .iter()
                .flatten()
                .any(|name| self.bindings.node(name).is_none());
        let mut detached_start = None;
        let starts = if is_constant {
            if by_graph {
                place = format!("coalesce({place}, ${parameter}_alone)");
            }
            let (node, condition) = self.constant_to_cypher(start)?;
            let condition = condition.unwrap_or_default();
            let label = if Self::is_indexed(start) {
                ":Resource"
            } else {
                ""
            };
            PathStarts::Constant(format!(
                "MATCH ({node}{label}) WHERE {condition} RETURN null, id({node})"
            ))
        } else {
            let given = self.is_given(start);
            let ids = (!given).then_some(sources.as_str());
            let is_unbound = values
                .iter()
                .flatten()
                .map(|name| self.exists_values[name].as_str())
                .collect::<Vec<_>>()
                .join(" AND ");
            let node = if detached {
                let placed = self.place_value(&values, match_parts, where_parts);
                detached_start.insert(placed).node.clone()
            } else {
                self.place_node(start, ids, match_parts, where_parts)?
            };
            place.push_str(&index_lookup(&node));
            if !is_unbound.is_empty() && !detached {
                place = format!(
                    "(coalesce({place}, []) + CASE WHEN {is_unbound} THEN [] ELSE [id({node})] END)"
                );
            }
            let before = if given {
                self.repeatable_clauses(match_parts, where_parts)
            } else {
                None
            };
            match before {
                Some(before) => PathStarts::Nodes(self.start_nodes(
                    Some((before, &node)),
                    graph.as_deref(),
                    within.as_deref(),
                )),
                None if reflexive => {
                    PathStarts::Nodes(self.start_nodes(None, graph.as_deref(), within.as_deref()))
                }
                None => PathStarts::Any,
            }
        };
        let scope = StepScope {
            backward,
            by_graph,
            graphs: graphs.as_deref().zip(within.as_deref()),
        };
        let (steps, mut paths) = self.path_steps(step, &scope, None)?;
        // Translate nested paths once, or the work doubles with each level.
        let steps_from = if starts == PathStarts::Any || !paths.is_empty() {
            None
        } else {
            let from = format!("${parameter}_from");
            Some(self.path_steps(step, &scope, Some(&from))?.0)
        };
        self.paths.append(&mut paths);
        self.paths.push(PathClosure {
            parameter,
            steps,
            steps_from,
            graphs,
            starts,
            repeat,
            reflexive,
            by_graph,
        });
        if let Some(value) = detached_start {
            self.place_value_ends(&value, [start, end], &place, match_parts, where_parts);
            Ok(())
        } else if is_constant && reflexive {
            self.place_term(start, end, &place, match_parts, where_parts)
        } else {
            self.place_node(end, Some(&place), match_parts, where_parts)
                .map(|_| ())
        }
    }

    /// Match the node of a value whose id is known, for a pattern that needs a node.
    /// FalkorDB 6.2.0 looks up an id in a subquery only for a node on its own.
    fn place_known(
        &mut self,
        term: &SparqlTerm,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
    ) {
        let Some(name) = Self::term_name(term) else {
            return;
        };
        let value = self.bindings.value_vars.get(&name);
        let id = value.and_then(|value| self.node_ids.get(value)).cloned();
        if let Some(id) = id.filter(|_| !self.bindings.nullable.contains(&name)) {
            self.flush_conditions(match_parts, where_parts);
            Self::separate(match_parts);
            let node = format!("`rdf:{}`", self.next_var("n"));
            match_parts.extend([
                PatternPart::Clause(format!("MATCH ({node}) WHERE id({node}) = {id}")),
                PatternPart::Clause("WITH *".into()),
            ]);
            self.bindings.value_vars.remove(&name);
            self.bindings.nodes.insert(name, node);
        }
    }

    /// Whether each statement shares a node with one before it.
    fn follow_each_other<'a>(mut triples: impl Iterator<Item = &'a TriplePattern>) -> bool {
        let ends = |triple: &TriplePattern| [&triple.subject, &triple.object].map(Self::term_name);
        let mut names: HashSet<_> = triples.next().map(ends).into_iter().flatten().collect();
        names.remove(&None);
        triples.all(|triple| {
            let ends = ends(triple);
            let is_connected = ends.iter().any(|name| names.contains(name));
            names.extend(ends.into_iter().filter(Option::is_some));
            is_connected
        })
    }

    /// Whether the names of the graphs that the current pattern is for are in the query.
    fn has_known_graphs(&self) -> bool {
        let scope = self.active_graph.as_ref();
        let name = scope.and_then(|scope| scope.name.as_ref());
        self.dataset.is_some() || name.is_some_and(|name| name.starts_with('\''))
    }

    /// Whether an earlier pattern or an index gives the subject or object of a statement.
    fn has_known_end(&self, triple: &TriplePattern) -> bool {
        [&triple.subject, &triple.object].into_iter().any(|term| {
            Self::is_indexed(term)
                || Self::term_name(term).is_some_and(|name| self.bindings.contains(&name))
        })
    }

    /// Whether the index on the `uri` of resources finds the node of this term. It has no long IRIs.
    fn is_indexed(term: &SparqlTerm) -> bool {
        matches!(term, SparqlTerm::NamedNode(node) if node.as_str().len() <= MAX_INDEXED_BYTES)
    }

    /// Match the node of an IRI on its own, before the statements with it.
    ///
    /// FalkorDB 6.2.0 uses an index only for a node with a label, and in a subquery it
    /// only scans for a node that no relationship is matched with. Without this, it
    /// reads all relationships.
    fn place_constant(
        &mut self,
        term: &SparqlTerm,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
    ) {
        let SparqlTerm::NamedNode(node) = term else {
            return;
        };
        if !Self::is_indexed(term) || self.constants.contains_key(node.as_str()) {
            return;
        }
        self.flush_conditions(match_parts, where_parts);
        Self::separate(match_parts);
        let var = self.next_var("n");
        let iri = escape_cypher_string(node.as_str());
        match_parts.extend([
            PatternPart::Clause(format!("MATCH ({var}:Resource) WHERE {var}.uri = '{iri}'")),
            PatternPart::Clause("WITH *".into()),
        ]);
        self.constants.insert(node.as_str().to_string(), var);
    }

    /// Match the node of a term, only among those of a list of ids if there is one.
    fn place_node(
        &mut self,
        term: &SparqlTerm,
        ids: Option<&str>,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
    ) -> Result<String, MapperError> {
        self.place_known(term, match_parts, where_parts);
        let earlier = Self::term_name(term).and_then(|name| self.bindings.node(&name).cloned());
        let (node, condition) = self.pattern_term_to_cypher(term)?;
        if earlier.as_ref() == Some(&node) {
            where_parts.extend(ids.map(|ids| format!("id({node}) IN {ids}")));
            return Ok(node);
        }
        self.flush_conditions(match_parts, where_parts);
        Self::separate(match_parts);
        if let Some(ids) = ids {
            let id = format!("`rdf:{}`", self.next_var("id"));
            match_parts.extend([
                PatternPart::Clause(format!("UNWIND {ids} AS {id}")),
                PatternPart::Clause("WITH *".into()),
                PatternPart::Clause(format!("MATCH ({node}) WHERE id({node}) = {id}")),
            ]);
        } else {
            match_parts.push(PatternPart::Clause(format!("MATCH ({node})")));
        }
        match_parts.push(PatternPart::Clause("WITH *".into()));
        where_parts.extend(condition);
        Ok(node)
    }

    /// End the clauses so far. FalkorDB 6.2.0 mixes up variables if a `MATCH` directly
    /// follows another that it shares no node with.
    fn separate(match_parts: &mut Vec<PatternPart>) {
        if !match_parts.is_empty() {
            match_parts.push(PatternPart::Clause("WITH *".into()));
        }
    }

    /// Bind the end of a path that starts at a constant and can have no step. The
    /// constant itself is an end, even if it is no node of the graph.
    fn place_term(
        &mut self,
        constant: &SparqlTerm,
        end: &SparqlTerm,
        ids: &str,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
    ) -> Result<(), MapperError> {
        let Some(name) = Self::term_name(end) else {
            // Another constant.
            self.place_node(end, Some(ids), match_parts, where_parts)?;
            return Ok(());
        };
        if self.bindings.node(&name).is_some() && !self.bindings.nullable.contains(&name) {
            self.place_node(end, Some(ids), match_parts, where_parts)?;
            return Ok(());
        }
        let constant = match constant {
            SparqlTerm::NamedNode(node) => Self::ground_term_map(&node.clone().into())?,
            SparqlTerm::Literal(literal) => Self::ground_term_map(&literal.clone().into())?,
            SparqlTerm::Triple(triple) => triple_term_map(triple)?,
            _ => {
                return Err(MapperError::MappingError(
                    "Unsupported term in a property path".into(),
                ))
            }
        };
        self.flush_conditions(match_parts, where_parts);
        Self::separate(match_parts);
        let id = format!("`rdf:{}`", self.next_var("id"));
        let node = format!("`rdf:{}`", self.next_var("n"));
        let term = format!("`rdf:{}`", self.next_var("term"));
        match_parts.extend([
            PatternPart::Clause(format!("UNWIND {ids} AS {id}")),
            PatternPart::Clause("WITH *".into()),
            PatternPart::Clause(format!("OPTIONAL MATCH ({node}) WHERE id({node}) = {id}")),
            PatternPart::Clause(format!(
                "WITH *, CASE WHEN {id} = {MISSING_NODE} THEN {constant} ELSE {} END AS {term}",
                node_term_map(&node)
            )),
        ]);
        if self.bindings.contains(&name) {
            where_parts.push(self.join_condition(&name, &term));
            self.adopt(&name, &term, match_parts, where_parts);
        } else {
            self.node_ids.insert(term.clone(), id);
            self.bindings.value_vars.insert(name, term);
        }
        Ok(())
    }

    /// Match the node of the first of two values, if it has one. A value that is not
    /// stored has none, and every node can be that of an unbound first variable.
    fn place_value(
        &mut self,
        values: &[Option<String>; 2],
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
    ) -> DetachedStart {
        self.flush_conditions(match_parts, where_parts);
        Self::separate(match_parts);
        let mut terms = Vec::with_capacity(2);
        let mut uri = None;
        for (i, name) in values.iter().enumerate() {
            let operand = name.as_ref().map(|name| self.binding_operand(name));
            if let (0, Some(Operand::Iri { value, .. })) = (i, &operand) {
                uri = Some(value.clone());
            }
            let term = operand.map_or_else(|| "null".into(), |operand| self.term(&operand));
            let alias = format!("`rdf:{}`", self.next_var("value"));
            terms.push((term, alias));
        }
        let node = format!("`rdf:{}`", self.next_var("n"));
        let start = terms[0].1.clone();
        let same = uri.map_or_else(
            || same_term(&node, &start),
            |uri| format!("{node}.uri = {uri}"),
        );
        let own = format!("`rdf:{}`", self.next_var("value"));
        // The pattern itself can bind a variable that has no value outside.
        let outer: Vec<_> = values
            .iter()
            .zip(&terms)
            .filter_map(|(name, (_, term))| {
                let is_unbound = &self.exists_values[name.as_ref()?];
                Some(format!("CASE WHEN {is_unbound} THEN null ELSE {term} END"))
            })
            .collect();
        let columns: Vec<_> = terms
            .iter()
            .map(|(term, alias)| format!("{term} AS {alias}"))
            .collect();
        match_parts.extend([
            PatternPart::Clause(format!("WITH *, {}", columns.join(", "))),
            PatternPart::Clause(format!("WITH *, coalesce({}) AS {own}", outer.join(", "))),
            PatternPart::Clause(format!(
                "OPTIONAL MATCH ({node}) WHERE ({start} IS NULL OR {same})"
            )),
            PatternPart::Clause("WITH *".into()),
        ]);
        DetachedStart { node, start, own }
    }

    /// Bind both ends of a path that starts at a value which may not be stored. The value
    /// itself is always an end. It can appear twice, which makes no difference in `EXISTS`.
    fn place_value_ends(
        &mut self,
        value: &DetachedStart,
        ends: [&SparqlTerm; 2],
        ids: &str,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
    ) {
        let DetachedStart { node, start, own } = value;
        let id = format!("`rdf:{}`", self.next_var("id"));
        let to = format!("`rdf:{}`", self.next_var("n"));
        let terms = [(); 2].map(|()| format!("`rdf:{}`", self.next_var("term")));
        match_parts.extend([
            PatternPart::Clause(format!(
                "UNWIND CASE WHEN {node} IS NULL THEN [] ELSE coalesce({ids}, []) END + \
                 CASE WHEN {own} IS NULL THEN [] \
                 WHEN {start} IS NULL OR {node} IS NULL THEN [{MISSING_NODE}] \
                 ELSE [id({node})] END AS {id}"
            )),
            PatternPart::Clause("WITH *".into()),
            PatternPart::Clause(format!("OPTIONAL MATCH ({to}) WHERE id({to}) = {id}")),
            PatternPart::Clause(format!(
                "WITH *, CASE WHEN {id} = {MISSING_NODE} THEN {own} \
                 ELSE coalesce({start}, {}) END AS {}, \
                 CASE WHEN {id} = {MISSING_NODE} THEN {own} ELSE {} END AS {}",
                node_term_map(node),
                terms[0],
                node_term_map(&to),
                terms[1]
            )),
        ]);
        for (end, term) in ends.into_iter().zip(terms) {
            let Some(name) = Self::term_name(end) else {
                continue;
            };
            if self.bindings.contains(&name) {
                where_parts.push(self.join_condition(&name, &term));
                self.adopt(&name, &term, match_parts, where_parts);
            } else {
                self.node_ids.insert(term.clone(), id.clone());
                self.bindings.value_vars.insert(name, term);
            }
        }
    }

    /// Add the prologue to a query for a part of the clauses, and keep it.
    fn add_copied_prologue(&mut self, query: &mut String) {
        let prologue = self.prologue.clone();
        self.add_prologue(query);
        self.prologue = prologue;
    }

    /// Query for the nodes of the active graph that a path can start at: those that a
    /// variable has after the clauses of `given`, or all. `within` is the list of graphs.
    fn start_nodes(
        &mut self,
        given: Option<(String, &str)>,
        graph: Option<&str>,
        within: Option<&str>,
    ) -> String {
        let fixed = graph.filter(|name| name.starts_with('\''));
        let mut query = String::new();
        let mut name = "null";
        // With the index, each given node would search the whole graph.
        let edge_graph = if given.is_some() {
            without_index("`rdf:edge`.graph")
        } else {
            "`rdf:edge`.graph".into()
        };
        let mut scope = fixed.map(|graph| format!(" WHERE {edge_graph} = {graph}"));
        let named = self.named_graphs();
        if let Some((before, node)) = given {
            query = before;
            self.add_copied_prologue(&mut query);
            let each = graph.filter(|_| fixed.is_none());
            write!(
                query,
                "\nWITH DISTINCT {} AS `rdf:start_graph`, {node} AS `rdf:start`\n",
                each.unwrap_or("null")
            )
            .unwrap();
            name = "`rdf:start_graph`";
            if each.is_some() {
                scope = Some(format!(" WHERE {edge_graph} = {name}"));
            }
        } else if graph.is_some() && fixed.is_none() {
            name = "`rdf:edge`.graph";
            scope = within.map(|graphs| format!(" WHERE {edge_graph} IN {graphs}"));
        }
        if let Some(named) = named.filter(|_| graph.is_some()) {
            // A graph that is not in the dataset has no starts.
            let condition = format!("{edge_graph} IN {named}");
            scope = Some(scope.map_or_else(
                || format!(" WHERE {condition}"),
                |scope| format!("{scope} AND {condition}"),
            ));
        }
        if name == "`rdf:start_graph`" && graph.is_none() && self.dataset.is_none() {
            // To follow relationships of all types to a node takes `FalkorDB` far longer than to
            // count them.
            let more = |degree: &str| {
                format!("{degree}(`rdf:start`) > {degree}(`rdf:start`, '{NAMED_STATEMENT_TYPE}')")
            };
            write!(
                query,
                "WHERE {} OR {}\nRETURN DISTINCT {name}, id(`rdf:start`)",
                more("outdegree"),
                more("indegree")
            )
            .unwrap();
            return query;
        }
        let edge = if graph.is_some() {
            format!(":`{NAMED_STATEMENT_TYPE}`")
        } else if let Some(dataset) = &self.dataset {
            scope = Some(format!(" WHERE {edge_graph} IN {}", dataset.default));
            format!(":`{NAMED_STATEMENT_TYPE}`")
        } else {
            scope = Some(format!(
                " WHERE type(`rdf:edge`) <> '{NAMED_STATEMENT_TYPE}'"
            ));
            String::new()
        };
        write!(
            query,
            "MATCH (`rdf:start`)-[`rdf:edge`{edge}]-(){}\nRETURN DISTINCT {name}, id(`rdf:start`)",
            scope.unwrap_or_default()
        )
        .unwrap();
        query
    }

    /// Query for the graph, start and end of each single step of a repeated path, or of
    /// those that start at one of the ids in `from`. Also returns the paths it depends on.
    fn path_steps(
        &mut self,
        step: &PropertyPathExpression,
        scope: &StepScope<'_>,
        from: Option<&str>,
    ) -> Result<(String, Vec<PathClosure>), MapperError> {
        use SparqlPattern as GP;
        let StepScope {
            backward, by_graph, ..
        } = *scope;
        let variable = SparqlVariable::new_unchecked;
        let (subject, object) = (variable("x").into(), variable("y").into());
        let mut pattern = match step {
            PropertyPathExpression::NamedNode(predicate) => GP::Bgp {
                patterns: vec![TriplePattern {
                    subject,
                    predicate: predicate.clone().into(),
                    object,
                }],
            },
            step => GP::Path {
                subject,
                path: step.clone(),
                object,
            },
        };
        if by_graph {
            pattern = GP::Graph {
                name: variable("graph").into(),
                inner: Box::new(pattern),
            };
        }
        let mut context = Self {
            var_counter: self.var_counter,
            enclosing: Some(String::new()),
            active_graph: self.active_graph.clone().filter(|_| !by_graph),
            path_graphs: scope.graphs.map(|(query, _)| query.to_string()),
            dataset: self.dataset.clone(),
            ..Self::default()
        };
        let ends = if backward { ["y", "x"] } else { ["x", "y"] };
        let mut body = PatternBody::default();
        if let Some(ids) = from {
            let start = SparqlTerm::Variable(variable(ends[0]));
            context.place_node(
                &start,
                Some(ids),
                &mut body.match_parts,
                &mut body.where_parts,
            )?;
        }
        context.process_pattern(
            &pattern,
            &mut body.match_parts,
            &mut body.where_parts,
            &mut body.bound_vars,
        )?;
        let graph = context.predicate_iri("graph");
        if let (Some(graph), Some((_, graphs))) = (&graph, scope.graphs) {
            // The relationships of the nodes in `from` are fewer than those of the graphs.
            let graph = from.map_or_else(|| graph.clone(), |_| without_index(graph));
            body.where_parts.push(format!("{graph} IN {graphs}"));
        }
        let mut query = context.render_body(&mut body, false);
        let [from, to] = ends.map(|name| context.bindings.node(name).cloned());
        let (Some(from), Some(to)) = (from, to) else {
            return Err(MapperError::MappingError(
                "Unsupported step in a property path".into(),
            ));
        };
        write!(
            query,
            "\nRETURN DISTINCT {}, id({from}), id({to})",
            graph.as_deref().unwrap_or("null")
        )
        .unwrap();
        context.add_prologue(&mut query);
        self.var_counter = context.var_counter;
        Ok((query, context.paths))
    }

    /// Remove the solutions that are compatible with one of `right` and share a bound
    /// variable with it.
    fn process_minus(
        &mut self,
        right: &SparqlPattern,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &HashSet<Variable>,
    ) -> Result<(), MapperError> {
        let visible: HashSet<_> = bound_vars.iter().map(|var| var.name.clone()).collect();
        let mut shared = Self::in_scope_variables(right);
        // A name that is bound outside, but not in this group, is another variable here.
        let hidden = shared
            .iter()
            .any(|name| self.bindings.contains(name) && !visible.contains(name));
        shared.retain(|name| visible.contains(name));
        // Solutions that share no variable are never removed.
        if shared.is_empty() {
            return Ok(());
        }
        let certain = certain_variables(right);
        let always_shared = shared
            .iter()
            .any(|name| certain.contains(name) && !self.bindings.nullable.contains(name));
        if always_shared && !hidden && self.can_correlate(right) {
            if let Some(found) = self.pattern_condition(right) {
                where_parts.push(format!("NOT {found}"));
                return Ok(());
            }
            let outer = self.bindings.clone();
            let before = self.clauses_so_far(match_parts, where_parts);
            let enclosing = std::mem::replace(&mut self.enclosing, before);
            let minus = self.translate_graph_pattern(right);
            self.enclosing = enclosing;
            self.bindings = outer;
            let found = self.hoist_exists(&mut minus?);
            self.flush_hoisted(match_parts, where_parts);
            where_parts.push(format!("NOT {found}"));
            return Ok(());
        }
        let names = Self::sorted(shared);
        let mut alone = self.start_alone(right, &names, match_parts, where_parts)?;
        let both_bound: Vec<_> = names
            .iter()
            .map(|name| {
                let inside = match self.binding_operand(name) {
                    Operand::Iri { value, .. } => value,
                    Operand::Term { path, .. } => path,
                    _ => "null".into(),
                };
                format!(
                    "({inside} IS NOT NULL AND {} IS NOT NULL)",
                    alone.outer_term(name)
                )
            })
            .collect();
        alone
            .body
            .where_parts
            .push(format!("({})", both_bound.join(" OR ")));
        let found = format!("`rdf:{}`", self.next_var("exists"));
        self.finish_alone(alone, &format!("count(*) > 0 AS {found}"), match_parts);
        where_parts.push(format!("NOT {found}"));
        Ok(())
    }

    /// Join the solutions so far with those of another group.
    fn process_joined(
        &mut self,
        pattern: &SparqlPattern,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        if self.can_correlate(pattern) {
            // The expressions of a group see only the variables of the group.
            let mut inner = self.substituted.clone();
            self.process_pattern(pattern, match_parts, where_parts, &mut inner)?;
            bound_vars.extend(inner);
            return Ok(());
        }
        self.join_alone(pattern, match_parts, where_parts, bound_vars)
    }

    /// The variables that `left` and `right` share, if it is better to evaluate the groups of
    /// `right` for the values of `left` than to compare all solutions of both.
    ///
    /// The groups for a value of a key are the same if only the statements with this value are
    /// matched. That is less work if no two solutions of `left` have the same keys, the nodes of
    /// these are known, and `right` has no other node to start at.
    fn shared_group_keys(
        &self,
        left: &SparqlPattern,
        right: &SparqlPattern,
    ) -> Option<Vec<String>> {
        if self.active_graph.is_some() || !self.exists_values.is_empty() {
            return None;
        }
        // A condition for the solutions of `left` can already be there.
        let left = match left {
            SparqlPattern::Filter { inner, .. } => inner,
            left => left,
        };
        let (_, left_keys) = joins::groups(left)?;
        let (inner, right_keys) = joins::groups(right)?;
        let shared: HashSet<_> = Self::in_scope_variables(right)
            .into_iter()
            .filter(|name| self.bindings.contains(name))
            .collect();
        let nodes = joins::nodes_of_open_statements(inner)?;
        // A repeated path in an `EXISTS` needs clauses that work without the solutions of `left`
        // to find its start nodes.
        let mut in_exists = HashSet::new();
        for expr in joins::group_expressions(right) {
            Self::exists_variables(expr, &mut in_exists);
        }
        if !in_exists.is_empty() {
            return None;
        }
        let is_key = |name: &String| {
            right_keys.iter().any(|key| key.as_str() == name)
                && nodes.contains(name)
                && !self.bindings.nullable.contains(name)
                && self.node_id(name).is_some()
        };
        let is_unique = left_keys.iter().all(|key| shared.contains(key.as_str()));
        (is_unique && !shared.is_empty() && shared.iter().all(is_key)).then(|| Self::sorted(shared))
    }

    /// Join the solutions so far with the groups of a nested query for their values of `keys`.
    fn join_by_keys(
        &mut self,
        pattern: &SparqlPattern,
        keys: &[String],
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        self.flush_conditions(match_parts, where_parts);
        let outer = std::mem::take(&mut self.bindings);
        for key in keys {
            if let Some(node) = outer.nodes.get(key) {
                self.bindings.nodes.insert(key.clone(), node.clone());
            } else if let Some(value) = outer.value_vars.get(key) {
                self.bindings.value_vars.insert(key.clone(), value.clone());
            }
        }
        // The nested query cannot see other variables, and it depends on the clauses so far.
        let mut inner_vars = HashSet::new();
        let enclosing = self.enclosing.take();
        self.has_keys = true;
        let result = self.process_pattern(pattern, match_parts, where_parts, &mut inner_vars);
        self.has_keys = false;
        self.enclosing = enclosing;
        result?;
        bound_vars.extend(inner_vars);
        self.flush_conditions(match_parts, where_parts);
        let inner = std::mem::replace(&mut self.bindings, outer);
        // The keys have the same values, and a nested query only has values.
        for (name, value) in inner.value_vars {
            if !keys.contains(&name) {
                if inner.nullable.contains(&name) {
                    self.bindings.nullable.insert(name.clone());
                }
                self.bindings.value_vars.insert(name, value);
            }
        }
        Ok(())
    }

    /// Join the solutions so far with those of a pattern that is evaluated on its own.
    fn join_alone(
        &mut self,
        pattern: &SparqlPattern,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        let shared = Self::in_scope_variables(pattern)
            .into_iter()
            .filter(|name| self.bindings.contains(name))
            .collect();
        let shared = Self::sorted(shared);
        let mut alone = self.start_alone(pattern, &shared, match_parts, where_parts)?;
        self.adopt_outer(&mut alone, &shared);
        let row = self.collect_alone(alone, false, bound_vars, match_parts, where_parts);
        let certain = certain_variables(pattern);
        for name in Self::in_scope_variables(pattern) {
            if self.bindings.value_vars.get(&name) == Some(&format!("{row}.`{name}`"))
                && certain.contains(&name)
            {
                self.bindings.nullable.remove(&name);
            }
        }
        Ok(())
    }

    /// Bind the variables of a nested query to the fields of a solution map.
    fn bind_solutions(
        &mut self,
        row: &str,
        pattern: &SparqlPattern,
        names: Vec<String>,
        bound_vars: &mut HashSet<Variable>,
    ) {
        self.bindings = Bindings::default();
        self.bind_solution_map(row, &names);
        let certain = certain_variables(pattern);
        self.bindings.nullable = names
            .iter()
            .filter(|name| !certain.contains(*name))
            .cloned()
            .collect();
        bound_vars.extend(names.into_iter().map(Variable::new));
    }

    /// A `UNION` inside another pattern. Each branch joins with the solutions so far.
    fn process_union(
        &mut self,
        pattern: &SparqlPattern,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        self.flush_conditions(match_parts, where_parts);
        self.ensure_row(match_parts);
        let outer = self.bindings.clone();
        let in_scope = Self::in_scope_variables(pattern);
        let mut branches = Vec::new();
        Self::flatten_union(pattern, &mut branches);
        // The parts of a path sequence meet in a blank node.
        let path_ends = branches.iter().flat_map(|branch| match branch {
            SparqlPattern::Path {
                subject, object, ..
            } => [Self::term_name(subject), Self::term_name(object)],
            _ => [None, None],
        });
        let names = Self::sorted(
            in_scope
                .iter()
                .cloned()
                .chain(path_ends.flatten())
                .filter(|name| !outer.contains(name) || outer.nullable.contains(name))
                .collect(),
        );
        let mut parts = Vec::with_capacity(branches.len());
        let before = self.clauses_so_far(match_parts, where_parts);
        let enclosing = std::mem::replace(&mut self.enclosing, before);
        for branch in branches {
            self.bindings = outer.clone();
            let mut body = PatternBody::default();
            self.process_joined(
                branch,
                &mut body.match_parts,
                &mut body.where_parts,
                &mut body.bound_vars,
            )?;
            let query = self.render_body(&mut body, true);
            let map = self.solution_map(&names);
            parts.push((query, map, std::mem::take(&mut self.bindings)));
        }
        self.enclosing = enclosing;

        // A variable that is a node in each branch stays one, so that later statements
        // can start from it.
        let nodes: Vec<_> = names
            .iter()
            .filter(|name| {
                parts
                    .iter()
                    .all(|(_, _, bindings)| bindings.nodes.contains_key(*name))
            })
            .map(|name| (name.clone(), format!("`rdf:{}`", self.next_var("n"))))
            .collect();
        let row = format!("`rdf:{}`", self.next_var("row"));
        let mut nullable = HashSet::new();
        let queries: Vec<_> = parts
            .into_iter()
            .map(|(query, map, bindings)| {
                let mut columns = vec![format!("{map} AS {row}")];
                columns.extend(
                    nodes
                        .iter()
                        .map(|(name, alias)| format!("{} AS {alias}", bindings.nodes[name])),
                );
                nullable.extend(
                    names
                        .iter()
                        .filter(|name| {
                            !bindings.contains(name) || bindings.nullable.contains(*name)
                        })
                        .cloned(),
                );
                format!("WITH *\n{query}\nRETURN {}", columns.join(", "))
            })
            .collect();
        match_parts.push(PatternPart::Clause(format!(
            "CALL {{ {} }}",
            queries.join("\nUNION ALL\n")
        )));
        match_parts.push(PatternPart::Clause("WITH *".into()));
        self.bindings = outer;
        for name in &names {
            self.bindings.remove(name);
        }
        self.bind_solution_map(&row, &names);
        for (name, alias) in nodes {
            self.bindings.value_vars.remove(&name);
            self.bindings.nodes.insert(name, alias);
        }
        self.bindings.nullable.extend(nullable);
        bound_vars.extend(in_scope.into_iter().map(Variable::new));
        Ok(())
    }

    /// A `SELECT` inside another pattern.
    fn process_nested_select(
        &mut self,
        pattern: &SparqlPattern,
        match_parts: &mut Vec<PatternPart>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        use SparqlPattern as GP;
        let mut inner = pattern;
        let mut slice = None;
        let mut distinct = false;
        let mut order: &[spargebra::algebra::OrderExpression] = &[];
        if let GP::Slice {
            inner: sliced,
            start,
            length,
        } = inner
        {
            slice = Some((*start, *length));
            inner = sliced;
        }
        if let GP::Distinct { inner: all } = inner {
            distinct = true;
            inner = all;
        } else if let GP::Reduced { inner: all } = inner {
            inner = all;
        }
        let names = Self::sorted(Self::in_scope_variables(inner));
        if let GP::Project { inner: all, .. } = inner {
            inner = all;
        }
        if let GP::OrderBy {
            inner: ordered,
            expression,
        } = inner
        {
            // Without a slice, the order of a nested query has no effect.
            if slice.is_some() {
                order = expression;
            }
            inner = ordered;
        }

        let mut body = self.translate_graph_pattern(inner)?;
        self.set_scope(&body.bound_vars);
        self.start_solution(inner);
        let mut keys = Vec::with_capacity(order.len());
        let mut directions = Vec::with_capacity(order.len());
        self.before_exists = self.clauses_so_far(&body.match_parts, &body.where_parts);
        for (i, condition) in order.iter().enumerate() {
            use spargebra::algebra::OrderExpression as OE;
            let (expression, direction) = match condition {
                OE::Asc(expression) => (expression, ""),
                OE::Desc(expression) => (expression, " DESC"),
            };
            let name = format!("`{ORDER_COLUMN_PREFIX}{i}`");
            keys.push(format!("{} AS {name}", self.order_key(expression)?));
            directions.push(format!("{name} IS NOT NULL{direction}, {name}{direction}"));
        }
        self.before_exists = None;
        self.flush_hoisted(&mut body.match_parts, &mut body.where_parts);
        let mut map = self.solution_map(&names);
        let row = format!("`rdf:{}`", self.next_var("row"));
        // Keep the ids of nodes, so that later patterns do not search for their terms. A term
        // is always the same node, so this makes no more solutions distinct. An unbound
        // variable has the id null.
        let mut with_id = Vec::new();
        map.truncate(map.len() - 1);
        for name in &names {
            if let Some(id) = self.node_id(name) {
                write!(map, ", `rdf:id:{name}`: {id}").unwrap();
                with_id.push(name.clone());
            }
        }
        map.push('}');
        let mut query = self.render_body(&mut body, true);
        if let Some((start, length)) = slice {
            let distinct_rows = if distinct && keys.is_empty() {
                "DISTINCT "
            } else {
                ""
            };
            let columns = [vec![format!("{map} AS {row}")], keys.clone()].concat();
            write!(query, "\nWITH {distinct_rows}{}", columns.join(", ")).unwrap();
            let order_by = format!("\nORDER BY {}", directions.join(", "));
            if !keys.is_empty() {
                query.push_str(&order_by);
                if distinct {
                    // Each solution takes the place of its first occurrence.
                    let names: Vec<_> = (0..keys.len())
                        .map(|i| format!("`{ORDER_COLUMN_PREFIX}{i}`"))
                        .collect();
                    let first: Vec<_> = names
                        .iter()
                        .enumerate()
                        .map(|(i, name)| format!("`rdf:keys`[{i}] AS {name}"))
                        .collect();
                    write!(
                        query,
                        "\nWITH {row}, collect([{}])[0] AS `rdf:keys`\nWITH {row}, {}{order_by}",
                        names.join(", "),
                        first.join(", ")
                    )
                    .unwrap();
                }
            }
            if start > 0 {
                write!(query, "\nSKIP {start}").unwrap();
            }
            if let Some(length) = length {
                write!(query, "\nLIMIT {length}").unwrap();
            }
            write!(query, "\nRETURN {row}").unwrap();
        } else {
            let distinct = if distinct { "DISTINCT " } else { "" };
            write!(query, "\nRETURN {distinct}{map} AS {row}").unwrap();
        }
        match_parts.push(PatternPart::Clause(format!("CALL {{ WITH *\n{query} }}")));
        match_parts.push(PatternPart::Clause("WITH *".into()));
        self.bind_solutions(&row, pattern, names, bound_vars);
        self.keep_node_ids(&row, with_id);
        Ok(())
    }

    /// The id of the node that a variable is the term of, if it is known.
    fn node_id(&self, name: &str) -> Option<String> {
        if let Some(node) = self.bindings.node(name) {
            return Some(format!("id({node})"));
        }
        let value = self.bindings.value_vars.get(name)?;
        self.node_ids.get(value).cloned()
    }

    /// Remember that these variables have their node ids in the map of a solution.
    fn keep_node_ids(&mut self, row: &str, names: Vec<String>) {
        for name in names {
            self.node_ids
                .insert(format!("{row}.`{name}`"), format!("{row}.`rdf:id:{name}`"));
        }
    }

    /// `GROUP BY` with its aggregates. Without a variable, all solutions are one group.
    fn process_group(
        &mut self,
        inner: &SparqlPattern,
        variables: &[SparqlVariable],
        aggregates: &[(SparqlVariable, spargebra::algebra::AggregateExpression)],
        match_parts: &mut Vec<PatternPart>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        let mut body = self.translate_graph_pattern(inner)?;
        self.set_scope(&body.bound_vars);
        self.start_solution(inner);
        let mut names: Vec<String> = Vec::new();
        let mut values = Vec::new();
        let mut columns = Vec::new();
        let mut fields = vec!["_: 0".to_string()];
        let mut with_id = Vec::new();
        for variable in variables {
            let name = variable.as_str().to_string();
            if names.contains(&name) {
                continue;
            }
            let operand = self.variable_operand(&name);
            let term = self.term(&operand);
            let key = format!("`rdf:{}`", self.next_var("key"));
            fields.push(format!("`{name}`: {key}"));
            values.push(format!("{term} AS {key}"));
            columns.push(key);
            // All rows of a group have the same node, as in `process_nested_select`.
            if let Some(id) = self.node_id(&name) {
                let alias = format!("`rdf:{}`", self.next_var("id"));
                values.push(format!("{id} AS {alias}"));
                columns.push(format!("min({alias}) AS {alias}"));
                fields.push(format!("`rdf:id:{name}`: {alias}"));
                with_id.push(name.clone());
            }
            names.push(name);
        }
        // Blank nodes, and the names for triple terms with variables, are no part of a solution.
        let solution = body.bound_vars.iter().map(|var| var.name.clone());
        let solution = Self::sorted(solution.filter(|name| !name.starts_with("_:")).collect());
        self.before_exists = self.clauses_so_far(&body.match_parts, &body.where_parts);
        for (variable, aggregate) in aggregates {
            let value = format!("`rdf:{}`", self.next_var("value"));
            let result = format!("`rdf:{}`", self.next_var("result"));
            let aggregate = self.aggregate(aggregate, &value, &result, &solution)?;
            values.push(format!("{} AS {value}", aggregate.value));
            columns.push(format!("{} AS {result}", aggregate.column));
            fields.push(format!("`{}`: {}", variable.as_str(), aggregate.term));
            names.push(variable.as_str().to_string());
        }
        self.before_exists = None;
        self.flush_hoisted(&mut body.match_parts, &mut body.where_parts);
        let mut query = self.render_body(&mut body, true);
        // Without an aggregate, count to have one row even if there is no solution.
        values.push("0 AS `rdf:row`".into());
        columns.push("count(*) AS `rdf:size`".into());
        let row = format!("`rdf:{}`", self.next_var("row"));
        write!(
            query,
            "\nWITH {}\nWITH {}\nRETURN {{{}}} AS {row}",
            values.join(", "),
            columns.join(", "),
            fields.join(", ")
        )
        .unwrap();
        match_parts.push(PatternPart::Clause(format!("CALL {{ WITH *\n{query} }}")));
        match_parts.push(PatternPart::Clause("WITH *".into()));
        let certain = certain_variables(inner);
        self.bindings = Bindings::default();
        self.bind_solution_map(&row, &names);
        self.keep_node_ids(&row, with_id);
        self.bindings.nullable = names
            .iter()
            .filter(|name| !certain.contains(*name))
            .cloned()
            .collect();
        bound_vars.extend(names.into_iter().map(Variable::new));
        Ok(())
    }

    fn sorted(names: HashSet<String>) -> Vec<String> {
        let mut names: Vec<_> = names.into_iter().collect();
        names.sort();
        names
    }

    fn in_scope_variables(pattern: &SparqlPattern) -> HashSet<String> {
        let mut names = HashSet::new();
        pattern.on_in_scope_variable(|variable| {
            names.insert(variable.as_str().to_string());
        });
        names
    }

    /// Whether a pattern has the same solutions if its variables start with the values
    /// they have outside. That is so unless an expression, an `OPTIONAL` or a `MINUS`
    /// inside it can see that a variable is unbound.
    fn can_correlate(&self, pattern: &SparqlPattern) -> bool {
        use SparqlPattern as GP;
        let bound_by = |names: HashSet<String>, inner: &SparqlPattern| {
            let mut names = names
                .into_iter()
                .filter(|name| self.bindings.contains(name))
                .peekable();
            names.peek().is_none() || {
                let certain = certain_variables(inner);
                names.all(|name| certain.contains(&name))
            }
        };
        match pattern {
            GP::Join { left, right } => self.can_correlate(left) && self.can_correlate(right),
            GP::Graph { inner, .. } => self.can_correlate(inner),
            GP::Filter { inner, expr }
            | GP::Extend {
                inner,
                expression: expr,
                ..
            } => {
                let mut names = Self::in_scope_variables(inner);
                Self::exists_variables(expr, &mut names);
                bound_by(names, inner) && self.can_correlate(inner)
            }
            GP::LeftJoin {
                left,
                right,
                expression,
            } => {
                let mut names = Self::in_scope_variables(pattern);
                if let Some(expr) = expression {
                    Self::exists_variables(expr, &mut names);
                }
                Self::nested_variables(right, &mut names);
                bound_by(names, left) && self.can_correlate(left)
            }
            GP::Minus { left, .. } => {
                bound_by(Self::in_scope_variables(left), left) && self.can_correlate(left)
            }
            GP::Group { .. }
            | GP::OrderBy { .. }
            | GP::Distinct { .. }
            | GP::Reduced { .. }
            | GP::Project { .. }
            | GP::Slice { .. } => false,
            _ => true,
        }
    }

    /// Add the variables of a pattern, including those that are only in its `EXISTS`
    /// and `MINUS` patterns.
    fn nested_variables(pattern: &SparqlPattern, names: &mut HashSet<String>) {
        use SparqlPattern as GP;
        names.extend(Self::in_scope_variables(pattern));
        match pattern {
            GP::Join { left, right } | GP::Minus { left, right } | GP::Union { left, right } => {
                Self::nested_variables(left, names);
                Self::nested_variables(right, names);
            }
            GP::LeftJoin {
                left,
                right,
                expression,
            } => {
                Self::nested_variables(left, names);
                Self::nested_variables(right, names);
                if let Some(expr) = expression {
                    Self::exists_variables(expr, names);
                }
            }
            GP::Filter { inner, expr }
            | GP::Extend {
                inner,
                expression: expr,
                ..
            } => {
                Self::nested_variables(inner, names);
                Self::exists_variables(expr, names);
            }
            GP::Graph { inner, .. } => Self::nested_variables(inner, names),
            _ => {}
        }
    }

    /// Add the variables of the `EXISTS` patterns in an expression.
    fn exists_variables(expr: &SparqlExpression, names: &mut HashSet<String>) {
        use SparqlExpression as E;
        match expr {
            E::Exists(pattern) => Self::nested_variables(pattern, names),
            E::NamedNode(_) | E::Literal(_) | E::Variable(_) | E::Bound(_) => {}
            E::Or(a, b)
            | E::And(a, b)
            | E::Equal(a, b)
            | E::SameTerm(a, b)
            | E::Greater(a, b)
            | E::GreaterOrEqual(a, b)
            | E::Less(a, b)
            | E::LessOrEqual(a, b)
            | E::Add(a, b)
            | E::Subtract(a, b)
            | E::Multiply(a, b)
            | E::Divide(a, b) => {
                Self::exists_variables(a, names);
                Self::exists_variables(b, names);
            }
            E::UnaryPlus(a) | E::UnaryMinus(a) | E::Not(a) => Self::exists_variables(a, names),
            E::If(a, b, c) => {
                for part in [a, b, c] {
                    Self::exists_variables(part, names);
                }
            }
            E::In(needle, list) => {
                Self::exists_variables(needle, names);
                for item in list {
                    Self::exists_variables(item, names);
                }
            }
            E::Coalesce(list) | E::FunctionCall(_, list) => {
                for item in list {
                    Self::exists_variables(item, names);
                }
            }
        }
    }

    /// Translate a pattern that must not see the values its variables have outside, and
    /// keep the solutions compatible with the values of `names`. Until `finish_alone`
    /// the bindings are those of the pattern.
    fn start_alone(
        &mut self,
        pattern: &SparqlPattern,
        names: &[String],
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
    ) -> Result<Alone, MapperError> {
        self.flush_conditions(match_parts, where_parts);
        self.ensure_row(match_parts);
        let row = format!("`rdf:{}`", self.next_var("outer"));
        let mut columns = vec![format!("{} AS {row}", self.solution_map(names))];
        let graph = self.active_graph.clone();
        let same_for_each_row = graph.as_ref().is_none_or(|graph| {
            graph.variable.is_none()
                && graph
                    .name
                    .as_ref()
                    .is_some_and(|name| name.starts_with('\''))
        });
        if let Some(scope) = self.active_graph.as_mut().filter(|_| !same_for_each_row) {
            if let Some(name) = scope.name.take() {
                let alias = format!("`rdf:{}`", self.next_var("graph"));
                columns.push(format!("{name} AS {alias}"));
                if let Some(scope) = self.active_graph.as_mut() {
                    scope.name = Some(alias);
                }
            }
        }
        match_parts.push(PatternPart::Clause(format!(
            "WITH *, {}",
            columns.join(", ")
        )));
        let bindings = std::mem::take(&mut self.bindings);
        let alone = same_for_each_row.then(String::new);
        let enclosing = std::mem::replace(&mut self.enclosing, alone);
        let values = std::mem::take(&mut self.exists_values);
        let mut body = self.translate_graph_pattern(pattern)?;
        self.exists_values = values;
        self.enclosing = enclosing;
        if same_for_each_row {
            body = self.evaluate_first(pattern, body);
        }
        let mut alone = Alone {
            body,
            row,
            bindings,
            graph,
        };
        for name in names {
            if self.bindings.contains(name) {
                let condition = self.join_condition(name, &alone.outer_term(name));
                alone.body.where_parts.push(condition);
            }
        }
        // FalkorDB 6.2.0 loses the variables of a MATCH if a condition on it uses only
        // the imported ones, so later conditions follow a WITH.
        alone
            .body
            .match_parts
            .push(PatternPart::Clause("WITH *".into()));
        if !alone.body.where_parts.is_empty() {
            let conditions = std::mem::take(&mut alone.body.where_parts);
            alone.body.match_parts.push(PatternPart::Where(conditions));
        }
        alone
            .body
            .match_parts
            .push(PatternPart::Clause("WITH *".into()));
        Ok(alone)
    }

    /// Collect the solutions of a pattern at the start of the query, and return a body
    /// that reads them.
    fn evaluate_first(&mut self, pattern: &SparqlPattern, body: PatternBody) -> PatternBody {
        let mut body = body;
        let names = Self::sorted(body.bound_vars.iter().map(|var| var.name.clone()).collect());
        let map = self.solution_map(&names);
        let query = self.render_body(&mut body, true);
        let unit = self.next_var("unit");
        let rows = format!("`rdf:{}`", self.next_var("rows"));
        self.prologue.push(format!(
            "CALL {{ WITH *\nUNWIND [0] AS `rdf:{unit}`\nWITH *\n{query}\n\
             RETURN collect({map}) AS {rows} }}\nWITH *\n"
        ));
        let row = format!("`rdf:{}`", self.next_var("row"));
        let mut read = PatternBody::default();
        read.match_parts
            .push(PatternPart::Clause(format!("UNWIND {rows} AS {row}")));
        read.match_parts.push(PatternPart::Clause("WITH *".into()));
        self.bind_solutions(&row, pattern, names, &mut read.bound_vars);
        read
    }

    /// Put the subqueries that are evaluated once before the rest of a query.
    fn add_prologue(&mut self, cypher: &mut String) {
        if !self.prologue.is_empty() {
            let unit = self.next_var("unit");
            let first = std::mem::take(&mut self.prologue).concat();
            cypher.insert_str(0, &format!("UNWIND [0] AS `rdf:{unit}`\nWITH *\n{first}"));
        }
    }

    /// Give variables that a pattern left unbound the value they have outside.
    fn adopt_outer(&mut self, alone: &mut Alone, names: &[String]) {
        for name in names {
            let term = alone.outer_term(name);
            if self.bindings.contains(name) {
                self.adopt(
                    name,
                    &term,
                    &mut alone.body.match_parts,
                    &mut alone.body.where_parts,
                );
            } else {
                self.bindings.value_vars.insert(name.clone(), term);
                if alone.bindings.nullable.contains(name) {
                    self.bindings.nullable.insert(name.clone());
                }
            }
        }
    }

    /// Run the pattern for each row and return `result`, with the outer bindings again.
    fn finish_alone(&mut self, alone: Alone, result: &str, match_parts: &mut Vec<PatternPart>) {
        let mut alone = alone;
        let query = self.render_body(&mut alone.body, true);
        self.bindings = alone.bindings;
        self.active_graph = alone.graph;
        match_parts.push(PatternPart::Clause("WITH *".into()));
        // FalkorDB 6.2.0 can evaluate conditions in a subquery on the wrong variables if
        // it imports only some of the outer ones, so import all. Without the UNWIND, it
        // can move a condition before the MATCH that binds its variables.
        let unit = self.next_var("unit");
        match_parts.push(PatternPart::Clause(format!(
            "CALL {{ WITH *\nUNWIND [0] AS `rdf:{unit}`\nWITH *\n{query}\nRETURN {result} }}"
        )));
        match_parts.push(PatternPart::Clause("WITH *".into()));
    }

    /// Continue with each solution of a pattern, and if `optional` with an unbound one
    /// if there is none. Returns the variable that holds a solution.
    fn collect_alone(
        &mut self,
        alone: Alone,
        optional: bool,
        bound_vars: &mut HashSet<Variable>,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
    ) -> String {
        let names = Self::sorted(
            alone
                .body
                .bound_vars
                .iter()
                .map(|var| var.name.clone())
                .collect(),
        );
        bound_vars.extend(alone.body.bound_vars.iter().cloned());
        let map = self.solution_map(&names);
        let rows = format!("`rdf:{}`", self.next_var("rows"));
        self.finish_alone(alone, &format!("collect({map}) AS {rows}"), match_parts);
        self.unwind_rows(&rows, &names, optional, match_parts, where_parts)
    }

    /// Continue with each solution map of a list and bind its variables.
    fn unwind_rows(
        &mut self,
        rows: &str,
        names: &[String],
        optional: bool,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
    ) -> String {
        let row = format!("`rdf:{}`", self.next_var("row"));
        match_parts.push(PatternPart::Clause(if optional {
            format!("UNWIND CASE WHEN size({rows}) = 0 THEN [null] ELSE {rows} END AS {row}")
        } else {
            format!("UNWIND {rows} AS {row}")
        }));
        match_parts.push(PatternPart::Clause("WITH *".into()));
        let (known, new): (Vec<_>, Vec<_>) = names
            .iter()
            .cloned()
            .partition(|name| self.bindings.contains(name));
        self.bind_solution_map(&row, &new);
        self.bindings.nullable.extend(new);
        for name in known {
            self.adopt(&name, &format!("{row}.`{name}`"), match_parts, where_parts);
        }
        row
    }

    /// Match a pattern against one named graph, or against each of them for a variable.
    fn process_graph(
        &mut self,
        name: &spargebra::term::NamedNodePattern,
        inner: &SparqlPattern,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        use spargebra::term::NamedNodePattern as NNP;

        let scope = match name {
            NNP::NamedNode(node) => ActiveGraph {
                variable: None,
                name: Some(format!("'{}'", escape_cypher_literal(node.as_str()))),
                every: false,
            },
            NNP::Variable(variable) => ActiveGraph {
                variable: Some(variable.as_str().to_string()),
                name: None,
                every: !self.bindings.contains(variable.as_str())
                    && !Self::starts_with_statement(inner),
            },
        };
        if let NNP::Variable(variable) = name {
            let mut names = HashSet::new();
            Self::nested_variables(inner, &mut names);
            if !matches!(inner, SparqlPattern::Bgp { .. }) && names.contains(variable.as_str()) {
                return self.process_named_graphs(
                    variable.as_str(),
                    inner,
                    match_parts,
                    where_parts,
                    bound_vars,
                );
            }
        }
        let outer = self.active_graph.replace(scope.clone());
        if !Self::starts_with_statement(inner) {
            // Nothing in the pattern restricts the graph, so take each stored graph once.
            let graph = self.enumerate_graphs(scope.name, match_parts);
            self.bind_graph_name(&graph, false, where_parts);
        }
        let result = self.process_pattern(inner, match_parts, where_parts, bound_vars);
        self.active_graph = outer;
        if let NNP::Variable(variable) = name {
            bound_vars.insert(Variable::from(variable.clone()));
        }
        result
    }

    /// The list of the named graphs that `GRAPH` can use, or `None` for all of them.
    fn named_graphs(&self) -> Option<String> {
        self.dataset.as_ref()?.named.clone()
    }

    /// Continue with each stored graph, or with the one of the given name if it exists.
    fn enumerate_graphs(
        &mut self,
        name: Option<String>,
        match_parts: &mut Vec<PatternPart>,
    ) -> String {
        let graph = format!("`rdf:{}`", self.next_var("graph"));
        // One statement shows that a graph exists.
        let (filter, distinct, limit) = name.map_or_else(
            || (String::new(), "DISTINCT ", ""),
            |name| (format!(" {{graph: {name}}}"), "", " LIMIT 1"),
        );
        let named = self
            .named_graphs()
            .map_or_else(String::new, |named| format!("WHERE edge.graph IN {named} "));
        match_parts.push(PatternPart::Clause(format!(
            "CALL {{ MATCH ()-[edge:`{NAMED_STATEMENT_TYPE}`{filter}]->() \
             {named}RETURN {distinct}edge.graph AS {graph}{limit} }}"
        )));
        match_parts.push(PatternPart::Clause("WITH *".into()));
        graph
    }

    /// `GRAPH ?g` with a pattern that uses `?g` itself. The variable gets the name of the
    /// graph only after the pattern was evaluated for that graph.
    fn process_named_graphs(
        &mut self,
        variable: &str,
        inner: &SparqlPattern,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        self.flush_conditions(match_parts, where_parts);
        let graph = self.enumerate_graphs(None, match_parts);
        let term = format!("`rdf:{}`", self.next_var("graph"));
        match_parts.push(PatternPart::Clause(format!(
            "WITH *, {{uri: {graph}, isBlank: {graph} STARTS WITH '_:'}} AS {term}"
        )));
        let given = self.bindings.contains(variable);
        if given {
            // Leave out other graphs early.
            where_parts.push(self.join_condition(variable, &term));
        }
        let outer = self.active_graph.replace(ActiveGraph {
            variable: None,
            name: Some(graph.clone()),
            every: !given,
        });
        let result = self.process_pattern(inner, match_parts, where_parts, bound_vars);
        self.active_graph = outer;
        result?;
        if self.bindings.contains(variable) {
            self.flush_conditions(match_parts, where_parts);
            match_parts.push(PatternPart::Clause("WITH *".into()));
            where_parts.push(self.join_condition(variable, &term));
            self.adopt(variable, &term, match_parts, where_parts);
            self.bindings.nullable.remove(variable);
        } else {
            self.bindings
                .predicate_iris
                .insert(variable.to_string(), graph);
            self.bindings.graph_names.insert(variable.to_string());
        }
        bound_vars.insert(Variable::new(variable));
        Ok(())
    }

    /// Whether the first thing translated for a pattern is a statement that has to match.
    fn starts_with_statement(pattern: &SparqlPattern) -> bool {
        use SparqlPattern as GP;
        match pattern {
            GP::Bgp { patterns } => !patterns.is_empty(),
            GP::Join { left, right } => match left.as_ref() {
                GP::Bgp { patterns } if patterns.is_empty() => Self::starts_with_statement(right),
                GP::Values { .. } => {
                    matches!(right.as_ref(), GP::Bgp { patterns } if !patterns.is_empty())
                }
                left => Self::starts_with_statement(left),
            },
            GP::LeftJoin { left, .. } | GP::Minus { left, .. } => Self::starts_with_statement(left),
            GP::Filter { inner, .. } | GP::Extend { inner, .. } => {
                Self::starts_with_statement(inner)
            }
            _ => false,
        }
    }

    /// Give the active `GRAPH ?g` its graph name and join it with an earlier binding of `?g`.
    fn bind_graph_name(&mut self, graph: &str, in_statement: bool, conditions: &mut Vec<String>) {
        let Some(scope) = self.active_graph.as_mut() else {
            return;
        };
        let Some(variable) = scope.variable.clone() else {
            return;
        };
        scope.name = Some(graph.to_string());
        if let Some(prior) = self.predicate_iri(&variable) {
            let [left, right] = [graph, &prior].map(without_index);
            conditions.push(format!("({prior} IS NULL OR {left} = {right})"));
            self.bindings
                .predicate_iris
                .insert(variable.clone(), format!("coalesce({prior}, {graph})"));
            self.bindings.graph_names.insert(variable);
            return;
        }
        let (prior, term) = if let Some(term) = self.bindings.value_vars.get(&variable) {
            (term.clone(), term.clone())
        } else if let Some(node) = self.bindings.node(&variable).cloned() {
            if self.bindings.nullable.contains(&variable) {
                self.bindings.nodes.remove(&variable);
            }
            (node.clone(), node_term_map(&node))
        } else {
            self.bindings
                .predicate_iris
                .insert(variable.clone(), graph.to_string());
            self.bindings.graph_names.insert(variable);
            return;
        };
        // A node the same statement matches is always bound.
        conditions.push(if in_statement {
            format!("{} = {prior}.uri", without_index(graph))
        } else {
            format!(
                "({prior} IS NULL OR {} = {prior}.uri)",
                without_index(graph)
            )
        });
        // The earlier term stays when an OPTIONAL graph pattern has no match.
        let name = format!(
            "CASE WHEN {graph} IS NULL THEN null ELSE \
             {{uri: {graph}, isBlank: {graph} STARTS WITH '_:'}} END"
        );
        self.bindings
            .value_vars
            .insert(variable, format!("coalesce({term}, {name})"));
    }

    fn process_optional(
        &mut self,
        right: &SparqlPattern,
        expression: Option<&SparqlExpression>,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        // A pattern sees only its own variables, and its condition both sides.
        if !self.can_correlate(right) {
            let shared: HashSet<_> = Self::in_scope_variables(right)
                .into_iter()
                .filter(|name| self.bindings.contains(name))
                .collect();
            let names = if expression.is_some() {
                let mut names = shared;
                names.extend(bound_vars.iter().map(|var| var.name.clone()));
                Self::sorted(names)
            } else {
                Self::sorted(shared)
            };
            let mut alone = self.start_alone(right, &names, match_parts, where_parts)?;
            self.adopt_outer(&mut alone, &names);
            if let Some(expr) = expression {
                let visible = bound_vars.union(&alone.body.bound_vars).cloned().collect();
                self.start_solution(right);
                let enclosing = self.enclosing.take();
                self.process_filter(
                    expr,
                    &mut alone.body.match_parts,
                    &mut alone.body.where_parts,
                    &visible,
                )?;
                self.enclosing = enclosing;
            }
            self.collect_alone(alone, true, bound_vars, match_parts, where_parts);
            return Ok(());
        }
        let outer = self.bindings.clone();
        let before = self.clauses_so_far(match_parts, where_parts);
        let enclosing = std::mem::replace(&mut self.enclosing, before);
        let mut body = self.translate_graph_pattern(right)?;
        if let Some(expr) = expression {
            let visible = bound_vars.union(&body.bound_vars).cloned().collect();
            self.start_solution(right);
            self.process_filter(expr, &mut body.match_parts, &mut body.where_parts, &visible)?;
        }
        self.enclosing = enclosing;
        self.flush_conditions(match_parts, where_parts);
        self.ensure_row(match_parts);

        let mut patterns: Vec<&str> = Vec::new();
        let simple = body.match_parts.iter().all(|part| {
            let PatternPart::Match(pattern) = part else {
                return false;
            };
            let together = patterns.is_empty()
                || is_connected(&patterns, pattern)
                    && !patterns
                        .iter()
                        .any(|other| can_share_relationship(other, pattern));
            patterns.push(pattern);
            together
        });
        let merges = body.where_parts.iter();
        let merges = merges.filter(|text| text.contains(MERGED_STATEMENT));
        let simple = simple && merges.count() < 2;
        if simple && !body.match_parts.is_empty() {
            let mut optional = format!("OPTIONAL MATCH {}", patterns.join(", "));
            if !body.where_parts.is_empty() {
                write!(optional, " WHERE {}", body.where_parts.join(" AND ")).unwrap();
            }
            match_parts.push(PatternPart::Clause(optional));
            // Without a match, a variable keeps its earlier binding.
            let matched: Vec<_> = Self::nullable_variables(&outer, &body)
                .into_iter()
                .map(|name| {
                    let operand = self.binding_operand(&name);
                    let term = self.term(&operand);
                    (name, term)
                })
                .collect();
            let inner = std::mem::replace(&mut self.bindings, outer);
            self.bindings.add_optional(inner);
            match_parts.push(PatternPart::Clause("WITH *".into()));
            for (name, term) in matched {
                self.adopt(&name, &term, match_parts, where_parts);
            }
        } else {
            // Collect the solutions, and continue with an unbound one if there are none.
            let names: Vec<_> = body
                .bound_vars
                .iter()
                .map(|var| var.name.clone())
                .filter(|name| !outer.contains(name) || outer.nullable.contains(name))
                .collect();
            let row = self.solution_map(&names);
            let rows = format!("`rdf:{}`", self.next_var("rows"));
            let query = self.render_body(&mut body, true);
            match_parts.push(PatternPart::Clause("WITH *".into()));
            match_parts.push(PatternPart::Clause(format!(
                "CALL {{ WITH *\n{query}\nRETURN collect({row}) AS {rows} }}"
            )));
            self.bindings = outer;
            self.unwind_rows(&rows, &names, true, match_parts, where_parts);
        }
        bound_vars.extend(body.bound_vars);
        Ok(())
    }

    /// The variables of a pattern that have a binding outside it which can be unbound.
    fn nullable_variables(outer: &Bindings, body: &PatternBody) -> Vec<String> {
        let mut names: Vec<_> = body
            .bound_vars
            .iter()
            .map(|var| var.name.clone())
            .filter(|name| outer.nullable.contains(name))
            .collect();
        names.sort();
        names
    }

    /// Take a joined term for a variable whose earlier binding can be unbound.
    fn adopt(
        &mut self,
        name: &str,
        term: &str,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
    ) {
        if !self.bindings.nullable.contains(name) {
            return;
        }
        let operand = self.binding_operand(name);
        let prior = self.term(&operand);
        let alias = format!("`rdf:{}`", self.next_var("joined"));
        self.flush_conditions(match_parts, where_parts);
        match_parts.push(PatternPart::Clause(format!(
            "WITH *, coalesce({prior}, {term}) AS {alias}"
        )));
        self.bindings.remove(name);
        self.bindings.value_vars.insert(name.to_string(), alias);
        self.bindings.nullable.insert(name.to_string());
    }

    /// A Cypher map of the RDF terms bound to variables.
    pub(super) fn solution_map(&mut self, names: &[String]) -> String {
        // `FalkorDB` keeps the plans of queries by their text, so it must not depend on the order
        // of a set.
        let mut names: Vec<_> = names.iter().collect();
        names.sort();
        let fields: Vec<_> = names
            .into_iter()
            .map(|name| {
                let operand = if self.bindings.contains(name) {
                    self.binding_operand(name)
                } else {
                    Operand::Error
                };
                format!("`{name}`: {}", self.term(&operand))
            })
            .collect();
        // Rows with only nulls still count, so the map is never empty.
        format!(
            "{{{}}}",
            [vec!["_: 0".to_string()], fields].concat().join(", ")
        )
    }

    fn bind_solution_map(&mut self, row: &str, names: &[String]) {
        for name in names {
            self.bindings
                .value_vars
                .insert(name.clone(), format!("{row}.`{name}`"));
        }
    }

    /// Evaluate a pattern for the current row before the current clause, and return
    /// the variable that holds whether it has a solution.
    fn hoist_exists(&mut self, body: &mut PatternBody) -> String {
        let query = self.render_body(body, true);
        let found = format!("`rdf:{}`", self.next_var("exists"));
        self.hoisted.push(format!(
            "CALL {{ WITH *\n{query}\n{FIRST_MATCH}\nRETURN count(*) > 0 AS {found} }}"
        ));
        found
    }

    /// `EXISTS`: evaluate the pattern with the values of the current solution.
    pub(super) fn exists(&mut self, pattern: &SparqlPattern) -> Result<String, MapperError> {
        let bindings = self.bindings.clone();
        let scope = self.scope.clone();
        let hoisted = std::mem::take(&mut self.hoisted);
        let mut body = PatternBody {
            bound_vars: scope
                .iter()
                .map(|name| Variable::new(name.as_str()))
                .collect(),
            ..PatternBody::default()
        };
        let substituted = std::mem::replace(&mut self.substituted, body.bound_vars.clone());
        let unbound = scope.iter().map(|name| {
            let condition = match self.binding_operand(name) {
                Operand::Iri { value, .. } => format!("{value} IS NULL"),
                Operand::Term { path, .. } => format!("{path} IS NULL"),
                _ => "true".into(),
            };
            (name.clone(), condition)
        });
        let unbound = unbound.collect();
        let values = std::mem::replace(&mut self.exists_values, unbound);
        let before = self.before_exists.take();
        let enclosing = std::mem::replace(&mut self.enclosing, before.clone());
        let result = self.process_pattern(
            pattern,
            &mut body.match_parts,
            &mut body.where_parts,
            &mut body.bound_vars,
        );
        self.substituted = substituted;
        self.exists_values = values;
        self.enclosing = enclosing;
        self.before_exists = before;
        self.bindings = bindings;
        self.scope = scope;
        self.hoisted = hoisted;
        result?;
        Ok(self.hoist_exists(&mut body))
    }

    /// Condition for an existing binding to join with a term, where either may be unbound.
    fn join_condition(&self, name: &str, term: &str) -> String {
        if let Some(iri) = self.predicate_iri(name) {
            return format!(
                "({iri} IS NULL OR {term} IS NULL OR coalesce({term}.uri = {iri}, false))"
            );
        }
        let prior = self
            .bindings
            .value_vars
            .get(name)
            .or_else(|| self.bindings.node(name))
            .map_or(name, String::as_str);
        format!(
            "({prior} IS NULL OR {term} IS NULL OR {})",
            same_term(prior, term)
        )
    }

    fn process_bind(
        &mut self,
        var_name: &str,
        expression: &SparqlExpression,
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &HashSet<Variable>,
    ) -> Result<(), MapperError> {
        self.set_scope(bound_vars);
        self.before_exists = self.clauses_so_far(match_parts, where_parts);
        let operand = self.operand(expression);
        self.before_exists = None;
        let operand = operand?;
        self.flush_hoisted(match_parts, where_parts);
        self.flush_conditions(match_parts, where_parts);
        self.ensure_row(match_parts);
        if self.bindings.contains(var_name) {
            // EXISTS and MINUS evaluate a pattern for a row that can bind the variable.
            let term = self.term(&operand);
            let alias = format!("`rdf:{}`", self.next_var("bind"));
            match_parts.push(PatternPart::Clause(format!("WITH *, {term} AS {alias}")));
            where_parts.push(self.join_condition(var_name, &alias));
            self.adopt(var_name, &alias, match_parts, where_parts);
            return Ok(());
        }
        // An expression can fail, except for a variable that is always bound.
        let nullable = match expression {
            SparqlExpression::Variable(source) => {
                !self.scope.contains(source.as_str())
                    || self.bindings.nullable.contains(source.as_str())
            }
            SparqlExpression::NamedNode(_) | SparqlExpression::Literal(_) => false,
            _ => true,
        };
        if nullable {
            self.bindings.nullable.insert(var_name.to_string());
        }
        match operand {
            Operand::Term {
                path,
                is_node: true,
            } => {
                let node = self.variable_name(var_name);
                match_parts.push(PatternPart::Clause(format!("WITH *, {path} AS {node}")));
                self.bindings.nodes.insert(var_name.to_string(), node);
            }
            Operand::Iri {
                value,
                may_be_blank,
            } => {
                let iri = self.variable_name(var_name);
                match_parts.push(PatternPart::Clause(format!("WITH *, {value} AS {iri}")));
                self.bindings
                    .predicate_iris
                    .insert(var_name.to_string(), iri);
                if may_be_blank {
                    self.bindings.graph_names.insert(var_name.to_string());
                }
            }
            operand => {
                let term = self.term(&operand);
                let mut alias = format!("`{TERM_COLUMN_PREFIX}{var_name}`");
                if !self.used_names.insert(alias.clone()) {
                    alias = format!("`rdf:{}`", self.next_var("term"));
                }
                match_parts.push(PatternPart::Clause(format!("WITH *, {term} AS {alias}")));
                self.bindings.value_vars.insert(var_name.to_string(), alias);
            }
        }
        Ok(())
    }

    /// Continue with each node that is a value of one of the variables, which come from a
    /// nested query. Literals are left out, because they are not the subject of a statement.
    fn process_each_node(
        &mut self,
        name: &str,
        variables: &[SparqlExpression],
        match_parts: &mut Vec<PatternPart>,
    ) {
        let mut have_ids = true;
        let items: Vec<_> = variables
            .iter()
            .filter_map(|variable| match variable {
                SparqlExpression::Variable(name) => self.bindings.value_vars.get(name.as_str()),
                _ => None,
            })
            .map(|value| {
                let id = self.node_ids.get(value);
                have_ids &= id.is_some();
                let id = id.map_or("null", String::as_str);
                format!("{{uri: {value}.uri, id: {id}}}")
            })
            .collect();
        let [each, uri, known, found, node] = ["each", "uri", "known", "id", "n"]
            .map(|prefix| format!("`rdf:{}`", self.next_var(prefix)));
        match_parts.extend([
            PatternPart::Clause(format!("UNWIND [{}] AS {each}", items.join(", "))),
            PatternPart::Clause(format!(
                "WITH DISTINCT {each}.uri AS {uri}, {each}.id AS {known}"
            )),
            PatternPart::Where(vec![format!("{uri} IS NOT NULL")]),
        ]);
        let mut id = &known;
        if !have_ids {
            // Search only for computed terms. An index cannot find a long one, and the expression
            // prevents its use. A character has at most four bytes.
            let indexed = MAX_INDEXED_BYTES / 4;
            let search = ["Resource", "BlankNode"].map(|label| {
                [("<=", ""), (">", " + ''")]
                    .map(|(size, no_index)| {
                        format!(
                            "\nUNION ALL\nWITH *\n\
                             WITH * WHERE {known} IS NULL AND size({uri}) {size} {indexed}\n\
                             MATCH ({node}:{label}) WHERE {node}.uri{no_index} = {uri}\n\
                             RETURN id({node}) AS {found}"
                        )
                    })
                    .concat()
            });
            match_parts.extend([
                PatternPart::Clause("WITH *".into()),
                PatternPart::Clause(format!(
                    "CALL {{ WITH *\nWITH * WHERE {known} IS NOT NULL\nRETURN {known} AS {found}{} }}",
                    search.concat()
                )),
                PatternPart::Clause(format!("WITH DISTINCT {found}")),
            ]);
            id = &found;
        }
        match_parts.extend([
            PatternPart::Clause("WITH *".into()),
            PatternPart::Clause(format!("MATCH ({node}) WHERE id({node}) = {id}")),
            PatternPart::Clause("WITH *".into()),
        ]);
        self.bindings.nodes.insert(name.to_string(), node);
    }

    fn process_values(
        &mut self,
        variables: &[SparqlVariable],
        bindings: &[Vec<Option<GroundTerm>>],
        match_parts: &mut Vec<PatternPart>,
        where_parts: &mut Vec<String>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        let rows = bindings
            .iter()
            .map(|row| {
                let mut fields = vec!["_: 0".to_string()];
                for (variable, term) in variables.iter().zip(row) {
                    if let Some(term) = term {
                        let term = Self::ground_term_map(term)?;
                        fields.push(format!("`{}`: {term}", variable.as_str()));
                    }
                }
                Ok(format!("{{{}}}", fields.join(", ")))
            })
            .collect::<Result<Vec<_>, MapperError>>()?;
        let row = format!("`rdf:{}`", self.next_var("values"));
        self.flush_conditions(match_parts, where_parts);
        match_parts.push(PatternPart::Clause(format!(
            "UNWIND [{}] AS {row}",
            rows.join(", ")
        )));
        match_parts.push(PatternPart::Clause("WITH *".into()));
        let (known, new): (Vec<_>, Vec<_>) = variables
            .iter()
            .map(|variable| variable.as_str().to_string())
            .enumerate()
            .partition(|(_, name)| self.bindings.contains(name));
        for (_, name) in &known {
            where_parts.push(self.join_condition(name, &format!("{row}.`{name}`")));
        }
        for (_, name) in &known {
            self.adopt(name, &format!("{row}.`{name}`"), match_parts, where_parts);
        }
        for (i, name) in &new {
            if bindings.iter().any(|row| row[*i].is_none()) {
                self.bindings.nullable.insert(name.clone());
            }
        }
        bound_vars.extend(variables.iter().cloned().map(Variable::from));
        let names: Vec<_> = new.into_iter().map(|(_, name)| name).collect();
        self.bind_solution_map(&row, &names);
        Ok(())
    }

    fn ground_term_map(term: &GroundTerm) -> Result<String, MapperError> {
        match term {
            // An answer for `SERVICE` can have blank nodes, with their form in the graph.
            GroundTerm::NamedNode(node) => Ok(format!(
                "{{uri: '{}', isBlank: {}}}",
                escape_cypher_string(node.as_str()),
                node.as_str().starts_with("_:")
            )),
            GroundTerm::Literal(literal) => Ok(literal_term_map(literal)),
            GroundTerm::Triple(_) => {
                let SparqlTerm::Triple(triple) = GroundTermPattern::from(term.clone()).into()
                else {
                    return Err(MapperError::MappingError("Unsupported triple term".into()));
                };
                triple_term_map(&triple)
            }
        }
    }

    /// Translate a triple pattern to Cypher MATCH pattern
    fn translate_triple_pattern(
        &mut self,
        triple: &spargebra::term::TriplePattern,
    ) -> Result<(String, Vec<String>, HashSet<Variable>), MapperError> {
        let mut conditions = Vec::new();
        let mut bound_vars = HashSet::new();

        let graph_bound = self
            .active_graph
            .as_ref()
            .and_then(|scope| scope.variable.clone())
            .is_some_and(|name| self.bindings.contains(&name));

        // Translate subject
        let (subj_var, subj_cond) = self.pattern_term_to_cypher(&triple.subject)?;
        if let Some(cond) = subj_cond {
            conditions.push(cond);
        }
        self.add_term_variable(&triple.subject, &mut bound_vars);

        // Translate predicate
        let pred_str = self.predicate_to_cypher(&triple.predicate)?;
        self.add_predicate_variable(&triple.predicate, &mut bound_vars);

        // Translate object
        let (obj_var, obj_cond) = self.pattern_term_to_cypher(&triple.object)?;
        if let Some(cond) = obj_cond {
            conditions.push(cond);
        }
        self.add_term_variable(&triple.object, &mut bound_vars);

        let rel_var = self.next_var("r");
        let variable_predicate = match &triple.predicate {
            spargebra::term::NamedNodePattern::Variable(v) => Some(v),
            spargebra::term::NamedNodePattern::NamedNode(_) => None,
        };
        let rel_var = if variable_predicate.is_some() {
            format!("`rdf:{rel_var}`")
        } else {
            rel_var
        };
        // A predicate ?g is bound first, so the graph name joins with it.
        if let Some(v) = variable_predicate {
            let name = v.as_str();
            let iri = format!("{rel_var}.predicate");
            if let Some(prior_iri) = self.predicate_iri(name) {
                conditions.push(format!(
                    "{iri} IS NOT NULL AND ({prior_iri} IS NULL OR {iri} = {prior_iri})"
                ));
                self.bindings
                    .predicate_iris
                    .insert(name.to_string(), format!("coalesce({prior_iri}, {iri})"));
                self.bindings.nullable.remove(name);
            } else if let Some(term) = self.bindings.value_vars.get(name) {
                conditions.push(format!("({term} IS NULL OR {iri} = {term}.uri)"));
                self.bindings.remove(name);
                self.bindings.predicate_iris.insert(name.to_string(), iri);
            } else if let Some(node) = self.bindings.node(name).cloned() {
                let prior_iri = format!("{node}.uri");
                if self.bindings.nullable.contains(name) {
                    conditions.push(format!(
                        "{iri} IS NOT NULL AND ({node} IS NULL OR {iri} = {prior_iri})"
                    ));
                    self.bindings.remove(name);
                    self.bindings.predicate_iris.insert(name.to_string(), iri);
                } else {
                    conditions.push(format!("{iri} = {prior_iri}"));
                    self.bindings
                        .predicate_iris
                        .insert(name.to_string(), prior_iri);
                }
            } else {
                conditions.push(format!("{iri} IS NOT NULL"));
                self.bindings.predicate_iris.insert(name.to_string(), iri);
            }
        }

        let mut edge_type = String::new();
        if let Some(scope) = self.active_graph.clone() {
            edge_type = format!(":`{NAMED_STATEMENT_TYPE}`");
            let graph = format!("{rel_var}.graph");
            if let Some(named) = self.named_graphs() {
                let graph = self.graph_operand(&graph);
                conditions.push(format!("{graph} IN {named}"));
            }
            if let Some(name) = scope.name {
                conditions.push(if name.starts_with('\'') {
                    format!("{} = {name}", self.graph_operand(&graph))
                } else {
                    // The name can be the graph of another statement, and `FalkorDB` can use the
                    // index for both sides.
                    format!("{} = {}", without_index(&graph), without_index(&name))
                });
            } else {
                // Later conditions on the variable must not use the index for a known node. Other
                // patterns can have many rows, for which the plain property is faster to read.
                let graph = if self.is_anchored {
                    without_index(&graph)
                } else {
                    graph
                };
                self.bind_graph_name(&graph, !graph_bound, &mut conditions);
            }
        } else if let Some(dataset) = &self.dataset {
            edge_type = format!(":`{NAMED_STATEMENT_TYPE}`");
            let Dataset { default, .. } = dataset;
            let graph = self.graph_operand(&format!("{rel_var}.graph"));
            conditions.push(format!("{graph} IN {default}"));
            if dataset.merged {
                // Take a statement only from the first of the graphs that have it.
                conditions.push(format!(
                    "NOT any(`rdf:graph` IN [({subj_var})-[{MERGED_STATEMENT}{edge_type}]->({obj_var}) \
                     WHERE {MERGED_STATEMENT}.predicate = {rel_var}.predicate \
                     AND {} IN {default} | {MERGED_STATEMENT}.graph] \
                     WHERE `rdf:graph` < {rel_var}.graph)",
                    without_index(&format!("{MERGED_STATEMENT}.graph"))
                ));
            }
        } else if let Some(name) = relationship_type(&triple.predicate) {
            // FalkorDB stores the relationships of each type on their own.
            edge_type = format!(":{name}");
        } else {
            // Named statements carry the same `predicate` property, so exclude them by type.
            conditions.push(format!("type({rel_var}) <> '{NAMED_STATEMENT_TYPE}'"));
        }

        Ok((
            format!("({subj_var})-[{rel_var}{edge_type}{pred_str}]->({obj_var})"),
            conditions,
            bound_vars,
        ))
    }

    /// The graph of a relationship, for a comparison with names that are known before the pattern
    fn graph_operand(&self, graph: &str) -> String {
        if self.by_graph_index {
            graph.to_owned()
        } else {
            without_index(graph)
        }
    }

    fn predicate_iri(&self, name: &str) -> Option<String> {
        self.bindings.predicate_iris.get(name).cloned()
    }

    /// Convert a term pattern to a Cypher node, with a condition for a term it has to equal.
    fn pattern_term_to_cypher(
        &mut self,
        term: &spargebra::term::TermPattern,
    ) -> Result<(String, Option<String>), MapperError> {
        use spargebra::term::TermPattern as TP;
        let name = match term {
            TP::Variable(v) => v.as_str().to_string(),
            TP::BlankNode(b) => format!("_:{}", b.as_str()),
            _ => return self.constant_to_cypher(term),
        };
        let nullable = self.bindings.nullable.contains(&name);
        if let Some(prior) = self.bindings.node(&name).cloned() {
            if !nullable {
                return Ok((prior, None));
            }
            // MATCH finds nothing for a null node, but an unbound variable joins with any.
            let node = format!("`rdf:{}`", self.next_var("n"));
            let condition = format!("({prior} IS NULL OR {node} = {prior})");
            self.bindings.remove(&name);
            self.bindings.nodes.insert(name, node.clone());
            return Ok((node, Some(condition)));
        }
        if let Some(iri) = self.predicate_iri(&name) {
            // This compares each node, for which the plain property is faster to read.
            let iri = with_index(&iri);
            let node = format!("`rdf:{}`", self.next_var("n"));
            let mut condition = format!("{node}.uri = {iri}");
            if nullable {
                condition = format!("({iri} IS NULL OR {condition})");
                self.bindings.remove(&name);
                self.bindings.nodes.insert(name, node.clone());
            }
            return Ok((node, Some(condition)));
        }
        if let Some(value) = self.bindings.value_vars.remove(&name) {
            let node = format!("`rdf:{}`", self.next_var("n"));
            let condition = format!("({value} IS NULL OR {})", same_term(&node, &value));
            self.bindings.nullable.remove(&name);
            self.bindings.nodes.insert(name, node.clone());
            return Ok((node, Some(condition)));
        }
        let node = if matches!(term, TP::BlankNode(_)) {
            format!("`rdf:{}`", self.next_var("b"))
        } else {
            self.variable_name(&name)
        };
        self.bindings.nodes.insert(name, node.clone());
        Ok((node, None))
    }

    /// Convert a constant term to a Cypher node and its condition
    fn constant_to_cypher(
        &mut self,
        term: &spargebra::term::TermPattern,
    ) -> Result<(String, Option<String>), MapperError> {
        use spargebra::term::TermPattern as TP;

        match term {
            TP::NamedNode(n) => {
                if let Some(var) = self.constants.get(n.as_str()) {
                    return Ok((var.clone(), None));
                }
                let var = self.next_var("n");
                let condition = format!("{}.uri = '{}'", var, escape_cypher_string(n.as_str()));
                Ok((var, Some(condition)))
            }
            TP::Literal(lit) => {
                let var = self.next_var("l");
                let value = escape_cypher_literal(lit.value());
                let datatype = escape_cypher_string(lit.datatype().as_str());
                let language = language_tag_of(lit.as_ref()).map_or_else(
                    || format!("{var}.language IS NULL"),
                    |lang| {
                        format!(
                            "toLower({var}.language) = '{}'",
                            escape_cypher_string(&lang.to_ascii_lowercase())
                        )
                    },
                );
                let condition = format!(
                    "{var}:Literal AND {var}.value = '{value}' AND {var}.datatype = '{datatype}' AND {language}"
                );
                Ok((var, Some(condition)))
            }
            TP::Triple(triple) => {
                let var = self.next_var("n");
                let key = escape_cypher_literal(&term_key(triple)?);
                Ok((var.clone(), Some(format!("{var}.uri = '{key}'"))))
            }
            _ => Err(MapperError::MappingError("Unsupported term pattern".into())),
        }
    }

    /// Convert predicate to Cypher relationship type
    fn predicate_to_cypher(
        &self,
        pred: &spargebra::term::NamedNodePattern,
    ) -> Result<String, MapperError> {
        use spargebra::term::NamedNodePattern as NNP;

        match pred {
            NNP::NamedNode(n) => {
                // Use predicate property for matching
                Ok(format!(
                    "{{predicate: '{}'}}",
                    escape_cypher_string(n.as_str())
                ))
            }
            NNP::Variable(_v) => {
                // Variable predicate - no type constraint
                Ok(String::new())
            }
        }
    }

    /// Add variable from term pattern to bound vars set
    fn add_term_variable(
        &self,
        term: &spargebra::term::TermPattern,
        bound_vars: &mut HashSet<Variable>,
    ) {
        if let spargebra::term::TermPattern::Variable(v) = term {
            bound_vars.insert(Variable::from(v.clone()));
        }
    }

    /// Add variable from predicate pattern to bound vars set
    fn add_predicate_variable(
        &self,
        pred: &spargebra::term::NamedNodePattern,
        bound_vars: &mut HashSet<Variable>,
    ) {
        if let spargebra::term::NamedNodePattern::Variable(v) = pred {
            bound_vars.insert(Variable::from(v.clone()));
        }
    }

    /// Build RETURN clause for SELECT
    fn build_return_clause(
        &mut self,
        variables: &[Variable],
        distinct: bool,
        iri_columns: &HashSet<String>,
        order_keys: &[String],
    ) -> String {
        let mut vars = Vec::new();
        let mut iris = Vec::new();
        for v in variables {
            let name = &v.name;
            let operand = self.variable_operand(name);
            let (value, iri) = match &operand {
                // The same representation as a blank node that is not a graph name.
                Operand::Iri {
                    value,
                    may_be_blank: true,
                } => (
                    format!(
                        "CASE WHEN {value} STARTS WITH '_:' \
                         THEN {{uri: {value}, isBlank: true}} ELSE null END"
                    ),
                    format!("CASE WHEN {value} STARTS WITH '_:' THEN null ELSE {value} END"),
                ),
                Operand::Iri { value, .. } => ("null".to_string(), value.clone()),
                Operand::Term { path, is_node } if iri_columns.contains(name) => {
                    // Other UNION branches report this variable's IRIs in the side column.
                    let is_iri =
                        format!("{path}.uri IS NOT NULL AND NOT coalesce({path}.isBlank, false)");
                    let term = if *is_node {
                        node_term_map(path)
                    } else {
                        path.clone()
                    };
                    (
                        format!("CASE WHEN {is_iri} THEN null ELSE {term} END"),
                        format!("CASE WHEN {is_iri} THEN {path}.uri ELSE null END"),
                    )
                }
                _ => (self.term(&operand), "null".to_string()),
            };
            vars.push(format!("{value} AS {}", cypher_name(name)));
            if iri_columns.contains(name) {
                iris.push(format!("{iri} AS `{IRI_COLUMN_PREFIX}{name}`"));
            }
        }
        vars.extend(iris);
        if vars.is_empty() {
            vars.push(format!("1 AS {SOLUTION_COLUMN}"));
        }
        vars.extend(
            order_keys
                .iter()
                .enumerate()
                .map(|(i, key)| format!("{key} AS `{ORDER_COLUMN_PREFIX}{i}`")),
        );

        let distinct_str = if distinct { "DISTINCT " } else { "" };
        format!("\nRETURN {}{}", distinct_str, vars.join(", "))
    }

    fn visible_columns(return_vars: &[Variable], iri_columns: &HashSet<String>) -> Vec<String> {
        if return_vars.is_empty() {
            return vec![SOLUTION_COLUMN.into()];
        }
        return_vars
            .iter()
            .map(|v| cypher_name(&v.name))
            .chain(
                return_vars
                    .iter()
                    .filter(|v| iri_columns.contains(&v.name))
                    .map(|v| format!("`{IRI_COLUMN_PREFIX}{}`", v.name)),
            )
            .collect()
    }

    /// Visible columns, IRI side columns and sort keys after a CALL.
    fn outer_projection(
        return_vars: &[Variable],
        iri_columns: &HashSet<String>,
        order_by: &[falkorsemantic_parser::sparql::OrderCondition],
    ) -> String {
        Self::visible_columns(return_vars, iri_columns)
            .into_iter()
            .chain((0..order_by.len()).map(|i| format!("`{ORDER_COLUMN_PREFIX}{i}`")))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Deduplicate visible bindings for DISTINCT, keeping the complete sort-key
    /// tuple of each binding's first row in ORDER BY order.
    fn first_sort_keys(
        return_vars: &[Variable],
        iri_columns: &HashSet<String>,
        order_by: &[falkorsemantic_parser::sparql::OrderCondition],
    ) -> String {
        let columns = Self::visible_columns(return_vars, iri_columns);
        let keys: Vec<_> = (0..order_by.len())
            .map(|i| format!("`{ORDER_COLUMN_PREFIX}{i}`"))
            .collect();
        let tuple = format!("collect([{}])[0] AS `rdf:keys`", keys.join(", "));
        let projected: Vec<_> = keys
            .iter()
            .enumerate()
            .map(|(i, key)| format!("`rdf:keys`[{i}] AS {key}"))
            .collect();
        let grouping = columns.iter().cloned().chain([tuple]).collect::<Vec<_>>();
        let result = columns.into_iter().chain(projected).collect::<Vec<_>>();
        format!(
            "{}\nWITH {}\nRETURN {}",
            Self::build_order_clause(order_by),
            grouping.join(", "),
            result.join(", ")
        )
    }

    /// Order by the hidden sort-key columns; unbound keys sort first as in SPARQL.
    fn build_order_clause(order_by: &[falkorsemantic_parser::sparql::OrderCondition]) -> String {
        if order_by.is_empty() {
            return String::new();
        }
        let parts: Vec<_> = order_by
            .iter()
            .enumerate()
            .map(|(i, condition)| {
                let key = format!("`{ORDER_COLUMN_PREFIX}{i}`");
                let dir = if condition.descending { " DESC" } else { "" };
                format!("{key} IS NOT NULL{dir}, {key}{dir}")
            })
            .collect();
        format!("\nORDER BY {}", parts.join(", "))
    }

    /// The Cypher name of a SPARQL variable: its own, unless the query has already used
    /// that for the variable of another pattern, which a subquery could still see.
    fn variable_name(&mut self, name: &str) -> String {
        // `next_var` makes names such as `n_0`, which a query can use as well.
        let generated = name
            .rsplit_once('_')
            .is_some_and(|(_, count)| count.bytes().all(|byte| byte.is_ascii_digit()));
        // FalkorDB leaves out names such as `_x` where a query has `WITH *`.
        let hidden = name.starts_with('_');
        if !generated && !hidden && self.used_names.insert(name.to_string()) {
            cypher_name(name)
        } else {
            format!("`rdf:{}`", self.next_var("n"))
        }
    }

    /// Generate a unique variable name
    pub(super) fn next_var(&mut self, prefix: &str) -> String {
        let count = self.var_counter;
        self.var_counter += 1;
        format!("{prefix}_{count}")
    }
}

/// The Cypher map of a triple term without variables
fn triple_term_map(triple: &spargebra::term::TriplePattern) -> Result<String, MapperError> {
    let uri = escape_cypher_literal(&term_key(triple)?);
    Ok(format!("{{uri: '{uri}', isBlank: false}}"))
}

/// The text for a triple term without variables, as in the graph
fn term_key(triple: &spargebra::term::TriplePattern) -> Result<String, MapperError> {
    fn convert(triple: &spargebra::term::TriplePattern) -> Option<Triple> {
        let iri = |node: &SparqlNode| Iri::new_unchecked(node.as_str());
        let blank = |node: &SparqlNode| {
            let label = node.as_str().strip_prefix("_:")?;
            Some(falkorsemantic_parser::rdf::BlankNode::new(label))
        };
        let SparqlTerm::NamedNode(subject) = &triple.subject else {
            return None;
        };
        let subject = blank(subject).map_or_else(|| Subject::Iri(iri(subject)), Subject::BlankNode);
        let NamedNodePattern::NamedNode(predicate) = &triple.predicate else {
            return None;
        };
        let object = match &triple.object {
            SparqlTerm::NamedNode(node) => {
                blank(node).map_or_else(|| Object::Iri(iri(node)), Object::BlankNode)
            }
            SparqlTerm::Literal(literal) => {
                Object::Literal(match language_tag_of(literal.as_ref()) {
                    Some(tag) => Literal::with_language(literal.value(), tag).ok()?,
                    None => Literal::with_datatype(
                        literal.value(),
                        Iri::new_unchecked(literal.datatype().as_str()),
                    ),
                })
            }
            SparqlTerm::Triple(inner) => Object::Triple(Box::new(convert(inner)?)),
            SparqlTerm::Variable(_) | SparqlTerm::BlankNode(_) => return None,
        };
        Some(Triple::new(subject, iri(predicate), object))
    }
    convert(triple)
        .map(|triple| triple.term_key())
        .ok_or_else(|| MapperError::MappingError("Unsupported triple term".into()))
}

/// A term in a CONSTRUCT template — either a bound variable or a constant
#[derive(Debug, Clone, PartialEq)]
pub enum TemplateTerm {
    /// Variable bound in the WHERE clause; the string is the column name
    Bound(String),
    /// A constant IRI
    ConstantIri(String),
    /// A constant literal value with optional datatype/language metadata
    ConstantLiteral(Literal),
    /// A blank node — a fresh blank node is generated per result row using this label
    BlankNode(String),
    /// A triple term
    Triple(Box<TemplateTriple>),
}

/// A triple in a CONSTRUCT template
#[derive(Debug, Clone, PartialEq)]
pub struct TemplateTriple {
    /// Subject term
    pub subject: TemplateTerm,
    /// Predicate term
    pub predicate: TemplateTerm,
    /// Object term
    pub object: TemplateTerm,
}

impl TemplateTriple {
    /// Whether each solution gives other blank nodes, also inside of triple terms
    fn has_blank_node(&self) -> bool {
        [&self.subject, &self.object]
            .into_iter()
            .any(|term| match term {
                TemplateTerm::BlankNode(_) => true,
                TemplateTerm::Triple(triple) => triple.has_blank_node(),
                _ => false,
            })
    }
}

/// A translated Cypher query
#[derive(Debug, Clone)]
pub struct CypherQuery {
    /// The Cypher query string
    pub query: String,
    /// Variables to extract from results
    pub variables: Vec<String>,
    /// Type of query
    pub query_type: CypherQueryType,
    /// Template triples for CONSTRUCT queries (None for SELECT/ASK)
    pub construct_template: Option<Vec<TemplateTriple>>,
    /// Property paths to solve first. The query and later paths use their parameters.
    pub paths: Vec<PathClosure>,
    /// Values to compute before the paths, which can also use their parameters.
    pub lookups: Vec<TextLookup>,
}

/// Type of Cypher query
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CypherQueryType {
    /// SELECT query returning bindings
    Select,
    /// ASK query returning boolean
    Ask,
    /// CONSTRUCT query returning triples
    Construct,
}

/// Words that Cypher does not, or not always, read as a name.
const CYPHER_WORDS: &str = " all and any as asc ascending by call case contains count create csv \
    delete desc descending detach distinct else end ends exists false foreach from in infinity is \
    limit load match merge nan none not null on optional or order reduce remove return set \
    shortestpath single skip starts then true union unwind when where with xor yield ";

/// The Cypher name for a SPARQL variable, which can be a word of Cypher, start with a digit or
/// contain other letters than those of ASCII.
fn cypher_name(variable: &str) -> String {
    let is_plain = !variable.starts_with(|first: char| first.is_ascii_digit())
        && variable
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if is_plain && !CYPHER_WORDS.contains(&format!(" {} ", variable.to_ascii_lowercase())) {
        variable.to_string()
    } else {
        format!("`{variable}`")
    }
}

/// Whether Cypher calls a random function, outside of its strings and quoted names.
fn has_random_call(cypher: &str) -> bool {
    let mut code = String::with_capacity(cypher.len());
    let mut quote = None;
    let mut chars = cypher.chars();
    while let Some(char) = chars.next() {
        match quote {
            // A quoted name has no escapes: a doubled backtick ends and starts it.
            Some(end) if char == end => quote = None,
            Some('\'' | '"') if char == '\\' => {
                chars.next();
            }
            Some(_) => {}
            None if matches!(char, '\'' | '"' | '`') => quote = Some(char),
            None => code.push(char),
        }
    }
    code.contains("rand()") || code.contains("randomUUID()")
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use falkorsemantic_parser::sparql::SparqlParser;

    #[test]
    fn unusual_variable_names_are_quoted() {
        for name in ["x", "_x", "x1", "nullable", "End_"] {
            assert_eq!(cypher_name(name), name);
        }
        for name in ["1", "é", "null", "NOT", "yield", "all"] {
            assert_eq!(cypher_name(name), format!("`{name}`"));
        }
    }

    #[test]
    fn random_calls_are_not_text() {
        for random in [
            "WITH rand() AS r",
            "WITH 'it\\'s' + randomUUID() AS r",
            "MATCH (n:`a``b`) WHERE n.x < rand()",
            "WITH \"'\" AS a, rand() AS r, \"'\" AS b",
        ] {
            assert!(has_random_call(random), "{random}");
        }
        for same in [
            "WHERE n.value = 'rand()'",
            "WHERE n.value = 'it\\'s rand()' AND m.value = \"\\\"randomUUID()\"",
            "WHERE n.value = '\\\\' AND m.value = 'rand()'",
            "MATCH (n)-[:`rand()`]->(m:`a``rand()`)",
        ] {
            assert!(!has_random_call(same), "{same}");
        }
    }

    fn translate(sparql: &str) -> Result<CypherQuery, MapperError> {
        let parser = SparqlParser::new();
        let query = parser
            .parse(sparql)
            .map_err(|e| MapperError::MappingError(e.to_string()))?;
        let translator = SparqlToCypher::new();
        translator.translate(&query)
    }

    /// Each name and each condition is read once, not each pair of them.
    #[test]
    fn long_graph_names_are_read_once() {
        let graph = "g".repeat(4_000);
        for (start, step) in [("GRAPH", 1), ("", 2)] {
            let statements: String = (0..1_000)
                .map(|i| format!("?v{} <urn:p{i}> ?v{} . ", i * step, i * step + 1))
                .collect();
            let query = if start.is_empty() {
                format!("ASK FROM <urn:{graph}> {{ {statements} }}")
            } else {
                format!("ASK {{ GRAPH <urn:{graph}> {{ {statements} }} }}")
            };
            let time = std::time::Instant::now();
            translate(&query).unwrap();
            assert!(
                time.elapsed().as_secs() < 20,
                "{step}: {:?}",
                time.elapsed()
            );
        }
    }

    #[test]
    fn names_in_strings_are_no_variables() {
        for text in [
            "g.x = 'a'",
            "'a' = g",
            "`g` = \"\"",
            "'\\'' = g",
            "'\\\\' = g + 'x'",
            "{x: g}",
            "g:Literal AND x",
            "()-[:x{predicate: 'urn:x'}]->(g)",
        ] {
            assert!(names_in(text).any(|name| name == "g"), "{text}");
        }
        for text in [
            "'g'",
            "x = 'urn:g'",
            "'\\' g' = x",
            "\"' g\" + 'g'",
            "'g",
            "gg = x",
            "x.g = `y`.g",
            "`rdf:g`.x = 1",
            "x.`g` = 1",
            "(x)-[:g{predicate: 'urn:g'}]->()",
            "x:g AND x.value = 'a'",
            "{g: x, `g`: 1}",
        ] {
            assert!(names_in(text).all(|name| name != "g"), "{text}");
        }
    }

    #[test]
    fn only_the_first_pattern_uses_the_index_on_the_graph() {
        let by_index = |query: &str| {
            let cypher = translate(query).unwrap().query;
            let clauses: Vec<_> = cypher.split("MATCH").skip(1).collect();
            let is_plain = |clause: &&str| {
                clause.contains(".graph = 'urn:g'") || clause.contains(".graph IN ['urn:g']")
            };
            (
                clauses.iter().filter(|c| is_plain(c)).count(),
                clauses.len(),
            )
        };
        let two = "?a <urn:p> ?b . ?b <urn:q> ?c";
        assert_eq!(by_index("ASK { GRAPH <urn:g> { ?a ?p ?b } }"), (1, 1));
        assert_eq!(
            by_index(&format!("ASK {{ GRAPH <urn:g> {{ {two} }} }}")),
            (1, 2)
        );
        assert_eq!(by_index(&format!("ASK FROM <urn:g> {{ {two} }}")), (1, 2));
        // The value of ?p joins the patterns, but no node does.
        let (uses, _) = by_index("ASK { GRAPH <urn:g> { ?a ?p ?b . ?c ?p ?d } }");
        assert_eq!(uses, 0);
        for pattern in [
            "<urn:a> ?p ?b",
            "?a ?p ?b . ?b ?q <urn:c>",
            "<urn:a> !<urn:p> ?b",
        ] {
            let (uses, _) = by_index(&format!("ASK {{ GRAPH <urn:g> {{ {pattern} }} }}"));
            assert_eq!(uses, 0, "{pattern}");
        }
        // Neither the name of the graph nor a property is a variable.
        for name in ["g", "graph", "predicate", "r_0"] {
            let two = format!("?s <urn:p> ?o . ?o <urn:q> ?{name}");
            let query = format!("ASK {{ GRAPH <urn:g> {{ {two} }} }}");
            assert_eq!(by_index(&query), (1, 2), "{name}");
        }
        // The condition on both patterns waits for the second one.
        let query = "SELECT * { GRAPH <urn:g> { ?a ?p ?b . ?b ?p ?c } }";
        let cypher = translate(query).unwrap().query;
        let (first, second) = cypher.split_once("WITH *\nMATCH").unwrap();
        assert!(
            first.contains(".graph = 'urn:g'") && !first.contains("r_1"),
            "{cypher}"
        );
        assert!(
            second.contains(".predicate = `rdf:r_0`.predicate"),
            "{cypher}"
        );
    }

    #[test]
    fn datasets_restrict_every_statement() {
        let cypher = |clauses: &str, pattern: &str| {
            let query = translate(&format!("SELECT * {clauses} WHERE {{ {pattern} }}")).unwrap();
            let paths = query.paths.iter().map(|path| path.steps.clone());
            paths
                .chain([query.query.clone()])
                .collect::<Vec<_>>()
                .join("\n")
        };
        let statement = "?s <urn:p> ?o";
        assert!(!cypher("", statement).contains("rdf:named`"));
        let one = cypher("FROM <urn:a>", statement);
        assert!(one.contains(".graph IN ['urn:a']") && !one.contains(MERGED_STATEMENT));
        let merged = cypher("FROM <urn:a> FROM <urn:b>", "?s <urn:p> ?o . ?o <urn:q> ?x");
        assert_eq!(merged.matches("WHERE NOT any(").count(), 2, "{merged}");
        assert!(cypher("FROM NAMED <urn:a>", statement).contains(".graph IN []"));
        let named = cypher("FROM NAMED <urn:a>", "GRAPH ?g { ?s <urn:p>+ ?o }");
        assert_eq!(named.matches(".graph IN ['urn:a']").count(), 2, "{named}");
        assert!(cypher("FROM <urn:a>", "?s <urn:p>+ ?o").contains(".graph IN ['urn:a']"));
        let query = translate("SELECT * FROM NAMED <urn:a> { GRAPH ?g { ?s <urn:p>* ?o } }");
        let starts = &query.unwrap().paths[0].starts;
        assert!(matches!(starts, PathStarts::Nodes(query) if query.contains("IN ['urn:a']")));
        // The starts of a path too, also for a graph that is not in the dataset.
        for graph in [
            "GRAPH <urn:g2> {",
            "GRAPH ?g {",
            "?g <urn:q> ?s GRAPH ?g { ?s <urn:p> 1 .",
        ] {
            let sparql = format!("SELECT * FROM NAMED <urn:g1> {{ {graph} ?s <urn:p>* ?o }} }}");
            let query = translate(&sparql).unwrap();
            let PathStarts::Nodes(starts) = &query.paths[0].starts else {
                panic!("{:?}", query.paths);
            };
            let (_, scope) = starts.rsplit_once("MATCH").unwrap();
            assert!(
                scope.contains(".graph IN ['urn:g1']")
                    || scope.contains(".graph + '') IN ['urn:g1']"),
                "{starts}"
            );
        }
    }

    /// `FalkorDB` only keeps the plan of a query for one with the same text.
    #[test]
    fn a_query_always_has_the_same_translation() {
        let vars = "?s <urn:p> ?a ; <urn:q> ?b ; <urn:r> ?c";
        let more = "?s <urn:t> ?d ; <urn:u> ?e ; <urn:v> ?f";
        for pattern in [
            format!("{vars} OPTIONAL {{ {more} FILTER(?d > 1) }}"),
            format!("{vars} OPTIONAL {{ {more} OPTIONAL {{ ?s <urn:w> ?g ; <urn:x> ?h }} }}"),
            format!("{{ {vars} }} UNION {{ {more} }} UNION {{ ?s ?a ?d }}"),
            format!("{vars} {{ {more} }} UNION {{ ?s <urn:w> ?d, ?e, ?f }}"),
            format!("{vars} MINUS {{ {vars} . {more} }}"),
            format!("{vars} FILTER NOT EXISTS {{ {more} FILTER(?d = ?a && ?e = ?b) }}"),
            format!("{vars} {{ SELECT ?s ?d ?e ?f {{ {more} }} LIMIT 9 }}"),
            format!("GRAPH ?g {{ {vars} }} GRAPH ?h {{ {more} }}"),
            format!("{vars} . ?s <urn:p>+ ?d . ?d <urn:p>* ?e"),
            "?s <urn:p> [ <urn:q> ?a ; <urn:r> ?b, ?c ] ; <urn:t> [ <urn:u> ?d ]".into(),
            "?s <urn:p>/<urn:q>/^<urn:r> ?a . ?a (<urn:p>/<urn:q>)+ ?b".into(),
            "?s <urn:p> (1 ?a ?b) OPTIONAL { ?a <urn:q> [ <urn:r> ?c ] }".into(),
            "VALUES (?a ?b ?c ?d) { (1 2 3 4) (5 6 UNDEF 7) } ?s <urn:p> ?a, ?b, ?c, ?d".into(),
        ] {
            for head in [
                "SELECT *",
                "SELECT DISTINCT *",
                "SELECT (COUNT(*) AS ?n) (SUM(?a) AS ?m)",
                "DESCRIBE *",
                "CONSTRUCT { ?s <urn:z> ?a, ?b, ?c, ?d }",
                "DESCRIBE <urn:s1> <urn:s2>",
                "SELECT (AVG(?a) + MIN(?b) AS ?n)",
            ] {
                let sparql = if head.contains("AVG") {
                    format!(
                        "{head} WHERE {{ {pattern} }} GROUP BY (STR(?s)) (?a + 1) ?c \
                         HAVING (MAX(?b) > 1) ORDER BY SUM(?a) COUNT(*)"
                    )
                } else {
                    format!("{head} WHERE {{ {pattern} }}")
                };
                let texts: HashSet<_> = (0..8)
                    .map(|_| format!("{:?}", translate(&sparql).unwrap()))
                    .collect();
                assert_eq!(texts.len(), 1, "{sparql}");
            }
        }
    }

    #[test]
    fn repeated_paths_start_at_what_is_known() {
        let path = |pattern: &str| {
            let query = translate(&format!("SELECT * WHERE {{ {pattern} }}")).unwrap();
            assert_eq!(query.paths.len(), 1, "{pattern}");
            let path = query.paths[0].clone();
            assert!(query.query.contains(&format!("${}", path.parameter)));
            path
        };
        let forward = "id(x), id(y)";
        let any = path("?a <urn:p>+ ?b");
        assert_eq!(any.starts, PathStarts::Any);
        assert!(any.repeat && !any.reflexive && !any.by_graph);
        assert!(any.steps.contains("predicate: 'urn:p'") && any.steps.ends_with(forward));

        let constant = path("<urn:a> <urn:p>? ?b");
        assert_eq!(
            constant.starts,
            PathStarts::Constant(
                "MATCH (n_1:Resource) WHERE n_1.uri = 'urn:a' RETURN null, id(n_1)".into()
            )
        );
        // The index has no IRI over the limit.
        let long = "a".repeat(MAX_INDEXED_BYTES);
        let long = path(&format!("<urn:{long}> <urn:p>+ ?b"));
        assert!(
            matches!(&long.starts, PathStarts::Constant(query) if !query.contains(":Resource"))
        );
        assert!(!constant.repeat && constant.reflexive);

        let end = path("?a <urn:p>* <urn:b>");
        assert!(matches!(&end.starts, PathStarts::Constant(query) if query.contains("urn:b")));
        assert!(end.steps.ends_with("id(y), id(x)"));

        // The query for the starts has the clauses before the path.
        for pattern in [
            "?a <urn:name> 'n' . ?a <urn:p>+ ?b",
            "?a <urn:name> 'n' OPTIONAL { ?a <urn:p>+ ?b }",
            "?a <urn:name> 'n' FILTER EXISTS { ?a <urn:p>+ ?b }",
            "?a <urn:name> 'n' MINUS { ?a <urn:p>+ ?b }",
            "?a <urn:name> 'n' { ?a <urn:p>+ ?b } UNION { ?a <urn:q> ?b }",
            "{ SELECT ?a { ?a <urn:name> 'n' } ORDER BY EXISTS { ?a <urn:p>+ ?b } LIMIT 1 }",
            "{ SELECT (MAX(EXISTS { ?a <urn:p>+ ?b }) AS ?m) { ?a <urn:name> 'n' } }",
        ] {
            let starts = path(pattern).starts;
            assert!(
                matches!(&starts, PathStarts::Nodes(query) if query.contains("urn:name")),
                "{pattern}: {starts:?}"
            );
        }
        let sorted = "SELECT ?a { ?a <urn:name> 'n' } ORDER BY EXISTS { ?a <urn:p>+ ?b }";
        let starts = translate(sorted).unwrap().paths.remove(0).starts;
        assert!(matches!(&starts, PathStarts::Nodes(query) if query.contains("urn:name")));

        // Another query would get other random values.
        for random in [
            "BIND(IF(RAND() < 0.5, <urn:a>, <urn:b>) AS ?g) GRAPH ?g { ?a <urn:p>+ ?b }",
            "BIND(UUID() AS ?g) GRAPH ?g { ?g <urn:p>+ ?b }",
        ] {
            let path = path(random);
            assert!(path.graphs.is_none(), "{random}: {:?}", path.graphs);
            assert_eq!(path.starts, PathStarts::Any, "{random}");
        }

        // Each nested path is translated once.
        let nested = "(<urn:p>/".repeat(40) + "<urn:q>*" + &")*".repeat(40);
        let query = translate(&format!("SELECT * {{ <urn:a> {nested} ?b }}")).unwrap();
        assert_eq!(query.paths.len(), 41);

        // Only the graphs that the clauses before the path leave are read.
        let every = path("GRAPH ?g { ?a <urn:p>+ ?b }");
        assert!(every.by_graph && every.graphs.is_none());
        for pattern in [
            "?g <urn:name> 'n' GRAPH ?g { ?a <urn:p>+ ?b }",
            "?g <urn:name> 'n' GRAPH ?g { ?g <urn:p>+ ?b }",
            "GRAPH ?g { ?c <urn:name> 'n' . ?a <urn:p>* ?b }",
        ] {
            let path = path(pattern);
            let graphs = path.graphs.unwrap();
            assert!(graphs.contains("urn:name"), "{pattern}: {graphs}");
            assert!(path.steps.contains("_graphs"), "{pattern}: {}", path.steps);
        }
        assert!(!path("GRAPH <urn:g> { ?a <urn:p>+ ?b }").by_graph);
    }

    #[test]
    fn nested_repetitions_are_one_search() {
        let paths = |path: &str| {
            translate(&format!("SELECT * WHERE {{ ?a {path} ?b }}"))
                .unwrap()
                .paths
        };
        let nested = paths("((<urn:p>?)+)*");
        assert_eq!(nested.len(), 1);
        assert!(nested[0].repeat && nested[0].reflexive);
        // The steps of the outer path use the result of the inner one.
        let steps = paths("(<urn:p>+/<urn:q>)*");
        assert_eq!(steps.len(), 2);
        assert!(steps[1].steps.contains(&format!("${}", steps[0].parameter)));
        assert!(paths("<urn:p>/<urn:q>|^<urn:p>|!<urn:q>").is_empty());
    }

    #[test]
    fn deepest_accepted_queries_fit_the_stack() {
        let nest = |before: &str, open: &str, middle: &str, close: &str, n: usize| {
            format!(
                "ASK {{ {before}{}{middle}{} }}",
                open.repeat(n),
                close.repeat(n)
            )
        };
        let queries = [
            nest("FILTER", "(", "1=1", ")", 63),
            nest("FILTER(", "!(", "1=1", ")", 6) + "#",
            nest("", "{", "?s ?p ?o", "}", 63),
            nest("", "FILTER EXISTS { ", "?s ?p ?o", " }", 63),
            nest("", "?s ?p ?o OPTIONAL { ", "?s ?p ?o", " }", 63),
            nest("?s ?p ", "[ ?p ", "1", "]", 63),
            nest("BIND(", "UCASE(", "?a", ")", 60) + "#",
            nest("BIND((1", "+1", ") AS ?x)", "", 240),
            nest("FILTER(1=1", " || 1=1", ")", "", 240),
            nest("?s ?p ?o ", "OPTIONAL { ?s ?p ?o } ", "", "", 240),
            nest("?s ?p ?o ", "FILTER(1=1) ", "", "", 240),
            nest("?s ?p ?o ", "MINUS { ?s ?p ?o } ", "", "", 240),
            nest("", "{ SELECT ?s WHERE { ", "?s ?p ?o", " } }", 31),
            nest(
                "",
                "{ SELECT ?s (COUNT(*) AS ?n) WHERE { ",
                "?s ?p ?o",
                " } GROUP BY ?s }",
                31,
            ),
            nest("", "?s ?p ?o { ?s ?p ?o } UNION { ", "?s ?p ?o", " }", 63),
            nest("", "{ ?s ?p ?o } UNION ", "{ ?s ?p ?o }", "", 240),
        ]
        .map(|query| match query.strip_suffix(" }#") {
            // Close the bracket before the nested part.
            Some(open) if query.contains("BIND(") => format!("{open} AS ?x) }}"),
            Some(open) => format!("{open}) }}"),
            None => query,
        });
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                for query in queries {
                    if let Err(error) = translate(&query) {
                        panic!("{query}: {error}");
                    }
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn nested_expressions_translate_to_linear_text() {
        let size = |(open, close): (&str, &str), leaf: &str, depth: usize| {
            let expression = format!("{}{leaf}{}", open.repeat(depth), close.repeat(depth));
            let query = format!("SELECT ?r WHERE {{ ?s ?p ?v BIND({expression} AS ?r) }}");
            translate(&query)
                .unwrap_or_else(|e| panic!("{query}: {e}"))
                .query
                .len()
        };
        let mut failures = Vec::new();
        for shape in [
            ("(1 / ", ")"),
            ("(1.5 / ", ")"),
            ("(1e0 / ", ")"),
            ("(", " / 3)"),
            ("(1 + ", ")"),
            ("(?v * ", ")"),
            ("(-", ")"),
            ("(+", ")"),
            ("ROUND(", ")"),
            ("ABS(", ")"),
            ("CEIL(", ")"),
            ("FLOOR(", ")"),
            ("STR(", ")"),
            ("STRLEN(", ")"),
            ("UCASE(", ")"),
            ("IRI(", ")"),
            ("DATATYPE(", ")"),
            ("LANG(", ")"),
            ("YEAR(", ")"),
            ("SECONDS(", ")"),
            ("TZ(", ")"),
            ("ISNUMERIC(", ")"),
            ("SUBSTR(", ", 1)"),
            ("SUBSTR(", ", 1, 2)"),
            ("SUBSTR(\"abc\", ", ")"),
            ("SUBSTR(\"abc\", 1, ", ")"),
            ("STRBEFORE(", ", \"a\")"),
            ("STRAFTER(\"a\", ", ")"),
            ("REPLACE(", ", \"a\", \"b\")"),
            ("REPLACE(\"a\", \"a\", ", ")"),
            ("REPLACE(\"a\", ", ", \"a\")"),
            ("REGEX(", ", \"a\")"),
            ("CONTAINS(", ", \"a\")"),
            ("LANGMATCHES(", ", \"a\")"),
            ("STRLANG(", ", \"en\")"),
            ("STRLANG(\"a\", ", ")"),
            ("STRDT(", ", <urn:d>)"),
            ("STRDT(\"a\", ", ")"),
            ("CONCAT(\"a\", ", ")"),
            ("CONCAT(?v, ", ")"),
            ("COALESCE(", ", 1)"),
            ("IF(", ", 1, 2)"),
            ("IF(?v, 1, ", ")"),
            ("(1 = ", ")"),
            ("(?v = ", ")"),
            ("(1 < ", ")"),
            ("(?v < ", ")"),
            ("(true && ", ")"),
            ("(!", ")"),
            ("(", " IN (1, 2, ?v))"),
            ("(1 IN (", ", 2))"),
            ("SAMETERM(?v, ", ")"),
            ("<http://www.w3.org/2001/XMLSchema#integer>(", ")"),
            ("<http://www.w3.org/2001/XMLSchema#decimal>(", ")"),
            ("<http://www.w3.org/2001/XMLSchema#double>(", ")"),
            ("<http://www.w3.org/2001/XMLSchema#boolean>(", ")"),
            ("<http://www.w3.org/2001/XMLSchema#string>(", ")"),
            ("<http://www.w3.org/2001/XMLSchema#dateTime>(", ")"),
        ] {
            for leaf in ["2", "?v", "\"a\"", "true"] {
                let sizes = [3, 6].map(|depth| size(shape, leaf, depth));
                if sizes[1] > 3 * sizes[0] {
                    failures.push(format!("{}{leaf}{}: {sizes:?}", shape.0, shape.1));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn long_in_lists_translate_to_short_items() {
        let mut failures = Vec::new();
        for (needle, item) in [
            ("?v", "7"),
            ("?v", "1.5"),
            ("?v", "\"a\""),
            ("?v", "\"a\"@en"),
            ("?v", "<urn:a>"),
            ("?v", "true"),
            (
                "?v",
                "\"2020-01-01T00:00:00Z\"^^<http://www.w3.org/2001/XMLSchema#dateTime>",
            ),
            ("?v", "\"a\"^^<urn:d>"),
            ("STR(?v)", "\"a\""),
            ("(?v + 1)", "7"),
            ("STRLEN(STR(?v))", "7"),
        ] {
            let size = |count: usize| {
                let items = vec![item; count].join(", ");
                translate(&format!("ASK {{ ?s ?p ?v FILTER({needle} IN ({items})) }}"))
                    .unwrap()
                    .query
                    .len()
            };
            let per_item = (size(200) - size(100)) / 100;
            if per_item > item.len() + 120 {
                failures.push(format!(
                    "{needle} IN ({item}): {per_item} characters an item"
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn test_simple_select() {
        let result = translate("SELECT ?s ?p ?o WHERE { ?s ?p ?o }");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("MATCH"));
        assert!(cypher.query.contains("RETURN"));
        assert_eq!(cypher.query_type, CypherQueryType::Select);
    }

    #[test]
    fn bgp_renders_more_selective_matches_first_and_keeps_ties_in_order() {
        let cypher = translate(
            "SELECT ?s WHERE {
                ?s <urn:first> ?x .
                ?s <urn:second> ?y .
                <urn:anchor> <urn:selective> ?o .
            }",
        )
        .unwrap()
        .query;

        let selective = cypher.find("{predicate: 'urn:selective'}").unwrap();
        let first = cypher.find("{predicate: 'urn:first'}").unwrap();
        let second = cypher.find("{predicate: 'urn:second'}").unwrap();
        assert!(selective < first && first < second, "{cypher}");
    }

    #[test]
    fn test_variable_predicate_is_bound_and_returned() {
        let cypher = translate("SELECT ?s ?p ?o WHERE { ?s ?p ?o }").unwrap();
        assert!(
            cypher.query.contains("(s)-[`rdf:r_0`]->(o)"),
            "{}",
            cypher.query
        );
        assert!(
            cypher.query.contains("`rdf:r_0`.predicate AS `rdf:iri:p`"),
            "{}",
            cypher.query
        );
    }

    #[test]
    fn predicate_iri_conditions_follow_optional_scope() {
        let cypher = translate(
            "SELECT DISTINCT ?p ?v WHERE {
                <http://example.org/a> ?p ?o
                OPTIONAL { <http://example.org/b> ?p ?v }
                FILTER(isIRI(?p) && STR(?p) = \"http://example.org/name\")
            } ORDER BY ?p",
        )
        .unwrap();
        let query = cypher.query;
        assert!(query.contains("WHERE n_0.uri = 'http://example.org/a'"));
        assert!(query.contains(
            "MATCH (n_2:Resource) WHERE n_2.uri = 'http://example.org/b'\nWITH *\nMATCH (n_2)-[`rdf:r_3`]->(v)"
        ));
        assert!(query.contains(
            "`rdf:r_3`.predicate = `rdf:r_1`.predicate) AND type(`rdf:r_3`) <> 'rdf:named'\nRETURN collect("
        ));
        assert!(query.contains("`rdf:r_1`.predicate = 'http://example.org/name'"));
        assert!(query.contains("ELSE [2, `rdf:r_1`.predicate] END AS `rdf:order:0`"));
        // DISTINCT keeps the first complete sort-key tuple of each visible binding.
        assert!(query.contains("collect([`rdf:order:0`])[0] AS `rdf:keys`"));
        assert!(query.ends_with(
            "`rdf:keys`[0] AS `rdf:order:0`\nORDER BY `rdf:order:0` IS NOT NULL, `rdf:order:0`"
        ));
    }

    #[test]
    fn predicate_iri_is_projected_consistently_across_union_branches() {
        let cypher = translate(
            "SELECT DISTINCT ?p WHERE {
                { ?s ?p ?o } UNION { ?p <http://example.org/label> ?v } UNION
                { ?s <http://example.org/other> ?v }
            } ORDER BY STR(?p) LIMIT 1",
        )
        .unwrap();
        let query = cypher.query;
        assert!(query.contains("`rdf:r_0`.predicate AS `rdf:iri:p`"));
        assert!(query.contains("THEN p.uri ELSE null END AS `rdf:iri:p`"));
        assert!(query.contains("null AS p, null AS `rdf:iri:p`"));
        // Each branch computes the STR sort key for its own representation of ?p.
        assert!(
            query.contains("{value: `rdf:r_0`.predicate, datatype:"),
            "{query}"
        );
        assert!(query.contains("CASE WHEN coalesce(p.isBlank, false) OR"));
        // DISTINCT groups the visible columns after the UNION, ignoring sort keys.
        assert!(query.contains("\nUNION ALL\n"));
        assert!(query.ends_with(
            "WITH p, `rdf:iri:p`, collect([`rdf:order:0`])[0] AS `rdf:keys`\n\
             RETURN p, `rdf:iri:p`, `rdf:keys`[0] AS `rdf:order:0`\n\
             ORDER BY `rdf:order:0` IS NOT NULL, `rdf:order:0`\nLIMIT 1"
        ));
    }

    #[test]
    fn predicate_bindings_are_local_to_exists_patterns() {
        let query = translate(
            "SELECT ?p WHERE {
                ?s <http://example.org/name> ?o
                FILTER(EXISTS { ?a ?p ?b } && EXISTS { ?c ?p ?d })
            }",
        )
        .unwrap()
        .query;
        for relationship in ["(a)-[`rdf:r_1`]->(b)", "(c)-[`rdf:r_3`]->(d)"] {
            let edge = &relationship[6..13];
            assert!(
                query.contains(&format!(
                    "MATCH {relationship}\nWHERE `{edge}`.predicate IS NOT NULL AND \
                     type(`{edge}`) <> 'rdf:named'\n{FIRST_MATCH}\nRETURN count(*) > 0"
                )),
                "{query}"
            );
        }
        assert!(!query.contains("rdf:iri:p"), "{query}");
    }

    #[test]
    fn constant_predicates_use_the_relationship_type() {
        let cypher = translate(
            "SELECT ?o WHERE {
                <http://example.org/s> <http://example.org/p> ?o
                FILTER(EXISTS { ?o <http://example.org/q> ?x } || ?o = 1)
            }",
        )
        .unwrap();
        let query = cypher.query;
        assert!(
            query.starts_with(
                "MATCH (n_0:Resource) WHERE n_0.uri = 'http://example.org/s'\nWITH *\n\
                 MATCH (n_0)-[r_1:p{predicate: 'http://example.org/p'}]->(o)"
            ),
            "{query}"
        );
        assert!(
            query.contains(
                "CALL { WITH *\nMATCH (o)-[r_2:q{predicate: 'http://example.org/q'}]->(x)\n\
                 WITH 1 AS `rdf:match` LIMIT 1\n\
                 RETURN count(*) > 0 AS"
            ),
            "{query}"
        );
        // Statements of named graphs have a type of their own.
        assert!(!query.contains("rdf:named"), "{query}");
    }

    #[test]
    fn each_iri_of_a_pattern_is_matched_once_with_its_label() {
        let query = |text: &str| translate(text).unwrap().query;
        let one = query("ASK { <urn:a> <urn:p> ?x . ?x <urn:q> <urn:a> }");
        assert_eq!(one.matches("'urn:a'").count(), 1, "{one}");
        assert!(
            one.contains("MATCH (n_1:Resource) WHERE n_1.uri = 'urn:a'\nWITH *"),
            "{one}"
        );
        // Another pattern cannot use the node, because it may be in another subquery.
        let two = query("ASK { { <urn:a> <urn:p> ?x } UNION { <urn:a> <urn:q> ?x } }");
        assert_eq!(two.matches(":Resource) WHERE").count(), 2, "{two}");
        // The index has no IRI over the limit.
        let long = format!("urn:{}", "a".repeat(MAX_INDEXED_BYTES));
        let long = query(&format!("ASK {{ <{long}> <urn:p> ?x }}"));
        assert!(!long.contains(":Resource)"), "{long}");
    }

    #[test]
    fn test_literal_pattern_matches_datatype_and_language() {
        let cypher =
            translate("SELECT ?s WHERE { ?s <http://example.org/value> \"hello\"@en }").unwrap();
        assert!(
            cypher.query.contains(".value = 'hello'"),
            "{}",
            cypher.query
        );
        assert!(cypher.query.contains("#langString'"), "{}", cypher.query);
        assert!(
            cypher.query.contains(".language) = 'en'"),
            "{}",
            cypher.query
        );

        let cypher = translate("SELECT ?s WHERE { ?s <http://example.org/value> \"42\" }").unwrap();
        assert!(cypher.query.contains("#string'"), "{}", cypher.query);
        assert!(
            cypher.query.contains(".language IS NULL"),
            "{}",
            cypher.query
        );
    }

    #[test]
    fn test_select_with_uri() {
        let result = translate(
            "SELECT ?o WHERE { <http://example.org/Alice> <http://example.org/knows> ?o }",
        );
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("example.org/Alice"));
        assert!(cypher.query.contains("example.org/knows"));
    }

    #[test]
    fn test_select_distinct() {
        let result = translate("SELECT DISTINCT ?s WHERE { ?s ?p ?o }");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("DISTINCT"));
    }

    #[test]
    fn test_select_with_limit() {
        let result = translate("SELECT ?s WHERE { ?s ?p ?o } LIMIT 10");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("LIMIT 10"));
    }

    #[test]
    fn test_select_with_offset() {
        let result = translate("SELECT ?s WHERE { ?s ?p ?o } OFFSET 5");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("SKIP 5"));
    }

    #[test]
    fn test_ask_query() {
        let result = translate("ASK { ?s ?p ?o }");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("count(*)"));
        assert_eq!(cypher.query_type, CypherQueryType::Ask);
    }

    #[test]
    fn test_select_with_filter() {
        let result = translate(
            "SELECT ?s ?age WHERE { ?s <http://example.org/age> ?age . FILTER(?age > 18) }",
        );
        // Filter translation may not be fully supported yet
        // Using correct SPARQL syntax with FILTER inside WHERE clause
        assert!(result.is_ok(), "Translation failed: {:?}", result.err());
    }

    #[test]
    fn test_variables_extraction() {
        let result = translate("SELECT ?name ?age WHERE { ?s <http://example.org/name> ?name . ?s <http://example.org/age> ?age }");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.variables.contains(&"name".to_string()));
        assert!(cypher.variables.contains(&"age".to_string()));
    }

    #[test]
    fn test_select_with_order_by() {
        let result = translate(
            "SELECT ?s ?name WHERE { ?s <http://example.org/name> ?name } ORDER BY ?name",
        );
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("ORDER BY"),
            "Should contain ORDER BY clause"
        );
        assert!(
            cypher.query.contains("name"),
            "ORDER BY should reference the name variable"
        );
    }

    #[test]
    fn test_select_with_order_by_desc() {
        let result = translate(
            "SELECT ?s ?age WHERE { ?s <http://example.org/age> ?age } ORDER BY DESC(?age)",
        );
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("ORDER BY"),
            "Should contain ORDER BY clause"
        );
        assert!(
            cypher.query.contains("DESC"),
            "Should contain DESC for descending order"
        );
    }

    #[test]
    fn test_union_two_branches() {
        let result = translate(
            "SELECT ?s WHERE { { ?s <http://example.org/a> ?o } UNION { ?s <http://example.org/b> ?o } }",
        );
        assert!(
            result.is_ok(),
            "UNION translation failed: {:?}",
            result.err()
        );
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("UNION ALL"),
            "Should contain UNION ALL, got: {}",
            cypher.query
        );
        assert!(
            cypher.query.contains("example.org/a"),
            "Should contain first branch predicate"
        );
        assert!(
            cypher.query.contains("example.org/b"),
            "Should contain second branch predicate"
        );
        assert_eq!(cypher.query_type, CypherQueryType::Select);
    }

    #[test]
    fn test_union_both_branches_have_match_and_return() {
        let result = translate(
            "SELECT ?s ?o WHERE { { ?s <http://example.org/a> ?o } UNION { ?s <http://example.org/b> ?o } }",
        );
        assert!(
            result.is_ok(),
            "UNION translation failed: {:?}",
            result.err()
        );
        let cypher = result.unwrap();
        let parts: Vec<&str> = cypher.query.split("UNION ALL").collect();
        assert_eq!(parts.len(), 2, "Should have exactly 2 branches");
        for (i, part) in parts.iter().enumerate() {
            assert!(
                part.contains("MATCH"),
                "Branch {i} should contain MATCH, got: {part}"
            );
            assert!(
                part.contains("RETURN"),
                "Branch {i} should contain RETURN, got: {part}"
            );
        }
    }

    #[test]
    fn test_union_with_three_branches() {
        let result = translate(
            "SELECT ?s WHERE { \
                { ?s <http://example.org/a> ?o } \
                UNION { ?s <http://example.org/b> ?o } \
                UNION { ?s <http://example.org/c> ?o } \
            }",
        );
        assert!(result.is_ok(), "Triple UNION failed: {:?}", result.err());
        let cypher = result.unwrap();
        let parts: Vec<&str> = cypher.query.split("UNION ALL").collect();
        assert_eq!(
            parts.len(),
            3,
            "Should have 3 branches, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_construct_basic() {
        let result = translate("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }");
        assert!(result.is_ok(), "CONSTRUCT query should succeed");
        let query = result.unwrap();
        assert!(
            query.query.contains("MATCH"),
            "Query should contain MATCH clause"
        );
        assert!(
            query.query.contains("RETURN"),
            "Query should contain RETURN clause"
        );
        assert_eq!(query.query_type, CypherQueryType::Construct);
    }

    #[test]
    fn test_construct_reads_one_row_more_than_its_largest_result() {
        for (query, limit) in [
            ("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }", 100_001),
            (
                "CONSTRUCT { ?s ?p ?o ; <urn:q> ?o , 1 } WHERE { ?s ?p ?o }",
                33_334,
            ),
            ("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o } LIMIT 7", 7),
            (
                "CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o } LIMIT 900000",
                100_001,
            ),
            ("CONSTRUCT { <urn:s> <urn:p> 1 } WHERE { ?s ?p ?o }", 1),
        ] {
            let cypher = translate(query).unwrap().query;
            assert!(cypher.ends_with(&format!("LIMIT {limit}")), "{cypher}");
        }
    }

    #[test]
    fn test_construct_with_filter() {
        let result = translate("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o . FILTER(?o > 5) }");
        assert!(result.is_ok(), "CONSTRUCT with FILTER should succeed");
        let query = result.unwrap();
        assert!(
            query.query.contains("MATCH"),
            "Query should contain MATCH clause"
        );
        assert!(
            query.query.contains("WHERE"),
            "Query should contain WHERE clause for filter"
        );
        assert!(
            query.query.contains("RETURN"),
            "Query should contain RETURN clause"
        );
    }

    #[test]
    fn test_construct_query_type() {
        let result = translate("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }");
        assert!(result.is_ok());
        let query = result.unwrap();
        assert_eq!(
            query.query_type,
            CypherQueryType::Construct,
            "Query type should be Construct"
        );
        assert!(
            query.construct_template.is_some(),
            "construct_template should be populated"
        );
    }

    #[test]
    fn test_construct_literal_metadata_preserved() {
        let result = translate(
            r#"CONSTRUCT {
                ?s <http://example.org/p> "42"^^<http://www.w3.org/2001/XMLSchema#integer> .
                ?s <http://example.org/label> "hello"@en .
            } WHERE { ?s ?p ?o }"#,
        );
        assert!(result.is_ok(), "CONSTRUCT query should succeed");
        let query = result.unwrap();
        let template = query
            .construct_template
            .expect("construct_template should be populated");
        assert_eq!(template.len(), 2);

        match &template[0].object {
            TemplateTerm::ConstantLiteral(literal) => {
                assert_eq!(literal.value(), "42");
                assert_eq!(
                    literal.explicit_datatype().map(Iri::as_str),
                    Some("http://www.w3.org/2001/XMLSchema#integer")
                );
                assert!(literal.language().is_none());
            }
            other => panic!("expected ConstantLiteral, got: {other:?}"),
        }

        match &template[1].object {
            TemplateTerm::ConstantLiteral(literal) => {
                assert_eq!(literal.value(), "hello");
                assert_eq!(literal.language().as_deref(), Some("en"));
                assert!(literal.explicit_datatype().is_none());
            }
            other => panic!("expected ConstantLiteral, got: {other:?}"),
        }
    }

    #[test]
    fn test_union_with_filter() {
        let result = translate(
            "SELECT ?s ?o WHERE { \
                { ?s <http://example.org/a> ?o . FILTER(?o > 10) } \
                UNION \
                { ?s <http://example.org/b> ?o } \
            }",
        );
        assert!(
            result.is_ok(),
            "UNION with FILTER failed: {:?}",
            result.err()
        );
        let cypher = result.unwrap();
        assert!(cypher.query.contains("UNION ALL"));
        assert!(cypher.query.contains("WHERE"));
    }

    #[test]
    fn test_union_with_limit_offset() {
        let result = translate(
            "SELECT ?s WHERE { \
                { ?s <http://example.org/a> ?o } \
                UNION { ?s <http://example.org/b> ?o } \
            } LIMIT 10 OFFSET 5",
        );
        assert!(
            result.is_ok(),
            "UNION with LIMIT/OFFSET failed: {:?}",
            result.err()
        );
        let cypher = result.unwrap();
        assert!(cypher.query.contains("UNION ALL"));
        assert!(cypher.query.contains("LIMIT 10"));
        assert!(cypher.query.contains("SKIP 5"));
        // Should be wrapped in CALL { ... } since modifiers are present
        assert!(
            cypher.query.contains("CALL {"),
            "UNION with LIMIT/OFFSET should be wrapped in CALL block, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_union_variables() {
        let result = translate(
            "SELECT ?s ?o WHERE { { ?s <http://example.org/a> ?o } UNION { ?s <http://example.org/b> ?o } }",
        );
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.variables.contains(&"s".to_string()));
        assert!(cypher.variables.contains(&"o".to_string()));
    }

    #[test]
    fn test_union_select_star() {
        let result = translate(
            "SELECT * WHERE { { ?s <http://example.org/a> ?o } UNION { ?s <http://example.org/b> ?o } }",
        );
        assert!(
            result.is_ok(),
            "UNION with SELECT * failed: {:?}",
            result.err()
        );
        let cypher = result.unwrap();
        assert!(cypher.query.contains("UNION ALL"));
        // SELECT * should collect variables from all branches
        assert!(cypher.variables.contains(&"s".to_string()));
        assert!(cypher.variables.contains(&"o".to_string()));
    }

    #[test]
    fn test_union_with_order_by() {
        let result = translate(
            "SELECT ?s ?o WHERE { \
                { ?s <http://example.org/a> ?o } \
                UNION { ?s <http://example.org/b> ?o } \
            } ORDER BY ?s",
        );
        assert!(
            result.is_ok(),
            "UNION with ORDER BY failed: {:?}",
            result.err()
        );
        let cypher = result.unwrap();
        assert!(cypher.query.contains("UNION ALL"));
        assert!(
            cypher.query.contains("ORDER BY"),
            "Should contain ORDER BY clause, got: {}",
            cypher.query
        );
        // Should be wrapped in CALL { ... } since ORDER BY is present
        assert!(
            cypher.query.contains("CALL {"),
            "UNION with ORDER BY should be wrapped in CALL block, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_union_with_uri_in_branch() {
        let result = translate(
            "SELECT ?s WHERE { \
                { ?s <http://example.org/type> <http://example.org/Cat> } \
                UNION \
                { ?s <http://example.org/type> <http://example.org/Dog> } \
            }",
        );
        assert!(result.is_ok(), "UNION with URIs failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("UNION ALL"));
        // URI objects generate WHERE conditions
        let parts: Vec<&str> = cypher.query.split("UNION ALL").collect();
        assert_eq!(parts.len(), 2);
        assert!(
            parts[0].contains("WHERE"),
            "First branch should have WHERE for URI condition"
        );
        assert!(
            parts[1].contains("WHERE"),
            "Second branch should have WHERE for URI condition"
        );
    }

    #[test]
    fn test_union_distinct_uses_union_separator() {
        let result = translate(
            "SELECT DISTINCT ?s WHERE { \
                { ?s <http://example.org/a> ?o } \
                UNION { ?s <http://example.org/b> ?o } \
            }",
        );
        assert!(result.is_ok(), "DISTINCT UNION failed: {:?}", result.err());
        let cypher = result.unwrap();
        // DISTINCT should use UNION (not UNION ALL) and RETURN DISTINCT
        assert!(
            !cypher.query.contains("UNION ALL"),
            "DISTINCT UNION should not use UNION ALL, got: {}",
            cypher.query
        );
        assert!(
            cypher.query.contains("\nUNION\n"),
            "DISTINCT UNION should use UNION separator, got: {}",
            cypher.query
        );
        assert!(
            cypher.query.contains("RETURN DISTINCT"),
            "DISTINCT UNION should use RETURN DISTINCT, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_union_non_distinct_uses_union_all() {
        let result = translate(
            "SELECT ?s WHERE { \
                { ?s <http://example.org/a> ?o } \
                UNION { ?s <http://example.org/b> ?o } \
            }",
        );
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("UNION ALL"),
            "Non-distinct UNION should use UNION ALL, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_union_with_limit_wrapped_in_call() {
        let result = translate(
            "SELECT ?s ?o WHERE { \
                { ?s <http://example.org/a> ?o } \
                UNION { ?s <http://example.org/b> ?o } \
            } LIMIT 5",
        );
        assert!(result.is_ok());
        let cypher = result.unwrap();
        // Should be: CALL { <union> } RETURN ... LIMIT 5
        assert!(
            cypher.query.starts_with("CALL {"),
            "Should start with CALL block, got: {}",
            cypher.query
        );
        assert!(
            cypher.query.contains("LIMIT 5"),
            "Should have LIMIT, got: {}",
            cypher.query
        );
        // The RETURN after CALL should project the variables
        let after_call_close = cypher.query.split("}\n").last().unwrap();
        assert!(
            after_call_close.contains("RETURN"),
            "Should have RETURN after CALL block, got: {}",
            cypher.query
        );
    }

    #[test]
    fn integer_sums_add_16_bits_at_a_time() {
        // The server adds in doubles, so larger parts are inexact in a large group: the sum
        // of 2^22 + 1 values of 2^31 - 1 is odd and above 2^53.
        let query = translate("SELECT (SUM(?v) AS ?n) WHERE { ?s <urn:p> ?v }")
            .unwrap()
            .query;
        for part in ["/ 2147483648", "% 2147483648"] {
            for part_16 in ["/ 65536", "% 65536"] {
                let text = format!(".n {part} {part_16} ELSE 0 END))");
                assert_eq!(query.matches(&text).count(), 1, "{text}: {query}");
            }
        }
    }

    #[test]
    fn a_bgp_starts_at_earlier_bindings() {
        let bgp =
            "?a <urn:first> <urn:x> . ?c <urn:last> <urn:y> . ?a <urn:next> ?b . ?b <urn:then> ?c";
        for pattern in [
            format!("?s <urn:p> ?v BIND(?v AS ?c) {bgp}"),
            format!("?s <urn:p> ?c OPTIONAL {{ {bgp} }}"),
            format!("?s <urn:p> ?c FILTER EXISTS {{ {bgp} }}"),
        ] {
            let query = translate(&format!("SELECT * {{ {pattern} }}"))
                .unwrap()
                .query;
            let place = |name: &str| query.find(&format!("'urn:{name}'")).expect(name);
            assert!(place("last") < place("then"), "{query}");
            assert!(place("then") < place("next"), "{query}");
            assert!(place("next") < place("first"), "{query}");
        }
    }

    #[test]
    fn patterns_after_a_group_find_its_keys_by_id() {
        let keys = "{ SELECT ?k (COUNT(?s) AS ?n) { ?s <urn:p> ?k } GROUP BY ?k }";
        for next in ["?k <urn:q> ?o", "FILTER NOT EXISTS { ?k <urn:q> ?o }"] {
            let query = translate(&format!("SELECT ?k {{ {keys} {next} }}")).unwrap();
            assert!(query.query.contains(".`rdf:id:k`\n"), "{}", query.query);
        }
        // An unbound key has no node.
        let keys = keys.replace("?s <urn:p> ?k", "?s <urn:p> ?v OPTIONAL { ?s <urn:r> ?k }");
        let query = translate(&format!("SELECT ?k {{ {keys} ?k <urn:q> ?o }}")).unwrap();
        assert!(!query.query.contains(".`rdf:id:k`\n"), "{}", query.query);
    }

    #[test]
    fn groups_are_joined_by_their_keys() {
        let count = |name: &str, more: &str| {
            format!(
                "{{ SELECT ?k (COUNT(*) AS ?{name}) {{ ?s <urn:{name}> ?k {more} }} GROUP BY ?k }}"
            )
        };
        let is_joined_by_keys = |pattern: &str| {
            let query = translate(&format!("SELECT * {{ {pattern} }}"))
                .unwrap()
                .query;
            !query.contains("collect(")
        };
        let (a, b) = (count("a", ""), count("b", ""));
        assert!(is_joined_by_keys(&format!("{a} {b}")));
        assert!(is_joined_by_keys(&format!(
            "{a} {}",
            count("b", "FILTER(?s != ?k)")
        )));
        let having = b.replace("GROUP BY ?k", "GROUP BY ?k HAVING(COUNT(*) > 1)");
        assert!(is_joined_by_keys(&format!("{a} {having}")), "{having}");
        for other in [
            // The second one has a node to start at.
            format!("{a} {}", count("b", "; a <urn:Class>")),
            // The first one can have a key many times, or the second one has another key.
            format!("{} {b}", a.replace("GROUP BY ?k", "GROUP BY ?k ?s")),
            format!("{a} {{ SELECT (?s AS ?k) (COUNT(*) AS ?b) {{ ?s <urn:b> ?v }} GROUP BY ?s }}"),
            // The paths in an `EXISTS` start at the nodes of the group.
            format!("{a} {}", count("b", "FILTER EXISTS { ?k <urn:c>+ ?z }")),
            format!(
                "{a} {}",
                b.replace(
                    "GROUP BY ?k",
                    "GROUP BY ?k HAVING(EXISTS { ?k <urn:c>+ ?z })"
                )
            ),
            // A key can be unbound, or the second one is no group of statements.
            format!(
                "{a} {}",
                count("b", "").replace("?s <urn:b> ?k", "?s <urn:b> ?v OPTIONAL { ?v <urn:c> ?k }")
            ),
            format!(
                "{a} {}",
                b.replace("} GROUP BY ?k", "} GROUP BY ?k LIMIT 1")
            ),
        ] {
            assert!(!is_joined_by_keys(&other), "{other}");
        }
    }

    #[test]
    fn subquery_is_evaluated_once_at_the_start() {
        for wrap in ["{}", "OPTIONAL {{}}", "MINUS {{}}"] {
            let subquery = "{ SELECT ?s (COUNT(*) AS ?n) WHERE { ?s <urn:q> ?o } GROUP BY ?s }";
            let pattern = wrap.replace("{}", subquery);
            let query = translate(&format!("SELECT ?s WHERE {{ ?s <urn:p> ?v {pattern} }}"))
                .unwrap()
                .query;
            let position = |text: &str| query.find(text).unwrap_or_else(|| panic!("{query}"));
            assert!(position("urn:q") < position("urn:p"), "{query}");
            assert_eq!(query.matches("urn:q").count(), 1, "{query}");
        }
    }

    #[test]
    fn subqueries_import_all_outer_variables() {
        let query = translate(
            "SELECT * WHERE { OPTIONAL { ?w <urn:p> <urn:a> } MINUS { ?y <urn:q> ?z . ?w <urn:p> ?y } }",
        )
        .unwrap()
        .query;
        let calls = query.matches("CALL {").count();
        assert!(calls > 0);
        assert_eq!(query.matches("CALL { WITH *").count(), calls, "{query}");
    }

    #[test]
    fn nested_union_has_a_branch_for_each_side() {
        let query = translate(
            "SELECT ?x WHERE { ?x <urn:p> ?y { { ?x <urn:q> 1 } UNION { ?x <urn:r> 2 } } }",
        )
        .unwrap()
        .query;
        assert_eq!(query.matches("UNION ALL").count(), 1, "{query}");
    }

    #[test]
    fn describe_returns_statements() {
        let query = translate("DESCRIBE <http://example.org/resource>").unwrap();
        assert_eq!(query.query_type, CypherQueryType::Construct);
        assert_eq!(query.construct_template.unwrap().len(), 1);
        assert_eq!(query.paths.len(), 1);
        assert!(query.paths[0].steps.contains(".isBlank"));
        // The pattern is evaluated once for all variables.
        let query = translate("DESCRIBE ?x <urn:a> { ?x <urn:p> ?y }").unwrap();
        assert_eq!(query.paths.len(), 2);
        assert_eq!(query.query.matches("UNION").count(), 1, "{}", query.query);
        assert!(query.query.ends_with("\nLIMIT 100001"), "{}", query.query);
        let names: Vec<_> = (0..5000).map(|i| format!("?v{i}")).collect();
        let query = translate(&format!(
            "DESCRIBE {} {{ ?v1 ?v2 ?v3 BIND(RAND() AS ?v4) }}",
            names.join(" ")
        ))
        .unwrap();
        assert_eq!(query.query.matches("rand()").count(), 1);
        assert_eq!(query.paths.len(), 1);
        assert!(translate("DESCRIBE * {}").unwrap().paths.is_empty());
    }

    #[test]
    fn test_select_star() {
        let result = translate("SELECT * WHERE { ?s ?p ?o }");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("RETURN"));
    }

    #[test]
    fn test_optional_pattern() {
        let result = translate(
            "SELECT ?s ?r WHERE { ?s ?p ?o . OPTIONAL { ?s <http://example.org/q> ?r } }",
        );
        assert!(result.is_ok(), "OPTIONAL should translate successfully");
        let cypher = result.unwrap();
        assert!(cypher.query.contains("OPTIONAL MATCH"));
    }

    #[test]
    fn test_optional_with_filter_expression() {
        let result = translate(
            "SELECT ?s ?r WHERE { ?s <http://example.org/age> ?age . \
             OPTIONAL { ?s <http://example.org/q> ?r . FILTER(?r > 0) } }",
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_filter_and_expression() {
        let result = translate(
            "SELECT ?s WHERE { ?s <http://example.org/x> ?x . FILTER(?x > 1 && ?x < 100) }",
        );
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("AND"));
    }

    #[test]
    fn test_filter_or_expression() {
        let result = translate(
            "SELECT ?s WHERE { ?s <http://example.org/x> ?x . FILTER(?x < 1 || ?x > 100) }",
        );
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("OR"));
    }

    #[test]
    fn test_filter_not_expression() {
        let result = translate("SELECT ?s WHERE { ?s ?p ?o . FILTER(!BOUND(?s)) }");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("NOT"));
    }

    #[test]
    fn test_filter_bound_expression() {
        let result = translate("SELECT ?s WHERE { ?s ?p ?o . FILTER(BOUND(?s)) }");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("IS NOT NULL"));
    }

    #[test]
    fn test_filter_same_term() {
        let result = translate("SELECT ?s WHERE { ?s ?p ?o . FILTER(sameTerm(?s, ?o)) }");
        assert!(result.is_ok());
    }

    #[test]
    fn test_filter_less() {
        let result =
            translate("SELECT ?s WHERE { ?s <http://example.org/age> ?age . FILTER(?age < 18) }");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains('<'));
    }

    #[test]
    fn test_filter_less_or_equal() {
        let result =
            translate("SELECT ?s WHERE { ?s <http://example.org/age> ?age . FILTER(?age <= 18) }");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("<="));
    }

    #[test]
    fn test_filter_greater_or_equal() {
        let result =
            translate("SELECT ?s WHERE { ?s <http://example.org/age> ?age . FILTER(?age >= 18) }");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains(">="));
    }

    #[test]
    fn test_filter_named_node() {
        let result =
            translate("SELECT ?s WHERE { ?s ?p ?o . FILTER(?p = <http://example.org/type>) }");
        assert!(result.is_ok());
    }

    #[test]
    fn test_filter_str_function() {
        let result = translate(r#"SELECT ?s WHERE { ?s ?p ?o . FILTER(str(?s) = "test") }"#);
        assert!(result.is_ok());
    }

    #[test]
    fn test_filter_strlen_function() {
        let result = translate("SELECT ?s WHERE { ?s ?p ?o . FILTER(strlen(str(?s)) > 5) }");
        assert!(result.is_ok());
    }

    #[test]
    fn test_filter_ucase_function() {
        let result = translate(r#"SELECT ?s WHERE { ?s ?p ?o . FILTER(ucase(str(?s)) = "TEST") }"#);
        assert!(result.is_ok());
    }

    #[test]
    fn test_filter_lcase_function() {
        let result = translate(r#"SELECT ?s WHERE { ?s ?p ?o . FILTER(lcase(str(?s)) = "test") }"#);
        assert!(result.is_ok());
    }

    #[test]
    fn test_filter_contains_function() {
        let result =
            translate(r#"SELECT ?s WHERE { ?s ?p ?o . FILTER(contains(str(?s), "example")) }"#);
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.to_uppercase().contains("CONTAINS"));
    }

    #[test]
    fn test_filter_strstarts_function() {
        let result =
            translate(r#"SELECT ?s WHERE { ?s ?p ?o . FILTER(strstarts(str(?s), "http")) }"#);
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("STARTS WITH"));
    }

    #[test]
    fn test_filter_strends_function() {
        let result =
            translate(r#"SELECT ?s WHERE { ?s ?p ?o . FILTER(strends(str(?s), "suffix")) }"#);
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("ENDS WITH"));
    }

    #[test]
    fn test_filter_regex_function() {
        let result = translate(r#"SELECT ?s WHERE { ?s ?p ?o . FILTER(regex(str(?s), ".*")) }"#);
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("=~"));
    }

    #[test]
    fn test_filter_abs_function() {
        let result =
            translate("SELECT ?s WHERE { ?s <http://example.org/n> ?n . FILTER(abs(?n) > 0) }");
        assert!(result.is_ok());
    }

    #[test]
    fn test_filter_ceil_function() {
        let result =
            translate("SELECT ?s WHERE { ?s <http://example.org/n> ?n . FILTER(ceil(?n) > 0) }");
        assert!(result.is_ok());
    }

    #[test]
    fn test_filter_floor_function() {
        let result =
            translate("SELECT ?s WHERE { ?s <http://example.org/n> ?n . FILTER(floor(?n) > 0) }");
        assert!(result.is_ok());
    }

    #[test]
    fn test_filter_round_function() {
        let result =
            translate("SELECT ?s WHERE { ?s <http://example.org/n> ?n . FILTER(round(?n) > 0) }");
        assert!(result.is_ok());
    }

    #[test]
    fn test_filter_in_expression() {
        let result = translate(
            "SELECT ?s WHERE { ?s <http://example.org/type> ?t . \
             FILTER(?t IN (<http://example.org/Person>, <http://example.org/Animal>)) }",
        );
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("t.uri IN `rdf:let_1`"),
            "{}",
            cypher.query
        );
    }

    #[test]
    fn test_filter_if_expression() {
        let result = translate(
            "SELECT ?s WHERE { ?s <http://example.org/x> ?x . \
             FILTER(IF(BOUND(?x), ?x, 0) > 0) }",
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_filter_coalesce_expression() {
        let result = translate(
            "SELECT ?s WHERE { ?s <http://example.org/x> ?x . \
             FILTER(COALESCE(?x, 0) > 0) }",
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_minus_pattern() {
        let result = translate(
            "SELECT ?s WHERE { ?s ?p ?o . \
             MINUS { ?s <http://example.org/exclude> 1 } }",
        );
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("NOT `rdf:exists_"));
    }

    #[test]
    fn test_minus_without_a_shared_variable_removes_nothing() {
        let query = translate("SELECT ?s WHERE { ?s ?p ?o MINUS { ?x <urn:q> ?y } }")
            .unwrap()
            .query;
        assert!(!query.contains("urn:q"), "{query}");
    }

    #[test]
    fn unsupported_functions_are_errors() {
        for filter in [
            "EXISTS { ?s ?q ?x FILTER(MD5(?x) = ?o) }",
            "<urn:unknown>(?o)",
            "ENCODE_FOR_URI(STRUUID()) = \"x\"",
            "REGEX(?o, \"a\", \"g\")",
        ] {
            let error = translate(&format!("SELECT ?s WHERE {{ ?s ?p ?o FILTER({filter}) }}"))
                .unwrap_err()
                .to_string();
            assert!(error.contains("not supported"), "{error}");
        }
    }

    #[test]
    fn nested_expressions_grow_linearly() {
        let length = |levels| {
            let mut expression = "?o".to_string();
            for _ in 0..levels {
                expression = format!("IF(BOUND(?s), UCASE(CONCAT({expression}, \"x\")), ?o)");
            }
            translate(&format!(
                "SELECT * WHERE {{ ?s ?p ?o BIND({expression} AS ?v) }}"
            ))
            .unwrap()
            .query
            .len()
        };
        let (short, long) = (length(3), length(6));
        assert!(long < short * 5 / 2, "grew from {short} to {long} bytes");
    }

    #[test]
    fn test_named_graph_pattern() {
        let cypher = translate(
            "SELECT ?s WHERE { GRAPH <http://example.org/graph> { ?s ?p ?o } ?s <urn:q> ?v }",
        )
        .unwrap()
        .query;
        assert!(
            cypher.contains("(s)-[`rdf:r_0`:`rdf:named`]->(o)"),
            "{cypher}"
        );
        assert!(
            cypher.contains("`rdf:r_0`.graph = 'http://example.org/graph'"),
            "{cypher}"
        );
        // The scope ends with the clause.
        assert!(
            cypher.contains("(s)-[r_1:_unnamed{predicate: 'urn:q'}]->(v)"),
            "{cypher}"
        );
    }

    #[test]
    fn test_graph_variable_joins_statements_in_one_graph() {
        let cypher =
            translate("SELECT ?g WHERE { GRAPH ?g { ?s <urn:p> ?o . ?o <urn:q> ?v } }").unwrap();
        assert_eq!(cypher.variables, ["g"]);
        assert!(
            cypher.query.contains("(r_1.graph + '') = (r_0.graph + '')"),
            "{}",
            cypher.query
        );
        assert!(
            cypher.query.contains("ELSE r_0.graph END AS `rdf:iri:g`"),
            "{}",
            cypher.query
        );
        assert!(!cypher.query.contains("CALL"), "{}", cypher.query);
    }

    #[test]
    fn test_graph_without_a_leading_statement_enumerates_graphs() {
        let all = "`rdf:named`]->() RETURN DISTINCT edge.graph AS ";
        for (query, clause) in [
            ("SELECT * WHERE { GRAPH ?g { } }", all),
            (
                "SELECT * WHERE { GRAPH ?g { OPTIONAL { ?s <urn:p> ?o } } }",
                all,
            ),
            (
                "ASK { GRAPH <urn:g> { } }",
                "{graph: 'urn:g'}]->() RETURN edge.graph AS `rdf:graph_1` LIMIT 1 }",
            ),
        ] {
            let cypher = translate(query).unwrap().query;
            assert!(cypher.contains(clause), "{cypher}");
        }
    }

    #[test]
    fn test_graph_name_is_escaped() {
        let cypher = translate("ASK { GRAPH <urn:it's> { ?s ?p ?o } }")
            .unwrap()
            .query;
        assert!(cypher.contains(r"graph = 'urn:it\'s'"), "{cypher}");
    }

    #[test]
    fn test_values_pattern() {
        let result = translate(
            "SELECT ?s WHERE { \
             VALUES ?s { <http://example.org/a> <http://example.org/b> } \
             ?s ?p ?o }",
        );
        assert!(result.is_ok(), "VALUES failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher
                .query
                .contains("`s`: {uri: 'http://example.org/b', isBlank: false}"),
            "VALUES should list its terms, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_values_multi_variable() {
        let result = translate(
            "SELECT ?name ?age WHERE { \
             VALUES (?name ?age) { (\"Alice\" 30) (\"Bob\" 25) } \
             ?s <http://example.org/name> ?name . \
             ?s <http://example.org/age> ?age }",
        );
        assert!(
            result.is_ok(),
            "Multi-variable VALUES failed: {:?}",
            result.err()
        );
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("UNWIND"),
            "Multi-variable VALUES should use UNWIND, got: {}",
            cypher.query
        );
        for name in ["name", "age"] {
            assert!(
                cypher.query.contains(&format!(
                    "{name}.datatype = `rdf:values_2`.`{name}`.datatype"
                )),
                "Should compare both VALUES columns with exact literal datatypes, got: {}",
                cypher.query
            );
        }
    }

    #[test]
    fn test_service_returns_error() {
        let result = translate(
            "SELECT ?s WHERE { \
             SERVICE <http://endpoint.example.org/sparql> { ?s ?p ?o } }",
        );
        assert!(result.is_err(), "SERVICE clause should return an error");
        assert!(result.unwrap_err().to_string().contains("SERVICE"));
    }

    #[test]
    fn test_bind_extend_pattern() {
        let result = translate(
            "SELECT ?s ?upper WHERE { \
             ?s <http://example.org/name> ?name . \
             BIND(ucase(?name) AS ?upper) }",
        );
        assert!(result.is_ok(), "BIND failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(cypher.variables.contains(&"upper".to_string()));
        assert!(
            cypher.query.contains("WITH *,") || cypher.query.contains("WITH * ,"),
            "BIND should produce WITH *, got: {}",
            cypher.query
        );
        assert!(
            cypher.query.contains("AS upper"),
            "BIND should produce AS upper, got: {}",
            cypher.query
        );
        assert!(
            cypher.query.contains("toUpper("),
            "BIND(ucase(...)) should translate to toUpper, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_bind_simple_expression() {
        let result = translate(
            "SELECT ?s ?label WHERE { \
             ?s <http://example.org/name> ?name . \
             BIND(str(?name) AS ?label) }",
        );
        assert!(
            result.is_ok(),
            "BIND simple expression failed: {:?}",
            result.err()
        );
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("WITH *"),
            "Should contain WITH *, got: {}",
            cypher.query
        );
        assert!(
            cypher.query.contains("AS label"),
            "Should contain AS label, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_bind_variable_in_projection() {
        let result = translate(
            "SELECT ?s ?upper WHERE { \
             ?s <http://example.org/name> ?name . \
             BIND(ucase(?name) AS ?upper) }",
        );
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(
            cypher.variables.contains(&"upper".to_string()),
            "Bound variable should appear in projection"
        );
    }

    #[test]
    fn labelled_blank_nodes_are_limited() {
        let query = |calls: usize| {
            let nodes = vec!["BNODE(STR(?o))"; calls].join(", ");
            translate(&format!(
                "SELECT (COALESCE({nodes}) AS ?b) WHERE {{ ?s ?p ?o }}"
            ))
        };
        assert!(query(64).is_ok());
        // Calls in `ORDER BY` count once, although each branch has a copy.
        let nodes = vec!["BNODE(STR(?o))"; 32].join(", ");
        let union = vec!["{ ?s ?p ?o }"; 5].join(" UNION ");
        translate(&format!(
            "SELECT * {{ {union} }} ORDER BY COALESCE({nodes})"
        ))
        .unwrap();
        let error = query(65).unwrap_err().to_string();
        assert!(
            error.contains("More than 64 calls of BNODE with a label"),
            "{error}"
        );
    }

    #[test]
    fn bind_projection_keeps_the_kind_and_metadata_of_the_chosen_term() {
        let query = translate(
            "SELECT ?mixed ?tagged WHERE {
                BIND(IF(true, <urn:a>, \"text\") AS ?mixed)
                BIND(COALESCE(\"a\"@EN, \"b\"@fr) AS ?tagged)
            }",
        )
        .unwrap()
        .query;
        assert!(
            query.contains(
                "ELSE {uri: 'urn:a', isBlank: false} END WHEN false THEN {value: 'text', \
                 datatype: 'http://www.w3.org/2001/XMLSchema#string', language: null} END \
                 AS `rdf:term:mixed`"
            ),
            "{query}"
        );
        let lang = "'http://www.w3.org/1999/02/22-rdf-syntax-ns#langString'";
        assert!(
            query.contains(&format!(
                "coalesce({{value: 'a', datatype: {lang}, language: 'en'}}, \
                 {{value: 'b', datatype: {lang}, language: 'fr'}}) AS `rdf:term:tagged`"
            )),
            "{query}"
        );
    }

    #[test]
    fn order_by_variables_that_are_not_bound_are_null() {
        for query in [
            "SELECT ?s WHERE { ?s <urn:p> ?o } ORDER BY ?missing",
            "SELECT ?s WHERE { ?s <urn:p> ?o } ORDER BY (?missing + 1)",
        ] {
            let query = translate(query).unwrap().query;
            assert!(!query.contains("missing"), "{query}");
            assert!(query.ends_with("ORDER BY `rdf:order:0` IS NOT NULL, `rdf:order:0`"));
        }
        // Each branch of a UNION computes the key from its own variables.
        let query =
            translate("SELECT ?s WHERE { { ?s <urn:p> ?n } UNION { ?s <urn:q> ?m } } ORDER BY ?n")
                .unwrap()
                .query;
        assert_eq!(query.matches("null AS `rdf:order:0`").count(), 1, "{query}");
    }

    #[test]
    fn chained_bind_terms_reference_earlier_aliases() {
        let mut sparql = String::from("SELECT ?v20 WHERE { ?s <urn:p> ?o BIND(\"a\"@en AS ?v0)");
        for i in 1..=20 {
            let previous = i - 1;
            sparql.push_str(&format!(
                " BIND(IF(BOUND(?s), ?v{previous}, COALESCE(?v{previous}, ?v{previous})) AS ?v{i})"
            ));
        }
        sparql.push_str(" } ORDER BY ?v20");
        let query = translate(&sparql).unwrap().query;
        assert!(
            query.len() < 20_000,
            "translation grew to {} bytes",
            query.len()
        );
        assert!(query.contains(
            "CASE s IS NOT NULL WHEN true THEN `rdf:term:v19` \
             WHEN false THEN coalesce(`rdf:term:v19`, `rdf:term:v19`) END AS `rdf:term:v20`"
        ));
        assert_eq!(query.matches("language: 'en'").count(), 1);
    }

    #[test]
    fn test_bind_without_preceding_match() {
        let query = translate("SELECT ?x WHERE { BIND(42 AS ?x) }")
            .unwrap()
            .query;
        assert!(query.starts_with("UNWIND [0] AS"), "{query}");
        assert!(query.contains("{value: '42'"), "{query}");
        assert!(!query.contains("MATCH"), "{query}");
    }

    #[test]
    fn test_select_with_limit_and_offset() {
        let result = translate("SELECT ?s WHERE { ?s ?p ?o } LIMIT 10 OFFSET 5");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("LIMIT 10"));
        assert!(cypher.query.contains("SKIP 5"));
    }

    // --- Arithmetic expression tests (#65) ---

    #[test]
    fn test_arithmetic_addition() {
        let result = translate(
            "SELECT ?s WHERE { ?s <http://example.org/a> ?a . ?s <http://example.org/b> ?b . FILTER(?a + ?b > 10) }",
        );
        assert!(result.is_ok(), "Addition failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains('+'),
            "Should contain +, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_arithmetic_subtraction() {
        let result = translate(
            "SELECT ?s WHERE { ?s <http://example.org/a> ?a . ?s <http://example.org/b> ?b . FILTER(?a - ?b < 5) }",
        );
        assert!(result.is_ok(), "Subtraction failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains(" - "),
            "Should contain subtraction operator, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_arithmetic_multiplication() {
        let result =
            translate("SELECT ?s WHERE { ?s <http://example.org/a> ?a . FILTER(?a * 2 > 100) }");
        assert!(result.is_ok(), "Multiplication failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains(" * "),
            "Should contain multiplication operator, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_arithmetic_division() {
        let result =
            translate("SELECT ?s WHERE { ?s <http://example.org/a> ?a . FILTER(?a / 2 < 50) }");
        assert!(result.is_ok(), "Division failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains(" / "),
            "Should contain division operator, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_arithmetic_nested() {
        let result = translate(
            "SELECT ?s WHERE { ?s <http://example.org/a> ?a . ?s <http://example.org/b> ?b . FILTER((?a + ?b) * 2 > 10) }",
        );
        assert!(
            result.is_ok(),
            "Nested arithmetic failed: {:?}",
            result.err()
        );
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains('+'),
            "Should contain +, got: {}",
            cypher.query
        );
        assert!(
            cypher.query.contains('*'),
            "Should contain *, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_unary_minus() {
        let result =
            translate("SELECT ?s WHERE { ?s <http://example.org/a> ?a . FILTER(-?a > 0) }");
        assert!(result.is_ok(), "Unary minus failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("-("),
            "Should contain negation, got: {}",
            cypher.query
        );
    }

    // --- NOT IN expression test (#66) ---

    #[test]
    fn test_not_in_expression() {
        let result = translate(
            "SELECT ?s ?type WHERE { ?s <http://example.org/type> ?type . \
             FILTER(?type NOT IN (\"A\", \"B\")) }",
        );
        assert!(result.is_ok(), "NOT IN failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("NOT ("),
            "Should contain NOT applied to expression, got: {}",
            cypher.query
        );
        assert!(
            cypher.query.contains(" IN ["),
            "Should contain IN list expression, got: {}",
            cypher.query
        );
    }

    // --- String function tests (#73) ---

    #[test]
    fn test_substr_two_args() {
        let result = translate(
            "SELECT ?s ?name WHERE { ?s <http://example.org/name> ?name . FILTER(SUBSTR(?name, 1) = \"A\") }",
        );
        assert!(result.is_ok(), "SUBSTR(2 args) failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("substring(") && cypher.query.contains("- 1"),
            "Should contain substring with 1-indexed adjustment (- 1), got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_substr_three_args() {
        let result = translate(
            "SELECT ?s ?name WHERE { ?s <http://example.org/name> ?name . FILTER(SUBSTR(?name, 1, 5) = \"Alice\") }",
        );
        assert!(result.is_ok(), "SUBSTR(3 args) failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("substring(") && cypher.query.contains("- 1"),
            "Should contain substring with 1-indexed adjustment (- 1), got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_concat_function() {
        let result = translate(
            "SELECT ?s WHERE { ?s <http://example.org/first> ?first . ?s <http://example.org/last> ?last . \
             FILTER(CONCAT(?first, ?last) = \"JohnDoe\") }",
        );
        assert!(result.is_ok(), "CONCAT failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains('+'),
            "CONCAT should use + operator, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_replace_function() {
        let result = translate(
            "SELECT ?s ?name WHERE { ?s <http://example.org/name> ?name . \
             FILTER(REPLACE(?name, \"old\", \"new\") = \"new\") }",
        );
        assert!(result.is_ok(), "REPLACE failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("string.replaceRegEx("),
            "Should contain replace, got: {}",
            cypher.query
        );
    }

    #[test]
    fn known_regular_expressions_are_single_literals() {
        for (expression, pattern) in [
            (r#"REGEX(?o, "^a.*b")"#, "=~ '^a.*b'"),
            (r#"REGEX(?o, "^a.*b", "i")"#, "=~ '(?i)^a.*b'"),
            (r#"REGEX(?o, "a.b", "q")"#, r"=~ 'a\\.b'"),
            (r#"REGEX(?o, "a\\b'", "qis")"#, r"=~ '(?i)a\\\\b\''"),
            (r#"REPLACE(?o, "a", "x", "i")"#, ".value, '(?i)a', 'x')"),
            (
                r#"REPLACE(?o, "a.", "$0", "qi")"#,
                r".value, '(?i)a\\.', '$0')",
            ),
            (r#"REPLACE(?o, "(a)", "<$1>", "s")"#, ".value, '(?s)(a)', "),
            (r#"REPLACE(?o, "\\w", ?s, "i")"#, r".value, '(?i)\\w', "),
        ] {
            let query = translate(&format!("SELECT ({expression} AS ?r) {{ ?s <urn:p> ?o }}"))
                .unwrap()
                .query;
            assert!(query.contains(pattern), "{pattern}: {query}");
        }
    }

    #[test]
    fn test_lang_function() {
        let result = translate(
            "SELECT ?s ?name WHERE { ?s <http://example.org/name> ?name . FILTER(LANG(?name) = \"en\") }",
        );
        assert!(result.is_ok(), "LANG failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("coalesce(") && cypher.query.contains(".language"),
            "Should contain coalesce(...language, ''), got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_datatype_function() {
        let result = translate(
            "SELECT ?s ?age WHERE { ?s <http://example.org/age> ?age . \
             FILTER(DATATYPE(?age) = <http://www.w3.org/2001/XMLSchema#integer>) }",
        );
        assert!(result.is_ok(), "DATATYPE failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains(".datatype"),
            "Should contain .datatype, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_str_variable_reads_term_value() {
        let result = translate(
            "SELECT ?s ?label WHERE { ?s <http://example.org/name> ?name . \
             BIND(STR(?name) AS ?label) }",
        );
        assert!(result.is_ok(), "STR failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("coalesce(name.uri, name.value)")
                && cypher
                    .query
                    .contains("CASE WHEN coalesce(name.isBlank, false) OR"),
            "STR(?var) must not pass a node to toString, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_str_bind_variable_uses_to_string() {
        let result =
            translate("SELECT ?label WHERE { BIND(\"Alice\" AS ?x) BIND(STR(?x) AS ?label) }");
        assert!(result.is_ok(), "STR failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("RETURN `rdf:term:label` AS label")
                && !cypher.query.contains(" x.value"),
            "STR(?bindVar) must not access node properties, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_str_bind_alias_of_node_reads_term_value() {
        let result = translate(
            "ASK { ?s <http://example.org/p> ?o . BIND(?o AS ?x) \
             FILTER(STR(?x) = \"http://example.org/target\") }",
        );
        assert!(result.is_ok(), "STR failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("coalesce(x.uri, x.value)"),
            "BIND alias of a node must use node properties, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_str_bind_scalar_does_not_leak_across_union() {
        let result = translate(
            "SELECT ?s WHERE { { ?s <http://example.org/p> ?o . BIND(\"Alice\" AS ?x) } \
             UNION { ?s <http://example.org/q> ?x . \
             FILTER(STR(?x) = \"http://example.org/target\") } }",
        );
        assert!(result.is_ok(), "STR failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("coalesce(x.uri, x.value)"),
            "Node ?x in a later UNION branch must use node properties, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_str_of_an_expression_reads_its_value() {
        let query = translate(
            "SELECT ?s ?label WHERE { ?s <http://example.org/name> ?name . \
             BIND(STR(UCASE(?name)) AS ?label) }",
        )
        .unwrap()
        .query;
        assert!(query.contains("toUpper(name.value)"), "{query}");
    }

    // --- Type-checking function tests (#74) ---

    #[test]
    fn test_is_iri() {
        let result = translate("SELECT ?s ?o WHERE { ?s ?p ?o . FILTER(isIRI(?o)) }");
        assert!(result.is_ok(), "isIRI failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains(".uri IS NOT NULL")
                && cypher.query.contains("isBlank")
                && cypher.query.contains("false"),
            "Should check uri IS NOT NULL and isBlank = false, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_is_blank() {
        let result = translate("SELECT ?s ?o WHERE { ?s ?p ?o . FILTER(isBlank(?o)) }");
        assert!(result.is_ok(), "isBlank failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("ELSE coalesce(o.isBlank, false) END"),
            "Should check isBlank, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_is_literal() {
        let result = translate("SELECT ?s ?o WHERE { ?s ?p ?o . FILTER(isLiteral(?o)) }");
        assert!(result.is_ok(), "isLiteral failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("value IS NOT NULL"),
            "Should contain value IS NOT NULL, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_is_numeric() {
        let result = translate("SELECT ?s ?o WHERE { ?s ?p ?o . FILTER(isNumeric(?o)) }");
        assert!(result.is_ok(), "isNumeric failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("toFloat(") && cypher.query.contains("IS NOT NULL"),
            "Should contain toFloat(...) IS NOT NULL, got: {}",
            cypher.query
        );
    }

    // --- EXISTS / NOT EXISTS tests (#67) ---

    #[test]
    fn filters_for_strings_compare_the_text_first() {
        let conditions = |filter: &str| {
            let query = format!("SELECT * {{ ?s <urn:p> ?o FILTER({filter}) }}");
            let query = translate(&query).unwrap().query;
            query.matches("WHERE o.value = 'it\\'s' AND ").count()
        };
        for filter in [
            "?o = \"it's\"",
            "\"it's\"@en = ?o",
            "?s != <urn:a> && ?o = \"it's\"",
        ] {
            assert_eq!(conditions(filter), 1, "{filter}");
        }
        // These can be true for other texts.
        for filter in [
            "!(?o = \"it's\")",
            "?o = \"it's\" || ?s = <urn:a>",
            "?o != \"it's\"",
        ] {
            assert_eq!(conditions(filter), 0, "{filter}");
        }
        let number = translate("SELECT * { ?s <urn:p> ?o FILTER(?o = 1) }").unwrap();
        assert!(!number.query.contains("o.value = '1'"), "{}", number.query);
    }

    #[test]
    fn ask_and_exists_stop_at_the_first_solution() {
        let ask = translate("ASK { ?s <urn:p> ?o }").unwrap().query;
        assert_eq!(ask.matches(FIRST_MATCH).count(), 1, "{ask}");
        let both = "ASK { ?s <urn:p> ?o FILTER(EXISTS { ?s <urn:q> 1 } && ?o != 1) }";
        let both = translate(both).unwrap().query;
        assert_eq!(both.matches(FIRST_MATCH).count(), 2, "{both}");
    }

    #[test]
    fn single_statements_in_exists_are_conditions() {
        const TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
        let query = |clauses: &str| {
            let query = format!("SELECT * {{ ?s <urn:p> ?o {clauses} }}");
            translate(&query).unwrap().query
        };
        let class = format!("(s)-[:type{{predicate: '{TYPE}'}}]->({{uri: 'urn:C'}})");
        for (clauses, condition) in [
            (
                "FILTER EXISTS { ?s <urn:x:q> ?x }",
                "(s)-[:_unnamed{predicate: 'urn:x:q'}]->()",
            ),
            (
                "FILTER NOT EXISTS { ?s <urn:x:q> [] }",
                "NOT (s)-[:_unnamed{predicate: 'urn:x:q'}]->()",
            ),
            (
                "FILTER NOT EXISTS { ?x <urn:x:q> ?s }",
                "NOT ()-[:_unnamed{predicate: 'urn:x:q'}]->(s)",
            ),
            (
                "FILTER(!EXISTS { ?o <urn:x:q> ?s } && ?o != 1)",
                "NOT (o)-[:_unnamed{predicate: 'urn:x:q'}]->(s)",
            ),
            ("FILTER EXISTS { ?s a <urn:C> }", class.as_str()),
            (
                "MINUS { ?s <urn:x:q> ?x }",
                "NOT (s)-[:_unnamed{predicate: 'urn:x:q'}]->()",
            ),
        ] {
            let query = query(clauses);
            assert!(query.contains(condition), "{condition}: {query}");
            assert!(!query.contains(FIRST_MATCH), "{query}");
        }
        for clauses in [
            // Not the condition of a filter
            "FILTER(EXISTS { ?s <urn:x:q> ?x } || ?o = 1)",
            "BIND(EXISTS { ?s <urn:x:q> ?x } AS ?b)",
            // More than one statement, or a condition of its own
            "FILTER EXISTS { ?s <urn:x:q> ?x . ?x <urn:x:r> ?y }",
            "FILTER EXISTS { ?s <urn:x:q> ?x FILTER(?x > 1) }",
            "FILTER EXISTS { ?s <urn:x:q> ?x, ?x }",
            // Nothing known, the same new node twice, or a constant that needs the index
            "FILTER EXISTS { ?x <urn:x:q> ?y }",
            "FILTER EXISTS { ?s ?x ?y }",
            "FILTER EXISTS { ?x <urn:x:q> ?x }",
            "FILTER EXISTS { ?s <urn:x:q> <urn:a> }",
            "FILTER EXISTS { <urn:a> <urn:x:q> ?s }",
            // The variable can be unbound, or have a value without a node.
            "OPTIONAL { ?s <urn:x:r> ?x } FILTER EXISTS { ?x <urn:x:q> ?y }",
            "BIND(<urn:a> AS ?x) FILTER EXISTS { ?x <urn:x:q> ?y }",
            "FILTER EXISTS { GRAPH <urn:g> { ?s <urn:x:q> ?x } }",
        ] {
            let query = query(clauses);
            assert!(query.contains("count(*) > 0 AS"), "{clauses}: {query}");
        }
        let graphs = "SELECT * FROM <urn:g> { ?s <urn:p> ?o FILTER EXISTS { ?s <urn:x:q> ?x } }";
        assert!(translate(graphs).unwrap().query.contains(FIRST_MATCH));
    }

    #[test]
    fn test_filter_exists() {
        let result = translate(
            "SELECT ?s WHERE { ?s <http://example.org/name> ?name . \
             FILTER EXISTS { ?s <http://example.org/email> \"a@example.org\" } }",
        );
        assert!(result.is_ok(), "FILTER EXISTS failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("RETURN count(*) > 0 AS `rdf:exists_"),
            "Should evaluate the pattern for each row, got: {}",
            cypher.query
        );
        assert!(
            cypher.query.contains("example.org/email"),
            "EXISTS body should reference the inner predicate, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_filter_not_exists() {
        let result = translate(
            "SELECT ?s WHERE { ?s <http://example.org/name> ?name . \
             FILTER NOT EXISTS { ?s <http://example.org/deleted> true } }",
        );
        assert!(
            result.is_ok(),
            "FILTER NOT EXISTS failed: {:?}",
            result.err()
        );
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("NOT (`rdf:exists_"),
            "Should negate the result of the pattern, got: {}",
            cypher.query
        );
        assert!(
            cypher.query.contains("example.org/deleted"),
            "NOT EXISTS body should reference the inner predicate, got: {}",
            cypher.query
        );
    }
}
