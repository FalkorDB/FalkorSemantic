//! SPARQL to Cypher Translator
//!
//! Translates SPARQL queries to Cypher queries for execution against `FalkorDB`.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use falkorsemantic_parser::rdf::{Iri, Literal};
use falkorsemantic_parser::sparql::{
    ConstructQuery, GraphPattern, OrderCondition, Query, TermPattern, Variable,
};

use crate::graph::{
    escape_cypher_literal, escape_cypher_string, literal_match_condition, NAMED_STATEMENT_TYPE,
};
use crate::MapperError;

pub(super) const IRI_COLUMN_PREFIX: &str = "rdf:iri:";
/// Hidden sort keys are computed before RDF terms are projected as maps.
const ORDER_COLUMN_PREFIX: &str = "rdf:order:";
/// Each scalar BIND keeps its RDF term in a hidden alias, so later expressions
/// reference it instead of copying its projection.
const TERM_COLUMN_PREFIX: &str = "rdf:term:";
const SOLUTION_COLUMN: &str = "`rdf:solution`";
/// Integer keys stay exact; other numeric datatypes compare as floats.
const INTEGER_DATATYPES: &str = "['http://www.w3.org/2001/XMLSchema#integer', \
    'http://www.w3.org/2001/XMLSchema#int', \
    'http://www.w3.org/2001/XMLSchema#long', \
    'http://www.w3.org/2001/XMLSchema#short', \
    'http://www.w3.org/2001/XMLSchema#byte', \
    'http://www.w3.org/2001/XMLSchema#nonNegativeInteger', \
    'http://www.w3.org/2001/XMLSchema#nonPositiveInteger', \
    'http://www.w3.org/2001/XMLSchema#positiveInteger', \
    'http://www.w3.org/2001/XMLSchema#negativeInteger', \
    'http://www.w3.org/2001/XMLSchema#unsignedInt', \
    'http://www.w3.org/2001/XMLSchema#unsignedLong', \
    'http://www.w3.org/2001/XMLSchema#unsignedShort', \
    'http://www.w3.org/2001/XMLSchema#unsignedByte']";
const FLOAT_DATATYPES: &str = "['http://www.w3.org/2001/XMLSchema#decimal', \
    'http://www.w3.org/2001/XMLSchema#double', \
    'http://www.w3.org/2001/XMLSchema#float']";

struct SolutionPlan<'a> {
    pattern: &'a GraphPattern,
    projection: Option<&'a [Variable]>,
    distinct: bool,
    order_by: &'a [OrderCondition],
    limit: Option<usize>,
    offset: Option<usize>,
}

/// Translates SPARQL queries to Cypher
#[derive(Debug, Default)]
pub struct SparqlToCypher {
    /// Variable counter for generating unique Cypher variables
    var_counter: std::cell::RefCell<usize>,
    /// Scalar BIND variables and the hidden alias holding the RDF term chosen at runtime.
    value_vars: std::cell::RefCell<HashMap<String, String>>,
    /// Predicate-only bindings use the IRI stored on a relationship, not its identity.
    predicate_iris: std::cell::RefCell<HashMap<String, String>>,
    constructing: std::cell::Cell<bool>,
    construct_filter_scope: std::cell::RefCell<Option<HashSet<String>>>,
}

