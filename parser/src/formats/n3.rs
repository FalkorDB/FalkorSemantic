//! Notation3 parser, for the part of N3 that RDF can represent
//!
//! A formula `{ … }` is a graph with a blank node as its name, and `=>` is `log:implies`. RDF has no
//! variables, literals as subjects, or predicates that are not IRIs.

use std::collections::{HashMap, HashSet};

use oxrdf::vocab::rdf;
use oxrdf::{GraphName, NamedOrBlankNode, Term};
use oxttl::n3::{N3Parser, N3Quad, N3Term};

use super::common::{check_term_depth, ending_kept, prefixed, Converter, ParseErrorInfo};
use crate::rdf::Quad;

/// The statements of an N3 document
#[derive(Debug)]
pub struct N3Document {
    pub quads: Vec<Quad>,
    /// How many statements are left out, because RDF cannot represent them or a formula in them
    pub left_out: usize,
}

/// Parse N3 from a string.
///
/// If RDF cannot represent a statement, the whole formula or list with it is left out, and all
/// statements about these: a rule without some of its conditions would be another rule.
pub fn parse_n3(
    input: &str,
    base: Option<&str>,
    blank_node_prefix: Option<&str>,
) -> Result<N3Document, ParseErrorInfo> {
    check_term_depth(input)?;
    let converter = Converter::with_prefixes(input, base, prefixed(blank_node_prefix))?;
    converter.spend_brackets(input, b"({!^")?;
    let mut parser = N3Parser::new();
    if let Some(base) = base {
        parser = parser
            .with_base_iri(base)
            .map_err(|e| ParseErrorInfo::new(e.to_string()))?;
    }
    let mut statements = Vec::new();
    for quad in parser.for_slice(ending_kept(input).as_ref()) {
        let quad = quad.map_err(|e| ParseErrorInfo::new(e.to_string()))?;
        let terms = [&quad.subject, &quad.predicate, &quad.object];
        let nodes = terms.map(|term| match term {
            N3Term::BlankNode(node) => Some(node.clone()),
            _ => None,
        });
        let has_predicate =
            |iri| matches!(&quad.predicate, N3Term::NamedNode(node) if *node == iri);
        let is_rest = has_predicate(rdf::REST);
        let is_list = is_rest || has_predicate(rdf::FIRST);
        let graph = match &quad.graph_name {
            GraphName::BlankNode(node) => Some(node.clone()),
            _ => None,
        };
        // What is no longer complete without this statement: the formula with it, and the list
        let list = nodes[0].clone().filter(|_| is_list);
        let wholes = [graph, list];
        let quad = to_rdf(quad).map(|quad| converter.quad(quad)).transpose()?;
        statements.push((nodes, wholes, is_rest, quad));
    }
    let mut users: HashMap<_, Vec<_>> = HashMap::new();
    let mut open = Vec::new();
    for (nodes, wholes, is_rest, quad) in &statements {
        for whole in wholes.iter().flatten() {
            for node in nodes.iter().flatten() {
                users.entry(node).or_default().push(whole);
            }
            if quad.is_none() {
                open.push(whole);
            }
        }
        // The rest of a list has no meaning without its start.
        if let (Some(list), Some(tail), true) = (&wholes[1], &nodes[2], *is_rest) {
            users.entry(list).or_default().push(tail);
        }
    }
    let mut left_out = HashSet::new();
    while let Some(node) = open.pop() {
        if left_out.insert(node.clone()) {
            open.extend(users.remove(node).unwrap_or_default());
        }
    }
    let size = statements.len();
    let quads: Vec<_> = statements
        .into_iter()
        .filter(|(nodes, wholes, ..)| {
            let mut nodes = nodes.iter().chain(wholes).flatten();
            !nodes.any(|node| left_out.contains(node))
        })
        .filter_map(|(.., quad)| quad)
        .collect();
    Ok(N3Document {
        left_out: size - quads.len(),
        quads,
    })
}

