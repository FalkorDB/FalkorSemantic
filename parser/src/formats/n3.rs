//! Notation3 parser, for the part of N3 that RDF can represent
//!
//! A formula `{ … }` is a graph with a blank node as its name, and `=>` is `log:implies`. RDF has no
//! variables, literals as subjects, or predicates that are not IRIs.

use std::collections::{HashMap, HashSet};

use oxrdf::vocab::rdf;
use oxrdf::{BlankNode, GraphName, NamedNodeRef, NamedOrBlankNode, NamedOrBlankNodeRef, Term};
use oxttl::n3::{N3Parser, N3Quad, N3Term};

use super::common::{check_term_depth, ending_kept, prefixed, Converter, ParseErrorInfo};
use crate::rdf::{Iri, Quad};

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
    converter.spend_brackets(input, base, b"({!^")?;
    let mut parser = N3Parser::new();
    if let Some(base) = base {
        parser = parser
            .with_base_iri(base)
            .map_err(|e| ParseErrorInfo::new(e.to_string()))?;
    }
    let mut statements = Vec::new();
    for quad in parser.for_slice(ending_kept(input).as_ref()) {
        let quad = quad.map_err(|e| ParseErrorInfo::new(e.to_string()))?;
        let has_predicate =
            |iri| matches!(&quad.predicate, N3Term::NamedNode(node) if *node == iri);
        let is_rest = has_predicate(rdf::REST);
        let list = match &quad.subject {
            _ if !is_rest && !has_predicate(rdf::FIRST) => None,
            N3Term::BlankNode(node) => Some(node.clone().into()),
            // The end of all lists is in none of them.
            N3Term::NamedNode(node) if *node != rdf::NIL => {
                converter.spend(node.as_str().len())?;
                Some(node.clone().into())
            }
            _ => None,
        };
        statements.push(Statement {
            blank: [&quad.subject, &quad.predicate, &quad.object].map(|term| match term {
                N3Term::BlankNode(node) => Some(node.clone()),
                _ => None,
            }),
            graph: match &quad.graph_name {
                GraphName::BlankNode(node) => Some(node.clone()),
                _ => None,
            },
            list,
            is_rest,
            quad: {
                let size = text_len(&quad);
                if let Some(quad) = to_rdf(quad) {
                    Some(converter.quad(quad)?)
                } else {
                    converter.count_statement()?;
                    converter.spend(size)?;
                    None
                }
            },
        });
    }
    let kept = kept(&statements);
    let size = statements.len();
    let quads: Vec<_> = statements
        .into_iter()
        .zip(kept)
        .filter_map(|(statement, kept)| statement.quad.filter(|_| kept))
        .collect();
    Ok(N3Document {
        left_out: size - quads.len(),
        quads,
    })
}

struct Statement {
    /// The blank nodes among the subject, predicate and object
    blank: [Option<BlankNode>; 3],
    /// The formula that the statement is in
    graph: Option<BlankNode>,
    /// The list or rest of a list that the statement is a part of
    list: Option<NamedOrBlankNode>,
    is_rest: bool,
    /// The statement in RDF, if there is one
    quad: Option<Quad>,
}

/// A formula or a list. The IRI of a list comes with the formula it is in, since another formula can
/// have another list with that IRI.
type Node<'a> = (Option<&'a BlankNode>, NamedOrBlankNodeRef<'a>);

impl Statement {
    fn node<'a>(&'a self, node: NamedOrBlankNodeRef<'a>) -> Node<'a> {
        (self.graph.as_ref().filter(|_| node.is_named_node()), node)
    }

    /// The formula and the list that need this statement
    fn wholes(&self) -> impl Iterator<Item = Node<'_>> {
        let graph = self
            .graph
            .as_ref()
            .map(|node| self.node(node.as_ref().into()));
        graph
            .into_iter()
            .chain(self.list.as_ref().map(|list| self.node(list.as_ref())))
    }

    /// The subject, predicate and object that can be a formula or a list
    fn nodes<'a>(&'a self, lists: &HashSet<Node<'a>>) -> [Option<Node<'a>>; 3] {
        let [subject, predicate, object] = &self.blank;
        let quad = self.quad.as_ref();
        let node = |blank: &'a Option<BlankNode>, iri: Option<&'a Iri>| {
            if let Some(blank) = blank {
                return Some(self.node(blank.as_ref().into()));
            }
            let iri = NamedNodeRef::new_unchecked(iri?.as_str());
            Some(self.node(iri.into())).filter(|node| lists.contains(node))
        };
        [
            node(subject, quad.and_then(|quad| quad.subject().as_iri())),
            node(predicate, quad.map(Quad::predicate)),
            node(object, quad.and_then(|quad| quad.object().as_iri())),
        ]
    }
}