impl SparqlToCypher {
    /// Create a new translator
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Translate a SPARQL query to Cypher
    pub fn translate(&self, query: &Query) -> Result<CypherQuery, MapperError> {
        self.value_vars.borrow_mut().clear();
        self.predicate_iris.borrow_mut().clear();
        self.constructing.set(matches!(query, Query::Construct(_)));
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

    fn translate_solutions(&self, plan: &SolutionPlan<'_>) -> Result<CypherQuery, MapperError> {
        // Check if the top-level pattern is a UNION
        if let spargebra::algebra::GraphPattern::Union { .. } = plan.pattern.inner() {
            return self.translate_solution_union(plan);
        }

        let mut cypher = String::new();

        // Translate the graph pattern to MATCH clause
        let (match_clause, where_clause, bound_vars) =
            self.translate_graph_pattern(plan.pattern)?;

        cypher.push_str(&match_clause);

        if !where_clause.is_empty() {
            write!(cypher, "\nWHERE {where_clause}").unwrap();
        }

        // Build RETURN clause
        let return_vars = plan.projection.map_or_else(
            || bound_vars.iter().cloned().collect::<Vec<_>>(),
            <[Variable]>::to_vec,
        );

        let iri_columns = self.predicate_iris.borrow().keys().cloned().collect();
        let order_by = plan.order_by;
        let unbound = Self::unbound_order_variables(order_by, &[], &bound_vars);
        if !unbound.is_empty() {
            write!(cypher, "\nWITH *, {}", unbound.join(", ")).unwrap();
        }
        let grouped = plan.distinct && !order_by.is_empty();
        let return_clause = self.build_return_clause(
            &return_vars,
            plan.distinct && !grouped,
            &iri_columns,
            &bound_vars,
            &self.order_keys(order_by)?,
        );
        if grouped {
            cypher.push_str(&return_clause.replacen("\nRETURN ", "\nWITH ", 1));
            cypher.push_str(&Self::first_sort_keys(&return_vars, &iri_columns, order_by));
        } else {
            cypher.push_str(&return_clause);
        }
        cypher.push_str(&Self::build_order_clause(order_by));

        // FalkorDB requires SKIP to precede LIMIT.
        if let Some(offset) = plan.offset {
            write!(cypher, "\nSKIP {offset}").unwrap();
        }
        if let Some(limit) = plan.limit {
            write!(cypher, "\nLIMIT {limit}").unwrap();
        }

        Ok(CypherQuery {
            query: cypher,
            variables: return_vars.iter().map(|v| v.name.clone()).collect(),
            query_type: CypherQueryType::Select,
            construct_template: None,
        })
    }

    fn translate_solution_union(
        &self,
        plan: &SolutionPlan<'_>,
    ) -> Result<CypherQuery, MapperError> {
        // Flatten nested UNIONs into a list of branches
        let mut branches = Vec::new();
        Self::flatten_union(plan.pattern.inner(), &mut branches);

        // Single pass: process each branch once, collecting match/where parts and variables
        let mut processed_branches = Vec::with_capacity(branches.len());
        let mut all_vars = HashSet::new();
        let mut iri_columns = HashSet::new();
        for branch in &branches {
            let mut match_parts = Vec::new();
            let mut where_parts = Vec::new();
            let mut bound_vars = HashSet::new();
            // Each branch has its own bindings, so BIND scalars must not leak across.
            self.value_vars.borrow_mut().clear();
            self.predicate_iris.borrow_mut().clear();
            self.process_pattern(branch, &mut match_parts, &mut where_parts, &mut bound_vars)?;
            all_vars.extend(bound_vars.iter().cloned());
            let branch_value_vars = self.value_vars.borrow().clone();
            let predicates = self.predicate_iris.borrow().clone();
            iri_columns.extend(predicates.keys().cloned());
            processed_branches.push((
                match_parts,
                where_parts,
                branch_value_vars,
                predicates,
                bound_vars,
            ));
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
        for (match_parts, where_parts, branch_value_vars, predicates, bound_vars) in
            &processed_branches
        {
            let mut cypher = String::new();
            self.value_vars.borrow_mut().clone_from(branch_value_vars);
            self.predicate_iris.borrow_mut().clone_from(predicates);

            let match_clause = self.solution_match_clause(match_parts);
            cypher.push_str(&match_clause);

            if !where_parts.is_empty() {
                write!(cypher, "\nWHERE {}", where_parts.join(" AND ")).unwrap();
            }

            // Sort keys may reference variables that only other branches bind.
            let unbound = Self::unbound_order_variables(order_by, &return_vars, bound_vars);
            if !unbound.is_empty() {
                write!(cypher, "\nWITH *, {}", unbound.join(", ")).unwrap();
            }

            let return_clause = self.build_return_clause(
                &return_vars,
                plan.distinct && !grouped,
                &iri_columns,
                bound_vars,
                &self.order_keys(order_by)?,
            );
            cypher.push_str(&return_clause);

            branch_queries.push(cypher);
        }

        // Use UNION (deduplicating) when DISTINCT, otherwise UNION ALL
        let union_separator = if plan.distinct && !grouped {
            "\nUNION\n"
        } else {
            "\nUNION ALL\n"
        };
        self.predicate_iris.borrow_mut().clear();
        let has_modifiers = !order_by.is_empty() || plan.limit.is_some() || plan.offset.is_some();
        if has_modifiers {
            // A leading WITH inside CALL {} is parsed as an import of outer variables.
            for branch in &mut branch_queries {
                if branch.starts_with("WITH ") {
                    branch.insert_str(0, "UNWIND [0] AS `rdf:unit`\n");
                }
            }
        }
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
        cypher.push_str(&Self::build_order_clause(order_by));
        if let Some(offset) = plan.offset {
            write!(cypher, "\nSKIP {offset}").unwrap();
        }
        if let Some(limit) = plan.limit {
            write!(cypher, "\nLIMIT {limit}").unwrap();
        }

        Ok(CypherQuery {
            query: cypher,
            variables: return_vars.iter().map(|v| v.name.clone()).collect(),
            query_type: CypherQueryType::Select,
            construct_template: None,
        })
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
    fn translate_ask(&self, pattern: &GraphPattern) -> Result<CypherQuery, MapperError> {
        let (match_clause, where_clause, _) = self.translate_graph_pattern(pattern)?;

        let mut cypher = match_clause;
        if !where_clause.is_empty() {
            write!(cypher, "\nWHERE {where_clause}").unwrap();
        }
        cypher.push_str("\nRETURN count(*) > 0 AS result");

        Ok(CypherQuery {
            query: cypher,
            variables: vec!["result".to_string()],
            query_type: CypherQueryType::Ask,
            construct_template: None,
        })
    }

    /// Translate a CONSTRUCT query
    fn translate_construct(&self, construct: &ConstructQuery) -> Result<CypherQuery, MapperError> {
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

    /// Translate a graph pattern to MATCH and WHERE clauses
    fn translate_graph_pattern(
        &self,
        pattern: &GraphPattern,
    ) -> Result<(String, String, HashSet<Variable>), MapperError> {
        let mut match_parts = Vec::new();
        let mut where_parts = Vec::new();
        let mut bound_vars = HashSet::new();

        self.process_pattern(
            pattern.inner(),
            &mut match_parts,
            &mut where_parts,
            &mut bound_vars,
        )?;

        let match_clause = self.solution_match_clause(&match_parts);

        let where_clause = where_parts.join(" AND ");

        Ok((match_clause, where_clause, bound_vars))
    }

    fn solution_match_clause(&self, match_parts: &[String]) -> String {
        if self.constructing.get() && match_parts.is_empty() {
            return "WITH 1 AS `rdf:unit`".into();
        }
        Self::build_match_clause(match_parts)
    }

    /// Build a MATCH clause from parts, properly separating OPTIONAL MATCH and
    /// WITH clauses from regular MATCH patterns.
    fn build_match_clause(match_parts: &[String]) -> String {
        if match_parts.is_empty() {
            return "MATCH (n)".to_string();
        }

        let mut clauses = Vec::new();
        let mut current_patterns = Vec::new();

        for part in match_parts {
            if part.starts_with("OPTIONAL MATCH")
                || part.starts_with("WITH ")
                || part.starts_with("WHERE ")
                || part.starts_with("UNWIND ")
            {
                if !current_patterns.is_empty() {
                    clauses.push(format!("MATCH {}", current_patterns.join(", ")));
                    current_patterns.clear();
                }
                clauses.push(part.clone());
            } else {
                current_patterns.push(part.clone());
            }
        }

        if !current_patterns.is_empty() {
            clauses.push(format!("MATCH {}", current_patterns.join(", ")));
        }

        clauses.join("\n")
    }

    /// Process a spargebra graph pattern recursively
    fn process_pattern(
        &self,
        pattern: &spargebra::algebra::GraphPattern,
        match_parts: &mut Vec<String>,
        where_parts: &mut Vec<String>,
        bound_vars: &mut HashSet<Variable>,
    ) -> Result<(), MapperError> {
        use spargebra::algebra::GraphPattern as GP;

        match pattern {
            GP::Bgp { patterns } => {
                for triple in patterns {
                    let (match_part, conditions, vars) =
                        self.translate_triple_pattern(triple, bound_vars)?;
                    match_parts.push(match_part);
                    where_parts.extend(conditions);
                    bound_vars.extend(vars);
                }
            }
            GP::Join { left, right } => {
                let (first, second) = if matches!(left.as_ref(), GP::Values { .. })
                    && matches!(right.as_ref(), GP::Bgp { .. })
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
                if !where_parts.is_empty() {
                    match_parts.push(format!("WHERE {}", where_parts.join(" AND ")));
                    where_parts.clear();
                }
                // OPTIONAL becomes OPTIONAL MATCH in Cypher
                let mut opt_match = Vec::new();
                let mut opt_where = Vec::new();
                self.process_pattern(right, &mut opt_match, &mut opt_where, bound_vars)?;
                // Handle the expression (filter on optional)
                if let Some(expr) = expression {
                    if let Some(filter) = self.translate_filter(expr, bound_vars)? {
                        opt_where.push(filter);
                    }
                }
                if !opt_match.is_empty() {
                    let mut optional = format!("OPTIONAL MATCH {}", opt_match.join(", "));
                    if !opt_where.is_empty() {
                        write!(optional, " WHERE {}", opt_where.join(" AND ")).unwrap();
                    }
                    match_parts.push(optional);
                    match_parts.push("WITH *".to_string());
                }
            }
            GP::Filter { inner, expr } => {
                self.process_pattern(inner, match_parts, where_parts, bound_vars)?;
                if let Some(filter) = self.translate_filter(expr, bound_vars)? {
                    where_parts.push(filter);
                }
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
                let expr_str = self.translate_expression(expression)?.ok_or_else(|| {
                    MapperError::InvalidTransformation(format!(
                        "Unsupported expression in BIND: {:?}",
                        expression
                    ))
                })?;
                let var_name = variable.as_str();
                // Use WITH * only when there are prior patterns to carry forward
                let has_prior_patterns = !match_parts.is_empty();
                if has_prior_patterns {
                    match_parts.push(format!("WITH *, {expr_str} AS {var_name}"));
                } else {
                    match_parts.push(format!("WITH {expr_str} AS {var_name}"));
                }
                // An alias of a term-node variable is still a node; anything else
                // (literals, function results, aliases of scalars) is a plain value.
                let is_scalar = match expression {
                    spargebra::algebra::Expression::Variable(src) => {
                        self.value_vars.borrow().contains_key(src.as_str())
                    }
                    _ => true,
                };
                if is_scalar {
                    use spargebra::algebra::Expression as E;
                    // Expressions that choose among terms keep the chosen term's
                    // kind and metadata; other results are typed by their value.
                    let term = match expression {
                        E::Literal(_)
                        | E::NamedNode(_)
                        | E::Variable(_)
                        | E::If(..)
                        | E::Coalesce(_) => self.term_projection(expression)?,
                        _ if self.scalar_is_iri(expression) == Some(true) => {
                            Self::iri_term_map(var_name)
                        }
                        _ => Self::runtime_term_map(var_name),
                    };
                    let alias = format!("`{TERM_COLUMN_PREFIX}{var_name}`");
                    match_parts.push(format!(
                        "WITH *, CASE WHEN {var_name} IS NULL THEN null ELSE {term} END AS {alias}"
                    ));
                    self.value_vars
                        .borrow_mut()
                        .insert(var_name.to_string(), alias);
                } else {
                    self.value_vars.borrow_mut().remove(var_name);
                }
                if self.scalar_is_iri(expression) == Some(true) {
                    self.predicate_iris
                        .borrow_mut()
                        .insert(var_name.to_string(), var_name.to_string());
                }
                bound_vars.insert(Variable::from(variable.clone()));
            }
            GP::OrderBy { .. }
            | GP::Distinct { .. }
            | GP::Reduced { .. }
            | GP::Project { .. }
            | GP::Slice { .. }
            | GP::Group { .. }
                if self.constructing.get() =>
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
            GP::Graph { inner, .. } => {
                if self.constructing.get() {
                    return Err(MapperError::MappingError(
                        "GRAPH is not yet supported for CONSTRUCT".into(),
                    ));
                }
                // Named graph - translate inner pattern
                self.process_pattern(inner, match_parts, where_parts, bound_vars)?;
            }
            GP::Group { inner, .. } => {
                self.process_pattern(inner, match_parts, where_parts, bound_vars)?;
            }
            GP::Values {
                variables,
                bindings,
            } => {
                use spargebra::term::GroundTerm;

                if self.constructing.get() {
                    return Err(MapperError::MappingError(
                        "VALUES is not yet supported for CONSTRUCT".into(),
                    ));
                }
                let already_bound = variables
                    .iter()
                    .all(|var| bound_vars.contains(&Variable::from(var.clone())));
                if already_bound
                    && (bindings.is_empty()
                        || bindings.iter().collect::<HashSet<_>>().len() != bindings.len()
                        || bindings
                            .iter()
                            .flatten()
                            .any(|cell| !matches!(cell, Some(GroundTerm::NamedNode(_)))))
                {
                    let rows = bindings
                        .iter()
                        .map(|row| {
                            let conditions = variables
                                .iter()
                                .zip(row)
                                .filter_map(|(var, cell)| {
                                    let name = var.as_str();
                                    let term = cell.as_ref()?;
                                    let iri = self.predicate_iri(name);
                                    Some(match term {
                                        GroundTerm::NamedNode(node) => {
                                            let binding =
                                                iri.unwrap_or_else(|| format!("{name}.uri"));
                                            format!(
                                                "{binding} = '{}'",
                                                escape_cypher_string(node.as_str())
                                            )
                                        }
                                        GroundTerm::Literal(_) if iri.is_some() => "false".into(),
                                        GroundTerm::Literal(literal) => literal_match_condition(
                                            name,
                                            literal.value(),
                                            literal.language(),
                                            Some(literal.datatype().as_str()),
                                        ),
                                        #[allow(unreachable_patterns)]
                                        _ => "false".into(),
                                    })
                                })
                                .collect::<Vec<_>>();
                            if conditions.is_empty() {
                                "true".to_string()
                            } else {
                                format!("({})", conditions.join(" AND "))
                            }
                        })
                        .collect::<Vec<_>>();
                    match rows.as_slice() {
                        [] => {
                            where_parts.push("false".into());
                            return Ok(());
                        }
                        [condition] => {
                            where_parts.push(condition.clone());
                            return Ok(());
                        }
                        _ => {}
                    }
                    let row = format!("`rdf:{}`", self.next_var("values"));
                    match_parts.push(format!("UNWIND [{}] AS {row}", rows.join(", ")));
                    match_parts.push("WITH *".into());
                    where_parts.push(row);
                    return Ok(());
                }
                for var in variables {
                    bound_vars.insert(Variable::from(var.clone()));
                }

                if variables.len() == 1 && !bindings.is_empty() {
                    // Single variable: WHERE var.uri/value IN ['v1', 'v2', ...]
                    let var_name = variables[0].as_str();
                    let terms: Vec<&spargebra::term::GroundTerm> = bindings
                        .iter()
                        .filter_map(|row| row.first().and_then(|v| v.as_ref()))
                        .collect();
                    if !terms.is_empty() {
                        let all_iris = terms
                            .iter()
                            .all(|t| matches!(t, spargebra::term::GroundTerm::NamedNode(_)));
                        let predicate = self.predicate_iri(var_name);
                        let values: Vec<String> = terms
                            .iter()
                            .filter(|term| {
                                predicate.is_none()
                                    || matches!(term, spargebra::term::GroundTerm::NamedNode(_))
                            })
                            .map(|term| self.ground_term_to_cypher(term))
                            .collect();
                        let binding = predicate.unwrap_or_else(|| {
                            let prop = if all_iris { "uri" } else { "value" };
                            format!("{var_name}.{prop}")
                        });
                        where_parts.push(format!("{binding} IN [{}]", values.join(", ")));
                    }
                } else if variables.len() > 1 && !bindings.is_empty() {
                    // Multi variable: UNWIND [{x: 'v1', y: 'v2'}, ...] AS _values
                    let rows: Vec<String> = bindings
                        .iter()
                        .map(|row| {
                            let fields: Vec<String> = variables
                                .iter()
                                .zip(row.iter())
                                .filter_map(|(var, val)| {
                                    val.as_ref().map(|term| {
                                        format!(
                                            "{}: {}",
                                            var.as_str(),
                                            if self.predicate_iri(var.as_str()).is_some()
                                                && !matches!(
                                                    term,
                                                    spargebra::term::GroundTerm::NamedNode(_)
                                                )
                                            {
                                                "null".into()
                                            } else {
                                                self.ground_term_to_cypher(term)
                                            }
                                        )
                                    })
                                })
                                .collect();
                            format!("{{{}}}", fields.join(", "))
                        })
                        .collect();
                    match_parts.push(format!("UNWIND [{}] AS _values", rows.join(", ")));
                    match_parts.push("WITH *".to_string());
                    for (i, var) in variables.iter().enumerate() {
                        let name = var.as_str();
                        let first_term = bindings
                            .iter()
                            .find_map(|row| row.get(i).and_then(|v| v.as_ref()));
                        let prop = if first_term
                            .is_some_and(|t| matches!(t, spargebra::term::GroundTerm::NamedNode(_)))
                        {
                            "uri"
                        } else {
                            "value"
                        };
                        let binding = self
                            .predicate_iri(name)
                            .unwrap_or_else(|| format!("{name}.{prop}"));
                        where_parts.push(format!("{binding} = _values.{name}"));
                    }
                }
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
                if self.constructing.get() {
                    return Err(MapperError::MappingError(
                        "Property paths are not yet supported for CONSTRUCT".into(),
                    ));
                }
                // Property path - simplified translation
                let (subj_var, subj_cond) = self.term_to_cypher(subject)?;
                let (obj_var, obj_cond) = self.term_to_cypher(object)?;

                // Basic path translation (simplified)
                let path = format!("`rdf:{}`", self.next_var("path"));
                let path_pattern = format!("{path} = ({subj_var})-[*]->({obj_var})");
                match_parts.push(path_pattern);
                where_parts.push(format!(
                    "all(edge IN relationships({path}) WHERE type(edge) <> '{NAMED_STATEMENT_TYPE}')"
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
                // MINUS becomes NOT EXISTS in Cypher
                self.process_pattern(left, match_parts, where_parts, bound_vars)?;
                let mut minus_match = Vec::new();
                let mut minus_where = Vec::new();
                self.process_local_pattern(right, &mut minus_match, &mut minus_where)?;
                if !minus_match.is_empty() {
                    let mut clause = Self::build_match_clause(&minus_match);
                    if !minus_where.is_empty() {
                        write!(clause, " WHERE {}", minus_where.join(" AND ")).unwrap();
                    }
                    where_parts.push(format!("NOT EXISTS {{ {clause} }}"));
                }
            }
        }

        Ok(())
    }

    fn process_local_pattern(
        &self,
        pattern: &spargebra::algebra::GraphPattern,
        match_parts: &mut Vec<String>,
        where_parts: &mut Vec<String>,
    ) -> Result<(), MapperError> {
        let outer_predicates = self.predicate_iris.borrow().clone();
        let outer_values = self.value_vars.borrow().clone();
        let result = self.process_pattern(pattern, match_parts, where_parts, &mut HashSet::new());
        self.predicate_iris.replace(outer_predicates);
        self.value_vars.replace(outer_values);
        result
    }

    /// Translate a triple pattern to Cypher MATCH pattern
    fn translate_triple_pattern(
        &self,
        triple: &spargebra::term::TriplePattern,
        previously_bound: &HashSet<Variable>,
    ) -> Result<(String, Vec<String>, HashSet<Variable>), MapperError> {
        let mut conditions = Vec::new();
        let mut bound_vars = HashSet::new();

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
        if let spargebra::term::NamedNodePattern::Variable(v) = &triple.predicate {
            let name = v.as_str();
            let rel_var = format!("`rdf:{rel_var}`");
            let iri = format!("{rel_var}.predicate");
            if let Some(prior_iri) = self.predicate_iri(name) {
                conditions.push(format!(
                    "{iri} IS NOT NULL AND ({prior_iri} IS NULL OR {iri} = {prior_iri})"
                ));
                self.predicate_iris
                    .borrow_mut()
                    .insert(name.to_string(), format!("coalesce({prior_iri}, {iri})"));
            } else if self.value_vars.borrow().contains_key(name) {
                conditions.push("false".into());
            } else if name == subj_var
                || name == obj_var
                || previously_bound.contains(&Variable::from(v.clone()))
            {
                let prior_iri = format!("{name}.uri");
                conditions.push(format!("{iri} = {prior_iri}"));
                self.predicate_iris
                    .borrow_mut()
                    .insert(name.to_string(), prior_iri);
            } else {
                conditions.push(format!("{iri} IS NOT NULL"));
                self.predicate_iris
                    .borrow_mut()
                    .insert(name.to_string(), iri);
            }
            conditions.push(format!("type({rel_var}) <> '{NAMED_STATEMENT_TYPE}'"));
            return Ok((
                format!("({subj_var})-[{rel_var}]->({obj_var})"),
                conditions,
                bound_vars,
            ));
        }

        // Named statements carry the same `predicate` property, so exclude them by type.
        conditions.push(format!("type({rel_var}) <> '{NAMED_STATEMENT_TYPE}'"));
        let pattern = format!("({subj_var})-[{rel_var}{pred_str}]->({obj_var})");

        Ok((pattern, conditions, bound_vars))
    }

    fn predicate_iri(&self, name: &str) -> Option<String> {
        self.predicate_iris.borrow().get(name).cloned()
    }

    fn variable_lexical(&self, name: &str) -> String {
        if let Some(iri) = self.predicate_iri(name) {
            iri
        } else if self.value_vars.borrow().contains_key(name) {
            format!("toString({name})")
        } else {
            // STR is undefined for blank nodes, and FalkorDB cannot stringify a node.
            format!(
                "CASE WHEN coalesce({name}.isBlank, false) THEN null \
                 ELSE toString(coalesce({name}.value, {name}.uri)) END"
            )
        }
    }

    fn scalar_is_iri(&self, expr: &spargebra::algebra::Expression) -> Option<bool> {
        use spargebra::algebra::{Expression as E, Function as F};
        match expr {
            E::NamedNode(_) | E::FunctionCall(F::Datatype, _) => Some(true),
            E::Literal(_) | E::FunctionCall(F::Str, _) => Some(false),
            E::Variable(v) if self.predicate_iri(v.as_str()).is_some() => Some(true),
            E::Variable(v) if self.value_vars.borrow().contains_key(v.as_str()) => Some(false),
            E::If(_, yes, no) => {
                let kind = self.scalar_is_iri(yes)?;
                (self.scalar_is_iri(no) == Some(kind)).then_some(kind)
            }
            E::Coalesce(choices) => {
                let kind = self.scalar_is_iri(choices.first()?)?;
                choices
                    .iter()
                    .all(|choice| self.scalar_is_iri(choice) == Some(kind))
                    .then_some(kind)
            }
            _ => None,
        }
    }

    fn different_scalar_term_kinds(
        &self,
        left: &spargebra::algebra::Expression,
        right: &spargebra::algebra::Expression,
    ) -> bool {
        matches!(
            (self.scalar_is_iri(left), self.scalar_is_iri(right)),
            (Some(true), Some(false)) | (Some(false), Some(true))
        )
    }

    fn term_equality(left: &str, right: &str, different_kinds: bool) -> String {
        if different_kinds {
            format!("CASE WHEN {left} IS NULL OR {right} IS NULL THEN null ELSE false END")
        } else {
            format!("{left} = {right}")
        }
    }

    fn pattern_term_to_cypher(
        &self,
        term: &spargebra::term::TermPattern,
    ) -> Result<(String, Option<String>), MapperError> {
        if let spargebra::term::TermPattern::Variable(v) = term {
            if let Some(iri) = self.predicate_iri(v.as_str()) {
                let node = format!("`rdf:{}`", self.next_var("n"));
                let condition = format!("{node}.uri = {iri}");
                return Ok((node, Some(condition)));
            }
        }
        self.term_to_cypher(term)
    }

    /// Convert a term pattern to Cypher variable/value
    fn term_to_cypher(
        &self,
        term: &spargebra::term::TermPattern,
    ) -> Result<(String, Option<String>), MapperError> {
        use spargebra::term::TermPattern as TP;

        match term {
            TP::Variable(v) => Ok((v.as_str().to_string(), None)),
            TP::NamedNode(n) => {
                let var = self.next_var("n");
                let condition = format!("{}.uri = '{}'", var, escape_cypher_string(n.as_str()));
                Ok((var, Some(condition)))
            }
            TP::BlankNode(b) => {
                let var = self.next_var("b");
                let condition = format!("{}.uri = '_:{}'", var, b.as_str());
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

    fn translate_filter(
        &self,
        expr: &spargebra::algebra::Expression,
        bound_vars: &HashSet<Variable>,
    ) -> Result<Option<String>, MapperError> {
        if !self.constructing.get() {
            return self.translate_expression(expr);
        }
        let scope = bound_vars.iter().map(|var| var.name.clone()).collect();
        let previous = self.construct_filter_scope.replace(Some(scope));
        let result = self.translate_expression(expr);
        self.construct_filter_scope.replace(previous);
        result
    }

    fn is_unbound_filter_variable(&self, name: &str) -> bool {
        self.construct_filter_scope
            .borrow()
            .as_ref()
            .is_some_and(|scope| !scope.contains(name))
    }

    /// Translate a SPARQL expression to Cypher
    fn translate_expression(
        &self,
        expr: &spargebra::algebra::Expression,
    ) -> Result<Option<String>, MapperError> {
        use spargebra::algebra::{Expression as E, Function as F};

        let result = match expr {
            E::Equal(..) | E::SameTerm(..) | E::In(..) if self.constructing.get() => {
                return Err(MapperError::MappingError(
                    "RDF equality comparisons (=, !=, sameTerm, IN, NOT IN) are not yet supported for CONSTRUCT".into(),
                ));
            }
            E::Equal(left, right) | E::SameTerm(left, right) => {
                let l = self.translate_expression(left)?;
                let r = self.translate_expression(right)?;
                match (l, r) {
                    (Some(l), Some(r)) => Some(Self::term_equality(
                        &l,
                        &r,
                        self.different_scalar_term_kinds(left, right),
                    )),
                    _ => None,
                }
            }
            E::Less(left, right) => {
                let l = self.comparison_operand(left)?;
                let r = self.comparison_operand(right)?;
                match (l, r) {
                    (Some(l), Some(r)) => Some(format!("{l} < {r}")),
                    _ => None,
                }
            }
            E::Greater(left, right) => {
                let l = self.comparison_operand(left)?;
                let r = self.comparison_operand(right)?;
                match (l, r) {
                    (Some(l), Some(r)) => Some(format!("{l} > {r}")),
                    _ => None,
                }
            }
            E::LessOrEqual(left, right) => {
                let l = self.comparison_operand(left)?;
                let r = self.comparison_operand(right)?;
                match (l, r) {
                    (Some(l), Some(r)) => Some(format!("{l} <= {r}")),
                    _ => None,
                }
            }
            E::GreaterOrEqual(left, right) => {
                let l = self.comparison_operand(left)?;
                let r = self.comparison_operand(right)?;
                match (l, r) {
                    (Some(l), Some(r)) => Some(format!("{l} >= {r}")),
                    _ => None,
                }
            }
            E::And(left, right) => {
                let l = self.translate_expression(left)?;
                let r = self.translate_expression(right)?;
                match (l, r) {
                    (Some(l), Some(r)) => Some(format!("({l} AND {r})")),
                    (Some(l), None) => Some(l),
                    (None, Some(r)) => Some(r),
                    _ => None,
                }
            }
            E::Or(left, right) => {
                let l = self.translate_expression(left)?;
                let r = self.translate_expression(right)?;
                match (l, r) {
                    (Some(l), Some(r)) => Some(format!("({l} OR {r})")),
                    _ => None,
                }
            }
            E::Not(inner) => {
                let i = self.translate_expression(inner)?;
                i.map(|i| format!("NOT ({i})"))
            }
            E::Variable(v) if self.is_unbound_filter_variable(v.as_str()) => Some("null".into()),
            E::Variable(v) => Some(
                self.predicate_iri(v.as_str())
                    .unwrap_or_else(|| v.as_str().to_string()),
            ),
            E::Literal(lit) => {
                let value = lit.value();
                let dt = lit.datatype();
                // Render numeric and boolean literals unquoted for valid Cypher arithmetic
                if dt == oxrdf::vocab::xsd::BOOLEAN {
                    match value {
                        "true" | "1" => Some("true".into()),
                        "false" | "0" => Some("false".into()),
                        _ => {
                            return Err(MapperError::MappingError(
                                "Invalid SPARQL boolean lexical form".into(),
                            ))
                        }
                    }
                } else if Self::is_numeric_datatype(dt) {
                    if !value.parse::<f64>().is_ok_and(f64::is_finite) {
                        return Err(MapperError::MappingError(
                            "Unsupported SPARQL numeric lexical form".into(),
                        ));
                    }
                    Some(value.to_string())
                } else if dt == oxrdf::vocab::xsd::DATE {
                    Some(format!("date('{}')", escape_cypher_string(value)))
                } else {
                    Some(format!("'{}'", escape_cypher_literal(value)))
                }
            }
            E::NamedNode(node) => Some(format!("'{}'", escape_cypher_string(node.as_str()))),
            E::Bound(v) if self.is_unbound_filter_variable(v.as_str()) => Some("false".into()),
            E::Bound(v) => Some(format!(
                "{} IS NOT NULL",
                self.predicate_iri(v.as_str())
                    .as_deref()
                    .unwrap_or(v.as_str())
            )),
            E::If(cond, then_expr, else_expr) => {
                let c = self.translate_expression(cond)?;
                let t = self.translate_expression(then_expr)?;
                let e = self.translate_expression(else_expr)?;
                match (c, t, e) {
                    (Some(c), Some(t), Some(e)) => {
                        Some(format!("CASE WHEN {c} THEN {t} ELSE {e} END"))
                    }
                    _ => None,
                }
            }
            E::Coalesce(exprs) => {
                let parts = self.expression_list(exprs)?;
                if parts.is_empty() {
                    None
                } else {
                    Some(format!("coalesce({})", parts.join(", ")))
                }
            }
            E::FunctionCall(func, args) => {
                if let Some(E::Variable(v)) = args.first() {
                    if let Some(iri) = self.predicate_iri(v.as_str()) {
                        match func {
                            F::Str => return Ok(Some(iri)),
                            F::IsIri => return Ok(Some(format!("{iri} IS NOT NULL"))),
                            F::IsBlank | F::IsLiteral | F::IsNumeric => {
                                return Ok(Some("false".into()))
                            }
                            F::Lang | F::Datatype => return Ok(Some("null".into())),
                            _ => {}
                        }
                    }
                }
                // Map common SPARQL functions to Cypher
                let arg_strs = self.expression_list(args)?;

                match func {
                    F::Str => match args.first() {
                        Some(E::Variable(v)) if self.is_unbound_filter_variable(v.as_str()) => {
                            Some("null".into())
                        }
                        Some(E::Variable(v)) => Some(self.variable_lexical(v.as_str())),
                        _ => arg_strs.first().map(|a| format!("toString({a})")),
                    },
                    F::StrLen => arg_strs.first().map(|a| format!("size({a})")),
                    F::UCase => arg_strs.first().map(|a| format!("toUpper({a})")),
                    F::LCase => arg_strs.first().map(|a| format!("toLower({a})")),
                    F::Contains => {
                        if arg_strs.len() >= 2 {
                            Some(format!("{} CONTAINS {}", arg_strs[0], arg_strs[1]))
                        } else {
                            None
                        }
                    }
                    F::StrStarts => {
                        if arg_strs.len() >= 2 {
                            Some(format!("{} STARTS WITH {}", arg_strs[0], arg_strs[1]))
                        } else {
                            None
                        }
                    }
                    F::StrEnds => {
                        if arg_strs.len() >= 2 {
                            Some(format!("{} ENDS WITH {}", arg_strs[0], arg_strs[1]))
                        } else {
                            None
                        }
                    }
                    F::Regex => {
                        if arg_strs.len() >= 2 {
                            Some(format!("{} =~ {}", arg_strs[0], arg_strs[1]))
                        } else {
                            None
                        }
                    }
                    F::SubStr => {
                        // SPARQL SUBSTR is 1-indexed, Cypher substring is 0-indexed
                        match arg_strs.len() {
                            2 => Some(format!("substring({}, {} - 1)", arg_strs[0], arg_strs[1])),
                            3.. => Some(format!(
                                "substring({}, {} - 1, {})",
                                arg_strs[0], arg_strs[1], arg_strs[2]
                            )),
                            _ => None,
                        }
                    }
                    F::Concat => {
                        if arg_strs.is_empty() {
                            None
                        } else {
                            Some(format!("({})", arg_strs.join(" + ")))
                        }
                    }
                    F::Replace => {
                        // SPARQL REPLACE has 3 args (str, pattern, replacement)
                        // 4th arg (flags) is not supported in Cypher
                        if arg_strs.len() == 3 {
                            Some(format!(
                                "replace({}, {}, {})",
                                arg_strs[0], arg_strs[1], arg_strs[2]
                            ))
                        } else {
                            None
                        }
                    }
                    F::Lang => arg_strs
                        .first()
                        .map(|a| format!("coalesce({a}.language, '')")),
                    F::Datatype => arg_strs.first().map(|a| format!("{a}.datatype")),
                    F::IsIri => arg_strs.first().map(|a| {
                        format!("({a}.uri IS NOT NULL AND coalesce({a}.isBlank, false) = false)")
                    }),
                    F::IsBlank => arg_strs
                        .first()
                        .map(|a| format!("({a}.uri IS NOT NULL AND {a}.isBlank = true)")),
                    F::IsLiteral => arg_strs.first().map(|a| format!("{a}.value IS NOT NULL")),
                    F::IsNumeric => arg_strs
                        .first()
                        .map(|a| format!("toFloat({a}.value) IS NOT NULL")),
                    F::Abs => arg_strs.first().map(|a| format!("abs({a})")),
                    F::Ceil => arg_strs.first().map(|a| format!("ceil({a})")),
                    F::Floor => arg_strs.first().map(|a| format!("floor({a})")),
                    F::Round => arg_strs.first().map(|a| format!("round({a})")),
                    _ => None, // Unsupported function
                }
            }
            E::In(expr, list) => {
                let e = self.translate_expression(expr)?;
                if let Some(e) = &e {
                    if list
                        .iter()
                        .any(|item| self.different_scalar_term_kinds(expr, item))
                    {
                        let mut comparisons = Vec::new();
                        for item in list {
                            if let Some(value) = self.translate_expression(item)? {
                                comparisons.push(Self::term_equality(
                                    e,
                                    &value,
                                    self.different_scalar_term_kinds(expr, item),
                                ));
                            }
                        }
                        return Ok((!comparisons.is_empty())
                            .then(|| format!("({})", comparisons.join(" OR "))));
                    }
                }
                let items = self.expression_list(list)?;
                match e {
                    Some(e) if !items.is_empty() => {
                        Some(format!("{} IN [{}]", e, items.join(", ")))
                    }
                    Some(_) if list.is_empty() => Some("false".into()),
                    _ => None,
                }
            }
            E::Add(left, right) => {
                let l = self.translate_expression(left)?;
                let r = self.translate_expression(right)?;
                match (l, r) {
                    (Some(l), Some(r)) => Some(format!("({l} + {r})")),
                    _ => None,
                }
            }
            E::Subtract(left, right) => {
                let l = self.translate_expression(left)?;
                let r = self.translate_expression(right)?;
                match (l, r) {
                    (Some(l), Some(r)) => Some(format!("({l} - {r})")),
                    _ => None,
                }
            }
            E::Multiply(left, right) => {
                let l = self.translate_expression(left)?;
                let r = self.translate_expression(right)?;
                match (l, r) {
                    (Some(l), Some(r)) => Some(format!("({l} * {r})")),
                    _ => None,
                }
            }
            E::Divide(left, right) => {
                let l = self.translate_expression(left)?;
                let r = self.translate_expression(right)?;
                match (l, r) {
                    (Some(l), Some(r)) => Some(format!("({l} / {r})")),
                    _ => None,
                }
            }
            E::UnaryPlus(inner) => self.translate_expression(inner)?,
            E::UnaryMinus(inner) => {
                let i = self.translate_expression(inner)?;
                i.map(|i| format!("-({i})"))
            }
            E::Exists(_) if self.constructing.get() => {
                return Err(MapperError::MappingError(
                    "EXISTS and NOT EXISTS are not yet supported for CONSTRUCT".into(),
                ));
            }
            E::Exists(pattern) => {
                let mut match_parts = Vec::new();
                let mut where_parts = Vec::new();
                self.process_local_pattern(pattern, &mut match_parts, &mut where_parts)?;
                if match_parts.is_empty() {
                    None
                } else {
                    let match_str = format!("MATCH {}", match_parts.join(", "));
                    if where_parts.is_empty() {
                        Some(format!("EXISTS {{ {match_str} }}"))
                    } else {
                        Some(format!(
                            "EXISTS {{ {match_str} WHERE {} }}",
                            where_parts.join(" AND ")
                        ))
                    }
                }
            }
        };

        if self.constructing.get() && result.is_none() {
            return Err(MapperError::MappingError(
                "Unsupported expression in CONSTRUCT".into(),
            ));
        }
        Ok(result)
    }

    fn expression_list(
        &self,
        expressions: &[spargebra::algebra::Expression],
    ) -> Result<Vec<String>, MapperError> {
        let mut parts = Vec::with_capacity(expressions.len());
        for expression in expressions {
            match self.translate_expression(expression) {
                Ok(Some(part)) => parts.push(part),
                Err(err) if self.constructing.get() => return Err(err),
                _ => {}
            }
        }
        Ok(parts)
    }

    fn is_numeric_datatype(datatype: oxrdf::NamedNodeRef<'_>) -> bool {
        [INTEGER_DATATYPES, FLOAT_DATATYPES]
            .iter()
            .flat_map(|datatypes| datatypes.split('\''))
            .any(|iri| iri == datatype.as_str())
    }

    fn comparison_operand(
        &self,
        expression: &spargebra::algebra::Expression,
    ) -> Result<Option<String>, MapperError> {
        use spargebra::algebra::Expression as E;
        if !self.constructing.get() {
            return self.translate_expression(expression);
        }
        match expression {
            E::Variable(variable) => {
                let name = variable.as_str();
                if self.is_unbound_filter_variable(name) || self.predicate_iri(name).is_some() {
                    return Ok(Some("null".into()));
                }
                let values = self.value_vars.borrow();
                let term = values.get(name).map_or(name, String::as_str);
                Ok(Some(format!(
                    "CASE WHEN {term}.datatype IN {INTEGER_DATATYPES} \
                     THEN coalesce(toInteger({term}.value), toFloat({term}.value)) \
                     WHEN {term}.datatype IN {FLOAT_DATATYPES} THEN toFloat({term}.value) END"
                )))
            }
            E::Literal(literal) if Self::is_numeric_datatype(literal.datatype()) => {
                self.translate_expression(expression)
            }
            _ => Err(MapperError::MappingError(
                "CONSTRUCT ordered comparisons require numeric literal operands or variables"
                    .into(),
            )),
        }
    }

    /// Build RETURN clause for SELECT
    fn build_return_clause(
        &self,
        variables: &[Variable],
        distinct: bool,
        iri_columns: &HashSet<String>,
        bound_vars: &HashSet<Variable>,
        order_keys: &[String],
    ) -> String {
        let mut vars = Vec::new();
        let mut iris = Vec::new();
        for v in variables {
            let name = &v.name;
            let is_bound = bound_vars.contains(v);
            let (value, iri) = if let Some(iri) = self.predicate_iri(name) {
                ("null".to_string(), iri)
            } else if !is_bound {
                ("null".to_string(), "null".to_string())
            } else if let Some(term) = self.value_vars.borrow().get(name) {
                if iri_columns.contains(name) {
                    // Other UNION branches report this variable's IRIs in the side column.
                    let is_iri = format!("{term}.uri IS NOT NULL AND NOT {term}.isBlank");
                    (
                        format!("CASE WHEN {is_iri} THEN null ELSE {term} END"),
                        format!("CASE WHEN {is_iri} THEN {term}.uri ELSE null END"),
                    )
                } else {
                    (term.clone(), "null".to_string())
                }
            } else if iri_columns.contains(name) {
                let is_iri =
                    format!("{name}.uri IS NOT NULL AND NOT coalesce({name}.isBlank, false)");
                let node = Self::project_term_node(name);
                (
                    format!("CASE WHEN {is_iri} THEN null ELSE {node} END"),
                    format!("CASE WHEN {is_iri} THEN {name}.uri ELSE null END"),
                )
            } else {
                (Self::project_term_node(name), "null".to_string())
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

    /// Project only the RDF fields so the compact reply contains named properties.
    fn project_term_node(name: &str) -> String {
        format!(
            "CASE WHEN {name} IS NULL THEN null \
             WHEN {name}.uri IS NOT NULL THEN \
             {{uri: {name}.uri, isBlank: coalesce({name}.isBlank, false)}} \
             ELSE {{value: {name}.value, datatype: {name}.datatype, language: {name}.language}} END"
        )
    }

    fn iri_term_map(iri: &str) -> String {
        format!("CASE WHEN {iri} IS NULL THEN null ELSE {{uri: {iri}, isBlank: false}} END")
    }

    /// Match the stored literal representation so DISTINCT treats both as one term.
    fn literal_term_map(literal: &oxrdf::Literal) -> String {
        let language = literal.language().map_or_else(
            || "null".to_string(),
            |language| format!("'{}'", escape_cypher_string(&language.to_ascii_lowercase())),
        );
        format!(
            "{{value: '{}', datatype: '{}', language: {language}}}",
            escape_cypher_literal(literal.value()),
            escape_cypher_string(literal.datatype().as_str())
        )
    }

    /// Project the RDF term an expression selects at runtime, so IF and COALESCE
    /// keep the kind, datatype and language of the branch that produced the value.
    fn term_projection(
        &self,
        expr: &spargebra::algebra::Expression,
    ) -> Result<String, MapperError> {
        use spargebra::algebra::Expression as E;
        let translate = |expr: &E| {
            self.translate_expression(expr)?.ok_or_else(|| {
                MapperError::InvalidTransformation(format!(
                    "Unsupported expression in BIND: {expr:?}"
                ))
            })
        };
        Ok(match expr {
            E::Literal(literal) => Self::literal_term_map(literal),
            E::NamedNode(node) => format!(
                "{{uri: '{}', isBlank: false}}",
                escape_cypher_string(node.as_str())
            ),
            E::Variable(v) => {
                let name = v.as_str();
                if let Some(iri) = self.predicate_iri(name) {
                    Self::iri_term_map(&iri)
                } else if let Some(term) = self.value_vars.borrow().get(name) {
                    term.clone()
                } else {
                    Self::project_term_node(name)
                }
            }
            E::If(condition, yes, no) => format!(
                "CASE WHEN {} THEN {} ELSE {} END",
                translate(condition)?,
                self.term_projection(yes)?,
                self.term_projection(no)?
            ),
            E::Coalesce(choices) => {
                let mut cases = String::new();
                for choice in choices {
                    let value = match self.translate_expression(choice) {
                        Ok(value) => value,
                        Err(err) if self.constructing.get() => return Err(err),
                        Err(_) => None,
                    };
                    if let Some(value) = value {
                        let term = self.term_projection(choice)?;
                        write!(cases, " WHEN {value} IS NOT NULL THEN {term}").unwrap();
                    }
                }
                format!("CASE{cases} ELSE null END")
            }
            _ if self.scalar_is_iri(expr) == Some(true) => Self::iri_term_map(&translate(expr)?),
            _ => Self::runtime_term_map(&format!("({})", translate(expr)?)),
        })
    }

    /// Type a computed value as an RDF term so it compares equal to stored terms.
    fn runtime_term_map(value: &str) -> String {
        let typed = |datatype: &str| {
            format!(
                "{{value: toString({value}), datatype: 'http://www.w3.org/2001/XMLSchema#{datatype}', language: null}}"
            )
        };
        format!(
            "CASE typeOf({value}) \
             WHEN 'String' THEN {{value: {value}, datatype: 'http://www.w3.org/2001/XMLSchema#string', language: null}} \
             WHEN 'Integer' THEN {} WHEN 'Float' THEN {} WHEN 'Boolean' THEN {} \
             WHEN 'Node' THEN {} ELSE null END",
            typed("integer"),
            typed("double"),
            typed("boolean"),
            Self::project_term_node(value)
        )
    }

    /// Order IRIs by IRI, numeric literals by value and other literals lexically.
    fn term_sort_key(term: &str) -> String {
        format!(
            "CASE WHEN {term}.uri IS NOT NULL THEN {term}.uri \
             WHEN {term}.datatype IN {INTEGER_DATATYPES} \
             THEN coalesce(toInteger({term}.value), toFloat({term}.value)) \
             WHEN {term}.datatype IN {FLOAT_DATATYPES} THEN toFloat({term}.value) \
             ELSE {term}.value END"
        )
    }

    /// Sort keys evaluated in the RETURN scope, where BIND values are not yet RDF maps.
    fn order_keys(
        &self,
        order_by: &[falkorsemantic_parser::sparql::OrderCondition],
    ) -> Result<Vec<String>, MapperError> {
        use spargebra::algebra::Expression as E;
        order_by
            .iter()
            .map(|condition| match condition.expression.inner() {
                E::Variable(v) => Ok({
                    let name = v.as_str();
                    if let Some(iri) = self.predicate_iri(name) {
                        iri
                    } else if let Some(term) = self.value_vars.borrow().get(name) {
                        Self::term_sort_key(term)
                    } else {
                        Self::term_sort_key(name)
                    }
                }),
                expr => {
                    let projected = match expr {
                        E::If(..) | E::Coalesce(_) => self
                            .term_projection(expr)
                            .map(|term| Some(Self::term_sort_key(&format!("({term})")))),
                        _ => self.translate_expression(expr),
                    };
                    match projected {
                        Ok(Some(key)) => Ok(key),
                        Err(err) if self.constructing.get() => Err(err),
                        _ => Ok("null".into()),
                    }
                }
            })
            .collect()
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

    /// Variables used by ORDER BY or projected but not bound here, as null bindings.
    fn unbound_order_variables(
        order_by: &[falkorsemantic_parser::sparql::OrderCondition],
        return_vars: &[Variable],
        bound_vars: &HashSet<Variable>,
    ) -> Vec<String> {
        if order_by.is_empty() {
            return Vec::new();
        }
        let mut names = std::collections::BTreeSet::new();
        for condition in order_by {
            Self::expression_variables(condition.expression.inner(), &mut names);
        }
        names.extend(return_vars.iter().map(|v| v.name.clone()));
        let bound: HashSet<_> = bound_vars.iter().map(|v| v.name.as_str()).collect();
        names
            .into_iter()
            .filter(|name| !bound.contains(name.as_str()))
            .map(|name| format!("null AS {name}"))
            .collect()
    }

    fn expression_variables(
        expr: &spargebra::algebra::Expression,
        names: &mut std::collections::BTreeSet<String>,
    ) {
        use spargebra::algebra::Expression as E;
        match expr {
            E::Variable(v) | E::Bound(v) => {
                names.insert(v.as_str().to_string());
            }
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
                Self::expression_variables(a, names);
                Self::expression_variables(b, names);
            }
            E::UnaryPlus(a) | E::UnaryMinus(a) | E::Not(a) => Self::expression_variables(a, names),
            E::In(a, list) => {
                Self::expression_variables(a, names);
                for item in list {
                    Self::expression_variables(item, names);
                }
            }
            E::If(a, b, c) => {
                for item in [a, b, c] {
                    Self::expression_variables(item, names);
                }
            }
            E::Coalesce(list) | E::FunctionCall(_, list) => {
                for item in list {
                    Self::expression_variables(item, names);
                }
            }
            _ => {}
        }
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
    fn next_var(&self, prefix: &str) -> String {
        let count = *self.var_counter.borrow();
        *self.var_counter.borrow_mut() += 1;
        format!("{prefix}_{count}")
    }

    /// Convert a spargebra GroundTerm to a Cypher literal string
    fn ground_term_to_cypher(&self, term: &spargebra::term::GroundTerm) -> String {
        use spargebra::term::GroundTerm;
        match term {
            GroundTerm::NamedNode(n) => format!("'{}'", escape_cypher_string(n.as_str())),
            GroundTerm::Literal(lit) => format!("'{}'", escape_cypher_literal(lit.value())),
            #[allow(unreachable_patterns)]
            _ => "'?'".to_string(),
        }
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
    fn test_simple_select() {
        let result = translate("SELECT ?s ?p ?o WHERE { ?s ?p ?o }");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("MATCH"));
        assert!(cypher.query.contains("RETURN"));
        assert_eq!(cypher.query_type, CypherQueryType::Select);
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
        assert!(query.contains(
            "coalesce(`rdf:r_1`.predicate, `rdf:r_3`.predicate) = 'http://example.org/name'"
        ));
        assert!(
            query.contains("coalesce(`rdf:r_1`.predicate, `rdf:r_3`.predicate) AS `rdf:order:0`")
        );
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
        assert!(query.contains("`rdf:r_0`.predicate AS `rdf:order:0`"));
        assert!(query.contains("ELSE toString(coalesce(p.value, p.uri)) END AS `rdf:order:0`"));
        // DISTINCT groups the visible columns after the UNION, ignoring sort keys.
        assert!(query.contains("\nWITH *, null AS p\nRETURN null AS p"));
        assert!(query.contains("\nUNION ALL\n"));
        assert!(query.ends_with(
            "WITH p, `rdf:iri:p`, collect([`rdf:order:0`])[0] AS `rdf:keys`\n\
             RETURN p, `rdf:iri:p`, `rdf:keys`[0] AS `rdf:order:0`\n\
             ORDER BY `rdf:order:0` IS NOT NULL, `rdf:order:0`\nLIMIT 1"
        ));
    }

    #[test]
    fn predicate_bindings_are_local_to_exists_patterns() {
        let cypher = translate(
            "SELECT ?p WHERE {
                ?s <http://example.org/name> ?o
                FILTER(EXISTS { ?a ?p ?b } && EXISTS { ?c ?p ?d })
            }",
        )
        .unwrap();
        let query = cypher.query;
        assert!(query.contains(
            "EXISTS { MATCH (a)-[`rdf:r_1`]->(b) WHERE `rdf:r_1`.predicate IS NOT NULL AND type(`rdf:r_1`) <> 'rdf:named' }"
        ));
        assert!(query.contains(
            "EXISTS { MATCH (c)-[`rdf:r_2`]->(d) WHERE `rdf:r_2`.predicate IS NOT NULL AND type(`rdf:r_2`) <> 'rdf:named' }"
        ));
        assert!(!query.contains("rdf:iri:p"));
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
            query.contains("EXISTS { MATCH (o)-[r_2{predicate: 'http://example.org/q'}]->(x) WHERE type(r_2) <> 'rdf:named' }"),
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
        assert!(cypher.query.contains("IN"));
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
        assert!(cypher.query.contains("NOT EXISTS"));
    }

    #[test]
    fn test_named_graph_pattern() {
        let result = translate("SELECT ?s WHERE { GRAPH <http://example.org/graph> { ?s ?p ?o } }");
        assert!(result.is_ok());
        let cypher = result.unwrap();
        assert!(cypher.query.contains("MATCH"));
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
            cypher.query.contains(".uri IN ["),
            "Single-variable VALUES with IRIs should use .uri IN, got: {}",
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
        assert!(
            cypher
                .query
                .contains("name.datatype = 'http://www.w3.org/2001/XMLSchema#string'")
                && cypher
                    .query
                    .contains("age.datatype = 'http://www.w3.org/2001/XMLSchema#integer'"),
            "Should compare both VALUES columns with exact literal datatypes, got: {}",
            cypher.query
        );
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
            "SELECT ?mixed ?fallback ?tagged WHERE {
                ?s <urn:knows> ?o
                BIND(IF(true, <urn:a>, \"text\") AS ?mixed)
                BIND(COALESCE(?o, <urn:fallback>) AS ?fallback)
                BIND(COALESCE(\"a\"@EN, \"b\"@fr) AS ?tagged)
            }",
        )
        .unwrap()
        .query;
        let string = "'http://www.w3.org/2001/XMLSchema#string'";
        assert!(query.contains(&format!(
            "CASE WHEN mixed IS NULL THEN null ELSE CASE WHEN true THEN \
             {{uri: 'urn:a', isBlank: false}} ELSE \
             {{value: 'text', datatype: {string}, language: null}} END END AS `rdf:term:mixed`"
        )));
        assert!(query.contains(
            "CASE WHEN o IS NOT NULL THEN CASE WHEN o IS NULL THEN null WHEN o.uri IS NOT NULL"
        ));
        assert!(query.contains("WHEN 'urn:fallback' IS NOT NULL THEN {uri: 'urn:fallback'"));
        let lang = "'http://www.w3.org/1999/02/22-rdf-syntax-ns#langString'";
        assert!(query.contains(&format!(
            "WHEN 'a' IS NOT NULL THEN {{value: 'a', datatype: {lang}, language: 'en'}} \
             WHEN 'b' IS NOT NULL THEN {{value: 'b', datatype: {lang}, language: 'fr'}}"
        )));
    }

    #[test]
    fn order_by_bind_alias_uses_the_value_before_projection() {
        let query = translate("SELECT ?v WHERE { BIND(2 AS ?v) } ORDER BY (?v + 1)")
            .unwrap()
            .query;
        assert!(query.contains("RETURN `rdf:term:v` AS v, (v + 1) AS `rdf:order:0`"));
        assert!(query.ends_with("ORDER BY `rdf:order:0` IS NOT NULL, `rdf:order:0`"));

        // ORDER BY variables that are not bound are null rather than undefined.
        let query = translate("SELECT ?s WHERE { ?s <urn:p> ?o } ORDER BY ?missing")
            .unwrap()
            .query;
        assert!(query.contains("\nWITH *, null AS missing\nRETURN"));
        let query =
            translate("SELECT ?s WHERE { { ?s <urn:p> ?n } UNION { ?s <urn:q> ?m } } ORDER BY ?n")
                .unwrap()
                .query;
        assert_eq!(query.matches("WITH *, null AS n\nRETURN").count(), 1);

        let query = translate(
            "SELECT ?x WHERE { { BIND(\"b\" AS ?x) } UNION { BIND(\"a\" AS ?x) } } \
             ORDER BY DESC(UCASE(?x))",
        )
        .unwrap()
        .query;
        assert_eq!(query.matches("toUpper(x) AS `rdf:order:0`").count(), 2);
        assert_eq!(query.matches("UNWIND [0] AS `rdf:unit`\nWITH ").count(), 2);
        assert!(query.ends_with(
            "RETURN x, `rdf:order:0`\nORDER BY `rdf:order:0` IS NOT NULL DESC, `rdf:order:0` DESC"
        ));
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
            "CASE WHEN s IS NOT NULL THEN `rdf:term:v19` \
             ELSE CASE WHEN v19 IS NOT NULL THEN `rdf:term:v19`"
        ));
        assert_eq!(query.matches("language: 'en'").count(), 1);
        // Resources sort by IRI even when they also carry a `value` property.
        assert!(
            query.contains("CASE WHEN `rdf:term:v20`.uri IS NOT NULL THEN `rdf:term:v20`.uri WHEN")
        );
    }

    #[test]
    fn test_bind_without_preceding_match() {
        let result = translate("SELECT ?x WHERE { BIND(42 AS ?x) }");
        assert!(result.is_ok(), "BIND-only failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.starts_with("WITH 42 AS x\n"),
            "BIND-only should not start with WITH *, got: {}",
            cypher.query
        );
        assert!(
            cypher.query.contains("WITH") && cypher.query.contains("AS x"),
            "Should contain WITH ... AS x, got: {}",
            cypher.query
        );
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
            cypher.query.contains("replace("),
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
            cypher
                .query
                .contains("toString(coalesce(name.value, name.uri))")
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
            cypher.query.contains("toString(x) AS label")
                && cypher.query.contains("RETURN `rdf:term:label` AS label")
                && !cypher.query.contains("x.value"),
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
            cypher.query.contains("toString(coalesce(x.value, x.uri))"),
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
            cypher.query.contains("toString(coalesce(x.value, x.uri))"),
            "Node ?x in a later UNION branch must use node properties, got: {}",
            cypher.query
        );
    }

    #[test]
    fn test_str_non_variable_uses_to_string() {
        let result = translate(
            "SELECT ?s ?label WHERE { ?s <http://example.org/name> ?name . \
             BIND(STR(UCASE(?name)) AS ?label) }",
        );
        assert!(result.is_ok(), "STR failed: {:?}", result.err());
        let cypher = result.unwrap();
        assert!(
            cypher.query.contains("toString(toUpper(name))"),
            "STR(expr) should wrap the expression in toString, got: {}",
            cypher.query
        );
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
            cypher.query.contains(".uri IS NOT NULL") && cypher.query.contains("isBlank = true"),
            "Should check uri IS NOT NULL and isBlank = true, got: {}",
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
            cypher.query.contains("EXISTS {") && cypher.query.contains("MATCH"),
            "Should contain EXISTS {{ MATCH ..., got: {}",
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
            cypher.query.contains("NOT (EXISTS {"),
            "Should contain NOT (EXISTS {{, got: {}",
            cypher.query
        );
        assert!(
            cypher.query.contains("example.org/deleted"),
            "NOT EXISTS body should reference the inner predicate, got: {}",
            cypher.query
        );
    }
}