/// The statement in RDF, if there is one
fn to_rdf(quad: N3Quad) -> Option<oxrdf::Quad> {
    let subject: NamedOrBlankNode = match quad.subject {
        N3Term::NamedNode(node) => node.into(),
        N3Term::BlankNode(node) => node.into(),
        _ => return None,
    };
    let N3Term::NamedNode(predicate) = quad.predicate else {
        return None;
    };
    let object: Term = match quad.object {
        N3Term::NamedNode(node) => node.into(),
        N3Term::BlankNode(node) => node.into(),
        N3Term::Literal(literal) => literal.into(),
        N3Term::Triple(triple) => (*triple).into(),
        N3Term::Variable(_) => return None,
    };
    Some(oxrdf::Quad::new(
        subject,
        predicate,
        object,
        quad.graph_name,
    ))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    const PREFIXES: &str =
        "@prefix : <urn:> . @prefix log: <http://www.w3.org/2000/10/swap/log#> . ";

    fn read(text: &str) -> N3Document {
        parse_n3(&format!("{PREFIXES}{text}"), None, None).unwrap()
    }

    /// Expect the same statements as in TriG, apart from the labels of blank nodes.
    fn check(n3: &str, trig: &str, left_out: usize) {
        let canonical = |quads: &[Quad]| {
            let quads = quads.iter().map(|quad| quad.to_string().parse().unwrap());
            let mut dataset: oxrdf::Dataset = quads.collect::<Vec<oxrdf::Quad>>().iter().collect();
            dataset.canonicalize(oxrdf::dataset::CanonicalizationAlgorithm::Unstable);
            dataset
        };
        let document = read(n3);
        let expected = super::super::parse_trig(&format!("{PREFIXES}{trig}")).unwrap();
        assert_eq!(canonical(&document.quads), canonical(&expected), "{n3}");
        assert_eq!(document.left_out, left_out, "{n3}");
    }

    #[test]
    fn test_turtle_is_n3() {
        let data = ":a :b 1, 'x'@en, (1 _:c) ; a :T . [ :p <urn:q> ] :r true .";
        check(data, data, 0);
    }

    #[test]
    fn test_formulas_are_graphs() {
        check(
            "{ :a :b :c . :d :e _:x } => { :f :g { :h :i 1 } } . :s :p {} .",
            "_:1 { :a :b :c . :d :e _:x } _:2 { :f :g _:3 } _:3 { :h :i 1 }
             _:1 log:implies _:2 . :s :p _:4 .",
            0,
        );
        check(
            "{ :a :b :c } <= { :d :e :f } .",
            "_:1 { :a :b :c } _:2 { :d :e :f } _:2 log:implies _:1 .",
            0,
        );
    }

    #[test]
    fn test_short_forms() {
        check(
            ":a = :b . :c is :d of :e . :f has :g :h . :i!:j :k :l^:m .",
            ":a <http://www.w3.org/2002/07/owl#sameAs> :b . :e :d :c . :f :g :h .
             :i :j _:1 . _:1 :k _:2 . _:2 :m :l .",
            0,
        );
    }

    #[test]
    fn test_what_rdf_cannot_represent_is_left_out() {
        // The rule, with both of its formulas, and not only the statements with variables
        check(
            ":a :b :c . { ?x a :Man . :Man :is :T } => { ?x a :Mortal } .",
            ":a :b :c .",
            4,
        );
        // The formula without variables could be about something else.
        check(
            "{ :a :b :c } => { ?x :y :z } . :s :says { :t :says { ?x :y :z } } . :d :e :f .",
            "_:1 { :a :b :c } :d :e :f .",
            5,
        );
        check(
            "'x' :p :o . :s _:p :o . :s :p ?x . :s :p :o .",
            ":s :p :o .",
            3,
        );
    }

    #[test]
    fn test_incomplete_lists_are_left_out() {
        check(":s :p (1 ?x 2), 3 ; :q ( { ?x :y :z } ) .", ":s :p 3 .", 11);
        check(
            ":s :p (1 (2 ?x)) , (4) . { :s :p (1 ?x) } => {} .",
            ":s :p (4) .",
            15,
        );
        // Statements about an item can stand alone.
        check(":s :p (_:x ?y) . _:x :q 1 .", "_:x :q 1 .", 5);
    }

    #[test]
    fn test_errors_and_limits() {
        let error = |text: &str| parse_n3(text, None, None).unwrap_err().to_string();
        assert!(!error("@forAll :x . :x :y :z .").is_empty());
        assert!(!error("{ <urn:a> <urn:b> <urn:c>").is_empty());
        assert!(!error("<a> <b> <c> .").is_empty());
        let quads = parse_n3("<a> <b> <c> .", Some("http://e.org/"), None)
            .unwrap()
            .quads;
        assert_eq!(quads[0].subject().to_string(), "<http://e.org/a>");
        let nested = |length: usize, open: &str, close: &str| {
            let (open, close) = (open.repeat(3_000), close.repeat(3_000));
            let prefix = "x".repeat(length);
            format!("@prefix e: <u:{prefix}> . e:s e:p {open} 1 {close} .")
        };
        for (open, close) in [("{ e:s e:p ", " }"), ("(", ")"), ("[ e:p ", "]")] {
            assert!(
                parse_n3(&nested(10, open, close), None, None).is_ok(),
                "{open}"
            );
            let error = error(&nested(100_000, open, close));
            assert!(error.contains("Use shorter prefixes"), "{error}");
        }
    }
}