/// Which statements are not about a formula or list that RDF cannot represent, nor in one
fn kept(statements: &[Statement]) -> Vec<bool> {
    let lists = statements.iter().filter_map(|statement| {
        let list = statement.list.as_ref()?;
        Some(statement.node(list.as_ref()))
    });
    let lists: HashSet<_> = lists.collect();
    let mut users: HashMap<_, Vec<_>> = HashMap::new();
    let mut open = Vec::new();
    for statement in statements {
        let nodes = statement.nodes(&lists);
        for whole in statement.wholes() {
            for node in nodes.into_iter().flatten() {
                users.entry(node).or_default().push(whole);
            }
            if statement.quad.is_none() {
                open.push(whole);
            }
        }
        if let (Some(list), Some(tail), true) = (&statement.list, nodes[2], statement.is_rest) {
            users
                .entry(statement.node(list.as_ref()))
                .or_default()
                .push(tail);
        }
    }
    let mut left_out = HashSet::new();
    while let Some(node) = open.pop() {
        if left_out.insert(node) {
            open.extend(users.remove(&node).unwrap_or_default());
        }
    }
    let is_kept = |statement: &Statement| {
        let nodes = statement.nodes(&lists);
        let mut nodes = nodes.into_iter().flatten().chain(statement.wholes());
        !nodes.any(|node| left_out.contains(&node))
    };
    statements.iter().map(is_kept).collect()
}

