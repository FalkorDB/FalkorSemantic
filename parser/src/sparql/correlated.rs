//! `SERVICE` clauses in an `EXISTS` that depend on the pattern around it
//!
//! `EXISTS` has the values of each solution around it, but an endpoint gets one request for all of them. That
//! gives the same result if a variable is only joined with the answer, and another one if it is, for example,
//! in a `FILTER` of the clause.

use std::collections::BTreeSet;

use spargebra::algebra::{
    AggregateExpression, Expression, GraphPattern, OrderExpression, PropertyPathExpression,
};
use spargebra::term::{NamedNodePattern, Variable};

use super::text_calls::parts;
use super::{SparqlError, SparqlResult};

type Variables = BTreeSet<Variable>;

/// Return an error if the answer for a `SERVICE` clause depends on the values around an `EXISTS`.
pub(super) fn check_exists(pattern: &GraphPattern) -> SparqlResult<()> {
    check(pattern, &Variables::new())
}

/// Whether values of the `outer` patterns can change the solutions of a pattern in an `EXISTS` more than a join
/// does.
pub(super) fn depends_on(pattern: &GraphPattern, outer: &[&GraphPattern]) -> bool {
    let mut outer = outer.iter().flat_map(|pattern| in_scope(pattern));
    let values = Needs::of(pattern).values;
    outer.any(|variable| values.contains(&variable))
}

/// `outer` are the variables that have values from around the `EXISTS` that the pattern is in.
fn check(pattern: &GraphPattern, outer: &Variables) -> SparqlResult<()> {
    let scope: Variables;
    let mut outer = outer;
    match pattern {
        GraphPattern::Service { inner, .. } => {
            return match Needs::of(inner).values.intersection(outer).next() {
                None => Ok(()),
                Some(variable) => Err(SparqlError::unsupported(format!(
                    "SERVICE in EXISTS cannot use the value that {variable} has around the EXISTS"
                ))),
            };
        }
        // Other variables in here only have the same name.
        GraphPattern::Project { variables, .. } | GraphPattern::Group { variables, .. } => {
            scope = common(outer, variables);
            outer = &scope;
        }
        _ => {}
    }
    let (patterns, expressions) = children(pattern);
    for pattern in &patterns {
        check(pattern, outer)?;
    }
    if expressions.is_empty() {
        return Ok(());
    }
    let mut outer = outer.clone();
    outer.extend(patterns.into_iter().flat_map(in_scope));
    expressions
        .into_iter()
        .try_for_each(|expression| check_expression(expression, &outer))
}

fn check_expression(expression: &Expression, outer: &Variables) -> SparqlResult<()> {
    if let Expression::Exists(pattern) = expression {
        return check(pattern, outer);
    }
    let mut parts = parts(expression).into_iter();
    parts.try_for_each(|part| check_expression(part, outer))
}

/// What the solutions of a pattern need from around it
#[derive(Default)]
struct Needs {
    /// The variables with a value in each solution
    bound: Variables,
    /// The variables whose values from around the pattern can change more than a join with it does
    values: Variables,
}

