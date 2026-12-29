//! The order of joins with nested queries
//!
//! The solutions of a nested query are joined by comparing them with all solutions so far. To
//! have few of these, and to start at the nodes that a nested query finds, the parts of a join
//! are put in another order before the translation. The order of a join does not change its
//! solutions.

use std::borrow::Cow;
use std::collections::HashSet;

use falkorsemantic_parser::sparql::{has_random_value, is_within_limits, MAX_DEPTH};
use spargebra::algebra::{AggregateExpression, Expression, GraphPattern as GP};
use spargebra::term::{NamedNodePattern, TermPattern, Variable};

use super::translator::certain_variables;

/// Order the joins of a pattern that have a nested query as a part. The patterns of `EXISTS` keep
/// their order. So does a pattern that would be too deep afterwards, as the parts of a join and the
/// conditions of a filter become a chain.
pub(super) fn order_joins(pattern: &GP) -> Cow<'_, GP> {
    if has_nested_join(pattern) && links(pattern) <= MAX_DEPTH {
        let ordered = ordered(pattern.clone());
        if is_within_limits(&ordered) {
            return Cow::Owned(ordered);
        }
    }
    Cow::Borrowed(pattern)
}

/// The number of joins, and of `&&` in filters
fn links(pattern: &GP) -> usize {
    fn conjunctions(expr: &Expression) -> usize {
        match expr {
            Expression::And(left, right) => 1 + conjunctions(left) + conjunctions(right),
            _ => 0,
        }
    }
    let own = match pattern {
        GP::Join { .. } => 1,
        GP::Filter { expr, .. } => conjunctions(expr),
        _ => 0,
    };
    own + children(pattern).into_iter().map(links).sum::<usize>()
}

/// Whether a part of a join can be changed on its own: nested queries, joins, and filters of these
pub(super) fn is_independent(part: &GP) -> bool {
    match part {
        GP::Filter { inner, .. } => is_independent(inner),
        GP::Join { .. } => true,
        part => is_nested_query(part),
    }
}

/// The parts of a pattern that do not start at values from outside of it. The patterns of
/// `OPTIONAL`, `MINUS`, `EXISTS` and `GRAPH` can do so, and statements in a join.
pub(super) fn independent_parts(pattern: &mut GP) -> Vec<&mut GP> {
    match pattern {
        GP::Join { left, right } => [left, right]
            .into_iter()
            .map(|part| &mut **part)
            .filter(|part| is_independent(part))
            .collect(),
        GP::Union { left, right } => vec![left, right],
        GP::LeftJoin { left: inner, .. }
        | GP::Minus { left: inner, .. }
        | GP::Filter { inner, .. }
        | GP::Extend { inner, .. }
        | GP::OrderBy { inner, .. }
        | GP::Project { inner, .. }
        | GP::Distinct { inner }
        | GP::Reduced { inner }
        | GP::Slice { inner, .. }
        | GP::Group { inner, .. } => vec![inner],
        GP::Bgp { .. }
        | GP::Path { .. }
        | GP::Values { .. }
        | GP::Graph { .. }
        | GP::Service { .. } => Vec::new(),
    }
}

/// The patterns directly inside of a pattern
fn children(pattern: &GP) -> Vec<&GP> {
    match pattern {
        GP::Bgp { .. } | GP::Path { .. } | GP::Values { .. } => Vec::new(),
        GP::Join { left, right }
        | GP::LeftJoin { left, right, .. }
        | GP::Union { left, right }
        | GP::Minus { left, right } => vec![left, right],
        GP::Filter { inner, .. }
        | GP::Graph { inner, .. }
        | GP::Extend { inner, .. }
        | GP::OrderBy { inner, .. }
        | GP::Project { inner, .. }
        | GP::Distinct { inner }
        | GP::Reduced { inner }
        | GP::Slice { inner, .. }
        | GP::Group { inner, .. }
        | GP::Service { inner, .. } => vec![inner],
    }
}

fn is_nested_query(pattern: &GP) -> bool {
    matches!(
        pattern,
        GP::Project { .. } | GP::Distinct { .. } | GP::Reduced { .. } | GP::Slice { .. }
    )
}

/// Whether a nested query is a part of this join
fn joins_nested_query(pattern: &GP) -> bool {
    let part = |pattern: &GP| is_nested_query(pattern) || joins_nested_query(pattern);
    matches!(pattern, GP::Join { left, right } if part(left) || part(right))
}

/// Whether the parts of this join can have another order. A random value would be another one for
/// each solution of the parts before it.
fn can_order(pattern: &GP) -> bool {
    joins_nested_query(pattern) && !has_random_value(pattern)
}

