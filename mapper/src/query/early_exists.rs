//! `EXISTS` filters before the statements that repeat their nodes
//!
//! A filter is evaluated for each solution of its pattern. In `?product a :T . ?offer :product
//! ?product FILTER NOT EXISTS { ?product :feature ?f }`, that is once for each offer, although the
//! answer only depends on the product. So evaluate it before the statements for the offers.

use std::borrow::Cow;
use std::collections::HashSet;

use falkorsemantic_parser::sparql::{has_random_value, is_within_limits};
use spargebra::algebra::{Expression, GraphPattern as GP};
use spargebra::term::{NamedNodePattern, TermPattern, TriplePattern};

use super::equal_nodes::names;
use super::joins::{and_all, conjuncts, independent_parts};
use super::translator::certain_variables;

/// The most statements of a pattern to change
const MAX_STATEMENTS: usize = 32;

/// Move statements after the `EXISTS` filters that do not need them. This is done for the same
/// parts of a query as in `split_equal_nodes`.
pub(super) fn exists_first(pattern: Cow<'_, GP>) -> Cow<'_, GP> {
    let mut changed = pattern.as_ref().clone();
    if move_filters(&mut changed) && is_within_limits(&changed) {
        return Cow::Owned(changed);
    }
    pattern
}

/// Whether a filter was moved
fn move_filters(pattern: &mut GP) -> bool {
    let moved = match pattern {
        GP::Filter { expr, inner } => split(expr, inner),
        _ => None,
    };
    let is_moved = moved.is_some();
    if let Some(moved) = moved {
        *pattern = moved;
    }
    independent_parts(pattern)
        .into_iter()
        .fold(is_moved, |any, part| move_filters(part) || any)
}

fn split(expr: &Expression, inner: &GP) -> Option<GP> {
    let (left, patterns) = match inner {
        GP::Bgp { patterns } => (None, patterns),
        GP::Join { left, right } => match right.as_ref() {
            GP::Bgp { patterns } => (Some(left), patterns),
            _ => return None,
        },
        _ => return None,
    };
    if patterns.len() > MAX_STATEMENTS {
        return None;
    }
    let mut conditions = Vec::new();
    conjuncts(expr, &mut conditions);
    let (exists, others): (Vec<_>, Vec<_>) =
        conditions.into_iter().partition(|expr| is_exists(expr));
    // All names in the text of the filters, as conditions in an `EXISTS` can use outer variables
    let text: Vec<_> = exists.iter().map(ToString::to_string).collect();
    let needed = patterns
        .iter()
        .flat_map(names)
        .filter(|name| text.iter().any(|text| has_name(text, name)))
        .collect();
    let certain = left.map_or_else(HashSet::new, |left| certain_variables(left));
    let certain = certain.iter().map(|name| format!("?{name}")).collect();
    let is_later = later(patterns, &needed, &certain);
    if exists.is_empty() || !is_later.contains(&true) {
        return None;
    }

    let of_part = |later: bool| GP::Bgp {
        patterns: patterns
            .iter()
            .zip(&is_later)
            .filter(|(_, &is_later)| is_later == later)
            .map(|(triple, _)| triple.clone())
            .collect(),
    };
    let first = match left {
        Some(left) if !is_later.contains(&false) => left.as_ref().clone(),
        Some(left) => join(left.as_ref().clone(), of_part(false)),
        None => of_part(false),
    };
    let first = filter(first, exists);
    Some(filter(join(first, of_part(true)), others))
}

fn join(left: GP, right: GP) -> GP {
    GP::Join {
        left: Box::new(left),
        right: Box::new(right),
    }
}

fn filter(inner: GP, conditions: Vec<&Expression>) -> GP {
    match and_all(conditions.into_iter().cloned().collect()) {
        Some(expr) => GP::Filter {
            expr,
            inner: Box::new(inner),
        },
        None => inner,
    }
}

/// Whether a text can have this name, and not only a longer one that starts with it
fn has_name(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(start, _)| {
        let next = text[start + name.len()..].chars().next();
        !next.is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

fn is_exists(expr: &Expression) -> bool {
    match expr {
        Expression::Exists(pattern) => !has_random_value(pattern),
        Expression::Not(expr) => {
            matches!(expr.as_ref(), Expression::Exists(pattern) if !has_random_value(pattern))
        }
        _ => false,
    }
}

/// Whether each statement can come after the filters. These are statements that
///
/// - are connected with the others by one node, so that the others stay connected,
/// - have no other name that is `needed`, and
/// - start with a relationship to this node, of which there can be many, and have no constant
///   node, so that they are not expected to leave fewer solutions.
fn later(
    patterns: &[TriplePattern],
    needed: &HashSet<String>,
    certain: &HashSet<String>,
) -> Vec<bool> {
    let mut is_later = vec![false; patterns.len()];
    let mut seen = vec![false; patterns.len()];
    for start in 0..patterns.len() {
        if seen[start] {
            continue;
        }
        // All statements that are connected by names that are not needed
        let mut part = vec![start];
        let mut own = HashSet::new();
        let mut shared = HashSet::new();
        seen[start] = true;
        let mut next = 0;
        while let Some(&index) = part.get(next) {
            next += 1;
            for name in names(&patterns[index]) {
                if needed.contains(&name) || certain.contains(&name) {
                    shared.insert(name);
                } else if own.insert(name.clone()) {
                    for (other, triple) in patterns.iter().enumerate() {
                        if !seen[other] && names(triple).contains(&name) {
                            seen[other] = true;
                            part.push(other);
                        }
                    }
                }
            }
        }
        let mut shared = shared.into_iter();
        let (Some(node), None) = (shared.next(), shared.next()) else {
            continue;
        };
        // A statement that stays must have the node, or the filter would not know it.
        let is_known = certain.contains(&node)
            || patterns.iter().enumerate().any(|(index, triple)| {
                !part.contains(&index)
                    && !is_later[index]
                    && (is_node(&triple.subject, &node) || is_node(&triple.object, &node))
            });
        let is_open = |term: &TermPattern| {
            matches!(term, TermPattern::Variable(_) | TermPattern::BlankNode(_))
        };
        let has_many = part.iter().map(|&index| &patterns[index]).all(|triple| {
            is_open(&triple.subject)
                && is_open(&triple.object)
                && !is_node(&triple.subject, &node)
                && matches!(&triple.predicate, NamedNodePattern::NamedNode(_))
        });
        if is_known && has_many {
            for index in part {
                is_later[index] = true;
            }
        }
    }
    is_later
}

fn is_node(term: &TermPattern, name: &str) -> bool {
    matches!(term, TermPattern::Variable(_)) && term.to_string() == name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(pattern: &str) -> Option<String> {
        let query = format!("PREFIX : <urn:> SELECT * {{ {pattern} }}");
        let pattern = match spargebra::SparqlParser::new().parse_query(&query).unwrap() {
            spargebra::Query::Select { pattern, .. } => pattern,
            query => panic!("{query}"),
        };
        match exists_first(Cow::Borrowed(&pattern)) {
            Cow::Owned(pattern) => Some(pattern.to_string()),
            Cow::Borrowed(_) => None,
        }
    }

    #[test]
    fn statements_with_many_solutions_are_later() {
        for pattern in [
            "?x a :T . ?o :of ?x ; :price ?c FILTER NOT EXISTS { ?x :p ?f }",
            "?x a :T . ?o :of ?x ; :price ?c FILTER(EXISTS { ?x :p ?f } && ?c > 1)",
            "{ SELECT DISTINCT ?f { ?p :p ?f } } ?x a :T . ?o :of ?x ; :price ?c \
             FILTER NOT EXISTS { ?x :p ?f }",
            "{ SELECT ?x { ?x :p ?f } } ?o :of ?x ; :price ?c FILTER NOT EXISTS { ?x :q ?f }",
            // Names that start with those of the offer and price
            "?x a :T . ?o :of ?x ; :price ?c FILTER NOT EXISTS { ?x :p ?other ; :q ?c_1, ?c2 }",
        ] {
            let text = moved(pattern).unwrap_or_else(|| panic!("{pattern}"));
            let exists = text.find("EXISTS").unwrap();
            assert!(exists < text.find("<urn:price>").unwrap(), "{text}");
            if let Some(condition) = text.find("?c > ") {
                assert!(condition > exists, "{text}");
            }
        }
    }

    #[test]
    fn one_statement_with_the_node_stays() {
        for unrelated in ["", "?t a :T . ", "{ SELECT ?t { ?t a :T } } "] {
            let pattern = "?o :of ?x . ?u :of ?x . ?v :of ?x FILTER NOT EXISTS { ?x :p ?f }";
            let text = moved(&format!("{unrelated}{pattern}")).unwrap();
            let (first, later) = text.split_once("NOT EXISTS").unwrap();
            assert_eq!(first.matches("<urn:of> ?x").count(), 1, "{text}");
            assert_eq!(later.matches("<urn:of> ?x").count(), 2, "{text}");
        }
    }

    #[test]
    fn other_filters_stay() {
        for pattern in [
            // The offer or its price is needed.
            "?x a :T . ?o :of ?x ; :price ?c FILTER NOT EXISTS { ?x :p ?o }",
            "?x a :T . ?o :of ?x ; :price ?c FILTER NOT EXISTS { ?x :p ?other, ?o }",
            "?x a :T . ?o :of ?x ; :price ?c FILTER NOT EXISTS { ?x :p ?f FILTER(?f > ?c) }",
            "?x a :T . ?o :of ?x ; :price ?c FILTER(?c > 1 || EXISTS { ?x :p ?f })",
            // These can leave fewer solutions.
            "?x a :T . ?o :of ?x ; :by :v FILTER NOT EXISTS { ?x :p ?f }",
            "?x a :T ; :name ?n FILTER NOT EXISTS { ?x :p ?f }",
            // The others would not be connected.
            "?x a :T . ?y a :U . ?o :of ?x ; :by ?y FILTER NOT EXISTS { ?x :p ?y }",
            // Nothing else has the node.
            "?o :of ?x ; :price ?c FILTER NOT EXISTS { ?x :p ?f }",
            // Another value for each solution
            "?x a :T . ?o :of ?x FILTER EXISTS { ?x :p ?f FILTER(RAND() < 0.5) }",
        ] {
            assert_eq!(moved(pattern), None, "{pattern}");
        }
    }
}
