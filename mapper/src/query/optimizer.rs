//! The order in which the triple patterns of a basic graph pattern (BGP) are joined

use std::collections::{BTreeSet, HashMap, HashSet};

use spargebra::term::{NamedNodePattern, TermPattern, TriplePattern};

/// Order the lowered patterns of a BGP. Each one shares a variable with an earlier one or with
/// `known`, the variables that have values already, as long as there is such a pattern.
/// Otherwise, all combinations of the solutions of both would be made first.
pub(super) fn order_bgp<T>(patterns: Vec<(&TriplePattern, T)>, known: &HashSet<String>) -> Vec<T> {
    let mut all = BTreeSet::new();
    let mut ready = BTreeSet::new();
    let mut by_name: HashMap<String, Vec<(u32, usize)>> = HashMap::new();
    for (index, (triple, _)) in patterns.iter().enumerate() {
        let place = (pattern_weight(triple), index);
        all.insert(place);
        for name in names(triple) {
            by_name.entry(name).or_default().push(place);
        }
    }
    for name in known {
        ready.extend(by_name.remove(name.as_str()).unwrap_or_default());
    }
    let mut order = Vec::with_capacity(patterns.len());
    while let Some(place) = ready.pop_first().or_else(|| all.first().copied()) {
        if !all.remove(&place) {
            continue;
        }
        order.push(place.1);
        for name in names(patterns[place.1].0) {
            ready.extend(by_name.remove(&name).unwrap_or_default());
        }
    }
    let mut parts: Vec<_> = patterns.into_iter().map(|(_, part)| Some(part)).collect();
    order
        .into_iter()
        .filter_map(|index| parts[index].take())
        .collect()
}

/// The variables at the ends of a triple pattern, and its blank nodes with `_:`
fn node_names(triple: &TriplePattern) -> impl Iterator<Item = String> + '_ {
    [&triple.subject, &triple.object]
        .into_iter()
        .filter_map(|term| match term {
            TermPattern::Variable(variable) => Some(variable.as_str().to_string()),
            TermPattern::BlankNode(node) => Some(node.to_string()),
            _ => None,
        })
}

/// The names of a triple pattern that connect it to others
fn names(triple: &TriplePattern) -> impl Iterator<Item = String> + '_ {
    let predicate = match &triple.predicate {
        NamedNodePattern::Variable(variable) => Some(variable.as_str().to_string()),
        NamedNodePattern::NamedNode(_) => None,
    };
    node_names(triple).chain(predicate)
}

/// How many statements a triple pattern may match, compared with other patterns. The more of its
/// terms are variables or blank nodes, the more it matches.
fn pattern_weight(triple: &TriplePattern) -> u32 {
    let has_predicate = !matches!(triple.predicate, NamedNodePattern::Variable(_));
    let is_type_pattern = matches!(&triple.predicate, NamedNodePattern::NamedNode(node)
        if node.as_str() == oxrdf::vocab::rdf::TYPE.as_str());
    let weight = match 2 - node_names(triple).count() + usize::from(has_predicate) {
        3 => 2,
        2 => 20,
        1 => 200,
        _ => 2000,
    };
    // Most classes have many members.
    weight + u32::from(is_type_pattern)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    /// The predicates of a BGP in the order for the join
    fn ordered(bgp: &str, known: &[&str]) -> String {
        use spargebra::algebra::GraphPattern as GP;
        let query = spargebra::SparqlParser::new()
            .parse_query(&format!("PREFIX : <urn:> ASK {{ {bgp} }}"))
            .unwrap();
        let spargebra::Query::Ask { pattern, .. } = query else {
            panic!("{query}");
        };
        let pattern = match pattern {
            GP::Project { inner, .. } => *inner,
            pattern => pattern,
        };
        let GP::Bgp { patterns } = pattern else {
            panic!("{pattern}");
        };
        let patterns = patterns
            .iter()
            .map(|triple| (triple, triple.predicate.to_string()))
            .collect();
        let known = known.iter().map(ToString::to_string).collect();
        order_bgp(patterns, &known)
            .join(" ")
            .replace(['<', '>'], "")
            .replace("urn:", "")
    }

    #[test]
    fn a_bgp_joins_connected_patterns_first() {
        // Both ends are selective, but only the patterns between them connect them.
        let ends = "?a :first :x . ?c :last :y . ?a :next ?b . ?b :then ?c";
        assert_eq!(ordered(ends, &[]), "first next then last");
        // The variables with values come first.
        assert_eq!(ordered(ends, &["c"]), "last then next first");
        // Blank nodes connect patterns, and are not known.
        assert_eq!(ordered("_:n :p ?o . ?x :q :y . ?x :r _:n", &[]), "q r p");
        // They are not the variables of the same name.
        assert_eq!(
            ordered("?a :first :x . _:a :other :y . ?a :next ?b", &[]),
            "first next other"
        );
        // A variable predicate connects patterns too.
        assert_eq!(
            ordered("?p :label :x . ?u :other :y . ?s ?p ?o . ?o :tail ?z", &[]),
            "label ?p tail other"
        );
        // Patterns without a connection come last, and none is lost.
        assert_eq!(
            ordered("?a :p ?b . ?c :q :x . ?d :r ?c . :s :t :o", &[]),
            "t q r p"
        );
        // A class can have many members.
        let class = ordered("?a a :Class . ?a :p :x", &[]);
        assert!(class.starts_with("p "), "{class}");
    }
}