fn has_nested_join(pattern: &GP) -> bool {
    joins_nested_query(pattern) || children(pattern).into_iter().any(has_nested_join)
}

fn ordered(pattern: GP) -> GP {
    let inside = |inner: Box<GP>| Box::new(ordered(*inner));
    match pattern {
        GP::Join { .. } if can_order(&pattern) => join(pattern, Vec::new()),
        GP::Join { left, right } => GP::Join {
            left: inside(left),
            right: inside(right),
        },
        GP::Filter { expr, inner } => {
            if can_order(&inner) {
                let mut conditions = Vec::new();
                conjuncts(&expr, &mut conditions);
                join(*inner, conditions.into_iter().cloned().collect())
            } else {
                GP::Filter {
                    expr,
                    inner: inside(inner),
                }
            }
        }
        GP::LeftJoin {
            left,
            right,
            expression,
        } => GP::LeftJoin {
            left: inside(left),
            right: inside(right),
            expression,
        },
        GP::Union { left, right } => GP::Union {
            left: inside(left),
            right: inside(right),
        },
        GP::Minus { left, right } => GP::Minus {
            left: inside(left),
            right: inside(right),
        },
        GP::Graph { name, inner } => GP::Graph {
            name,
            inner: inside(inner),
        },
        GP::Extend {
            inner,
            variable,
            expression,
        } => GP::Extend {
            inner: inside(inner),
            variable,
            expression,
        },
        GP::OrderBy { inner, expression } => GP::OrderBy {
            inner: inside(inner),
            expression,
        },
        GP::Project { inner, variables } => GP::Project {
            inner: inside(inner),
            variables,
        },
        GP::Distinct { inner } => GP::Distinct {
            inner: inside(inner),
        },
        GP::Reduced { inner } => GP::Reduced {
            inner: inside(inner),
        },
        GP::Slice {
            inner,
            start,
            length,
        } => GP::Slice {
            inner: inside(inner),
            start,
            length,
        },
        GP::Group {
            inner,
            variables,
            aggregates,
        } => GP::Group {
            inner: inside(inner),
            variables,
            aggregates,
        },
        pattern @ (GP::Bgp { .. } | GP::Path { .. } | GP::Values { .. } | GP::Service { .. }) => {
            pattern
        }
    }
}

/// The conditions that must all be true for an expression to be true
pub(super) fn conjuncts<'a>(expr: &'a Expression, conditions: &mut Vec<&'a Expression>) {
    if let Expression::And(left, right) = expr {
        conjuncts(left, conditions);
        conjuncts(right, conditions);
    } else {
        conditions.push(expr);
    }
}

pub(super) fn and_all(conditions: Vec<Expression>) -> Option<Expression> {
    conditions
        .into_iter()
        .reduce(|left, right| Expression::And(Box::new(left), Box::new(right)))
}

fn filter(pattern: GP, conditions: Vec<Expression>) -> GP {
    match and_all(conditions) {
        Some(expr) => GP::Filter {
            expr,
            inner: Box::new(pattern),
        },
        None => pattern,
    }
}

/// A part of a join, with what its place depends on
struct Part {
    pattern: GP,
    in_scope: HashSet<String>,
    certain: HashSet<String>,
}

/// The parts of a join, in their order. The structure of the join does not matter.
fn parts(pattern: GP, all: &mut Vec<Part>) {
    if let GP::Join { left, right } = pattern {
        parts(*left, all);
        parts(*right, all);
        return;
    }
    let pattern = ordered(pattern);
    let mut in_scope = HashSet::new();
    pattern.on_in_scope_variable(|variable| {
        in_scope.insert(variable.as_str().to_string());
    });
    all.push(Part {
        certain: certain_variables(&pattern),
        in_scope,
        pattern,
    });
}

