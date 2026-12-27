//! SPARQL to Cypher Translator
//!
//! Translates SPARQL queries to Cypher queries for execution against `FalkorDB`.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use falkorsemantic_parser::rdf::{Iri, Literal};
use falkorsemantic_parser::sparql::{
    ConstructQuery, GraphPattern, OrderCondition, Query, TermPattern, Variable,
};
use spargebra::algebra::{Expression as SparqlExpression, GraphPattern as SparqlPattern};
use spargebra::term::{GroundTerm, Variable as SparqlVariable};

use super::expression::{literal_term_map, node_term_map, same_term, Operand};
use super::optimizer::JoinOrderOptimizer;
use crate::graph::{escape_cypher_literal, escape_cypher_string, NAMED_STATEMENT_TYPE};
use crate::MapperError;

pub(super) const IRI_COLUMN_PREFIX: &str = "rdf:iri:";
/// Hidden sort keys are computed before RDF terms are projected as maps.
const ORDER_COLUMN_PREFIX: &str = "rdf:order:";
/// Each scalar BIND keeps its RDF term in a hidden alias, so later expressions
/// reference it instead of copying its projection.
const TERM_COLUMN_PREFIX: &str = "rdf:term:";
const SOLUTION_COLUMN: &str = "`rdf:solution`";

struct SolutionPlan<'a> {
    pattern: &'a GraphPattern,
    projection: Option<&'a [Variable]>,
    distinct: bool,
    order_by: &'a [OrderCondition],
    limit: Option<usize>,
    offset: Option<usize>,
}

enum PatternPart {
    Match(String),
    Clause(String),
}

impl PatternPart {
    fn text(&self) -> &str {
        match self {
            Self::Match(text) | Self::Clause(text) => text,
        }
    }
}

#[derive(Default)]
struct PatternBody {
    match_parts: Vec<PatternPart>,
    where_parts: Vec<String>,
    bound_vars: HashSet<Variable>,
}

/// Translates SPARQL queries to Cypher
#[derive(Debug, Default)]
pub struct SparqlToCypher {
    /// Variable counter for generating unique Cypher variables
    var_counter: Cell<usize>,
}

impl SparqlToCypher {
    /// Create a new translator
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Translate a SPARQL query to Cypher
    pub fn translate(&self, query: &Query) -> Result<CypherQuery, MapperError> {
        let mut context = TranslationContext {
            var_counter: self.var_counter.get(),
            constructing: matches!(query, Query::Construct(_)),
            ..TranslationContext::default()
        };
        let result = context.translate(query);
        self.var_counter.set(context.var_counter);
        result
    }
}

#[derive(Clone, Default)]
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
}

impl Bindings {
    fn contains(&self, name: &str) -> bool {
        self.nodes.contains_key(name)
            || self.value_vars.contains_key(name)
            || self.predicate_iris.contains_key(name)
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
}

#[derive(Default)]
pub(super) struct TranslationContext {
    var_counter: usize,
    pub(super) bindings: Bindings,
    /// Variables an expression can use. Others are unbound, even if an enclosing
    /// pattern binds them.
    pub(super) scope: HashSet<String>,
    /// Clauses an expression needs before the clause that evaluates it.
    hoisted: Vec<String>,
    /// `None` matches the default graph.
    active_graph: Option<ActiveGraph>,
    /// For the pattern of a `MINUS`: the terms that `VALUES` and `BIND` give each
    /// variable, before they join with the solution outside.
    contributed: HashMap<String, Vec<String>>,
    constructing: bool,
}

impl TranslationContext {
    fn translate(&mut self, query: &Query) -> Result<CypherQuery, MapperError> {
        match query {
            Query::Select(select) => self.translate_solutions(&SolutionPlan {
                pattern: &select.pattern,
                projection: select.projection.as_deref(),
                distinct: select.distinct,
                order_by: select.order_by.as_deref().unwrap_or_default(),
                limit: select.limit,
                offset: select.offset,
            }),
            Query::Ask(ask) => self.translate_ask(&ask.pattern),
            Query::Construct(construct) => self.translate_construct(construct),
            Query::Describe(_) => Err(MapperError::MappingError(
                "DESCRIBE queries not yet supported".into(),
            )),
        }
    }