impl Needs {
    fn of(pattern: &GraphPattern) -> Self {
        use GraphPattern as GP;
        match pattern {
            // Without a step, a value matches itself, even if the endpoint does not have it.
            GP::Path { path, .. } if can_be_empty(path) => Self {
                bound: in_scope(pattern),
                values: in_scope(pattern),
            },
            GP::Bgp { .. } | GP::Path { .. } => Self {
                bound: in_scope(pattern),
                values: Variables::new(),
            },
            GP::Values {
                variables,
                bindings,
            } => {
                let is_bound = |index: usize| bindings.iter().all(|row| row[index].is_some());
                let bound = variables.iter().enumerate();
                let bound = bound.filter(|(index, _)| is_bound(*index));
                Self {
                    bound: bound.map(|(_, variable)| variable.clone()).collect(),
                    values: Variables::new(),
                }
            }
            GP::Join { left, right } => {
                let (mut left, right) = (Self::of(left), Self::of(right));
                left.bound.extend(right.bound);
                left.values.extend(right.values);
                left
            }
            GP::Union { left, right } => {
                let (mut left, right) = (Self::of(left), Self::of(right));
                left.bound = common(&left.bound, &right.bound);
                left.values.extend(right.values);
                left
            }
            GP::LeftJoin {
                left,
                right,
                expression,
            } => {
                let mut used = mentioned(right);
                used.extend(expression.iter().flat_map(used_by));
                Self::of(left).with(Self::of(right).values).using(used)
            }
            // `MINUS` depends on which variables both sides have.
            GP::Minus { left, right } => Self::of(left).with(mentioned(right)),
            GP::Filter { inner, expr } => Self::of(inner).using(used_by(expr)),
            GP::Extend {
                inner,
                variable,
                expression,
            } => {
                let mut needs = Self::of(inner).using(used_by(expression));
                // Another expression can fail.
                if matches!(
                    expression,
                    Expression::NamedNode(_) | Expression::Literal(_)
                ) {
                    needs.bound.insert(variable.clone());
                }
                needs
            }
            GP::Graph { inner, name } => {
                let mut needs = Self::of(inner);
                if let NamedNodePattern::Variable(name) = name {
                    needs.bound.insert(name.clone());
                }
                needs
            }
            GP::Service {
                inner,
                name,
                silent,
            } => {
                let mut needs = Self::of(inner);
                if *silent {
                    needs.bound.clear();
                }
                if let NamedNodePattern::Variable(name) = name {
                    needs.values.insert(name.clone());
                }
                needs
            }
            // Other variables in here only have the same name.
            GP::Project { inner, variables }
            | GP::Group {
                inner, variables, ..
            } => {
                let mut needs = Self::of(inner);
                if matches!(pattern, GP::Group { .. }) {
                    // An aggregate can use a key that has no value here.
                    needs = needs.using(variables.iter().cloned().collect());
                }
                Self {
                    bound: common(&needs.bound, variables),
                    values: common(&needs.values, variables),
                }
            }
            // The order only matters with a limit.
            GP::OrderBy { inner, .. } | GP::Distinct { inner } | GP::Reduced { inner } => {
                Self::of(inner)
            }
            // A value would change which solutions are left.
            GP::Slice { inner, .. } => Self::of(inner).with(in_scope(inner)),
        }
    }

    fn with(mut self, values: Variables) -> Self {
        self.values.extend(values);
        self
    }

    /// Add variables that a part of the pattern uses, except those that always have a value there.
    fn using(mut self, used: Variables) -> Self {
        let unbound = used.difference(&self.bound).cloned().collect::<Vec<_>>();
        self.values.extend(unbound);
        self
    }
}

/// Whether a path can have no step
fn can_be_empty(path: &PropertyPathExpression) -> bool {
    use PropertyPathExpression as P;
    match path {
        P::ZeroOrMore(_) | P::ZeroOrOne(_) => true,
        P::NamedNode(_) | P::NegatedPropertySet(_) => false,
        P::Reverse(path) | P::OneOrMore(path) => can_be_empty(path),
        P::Sequence(first, second) => can_be_empty(first) && can_be_empty(second),
        P::Alternative(first, second) => can_be_empty(first) || can_be_empty(second),
    }
}

fn common<'a>(some: &Variables, others: impl IntoIterator<Item = &'a Variable>) -> Variables {
    let others = others.into_iter();
    others.filter(|name| some.contains(name)).cloned().collect()
}

fn in_scope(pattern: &GraphPattern) -> Variables {
    let mut variables = Variables::new();
    pattern.on_in_scope_variable(|variable| {
        variables.insert(variable.clone());
    });
    variables
}