/// Order the parts of a join, and filter as soon as the variables of a condition have their values.
fn join(pattern: GP, conditions: Vec<Expression>) -> GP {
    let mut left = Vec::new();
    parts(pattern, &mut left);
    let mut conditions = conditions;
    let mut certain = HashSet::new();
    let mut in_scope = HashSet::new();
    let mut result: Option<GP> = None;
    let mut started = false;
    while !left.is_empty() {
        let single = left.iter().position(|part| is_single(&part.pattern));
        let next = single.unwrap_or_else(|| {
            let connected = |part: &Part| !part.certain.is_disjoint(&certain);
            let next = left.iter().position(connected);
            next.unwrap_or_else(|| if started { 0 } else { first(&left) })
        });
        started |= single.is_none();
        let part = left.remove(next);
        certain.extend(part.certain);
        in_scope.extend(part.in_scope);
        let joined = match result {
            Some(result) => GP::Join {
                left: Box::new(result),
                right: Box::new(part.pattern),
            },
            None => part.pattern,
        };
        // At the end, the rest of the conditions keep their place.
        let early = if !left.is_empty() {
            let (early, late) = conditions.into_iter().partition(|condition| {
                let mut names = HashSet::new();
                is_simple(condition, &mut names)
                    && names.iter().all(|name| {
                        // A later part cannot give the variable another value.
                        certain.contains(name)
                            || in_scope.contains(name)
                                && !left.iter().any(|part| part.in_scope.contains(name))
                    })
            });
            conditions = late;
            early
        } else {
            Vec::new()
        };
        result = Some(filter(joined, early));
    }
    filter(result.unwrap_or_default(), conditions)
}

/// Whether a nested query has one solution at most, as it has aggregates without groups
fn is_single(pattern: &GP) -> bool {
    match pattern {
        GP::Group { variables, .. } => variables.is_empty(),
        GP::Project { inner, .. }
        | GP::Extend { inner, .. }
        | GP::Filter { inner, .. }
        | GP::OrderBy { inner, .. }
        | GP::Distinct { inner }
        | GP::Reduced { inner }
        | GP::Slice { inner, .. } => is_single(inner),
        _ => false,
    }
}

/// The part to start a join with, other than those with a single solution
fn first(parts: &[Part]) -> usize {
    if let Some(index) = parts.iter().position(|part| is_selective(&part.pattern)) {
        return index;
    }
    // A nested query keeps the nodes of its solutions, so statements with them start there.
    let starts_statements = |nested: &Part| {
        let nodes = nodes(&nested.pattern);
        parts.iter().any(|part| {
            matches!(part.pattern, GP::Bgp { .. } | GP::Path { .. })
                && !part.certain.is_disjoint(&nodes)
        })
    };
    parts
        .iter()
        .position(|part| is_nested_query(&part.pattern) && starts_statements(part))
        .unwrap_or(0)
}

/// Whether statements probably match few times. Many nodes can have the same class.
fn is_selective(pattern: &GP) -> bool {
    let GP::Bgp { patterns } = pattern else {
        return matches!(pattern, GP::Values { .. });
    };
    let is_constant =
        |term: &TermPattern| matches!(term, TermPattern::NamedNode(_) | TermPattern::Literal(_));
    patterns.iter().any(|triple| {
        let is_type = matches!(&triple.predicate, NamedNodePattern::NamedNode(node)
            if node.as_ref() == oxrdf::vocab::rdf::TYPE);
        is_constant(&triple.subject) || is_constant(&triple.object) && !is_type
    })
}

/// The pattern and the keys of the groups that a nested query has as solutions, if it is a `SELECT`
/// with all of these keys
pub(super) fn groups(pattern: &GP) -> Option<(&GP, &[Variable])> {
    fn inside(pattern: &GP) -> Option<(&GP, &[Variable])> {
        match pattern {
            GP::Group {
                inner, variables, ..
            } => Some((inner, variables)),
            GP::Filter { inner, .. } => inside(inner),
            GP::Extend {
                inner, variable, ..
            } => inside(inner).filter(|(_, keys)| !keys.contains(variable)),
            _ => None,
        }
    }
    let GP::Project { inner, variables } = pattern else {
        return None;
    };
    inside(inner).filter(|(_, keys)| keys.iter().all(|key| variables.contains(key)))
}

/// The expressions of a nested query with groups, up to its statements
pub(super) fn group_expressions(pattern: &GP) -> Vec<&Expression> {
    match pattern {
        GP::Project { inner, .. } => group_expressions(inner),
        GP::Filter { inner, expr }
        | GP::Extend {
            inner,
            expression: expr,
            ..
        } => {
            let mut all = group_expressions(inner);
            all.push(expr);
            all
        }
        GP::Group {
            inner, aggregates, ..
        } => {
            let mut all = group_expressions(inner);
            all.extend(
                aggregates
                    .iter()
                    .filter_map(|(_, aggregate)| match aggregate {
                        AggregateExpression::FunctionCall { expr, .. } => Some(expr),
                        AggregateExpression::CountSolutions { .. } => None,
                    }),
            );
            all
        }
        _ => Vec::new(),
    }
}