    fn translate_solutions(&mut self, plan: &SolutionPlan<'_>) -> Result<CypherQuery, MapperError> {
        // Check if the top-level pattern is a UNION
        if let spargebra::algebra::GraphPattern::Union { .. } = plan.pattern.inner() {
            return self.translate_solution_union(plan);
        }

        let mut body = self.translate_graph_pattern(plan.pattern.inner())?;
        let mut cypher = self.render_body(&mut body);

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

        Ok(CypherQuery {
            query: cypher,
            variables: return_vars.iter().map(|v| v.name.clone()).collect(),
            query_type: CypherQueryType::Select,
            construct_template: None,
        })
    }

    fn translate_solution_union(
        &mut self,
        plan: &SolutionPlan<'_>,
    ) -> Result<CypherQuery, MapperError> {
        // Flatten nested UNIONs into a list of branches
        let mut branches = Vec::new();
        Self::flatten_union(plan.pattern.inner(), &mut branches);

        // Single pass: process each branch once, collecting match/where parts and variables
        let mut processed_branches = Vec::with_capacity(branches.len());
        let mut all_vars = HashSet::new();
        let mut iri_columns = HashSet::new();
        for branch in branches {
            let body = self.translate_graph_pattern(branch)?;
            all_vars.extend(body.bound_vars.iter().cloned());
            // Leave fresh bindings for the next branch without copying these.
            let bindings = std::mem::take(&mut self.bindings);
            iri_columns.extend(bindings.predicate_iris.keys().cloned());
            processed_branches.push((body, bindings));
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
        for (mut body, bindings) in processed_branches {
            self.bindings = bindings;
            let mut cypher = self.render_body(&mut body);
            self.append_projection(
                &mut cypher,
                plan,
                &return_vars,
                &iri_columns,
                &body.bound_vars,
                true,
            )?;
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
        let order_keys = order_by
            .iter()
            .map(|condition| self.order_key(condition.expression.inner()))
            .collect::<Result<Vec<_>, _>>()?;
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

    /// Translate an ASK query
    fn translate_ask(&mut self, pattern: &GraphPattern) -> Result<CypherQuery, MapperError> {
        let mut body = self.translate_graph_pattern(pattern.inner())?;
        let mut cypher = self.render_body(&mut body);
        cypher.push_str("\nRETURN count(*) > 0 AS result");

        Ok(CypherQuery {
            query: cypher,
            variables: vec!["result".to_string()],
            query_type: CypherQueryType::Ask,
            construct_template: None,
        })
    }

    /// Translate a CONSTRUCT query
    fn translate_construct(
        &mut self,
        construct: &ConstructQuery,
    ) -> Result<CypherQuery, MapperError> {
        if construct.dataset.is_some() {
            return Err(MapperError::MappingError(
                "FROM and FROM NAMED are not yet supported for CONSTRUCT".into(),
            ));
        }

        // Collect unique variables referenced in the template (in order of first appearance)
        let mut template_vars: Vec<Variable> = Vec::new();
        let mut seen_vars: HashSet<String> = HashSet::new();

        // Build the template, recording which variables are needed
        let mut template_triples: Vec<TemplateTriple> = Vec::new();
        for triple in &construct.template {
            let subject =
                Self::term_to_template(&triple.subject, &mut template_vars, &mut seen_vars)?;
            let predicate =
                Self::term_to_template(&triple.predicate, &mut template_vars, &mut seen_vars)?;
            let object =
                Self::term_to_template(&triple.object, &mut template_vars, &mut seen_vars)?;
            template_triples.push(TemplateTriple {
                subject,
                predicate,
                object,
            });
        }

        // Constant templates without blank nodes produce at most one distinct graph.
        let limit = if template_vars.is_empty()
            && template_triples.iter().all(|triple| {
                !matches!(triple.subject, TemplateTerm::BlankNode(_))
                    && !matches!(triple.object, TemplateTerm::BlankNode(_))
            }) {
            Some(construct.limit.unwrap_or(1).min(1))
        } else {
            construct.limit
        };
        let mut query = self.translate_solutions(&SolutionPlan {
            pattern: &construct.pattern,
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
        })
    }

    fn translate_graph_pattern(
        &mut self,
        pattern: &SparqlPattern,
    ) -> Result<PatternBody, MapperError> {
        let mut body = PatternBody::default();
        self.process_pattern(
            pattern,
            &mut body.match_parts,
            &mut body.where_parts,
            &mut body.bound_vars,
        )?;
        Ok(body)
    }

    fn render_body(&mut self, body: &mut PatternBody) -> String {
        self.ensure_row(&mut body.match_parts);
        let mut cypher = Self::build_match_clause(&body.match_parts);
        if !body.where_parts.is_empty() {
            write!(cypher, "\nWHERE {}", body.where_parts.join(" AND ")).unwrap();
        }
        cypher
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
            match_parts.push(PatternPart::Clause(format!(
                "WHERE {}",
                where_parts.join(" AND ")
            )));
            where_parts.clear();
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
        let condition = self.condition(expr)?;
        self.flush_hoisted(match_parts, where_parts);
        self.ensure_row(match_parts);
        where_parts.push(condition);
        Ok(())
    }

    /// Build a MATCH clause from parts, properly separating OPTIONAL MATCH and
    /// WITH clauses from regular MATCH patterns.
    fn build_match_clause(match_parts: &[PatternPart]) -> String {
        let mut cypher = String::new();
        let mut current_patterns = Vec::new();

        for part in match_parts {
            match part {
                PatternPart::Match(pattern) => current_patterns.push(pattern.as_str()),
                PatternPart::Clause(clause) => {
                    Self::flush_matches(&mut cypher, &mut current_patterns);
                    if !cypher.is_empty() {
                        cypher.push('\n');
                    }
                    cypher.push_str(clause);
                }
            }
        }
        Self::flush_matches(&mut cypher, &mut current_patterns);
        cypher
    }

    fn flush_matches(cypher: &mut String, patterns: &mut Vec<&str>) {
        if !patterns.is_empty() {
            if !cypher.is_empty() {
                cypher.push('\n');
            }
            write!(cypher, "MATCH {}", patterns.join(", ")).unwrap();
            patterns.clear();
        }
    }

    fn join_match_parts(parts: &[PatternPart]) -> String {
        parts
            .iter()
            .map(PatternPart::text)
            .collect::<Vec<_>>()
            .join(", ")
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
                let mut matches = Vec::with_capacity(patterns.len());
                for triple in patterns {
                    let (match_part, conditions, vars) = self.translate_triple_pattern(triple)?;
                    matches.push((triple, match_part));
                    where_parts.extend(conditions);
                    bound_vars.extend(vars);
                }
                // Lower in input order: variable-predicate bindings depend on what is already bound.
                JoinOrderOptimizer::order_bgp(&mut matches);
                match_parts.extend(
                    matches
                        .into_iter()
                        .map(|(_, part)| PatternPart::Match(part)),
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
                self.process_pattern(second, match_parts, where_parts, bound_vars)?;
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
                self.process_filter(expr, match_parts, where_parts, bound_vars)?;
            }
            GP::Union { .. } => {
                // Top-level UNION is handled in translate_solution_union().
                // Nested UNION (e.g. UNION inside a JOIN) is not yet supported
                // because Cypher UNION must appear at the top level.
                return Err(MapperError::MappingError(
                    "Nested SPARQL UNION patterns are not yet supported. \
                     UNION must be the top-level graph pattern in the query."
                        .into(),
                ));
            }
            GP::Extend {
                inner,
                variable,
                expression,
            } => {
                self.process_pattern(inner, match_parts, where_parts, bound_vars)?;
                self.process_bind(
                    variable.as_str(),
                    expression,
                    match_parts,
                    where_parts,
                    bound_vars,
                )?;
                bound_vars.insert(Variable::from(variable.clone()));
            }
            GP::OrderBy { .. }
            | GP::Distinct { .. }
            | GP::Reduced { .. }
            | GP::Project { .. }
            | GP::Slice { .. }
            | GP::Group { .. }
                if self.constructing =>
            {
                return Err(MapperError::MappingError(
                    "Subqueries and grouping are not yet supported for CONSTRUCT".into(),
                ));
            }
            GP::OrderBy { inner, .. } | GP::Distinct { inner } | GP::Reduced { inner } => {
                self.process_pattern(inner, match_parts, where_parts, bound_vars)?;
            }
            GP::Project { inner, variables } => {
                self.process_pattern(inner, match_parts, where_parts, bound_vars)?;
                for v in variables {
                    bound_vars.insert(Variable::from(v.clone()));
                }
            }
            GP::Slice { inner, .. } => {
                self.process_pattern(inner, match_parts, where_parts, bound_vars)?;
            }
            GP::Graph { name, inner } => {
                self.process_graph(name, inner, match_parts, where_parts, bound_vars)?;
            }
            GP::Group { inner, .. } => {
                self.process_pattern(inner, match_parts, where_parts, bound_vars)?;
            }
            GP::Values {
                variables,
                bindings,
            } => {
                self.process_values(variables, bindings, match_parts, where_parts, bound_vars)?;
            }
            GP::Service { .. } => {
                return Err(MapperError::MappingError(
                    "SERVICE clause not supported".into(),
                ));
            }
            GP::Path {
                subject,
                path: _,
                object,
            } => {
                if self.constructing {
                    return Err(MapperError::MappingError(
                        "Property paths are not yet supported for CONSTRUCT".into(),
                    ));
                }
                // Property path - simplified translation
                let (subj_var, subj_cond) = self.pattern_term_to_cypher(subject)?;
                let (obj_var, obj_cond) = self.pattern_term_to_cypher(object)?;

                // Basic path translation (simplified)
                let path = format!("`rdf:{}`", self.next_var("path"));
                let path_pattern = format!("{path} = ({subj_var})-[*]->({obj_var})");
                match_parts.push(PatternPart::Match(path_pattern));
                let edge_scope = match self.active_graph.as_ref() {
                    None => format!("type(edge) <> '{NAMED_STATEMENT_TYPE}'"),
                    Some(ActiveGraph {
                        name: Some(name), ..
                    }) => {
                        format!("type(edge) = '{NAMED_STATEMENT_TYPE}' AND edge.graph = {name}")
                    }
                    Some(_) => {
                        return Err(MapperError::MappingError(
                            "Property path in a GRAPH clause has no graph to match".into(),
                        ))
                    }
                };
                where_parts.push(format!(
                    "all(edge IN relationships({path}) WHERE {edge_scope})"
                ));

                if let Some(cond) = subj_cond {
                    where_parts.push(cond);
                }
                if let Some(cond) = obj_cond {
                    where_parts.push(cond);
                }

                self.add_term_variable(subject, bound_vars);
                self.add_term_variable(object, bound_vars);
            }
            GP::Minus { left, right } => {
                self.process_pattern(left, match_parts, where_parts, bound_vars)?;
                let outer = self.bindings.clone();
                let contributed = std::mem::take(&mut self.contributed);
                let minus = self.translate_graph_pattern(right);
                self.bindings = outer;
                let contributed = std::mem::replace(&mut self.contributed, contributed);
                let mut minus = minus?;
                let shared: Vec<_> = minus.bound_vars.intersection(bound_vars).collect();
                // Solutions that share no variable are never removed.
                if !shared.is_empty() {
                    let condition = self.shares_a_bound_variable(right, &shared, &contributed)?;
                    minus.where_parts.extend(condition);
                    let found = self.hoist_exists(&mut minus);
                    self.flush_hoisted(match_parts, where_parts);
                    where_parts.push(format!("NOT {found}"));
                }
            }
        }

        Ok(())
    }

    /// The condition for a solution of the `MINUS` pattern `right` to have a variable
    /// that is bound on both sides, or nothing if there always is one.
    fn shares_a_bound_variable(
        &self,
        right: &SparqlPattern,
        shared: &[&Variable],
        contributed: &HashMap<String, Vec<String>>,
    ) -> Result<Option<String>, MapperError> {
        let certain = Self::certain_variables(right);
        if shared.iter().any(|variable| {
            certain.contains(&variable.name) && !self.bindings.nullable.contains(&variable.name)
        }) {
            return Ok(None);
        }
        let mut conditions = Vec::new();
        for name in shared.iter().map(|variable| &variable.name) {
            let outside = match self.binding_operand(name) {
                Operand::Iri { value, .. } => format!("{value} IS NOT NULL"),
                Operand::Term { path, .. } => format!("{path} IS NOT NULL"),
                _ => "true".into(),
            };
            if certain.contains(name) {
                conditions.push(outside);
                continue;
            }
            conditions.push(match contributed.get(name) {
                Some(terms) if !Self::is_optional_variable(right, name) => {
                    let inside: Vec<_> = terms
                        .iter()
                        .map(|term| format!("{term} IS NOT NULL"))
                        .collect();
                    format!("({outside} AND ({}))", inside.join(" OR "))
                }
                _ => {
                    return Err(MapperError::MappingError(format!(
                        "MINUS is not supported when its only shared variables, such as \
                         ?{name}, are in an OPTIONAL pattern"
                    )))
                }
            });
        }
        // Report nothing until every variable was looked at, as a later one can be certain.
        Ok(Some(format!("({})", conditions.join(" OR "))))
    }

    /// Variables that every solution of a pattern binds.
    fn certain_variables(pattern: &SparqlPattern) -> HashSet<String> {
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
                let mut variables = Self::certain_variables(left);
                variables.extend(Self::certain_variables(right));
                variables
            }
            GP::LeftJoin { left, .. } | GP::Minus { left, .. } => Self::certain_variables(left),
            GP::Filter { inner, .. }
            | GP::Extend { inner, .. }
            | GP::OrderBy { inner, .. }
            | GP::Distinct { inner }
            | GP::Reduced { inner }
            | GP::Slice { inner, .. } => Self::certain_variables(inner),
            GP::Project { inner, variables } => {
                let mut certain = Self::certain_variables(inner);
                certain.retain(|name| variables.iter().any(|v| v.as_str() == name));
                certain
            }
            GP::Graph { name: graph, inner } => {
                let mut variables = Self::certain_variables(inner);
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

    /// Whether an `OPTIONAL` inside a pattern can bind a variable.
    fn is_optional_variable(pattern: &SparqlPattern, name: &str) -> bool {
        use SparqlPattern as GP;
        match pattern {
            GP::LeftJoin { left, right, .. } => {
                let mut found = Self::is_optional_variable(left, name);
                right.on_in_scope_variable(|variable| found |= variable.as_str() == name);
                found
            }
            GP::Join { left, right } => {
                Self::is_optional_variable(left, name) || Self::is_optional_variable(right, name)
            }
            GP::Bgp { .. } | GP::Path { .. } | GP::Values { .. } => false,
            GP::Minus { left: inner, .. }
            | GP::Filter { inner, .. }
            | GP::Extend { inner, .. }
            | GP::Graph { inner, .. } => Self::is_optional_variable(inner, name),
            _ => true,
        }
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
            },
            NNP::Variable(variable) => ActiveGraph {
                variable: Some(variable.as_str().to_string()),
                name: None,
            },
        };
        let outer = self.active_graph.replace(scope.clone());
        if !Self::starts_with_statement(inner) {
            // Nothing in the pattern restricts the graph, so take each stored graph once.
            let graph = format!("`rdf:{}`", self.next_var("graph"));
            let filter = scope
                .name
                .map_or_else(String::new, |name| format!(" {{graph: {name}}}"));
            match_parts.push(PatternPart::Clause(format!(
                "CALL {{ MATCH ()-[edge:`{NAMED_STATEMENT_TYPE}`{filter}]->() \
                 RETURN DISTINCT edge.graph AS {graph} }}"
            )));
            match_parts.push(PatternPart::Clause("WITH *".into()));
            self.bind_graph_name(&graph, false, where_parts);
        }
        let result = self.process_pattern(inner, match_parts, where_parts, bound_vars);
        self.active_graph = outer;
        if let NNP::Variable(variable) = name {
            bound_vars.insert(Variable::from(variable.clone()));
        }
        result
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
            conditions.push(format!("({prior} IS NULL OR {graph} = {prior})"));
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
            format!("{graph} = {prior}.uri")
        } else {
            format!("({prior} IS NULL OR {graph} = {prior}.uri)")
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
        let outer = self.bindings.clone();
        let contributed = self.contributed.clone();
        let mut body = self.translate_graph_pattern(right)?;
        self.contributed = contributed;
        if let Some(expr) = expression {
            let visible = bound_vars.union(&body.bound_vars).cloned().collect();
            self.process_filter(expr, &mut body.match_parts, &mut body.where_parts, &visible)?;
        }
        self.flush_conditions(match_parts, where_parts);
        self.ensure_row(match_parts);

        let simple = body
            .match_parts
            .iter()
            .all(|part| matches!(part, PatternPart::Match(_)));
        if simple && !body.match_parts.is_empty() {
            let mut optional = format!(
                "OPTIONAL MATCH {}",
                Self::join_match_parts(&body.match_parts)
            );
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
            let (known, new): (Vec<_>, Vec<_>) = body
                .bound_vars
                .iter()
                .map(|var| var.name.clone())
                .filter(|name| !outer.contains(name) || outer.nullable.contains(name))
                .partition(|name| outer.contains(name));
            self.set_scope(&body.bound_vars);
            let row = self.solution_map(&[known.clone(), new.clone()].concat());
            let rows = format!("`rdf:{}`", self.next_var("rows"));
            let query = self.render_body(&mut body);
            match_parts.push(PatternPart::Clause("WITH *".into()));
            match_parts.push(PatternPart::Clause(format!(
                "CALL {{ WITH *\n{query}\nRETURN collect({row}) AS {rows} }}"
            )));
            let row = format!("`rdf:{}`", self.next_var("row"));
            match_parts.push(PatternPart::Clause(format!(
                "UNWIND CASE WHEN size({rows}) = 0 THEN [null] ELSE {rows} END AS {row}"
            )));
            match_parts.push(PatternPart::Clause("WITH *".into()));
            self.bindings = outer;
            self.bind_solution_map(&row, &new);
            self.bindings.nullable.extend(new);
            for name in known {
                self.adopt(&name, &format!("{row}.`{name}`"), match_parts, where_parts);
            }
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
    fn solution_map(&mut self, names: &[String]) -> String {
        let fields: Vec<_> = names
            .iter()
            .map(|name| {
                let operand = self.variable_operand(name);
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
        let query = self.render_body(body);
        let found = format!("`rdf:{}`", self.next_var("exists"));
        self.hoisted.push(format!(
            "CALL {{ WITH *\n{query}\nRETURN count(*) > 0 AS {found} }}"
        ));
        found
    }

    /// `EXISTS`: evaluate the pattern with the values of the current solution.
    pub(super) fn exists(&mut self, pattern: &SparqlPattern) -> Result<String, MapperError> {
        let bindings = self.bindings.clone();
        let scope = self.scope.clone();
        let hoisted = std::mem::take(&mut self.hoisted);
        let contributed = self.contributed.clone();
        let mut body = PatternBody {
            bound_vars: scope
                .iter()
                .map(|name| Variable::new(name.as_str()))
                .collect(),
            ..PatternBody::default()
        };
        let result = self.process_pattern(
            pattern,
            &mut body.match_parts,
            &mut body.where_parts,
            &mut body.bound_vars,
        );
        self.bindings = bindings;
        self.scope = scope;
        self.hoisted = hoisted;
        self.contributed = contributed;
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
        let operand = self.operand(expression)?;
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
            self.contribute(var_name, alias);
            return Ok(());
        }
        // An expression can fail, except for a variable that is always bound.
        let nullable = match expression {
            SparqlExpression::Variable(source) => {
                !self.bindings.contains(source.as_str())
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
                match_parts.push(PatternPart::Clause(format!("WITH *, {path} AS {var_name}")));
                self.bindings
                    .nodes
                    .insert(var_name.to_string(), var_name.to_string());
            }
            Operand::Iri {
                value,
                may_be_blank,
            } => {
                match_parts.push(PatternPart::Clause(format!(
                    "WITH *, {value} AS {var_name}"
                )));
                self.bindings
                    .predicate_iris
                    .insert(var_name.to_string(), var_name.to_string());
                if may_be_blank {
                    self.bindings.graph_names.insert(var_name.to_string());
                }
            }
            operand => {
                let term = self.term(&operand);
                let alias = format!("`{TERM_COLUMN_PREFIX}{var_name}`");
                match_parts.push(PatternPart::Clause(format!("WITH *, {term} AS {alias}")));
                self.bindings.value_vars.insert(var_name.to_string(), alias);
            }
        }
        Ok(())
    }

    fn contribute(&mut self, name: &str, term: String) {
        self.contributed
            .entry(name.to_string())
            .or_default()
            .push(term);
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
        for variable in variables {
            let name = variable.as_str();
            self.contribute(name, format!("{row}.`{name}`"));
            bound_vars.insert(Variable::from(variable.clone()));
        }
        let names: Vec<_> = new.into_iter().map(|(_, name)| name).collect();
        self.bind_solution_map(&row, &names);
        Ok(())
    }

    fn ground_term_map(term: &GroundTerm) -> Result<String, MapperError> {
        match term {
            GroundTerm::NamedNode(node) => Ok(format!(
                "{{uri: '{}', isBlank: false}}",
                escape_cypher_string(node.as_str())
            )),
            GroundTerm::Literal(literal) => Ok(literal_term_map(literal)),
            #[allow(unreachable_patterns)]
            _ => Err(MapperError::MappingError(
                "Unsupported term in VALUES".into(),
            )),
        }
    }

    /// Translate a triple pattern to Cypher MATCH pattern
    fn translate_triple_pattern(
        &mut self,
        triple: &spargebra::term::TriplePattern,
    ) -> Result<(String, Vec<String>, HashSet<Variable>), MapperError> {
        let mut conditions = Vec::new();
        let mut bound_vars = HashSet::new();

        // A variable predicate joins with a binding from an earlier statement.
        let previously_bound = match &triple.predicate {
            spargebra::term::NamedNodePattern::Variable(v) => {
                self.bindings.node(v.as_str()).cloned()
            }
            spargebra::term::NamedNodePattern::NamedNode(_) => None,
        };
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
            } else if let Some(node) =
                previously_bound.or_else(|| self.bindings.node(name).cloned())
            {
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
            if let Some(name) = scope.name {
                conditions.push(format!("{graph} = {name}"));
            } else {
                self.bind_graph_name(&graph, !graph_bound, &mut conditions);
            }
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
            name.clone()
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
                let var = self.next_var("n");
                let condition = format!("{}.uri = '{}'", var, escape_cypher_string(n.as_str()));
                Ok((var, Some(condition)))
            }
            TP::Literal(lit) => {
                let var = self.next_var("l");
                let value = escape_cypher_literal(lit.value());
                let datatype = escape_cypher_string(lit.datatype().as_str());
                let language = lit.language().map_or_else(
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
            #[allow(unreachable_patterns)]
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
            vars.push(format!("{value} AS {name}"));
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
            .map(|v| v.name.clone())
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

    /// Generate a unique variable name
    pub(super) fn next_var(&mut self, prefix: &str) -> String {
        let count = self.var_counter;
        self.var_counter += 1;
        format!("{prefix}_{count}")
    }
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
}

/// A triple in a CONSTRUCT template
#[derive(Debug, Clone)]
pub struct TemplateTriple {
    /// Subject term
    pub subject: TemplateTerm,
    /// Predicate term
    pub predicate: TemplateTerm,
    /// Object term
    pub object: TemplateTerm,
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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use falkorsemantic_parser::sparql::SparqlParser;

    fn translate(sparql: &str) -> Result<CypherQuery, MapperError> {
        let parser = SparqlParser::new();
        let query = parser
            .parse(sparql)
            .map_err(|e| MapperError::MappingError(e.to_string()))?;
        let translator = SparqlToCypher::new();
        translator.translate(&query)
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
        assert!(query.contains("OPTIONAL MATCH (n_2)-[`rdf:r_3`]->(v) WHERE n_2.uri"));
        assert!(query.contains(
            "`rdf:r_3`.predicate = `rdf:r_1`.predicate) AND type(`rdf:r_3`) <> 'rdf:named'\nWITH *"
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
        assert!(query.contains("IN [`rdf:r_0`.predicate] |"), "{query}");
        assert!(query.contains("CASE WHEN coalesce(p.isBlank, false) THEN null"));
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
                     type(`{edge}`) <> 'rdf:named'\nRETURN count(*) > 0"
                )),
                "{query}"
            );
        }
        assert!(!query.contains("rdf:iri:p"), "{query}");
    }

    #[test]
    fn constant_predicates_exclude_named_statements() {
        let cypher = translate(
            "SELECT ?o WHERE {
                <http://example.org/s> <http://example.org/p> ?o
                FILTER EXISTS { ?o <http://example.org/q> ?x }
            }",
        )
        .unwrap();
        let query = cypher.query;
        assert!(
            query.contains("MATCH (n_0)-[r_1{predicate: 'http://example.org/p'}]->(o)"),
            "{query}"
        );
        assert!(query.contains("type(r_1) <> 'rdf:named'"), "{query}");
        assert!(
            query.contains(
                "CALL { WITH *\nMATCH (o)-[r_2{predicate: 'http://example.org/q'}]->(x)\n\
                 WHERE type(r_2) <> 'rdf:named'\nRETURN count(*) > 0 AS"
            ),
            "{query}"
        );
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
    fn test_nested_union_returns_error() {
        let result = translate(
            "SELECT ?s ?name WHERE { \
                ?s <http://example.org/name> ?name . \
                { { ?s <http://example.org/a> ?o } UNION { ?s <http://example.org/b> ?o } } \
            }",
        );
        assert!(result.is_err(), "Nested UNION should return an error");
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("UNION") || err.to_string().contains("Nested"),
            "Error should mention UNION or Nested"
        );
    }

    #[test]
    fn test_describe_returns_error() {
        let result = translate("DESCRIBE <http://example.org/resource>");
        assert!(result.is_err(), "DESCRIBE queries should return an error");
        assert!(result.unwrap_err().to_string().contains("DESCRIBE"));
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
        assert!(cypher.query.contains("t.uri = 'http://example.org/Person'"));
        assert!(cypher.query.contains("t.uri = 'http://example.org/Animal'"));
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
             MINUS { ?s <http://example.org/exclude> ?x } }",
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
            "MD5(?o) = \"x\"",
            "<urn:unknown>(?o)",
            "REPLACE(?o, \"(a)\", \"$1\") = \"a\"",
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
            cypher.contains("(s)-[r_1{predicate: 'urn:q'}]->(v)"),
            "{cypher}"
        );
        assert!(cypher.contains("type(r_1) <> 'rdf:named'"), "{cypher}");
    }

    #[test]
    fn test_graph_variable_joins_statements_in_one_graph() {
        let cypher =
            translate("SELECT ?g WHERE { GRAPH ?g { ?s <urn:p> ?o . ?o <urn:q> ?v } }").unwrap();
        assert_eq!(cypher.variables, ["g"]);
        assert!(
            cypher.query.contains("r_1.graph = r_0.graph"),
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
        for (query, filter) in [
            ("SELECT * WHERE { GRAPH ?g { } }", "`rdf:named`]"),
            (
                "SELECT * WHERE { GRAPH ?g { OPTIONAL { ?s <urn:p> ?o } } }",
                "`rdf:named`]",
            ),
            ("ASK { GRAPH <urn:g> { } }", "`rdf:named` {graph: 'urn:g'}]"),
        ] {
            let cypher = translate(query).unwrap().query;
            assert!(cypher.contains("RETURN DISTINCT edge.graph"), "{cypher}");
            assert!(cypher.contains(filter), "{cypher}");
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
            cypher.query.contains("coalesce(name.value, name.uri)")
                && cypher
                    .query
                    .contains("coalesce(name.isBlank, false) THEN null"),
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
            cypher.query.contains("coalesce(x.value, x.uri)"),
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
            cypher.query.contains("coalesce(x.value, x.uri)"),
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
    fn test_filter_exists() {
        let result = translate(
            "SELECT ?s WHERE { ?s <http://example.org/name> ?name . \
             FILTER EXISTS { ?s <http://example.org/email> ?email } }",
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
             FILTER NOT EXISTS { ?s <http://example.org/deleted> ?d } }",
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