/// The size of the subject, predicate and object
fn text_len(quad: &N3Quad) -> usize {
    let terms = [&quad.subject, &quad.predicate, &quad.object];
    let sizes = terms.map(|term| match term {
        N3Term::NamedNode(node) => node.as_str().len(),
        N3Term::BlankNode(node) => node.as_str().len(),
        N3Term::Literal(literal) => {
            literal.value().len()
                + literal.datatype().as_str().len()
                + crate::rdf::language_tag_of(literal.as_ref()).map_or(0, |tag| tag.len())
        }
        N3Term::Variable(variable) => variable.as_str().len(),
        N3Term::Triple(_) => 0,
    });
    sizes.iter().sum()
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
        // The parser has no syntax for triple terms.
        N3Term::Variable(_) | N3Term::Triple(_) => return None,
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
    use super::super::common::EXPANSION_ADVICE;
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
    fn test_statements_that_are_left_out_count_for_the_limit() {
        let limits = |statements| crate::formats::DocumentLimits {
            term_bytes: 10_000,
            statements,
        };
        let parse = |statements| {
            crate::formats::with_limits(limits(statements), || {
                parse_n3("?a <urn:p> 1 . ?b <urn:p> 2 .", None, None)
            })
        };
        assert_eq!(parse(2).unwrap().left_out, 2);
        let error = parse(1).unwrap_err();
        assert!(error.message.contains("too many statements"), "{error}");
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
    fn test_incomplete_lists_can_have_iris() {
        let first = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#first>";
        let rest = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#rest>";
        let other = ":s :p (1) , 2 .";
        let list = |item: &str| format!(":l {first} {item} ; {rest} () . :s :q :l . {other}");
        check(&list("1"), &list("1"), 0);
        check(&list("?x"), other, 3);
        // Predicates are references, too.
        check(&format!("{} :s :l :o .", list("?x")), other, 4);
        // Another formula has another list with the same IRI, or only its name.
        let quoted = |name: &str, item: &str| {
            format!("{name} :says {{ :l {first} {item} ; {rest} () . :s :l :l }} .")
        };
        let kept =
            format!("_:1 {{ :l {first} 1 ; {rest} () . :s :l :l }} :keep :says _:1 . {other}");
        let both = format!("{} {} {other}", quoted(":keep", "1"), quoted(":drop", "?x"));
        check(&both, &kept, 4);
        check(
            &format!("{} {}", quoted(":keep", "1"), list("?x")),
            &kept,
            3,
        );
        // The first cell is incomplete, and then the second.
        let cells = |a: &str, b: &str| {
            format!(":a {first} {a} ; {rest} :b . :b {first} {b} ; {rest} () . {other}")
        };
        check(&cells("?x", "1"), other, 4);
        check(&cells("1", "?x"), other, 4);
        // The empty list is no part of a list.
        check(&format!("() {first} ?x . {other}"), other, 1);
    }

    #[test]
    fn test_brackets_in_text_are_not_counted() {
        let many = "!^({[".repeat(10_000);
        let prefix = "x".repeat(100_000);
        let start = format!("@prefix e: <u:{prefix}> . e:s e:p");
        for text in [
            format!("{start} '{many}' ."),
            format!("{start} \"\"\"'{many}\"\"\" ."),
            format!("{start} 1 . # {many}"),
            format!("{start} <urn:{}> .", "!(".repeat(10_000)),
        ] {
            let result = parse_n3(&text, None, None);
            assert!(result.is_ok(), "{}: {result:?}", &text[100_000..100_100]);
        }
        // `<=` and `<-` are operators or start an IRI. The brackets count in both cases.
        let open = "(".repeat(3_000);
        for text in [
            format!("{{}}<={open}=>"),
            format!("<=#> e:p {open}"),
            format!("<-#> e:p {open}"),
            format!("<='> e:p {open}"),
            format!("{{}}<='>' {open}"),
        ] {
            let error = parse_n3(&format!("{start} 1 . {text}"), Some("http://e.org/"), None);
            let error = error.unwrap_err().to_string();
            assert!(error.contains(EXPANSION_ADVICE), "{error}");
        }
    }

    #[test]
    fn test_errors_and_limits() {
        let error = |text: &str| parse_n3(text, None, None).unwrap_err().to_string();
        assert!(!error("@forAll :x . :x :y :z .").is_empty());
        assert!(!error("{ <urn:a> <urn:b> <urn:c>").is_empty());
        assert!(!error("<a> <b> <c> .").is_empty());
        assert!(!error("<urn:a> <urn:b> <<( <urn:a> <urn:b> <urn:c> )>> .").is_empty());
        let quads = parse_n3("<a> <b> <c> .", Some("http://e.org/"), None)
            .unwrap()
            .quads;
        assert_eq!(quads[0].subject().to_string(), "<http://e.org/a>");
        let nested = |length: usize, open: &str, close: &str| {
            let (open, close) = (open.repeat(3_000), close.repeat(3_000));
            let prefix = "x".repeat(length);
            format!("@prefix e: <u:{prefix}> . e:s e:p {open} 1 {close} .")
        };
        let left_out = |length: usize| {
            let prefix = "x".repeat(length);
            format!(
                "@prefix e: <u:{prefix}> . {}",
                "?x e:p e:o . ".repeat(1_000)
            )
        };
        let document = parse_n3(&left_out(10), None, None).unwrap();
        assert_eq!(document.left_out, 1_000);
        assert!(error(&left_out(100_000)).contains(EXPANSION_ADVICE));
        let language = vec!["abcdefgh"; 10_000].join("-");
        let tagged = format!("'a'@{language} <urn:p> 1{} .", ", 1".repeat(1_000));
        assert!(error(&tagged).contains(EXPANSION_ADVICE));
        for (open, close) in [("{ e:s e:p ", " }"), ("(", ")"), ("[ e:p ", "]")] {
            assert!(
                parse_n3(&nested(10, open, close), None, None).is_ok(),
                "{open}"
            );
            let error = error(&nested(100_000, open, close));
            assert!(error.contains(EXPANSION_ADVICE), "{error}");
            let relative = format!("<s> <p> {} 1 {} .", open.repeat(3_000), close.repeat(3_000));
            let relative = relative.replace("e:s", "<s>").replace("e:p", "<p>");
            let base = |length| format!("http://e.org/{}/", "x".repeat(length));
            assert!(parse_n3(&relative, Some(&base(10)), None).is_ok(), "{open}");
            let error = parse_n3(&relative, Some(&base(100_000)), None).unwrap_err();
            assert!(error.to_string().contains(EXPANSION_ADVICE), "{error}");
        }
    }
}
