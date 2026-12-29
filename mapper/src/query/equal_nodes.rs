//! Filters that compare the nodes of unconnected statements
//!
//! `?a = ?b` for two parts of a basic graph pattern without a common variable compares all
//! solutions of one part with all of the other. An IRI or blank node is only equal to itself, so
//! for these, the second part can start at the node of the first one. Other terms can be equal to
//! different ones, as in `1 = 01`, and still need the comparison.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use falkorsemantic_parser::sparql::is_within_limits;
use spargebra::algebra::{Expression, Function, GraphPattern as GP};
use spargebra::term::{NamedNodePattern, TermPattern, TriplePattern, Variable};

use super::joins::{and_all, conjuncts, is_nested_query};

/// The most statements of a pattern to split, and the most filters to split in a query. FalkorDB
/// takes long to plan large queries, which can cost more than the comparison.
const MAX_STATEMENTS: usize = 32;
const MAX_SPLITS: usize = 8;

/// Split such filters into a `UNION` for both kinds of terms. The patterns of `OPTIONAL`, `MINUS`,
/// `EXISTS` and `GRAPH`, and parts of a join, stay as they are: these can start at values from
/// outside.
pub(super) fn split_equal_nodes(pattern: Cow<'_, GP>) -> Cow<'_, GP> {
    if (1..=MAX_SPLITS).contains(&equalities(&pattern)) {
        let split = split(pattern.as_ref().clone());
        if is_within_limits(&split) {
            return Cow::Owned(split);
        }
    }
    pattern
}

/// The number of filters to split
fn equalities(pattern: &GP) -> usize {
    match pattern {
        GP::Filter { expr, inner } => match inner.as_ref() {
            GP::Bgp { patterns } => find_equality(expr, patterns).is_some().into(),
            inner => equalities(inner),
        },
        GP::Join { left, right } => [left, right]
            .into_iter()
            .filter(|part| is_independent(part))
            .map(|part| equalities(part))
            .sum(),
        GP::Union { left, right } => equalities(left) + equalities(right),
        GP::LeftJoin { left, .. } | GP::Minus { left, .. } => equalities(left),
        GP::Extend { inner, .. }
        | GP::OrderBy { inner, .. }
        | GP::Project { inner, .. }
        | GP::Distinct { inner }
        | GP::Reduced { inner }
        | GP::Slice { inner, .. }
        | GP::Group { inner, .. } => equalities(inner),
        GP::Bgp { .. }
        | GP::Path { .. }
        | GP::Values { .. }
        | GP::Graph { .. }
        | GP::Service { .. } => 0,
    }
}

/// Whether a part of a join can have filters to split: nested queries, joins, and filters of these
fn is_independent(part: &GP) -> bool {
    match part {
        GP::Filter { inner, .. } => is_independent(inner),
        GP::Join { .. } => true,
        part => is_nested_query(part),
    }
}

/// Split the filters that `equalities` counts.
fn split(pattern: GP) -> GP {
    let mut pattern = pattern;
    match &mut pattern {
        GP::Filter { expr, inner } => {
            if let GP::Bgp { patterns } = inner.as_ref() {
                if let Some(equality) = find_equality(expr, patterns) {
                    return equality.split(expr, patterns);
                }
            } else {
                split_in(inner);
            }
        }
        GP::Join { left, right } => {
            for part in [left, right] {
                if is_independent(part) {
                    split_in(part);
                }
            }
        }
        GP::Union { left, right } => {
            split_in(left);
            split_in(right);
        }
        GP::LeftJoin { left: inner, .. }
        | GP::Minus { left: inner, .. }
        | GP::Extend { inner, .. }
        | GP::OrderBy { inner, .. }
        | GP::Project { inner, .. }
        | GP::Distinct { inner }
        | GP::Reduced { inner }
        | GP::Slice { inner, .. }
        | GP::Group { inner, .. } => split_in(inner),
        GP::Bgp { .. }
        | GP::Path { .. }
        | GP::Values { .. }
        | GP::Graph { .. }
        | GP::Service { .. } => {}
    }
    pattern
}

fn split_in(pattern: &mut GP) {
    *pattern = split(std::mem::take(pattern));
}

/// A condition `?first = ?second` for the nodes of two unconnected parts
struct Equality {
    /// Its place among the conditions of the filter
    index: usize,
    first: Variable,
    second: Variable,
    /// Whether each statement is in the part of `first`
    in_first: Vec<bool>,
}

fn find_equality(expr: &Expression, patterns: &[TriplePattern]) -> Option<Equality> {
    if patterns.len() > MAX_STATEMENTS {
        return None;
    }
    let mut conditions = Vec::new();
    conjuncts(expr, &mut conditions);
    conditions.iter().enumerate().find_map(|(index, condition)| {
        let Expression::Equal(left, right) = condition else {
            return None;
        };
        let (Expression::Variable(left), Expression::Variable(right)) = (&**left, &**right) else {
            return None;
        };
        let is_node = |variable: &Variable| {
            let nodes = patterns.iter().flat_map(|triple| [&triple.subject, &triple.object]);
            let is_same = |term: &TermPattern| matches!(term, TermPattern::Variable(v) if v == variable);
            nodes.into_iter().any(is_same)
                && !patterns.iter().any(
                    |triple| matches!(&triple.predicate, NamedNodePattern::Variable(v) if v == variable),
                )
        };
        if !is_node(left) || !is_node(right) {
            return None;
        }
        let parts = parts(patterns);
        let part_of = |variable: &Variable| {
            let name = variable.to_string();
            let index = patterns.iter().position(|triple| names(triple).contains(&name))?;
            Some(parts[index])
        };
        let (left_part, right_part) = (part_of(left)?, part_of(right)?);
        if left_part == right_part {
            return None;
        }
        // Start at the part with a known node.
        let has_known_node = |part: usize| {
            patterns.iter().zip(&parts).any(|(triple, &other)| {
                part == other
                    && [&triple.subject, &triple.object]
                        .iter()
                        .any(|term| matches!(term, TermPattern::NamedNode(_) | TermPattern::Literal(_)))
            })
        };
        let (first, second, part) = if has_known_node(right_part) && !has_known_node(left_part) {
            (right, left, right_part)
        } else {
            (left, right, left_part)
        };
        Some(Equality {
            index,
            first: first.clone(),
            second: second.clone(),
            in_first: parts.iter().map(|&other| other == part).collect(),
        })
    })
}

/// The variables and blank nodes of a statement
fn names(triple: &TriplePattern) -> HashSet<String> {
    let mut names = HashSet::new();
    for term in [&triple.subject, &triple.object] {
        if matches!(term, TermPattern::Variable(_) | TermPattern::BlankNode(_)) {
            names.insert(term.to_string());
        }
    }
    if let NamedNodePattern::Variable(variable) = &triple.predicate {
        names.insert(variable.to_string());
    }
    names
}

/// The number of the connected part that each statement is in
fn parts(patterns: &[TriplePattern]) -> Vec<usize> {
    let mut parts: Vec<usize> = (0..patterns.len()).collect();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    for (index, triple) in patterns.iter().enumerate() {
        for name in names(triple) {
            let known = *by_name.entry(name).or_insert(index);
            let (from, to) = (parts[index], parts[known]);
            if from != to {
                for part in &mut parts {
                    if *part == from {
                        *part = to;
                    }
                }
            }
        }
    }
    parts
}

impl Equality {
    fn split(self, expr: &Expression, patterns: &[TriplePattern]) -> GP {
        let mut conditions = Vec::new();
        conjuncts(expr, &mut conditions);
        let mut others: Vec<_> = conditions.into_iter().cloned().collect();
        let equality = others.remove(self.index);
        let first = Expression::Variable(self.first.clone());
        let is_node = Expression::Or(
            Box::new(Expression::FunctionCall(
                Function::IsIri,
                vec![first.clone()],
            )),
            Box::new(Expression::FunctionCall(
                Function::IsBlank,
                vec![first.clone()],
            )),
        );
        let filter = |inner: GP, expr: Option<Expression>| match expr {
            Some(expr) => GP::Filter {
                expr,
                inner: Box::new(inner),
            },
            None => inner,
        };

        let mut same = patterns.to_vec();
        for triple in &mut same {
            for term in [&mut triple.subject, &mut triple.object] {
                if matches!(term, TermPattern::Variable(variable) if *variable == self.second) {
                    *term = self.first.clone().into();
                }
            }
        }
        let same = GP::Extend {
            inner: Box::new(filter(GP::Bgp { patterns: same }, Some(is_node.clone()))),
            variable: self.second,
            expression: first,
        };

        let of_part = |is_first: bool| GP::Bgp {
            patterns: patterns
                .iter()
                .zip(&self.in_first)
                .filter(|(_, &in_first)| in_first == is_first)
                .map(|(triple, _)| triple.clone())
                .collect(),
        };
        let compared = GP::Join {
            left: Box::new(filter(
                of_part(true),
                Some(Expression::Not(Box::new(is_node))),
            )),
            right: Box::new(of_part(false)),
        };
        let compared = filter(compared, Some(equality));
        filter(
            GP::Union {
                left: Box::new(same),
                right: Box::new(compared),
            },
            and_all(others),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(pattern: &str) -> GP {
        let query = format!("PREFIX : <urn:> SELECT * {{ {pattern} }}");
        match spargebra::SparqlParser::new().parse_query(&query).unwrap() {
            spargebra::Query::Select { pattern, .. } => pattern,
            query => panic!("{query}"),
        }
    }

    fn split_text(pattern: &str) -> Option<String> {
        match split_equal_nodes(Cow::Owned(parse(pattern))).to_string() {
            text if text == parse(pattern).to_string() => None,
            text => Some(text),
        }
    }

    #[test]
    fn unconnected_nodes_have_two_cases() {
        let text = split_text("?x :p ?b . :a :q ?a FILTER(?b = ?a && ?x != :a)").unwrap();
        // The second part starts at the node of the one with a known node.
        for part in [
            "?x <urn:p> ?a",
            "isIRI(?a)",
            "(?a AS ?b)",
            "?x <urn:p> ?b",
            "?b = ?a",
            "!(?x = <urn:a>)",
        ] {
            assert!(text.contains(part), "no {part} in {text}");
        }
    }

    #[test]
    fn other_filters_stay() {
        for pattern in [
            // Connected by a node, a predicate or a blank node
            "?x :p ?a ; :q ?b FILTER(?a = ?b)",
            "?x ?p ?a . ?y ?p ?b FILTER(?a = ?b)",
            "_:x :p ?a . _:x :q ?b FILTER(?a = ?b)",
            // Not two nodes
            "?x ?a :o . ?y :p ?b FILTER(?a = ?b)",
            "?x :p ?a . ?y :p ?b FILTER(?a = ?c)",
            "?x :p ?a . ?y :p ?b FILTER(?a = ?a)",
            "?x :p ?a . ?y :p ?b FILTER(?a = ?b || ?a = 1)",
            "?x :p ?a . ?y :p ?b FILTER(?a != ?b)",
            // These can start at other values.
            "?a :r ?o OPTIONAL { ?x :p ?a . ?y :p ?b FILTER(?a = ?b) }",
            "?a :r ?o MINUS { ?x :p ?a . ?y :p ?b FILTER(?a = ?b) }",
            "?a :r ?o { ?x :p ?a . ?y :p ?b FILTER(?a = ?b) }",
            "GRAPH ?g { ?x :p ?a . ?y :p ?b FILTER(?a = ?b) }",
        ] {
            assert_eq!(split_text(pattern), None, "{pattern}");
        }
    }

    #[test]
    fn large_queries_stay() {
        let statements = |count| {
            let many = "?x :p ?a . ".repeat(count - 1);
            split_text(&format!("{many} ?y :p ?b FILTER(?a = ?b)"))
        };
        assert!(statements(MAX_STATEMENTS).is_some());
        assert_eq!(statements(MAX_STATEMENTS + 1), None);

        let filters = |count| {
            let one = "{ ?x :p ?a . ?y :p ?b FILTER(?a = ?b) }";
            split_text(&vec![one; count].join(" UNION "))
        };
        assert!(filters(MAX_SPLITS).is_some());
        assert_eq!(filters(MAX_SPLITS + 1), None);
    }

    #[test]
    fn a_filtered_nested_query_is_split() {
        // The condition for `?x` moves to the nested query when the joins are ordered.
        let pattern = parse(
            "?x a :T FILTER(?x != :a) { SELECT ?x (COUNT(?b) AS ?n) \
             { :a :p ?a . ?x :p ?b FILTER(?a = ?b) } GROUP BY ?x }",
        );
        let ordered = super::super::joins::order_joins(&pattern);
        let text = split_equal_nodes(ordered).to_string();
        assert!(text.contains("UNION"), "{text}");
    }

    #[test]
    fn nested_queries_and_groups_are_split() {
        for pattern in [
            "?z :r ?x { SELECT ?x { ?x :p ?a . ?y :p ?b FILTER(?a = ?b) } }",
            "{ SELECT ?x (COUNT(*) AS ?n) { ?x :p ?a . ?y :p ?b FILTER(?a = ?b) } GROUP BY ?x }",
            "{ ?x :p ?a . ?y :p ?b FILTER(?a = ?b) } UNION { ?x :p ?a }",
        ] {
            assert!(split_text(pattern).is_some(), "{pattern}");
        }
    }
}