/// The variables that are a node of a statement, for statements without a known node
pub(super) fn nodes_of_open_statements(pattern: &GP) -> Option<HashSet<String>> {
    match pattern {
        GP::Filter { inner, .. } => nodes_of_open_statements(inner),
        GP::Bgp { patterns } => {
            let is_open = patterns.iter().all(|triple| {
                [&triple.subject, &triple.object].iter().all(|term| {
                    matches!(term, TermPattern::Variable(_) | TermPattern::BlankNode(_))
                })
            });
            is_open.then(|| nodes(pattern))
        }
        _ => None,
    }
}

/// The variables that are always a node of a statement
fn nodes(pattern: &GP) -> HashSet<String> {
    match pattern {
        GP::Bgp { patterns } => patterns
            .iter()
            .flat_map(|triple| [&triple.subject, &triple.object])
            .filter_map(|term| match term {
                TermPattern::Variable(variable) => Some(variable.as_str().to_string()),
                _ => None,
            })
            .collect(),
        GP::Join { left, right } => {
            let mut all = nodes(left);
            all.extend(nodes(right));
            all
        }
        GP::LeftJoin { left, .. } | GP::Minus { left, .. } => nodes(left),
        GP::Filter { inner, .. }
        | GP::Graph { inner, .. }
        | GP::Extend { inner, .. }
        | GP::OrderBy { inner, .. }
        | GP::Distinct { inner }
        | GP::Reduced { inner }
        | GP::Slice { inner, .. } => nodes(inner),
        GP::Project { inner, variables }
        | GP::Group {
            inner, variables, ..
        } => {
            let mut all = nodes(inner);
            all.retain(|name| variables.iter().any(|variable| variable.as_str() == name));
            all
        }
        GP::Path { .. } | GP::Union { .. } | GP::Values { .. } | GP::Service { .. } => {
            HashSet::new()
        }
    }
}