/// All variables in a pattern, except those that a subquery hides
fn mentioned(pattern: &GraphPattern) -> Variables {
    let mut variables = in_scope(pattern);
    if !matches!(pattern, GraphPattern::Project { .. }) {
        let (patterns, expressions) = children(pattern);
        variables.extend(patterns.into_iter().flat_map(mentioned));
        variables.extend(expressions.into_iter().flat_map(used_by));
    }
    variables
}

fn used_by(expression: &Expression) -> Variables {
    match expression {
        Expression::Variable(variable) | Expression::Bound(variable) => {
            std::iter::once(variable.clone()).collect()
        }
        Expression::Exists(pattern) => mentioned(pattern),
        _ => parts(expression).into_iter().flat_map(used_by).collect(),
    }
}

/// The direct parts of a pattern
fn children(pattern: &GraphPattern) -> (Vec<&GraphPattern>, Vec<&Expression>) {
    use GraphPattern as GP;
    match pattern {
        GP::Bgp { .. } | GP::Path { .. } | GP::Values { .. } => (vec![], vec![]),
        GP::Join { left, right } | GP::Union { left, right } | GP::Minus { left, right } => {
            (vec![left, right], vec![])
        }
        GP::LeftJoin {
            left,
            right,
            expression,
        } => (vec![left, right], expression.iter().collect()),
        GP::Filter { inner, expr }
        | GP::Extend {
            inner,
            expression: expr,
            ..
        } => (vec![inner], vec![expr]),
        GP::OrderBy { inner, expression } => {
            let keys = expression.iter().map(|order| {
                let (OrderExpression::Asc(key) | OrderExpression::Desc(key)) = order;
                key
            });
            (vec![inner], keys.collect())
        }
        GP::Group {
            inner, aggregates, ..
        } => {
            let expressions = aggregates.iter().filter_map(|(_, call)| match call {
                AggregateExpression::CountSolutions { .. } => None,
                AggregateExpression::FunctionCall { expr, .. } => Some(expr),
            });
            (vec![inner], expressions.collect())
        }
        GP::Graph { inner, .. }
        | GP::Project { inner, .. }
        | GP::Distinct { inner }
        | GP::Reduced { inner }
        | GP::Slice { inner, .. }
        | GP::Service { inner, .. } => (vec![inner], vec![]),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use crate::SparqlParser;

    fn check(pattern: &str) -> Result<(), String> {
        let text = format!("SELECT * {{ {pattern} }}");
        let query = SparqlParser::new().parse(&text).unwrap();
        query.services(&text).map(|_| ()).map_err(|e| e.to_string())
    }

    #[test]
    fn test_services_in_exists_cannot_use_values_from_around_it() {
        for body in [
            "?s <urn:n> ?n FILTER(?n = ?w)",
            "?s <urn:n> ?n FILTER(BOUND(?w))",
            "{ ?s <urn:n> ?n FILTER(?n = ?w) } ?s <urn:m> ?w",
            "?s <urn:n> ?n BIND(?w AS ?v)",
            "?s <urn:n> ?n OPTIONAL { ?s <urn:m> ?w }",
            "?s <urn:n> ?n OPTIONAL { ?s <urn:m> ?m FILTER(?m = ?w) }",
            "?s <urn:n> ?n MINUS { ?s <urn:m> ?w }",
            "?s <urn:n>* ?w",
            // The parser splits this path.
            "?s <urn:n>/<urn:m>* ?w",
            "?w <urn:n>? ?s",
            "?s ^(<urn:n>?/(<urn:m>|<urn:n>*)+) ?w",
            "?s <urn:n> ?w MINUS { ?t <urn:m> ?w }",
            "{ SELECT ?w (COUNT(?w) AS ?c) {} GROUP BY ?w }",
            "{ SELECT ?w { VALUES (?w ?n) { (UNDEF 1) } } GROUP BY ?w HAVING(COUNT(?w) > 0) }",
            "?s <urn:n> ?n BIND(?n + 1 AS ?w) FILTER(?w = 1)",
            "?s <urn:n> ?n FILTER NOT EXISTS { ?s <urn:m> ?w }",
            "?s <urn:n> ?n FILTER(1 IN (2, ?w + 1))",
            "{ ?s <urn:n> ?w } UNION { ?s <urn:n> ?n } FILTER(?w = 1)",
            "VALUES (?s ?w) { (<urn:a> UNDEF) } FILTER(?w = 1)",
            "{ SELECT ?s ?w { ?s <urn:n> ?w } LIMIT 1 }",
            "{ SELECT ?w (COUNT(?n) AS ?c) { ?s <urn:n> ?n FILTER(?n = ?w) } GROUP BY ?w }",
            "SERVICE ?w { ?s <urn:n> ?n }",
            "SERVICE SILENT <urn:x> { ?s <urn:n> ?w } FILTER(?w = 1)",
            "GRAPH ?g { ?s <urn:n> ?n FILTER(?n = ?w) }",
        ] {
            let clause = format!("SERVICE <http://a/> {{ {body} }}");
            for pattern in [
                format!("?x ?y ?w FILTER EXISTS {{ {clause} }}"),
                format!("?x ?y ?w BIND(!EXISTS {{ ?s ?p ?o {clause} }} AS ?b)"),
                format!("?x ?y ?z OPTIONAL {{ ?x ?p ?w FILTER EXISTS {{ {clause} }} }}"),
                format!("?x ?y ?w FILTER EXISTS {{ ?a ?b ?c FILTER EXISTS {{ {clause} }} }}"),
            ] {
                let error = check(&pattern).expect_err(&pattern);
                assert!(
                    error.contains("cannot use the value that ?w has"),
                    "{error}"
                );
            }
            // Without a value around it, nothing is missing.
            check(&format!("?x ?y ?z FILTER EXISTS {{ {clause} }}")).unwrap();
        }
    }

    #[test]
    fn test_services_in_exists_can_share_variables() {
        for body in [
            "?s <urn:n> ?w",
            "?s <urn:n> ?w FILTER(?w = 1)",
            "?s <urn:n>+ ?w OPTIONAL { ?s <urn:m> ?w } MINUS { ?s <urn:m> ?n }",
            "?s (<urn:n>|!<urn:m>)+ ?w",
            "BIND(1 AS ?w) FILTER(?w = 1)",
            "{ SELECT ?w { VALUES (?w ?n) { (1 1) } } GROUP BY ?w HAVING(COUNT(?w) > 0) }",
            "VALUES ?w { 1 2 } FILTER(?w = 1)",
            "{ ?s <urn:n> ?w } UNION { ?w <urn:n> ?s } FILTER(?w = 1)",
            "GRAPH ?w { ?s <urn:n> ?n } FILTER(ISIRI(?w))",
            "{ SELECT DISTINCT ?w { ?s <urn:n> ?w } ORDER BY ?w }",
            // These are other variables.
            "{ SELECT ?s { ?s <urn:n> ?n FILTER(?n = ?w) } LIMIT 1 }",
            "{ SELECT (COUNT(?w) AS ?c) { ?s <urn:n> ?w } }",
        ] {
            let clause = format!("SERVICE <http://a/> {{ {body} }}");
            check(&format!("?x ?y ?w FILTER EXISTS {{ {clause} }}")).expect(body);
        }
        let hidden = "SERVICE <http://a/> { ?s <urn:n> ?n FILTER(?n = ?w) }";
        for pattern in [
            // A filter outside of the clause has all values.
            "?x ?y ?w FILTER EXISTS { SERVICE <http://a/> { ?s ?p ?n } FILTER(?n = ?w) }",
            &format!("?x ?y ?w FILTER EXISTS {{ SELECT ?s {{ {hidden} }} }}"),
            &format!("?x ?y ?w {hidden}"),
        ] {
            check(pattern).expect(pattern);
        }
    }
}