/// Whether a condition only depends on the values of its variables. Adds these to `names`.
fn is_simple(expr: &Expression, names: &mut HashSet<String>) -> bool {
    use Expression as E;
    match expr {
        E::NamedNode(_) | E::Literal(_) => true,
        E::Variable(variable) | E::Bound(variable) => {
            names.insert(variable.as_str().to_string());
            true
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
        | E::Divide(a, b) => is_simple(a, names) && is_simple(b, names),
        E::UnaryPlus(a) | E::UnaryMinus(a) | E::Not(a) => is_simple(a, names),
        E::Exists(_) | E::If(..) | E::In(..) | E::Coalesce(_) | E::FunctionCall(..) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ordered pattern of a query
    fn order(pattern: &str) -> String {
        let query = format!("PREFIX : <urn:> SELECT * {{ {pattern} }}");
        let query = spargebra::SparqlParser::new().parse_query(&query).unwrap();
        let spargebra::Query::Select { pattern, .. } = query else {
            panic!("{query}");
        };
        order_joins(&pattern).to_string()
    }

    /// Check that these texts are in the ordered pattern, one after the other.
    fn expect(pattern: &str, texts: &[&str]) {
        let result = order(pattern);
        let mut rest = result.as_str();
        for text in texts {
            let Some((_, after)) = rest.split_once(text) else {
                panic!("no {text} at its place in {result}");
            };
            rest = after;
        }
    }

    const COUNT: &str = "{ SELECT ?k (COUNT(*) AS ?n) { ?s :count ?k } GROUP BY ?k }";

    #[test]
    fn statements_start_at_the_nodes_of_a_nested_query() {
        expect(&format!("?k :next ?o {COUNT}"), &["count", "next"]);
        expect(&format!("?k a :Class {COUNT}"), &["count", "Class"]);
        // Other statements match fewer nodes, or have none of the nested query.
        expect(&format!("?k :next :x {COUNT}"), &["next", "count"]);
        expect(&format!("?a :next ?n {COUNT}"), &["next", "count"]);
        expect(&format!("?a :next ?b {COUNT}"), &["next", "count"]);
    }

    #[test]
    fn a_single_solution_comes_first() {
        let total = "{ SELECT (SUM(?v) + 1 AS ?t) { ?x :sum ?v } }";
        expect(&format!("?a :next :x {total}"), &["sum", "next"]);
        // It does not change the order of the others.
        expect(
            &format!("?k :next ?o {total} {COUNT}"),
            &["sum", "count", "next"],
        );
    }

    #[test]
    fn connected_parts_come_first() {
        let max = "{ SELECT ?c (MAX(?v) AS ?m) { ?c :max ?v } GROUP BY ?c }";
        let average = "{ SELECT ?p (AVG(?v) AS ?a) { ?p :average ?v } GROUP BY ?p }";
        let count = "{ SELECT ?c ?p (COUNT(?r) AS ?n) { ?r :count ?p ; :in ?c } GROUP BY ?c ?p }";
        expect(
            &format!("{max} {average} {count} FILTER(?n = ?m && ?a > 1 && STR(?n) = '1')"),
            &["max", "count", "?n = ?m", "average"],
        );
    }

    #[test]
    fn conditions_wait_for_the_values_of_their_variables() {
        // The second nested query can give a value to `?x` too.
        let maybe = "{ SELECT ?k ?x { ?k :first ?s OPTIONAL { ?s :maybe ?x } } }";
        let other = "{ SELECT ?k ?x { ?k :second ?x } }";
        let last = "{ SELECT ?k ?y { ?k :third ?y } }";
        expect(
            &format!("{maybe} {other} {last} FILTER(!BOUND(?x))"),
            &["first", "second", "BOUND", "third"],
        );
        let early = order(&format!("{maybe} {other} {last} FILTER(!BOUND(?x))"));
        let second = early.find("second").unwrap();
        assert!(!early[..second].contains("BOUND"), "{early}");
        // These depend on more than values.
        for condition in ["EXISTS { ?k :then ?x }", "RAND() < ?x"] {
            let late = order(&format!("{other} {last} FILTER({condition})"));
            let text = if condition.contains("RAND") {
                "RAND"
            } else {
                "EXISTS"
            };
            assert!(late.find(text) > late.find("third"), "{late}");
        }
    }

    #[test]
    fn joins_with_random_values_keep_their_order() {
        for random in [
            "UUID()",
            "STRUUID()",
            "RAND()",
            "BNODE()",
            "IF(RAND() < 1, 1, 2)",
        ] {
            expect(
                &format!("{{ BIND({random} AS ?id) }} {COUNT} VALUES ?k {{ :x }}"),
                &["?id", "count", "VALUES"],
            );
        }
    }

    #[test]
    fn long_joins_keep_their_depth() {
        // The groups are a balanced tree, which is not deep.
        fn balanced(count: usize, leaf: &str, link: &str) -> String {
            if count == 1 {
                return leaf.into();
            }
            let half = count / 2;
            let sides = [half, count - half].map(|count| balanced(count, leaf, link));
            format!("{{ {} }} {link} {{ {} }}", sides[0], sides[1])
        }
        let values = |count| balanced(count, "VALUES ?v { 1 }", "");
        let conditions = |count| {
            balanced(count, "?n > 1", "&&")
                .replace('{', "(")
                .replace('}', ")")
        };
        let parse = |query: &str| {
            let query = format!("PREFIX : <urn:> SELECT * {{ {query} }}");
            match spargebra::SparqlParser::new().parse_query(&query).unwrap() {
                spargebra::Query::Select { pattern, .. } => pattern,
                query => panic!("{query}"),
            }
        };
        let is_ordered = |query: &str| matches!(order_joins(&parse(query)), Cow::Owned(_));
        assert!(is_ordered(&format!("{COUNT} {}", values(16))));
        assert!(!is_ordered(&format!("{COUNT} {}", values(300))));
        let filtered = |count| format!("?k :next ?o {COUNT} FILTER({})", conditions(count));
        assert!(is_ordered(&filtered(16)));
        assert!(!is_ordered(&filtered(300)));
        // Few enough parts, but too deep with what is inside of the first one
        let deep = "OPTIONAL { ?k :next ?o } ".repeat(150);
        let others = balanced(120, "?x :p ?y OPTIONAL { ?y :p ?z }", "");
        let query = format!("{{ ?k :p ?o {deep} }} {COUNT} {others}");
        assert!(!is_ordered(&query));
        assert!(is_within_limits(&order_joins(&parse(&query))));
    }

    #[test]
    fn other_joins_keep_their_order() {
        for pattern in [
            "?a :p ?b OPTIONAL { ?b :q ?c } ?c :r ?d FILTER(?a = ?b && ?c = ?d)",
            "{ ?a :p ?b } { ?c :q ?d } VALUES ?a { :x }",
        ] {
            let query = format!("PREFIX : <urn:> SELECT * {{ {pattern} }}");
            let query = spargebra::SparqlParser::new().parse_query(&query).unwrap();
            let spargebra::Query::Select { pattern, .. } = query else {
                panic!("{query}");
            };
            assert!(matches!(order_joins(&pattern), Cow::Borrowed(_)));
        }
        // A nested query deeper inside does not change the join around it.
        expect(
            &format!("VALUES ?a {{ :x }} {{ ?a :p ?b }} OPTIONAL {{ ?k :q ?b {COUNT} }}"),
            &["VALUES", ":p", "count", ":q"].map(|name| name.trim_start_matches(':')),
        );
    }
}
