//! Turtle Parser
//!
//! Parser for the Turtle (Terse RDF Triple Language) format. `oxttl` reads the grammar.

use oxrdf::{NamedOrBlankNode, Term};

use crate::rdf::{
    BlankNode, BlankNodeScope, Iri, Literal, NamespaceRegistry, Object, Subject, Triple,
};
use crate::{ParserError, Result};

/// Turtle parser
///
/// The prefixes `rdf`, `rdfs`, `xsd` and `owl` need no declaration. Each parser gives its own
/// labels to blank nodes, so that nodes of two documents stay apart. Language tags become
/// lowercase.
pub struct TurtleParser {
    base_iri: Option<Iri>,
    scope: BlankNodeScope,
}

impl TurtleParser {
    /// Create a new Turtle parser
    #[must_use]
    pub fn new() -> Self {
        Self {
            base_iri: None,
            scope: BlankNodeScope::generate(),
        }
    }

    /// Create a parser with a base IRI
    #[must_use]
    pub fn with_base(base_iri: Iri) -> Self {
        Self {
            base_iri: Some(base_iri),
            ..Self::new()
        }
    }

    /// Parse a Turtle document and return triples
    pub fn parse(&mut self, input: &str) -> Result<Vec<Triple>> {
        let error = |e: &dyn std::fmt::Display| ParserError::ParseError(e.to_string());
        let mut parser = oxttl::TurtleParser::new();
        if let Some(base) = &self.base_iri {
            parser = parser.with_base_iri(base.as_str()).map_err(|e| error(&e))?;
        }
        for (prefix, namespace) in NamespaceRegistry::with_defaults().prefixes() {
            parser = parser
                .with_prefix(prefix, namespace)
                .map_err(|e| error(&e))?;
        }
        // `oxttl` 0.2.6 loses an escaped dot (`ex:a\\.`) if the input ends with it.
        let input = format!("{input}\n");
        parser
            .for_slice(&input)
            .map(|triple| self.convert(triple.map_err(|e| error(&e))?))
            .collect()
    }

    fn blank_node(&self, node: &oxrdf::BlankNode) -> BlankNode {
        self.scope.map(node.as_str())
    }

    fn convert(&self, triple: oxrdf::Triple) -> Result<Triple> {
        let subject = match triple.subject {
            NamedOrBlankNode::NamedNode(node) => Subject::Iri(Iri::new(node.into_string())?),
            NamedOrBlankNode::BlankNode(node) => Subject::BlankNode(self.blank_node(&node)),
        };
        let predicate = Iri::new(triple.predicate.into_string())?;
        let object = match triple.object {
            Term::NamedNode(node) => Object::Iri(Iri::new(node.into_string())?),
            Term::BlankNode(node) => Object::BlankNode(self.blank_node(&node)),
            Term::Literal(literal) => Object::Literal(if let Some(language) = literal.language() {
                Literal::with_language(literal.value(), language)?
            } else if literal.datatype() == oxrdf::vocab::xsd::STRING {
                Literal::new(literal.value())
            } else {
                Literal::with_datatype(literal.value(), Iri::new(literal.datatype().as_str())?)
            }),
        };
        Ok(Triple::new(subject, predicate, object))
    }
}

impl Default for TurtleParser {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::rdf::xsd;

    const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
    const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";

    #[test]
    fn test_string_and_iri_escapes_are_decoded() {
        let data = r#"<urn:\u00e9> <urn:p> "y\u00e9\U0001F600", "\t\b\n\r\f\"\'\\u00e9", """a"b""c\u0022""" ."#;
        let triples = TurtleParser::new().parse(data).unwrap();
        assert_eq!(triples[0].subject().to_string(), "<urn:é>");
        let values: Vec<_> = triples
            .iter()
            .map(|triple| triple.object().as_literal().unwrap().value())
            .collect();
        assert_eq!(
            values,
            ["yé😀", "\t\u{8}\n\r\u{c}\"'\\u00e9", "a\"b\"\"c\""]
        );
        for data in [
            r#""\u00g9""#,
            r#""\uD800""#,
            r#""\x""#,
            r"<urn:\n>",
            "<urn:a b>",
        ] {
            let data = format!("<urn:s> <urn:p> {data} .");
            assert!(TurtleParser::new().parse(&data).is_err(), "{data}");
        }
    }

    /// The W3C tests for this also have an invalid declaration.
    #[test]
    fn test_prefixes_cannot_start_or_end_with_a_dot() {
        for name in ["valid.:o", ".valid:o", "valid:.o"] {
            let data = format!("@prefix valid: <urn:v:> . <urn:s> <urn:p> {name} .");
            assert!(TurtleParser::new().parse(&data).is_err(), "{name}");
        }
    }

    #[test]
    fn test_common_prefixes_need_no_declaration() {
        let data = "<urn:s> a rdfs:Class, owl:Class ; rdf:value \"1\"^^xsd:int .";
        let triples = TurtleParser::new().parse(data).unwrap();
        assert_eq!(triples.len(), 3);
        let data = "@prefix owl: <urn:own:> . <urn:s> a owl:x .";
        let triples = TurtleParser::new().parse(data).unwrap();
        assert_eq!(triples[0].object().to_string(), "<urn:own:x>");
    }

    #[test]
    fn test_errors_name_the_line() {
        for (data, line) in [
            ("<urn:s> x .", 1),
            ("<urn:s> a <urn:o> .\n\n<urn:s> x .", 3),
        ] {
            let error = TurtleParser::new().parse(data).unwrap_err().to_string();
            assert!(error.contains(&format!("line {line} ")), "{error}");
        }
    }

    #[test]
    fn test_blank_nodes_of_two_documents_differ() {
        let subject = || {
            let triples = TurtleParser::new().parse("_:a a <urn:o> .").unwrap();
            triples[0].subject().to_string()
        };
        assert_ne!(subject(), subject());
    }

    #[test]
    fn test_numeric_statement_before_e_prefixed_subject() {
        let data = "@prefix e: <urn:e:>. @prefix Ex: <urn:ex:>. \
                    <urn:s> <urn:p> 1. e:s <urn:p> 2.0. Ex:s <urn:p> 3.e-2.";
        let triples = TurtleParser::new().parse(data).unwrap();
        assert_eq!(triples.len(), 3);
        for (triple, (subject, value, datatype)) in triples.iter().zip([
            ("urn:s", "1", xsd::integer()),
            ("urn:e:s", "2.0", xsd::decimal()),
            ("urn:ex:s", "3.e-2", xsd::double()),
        ]) {
            assert_eq!(triple.subject().as_iri().unwrap().as_str(), subject);
            let literal = triple.object().as_literal().unwrap();
            assert_eq!(literal.value(), value);
            assert_eq!(literal.datatype(), datatype);
        }
    }

    #[test]
    fn test_terminating_dot_may_be_attached_to_names() {
        let data = "@prefix ex: <urn:ex:> . @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
                    ex:s ex:p ex:o.\n\
                    <urn:s> <urn:p> _:b.\n\
                    <urn:s> <urn:p> \"x\"^^xsd:string.\n\
                    ex:s ex:p ex:a.b..c.\n\
                    ex:s ex:p _:x..y.\n\
                    ex:s ex:p ex:end\\..";
        let triples = TurtleParser::new().parse(data).unwrap();
        let objects: Vec<_> = triples.iter().map(|t| t.object().to_string()).collect();
        assert_eq!(objects.len(), 6, "{objects:?}");
        assert_eq!(objects[0], "<urn:ex:o>");
        assert!(objects[1].starts_with("_:"), "{objects:?}");
        assert_eq!(
            triples[2].object().as_literal().unwrap().datatype(),
            xsd::string()
        );
        assert_eq!(objects[3], "<urn:ex:a.b..c>");
        assert!(objects[4].ends_with("x..y"), "{objects:?}");
    }

    #[test]
    fn test_local_name_escape_expands_to_the_escaped_character() {
        let data = "@prefix ex: <urn:ex:> . ex:person\\/1 ex:p ex:a\\.b\\..";
        let triples = TurtleParser::new().parse(data).unwrap();
        assert_eq!(triples.len(), 1);
        assert_eq!(triples[0].subject().to_string(), "<urn:ex:person/1>");
        assert_eq!(triples[0].object().to_string(), "<urn:ex:a.b.>");
    }

    #[test]
    fn test_invalid_local_name_escape_is_rejected() {
        for data in [
            "@prefix ex: <urn:ex:> . ex:s ex:p ex:a\\b .",
            "@prefix ex: <urn:ex:> . ex:s ex:p ex:a\\",
        ] {
            assert!(TurtleParser::new().parse(data).is_err(), "{data}");
        }
    }

    #[test]
    fn test_long_interior_dot_runs_lex_in_linear_time() {
        // Rescanning the dot run at every dot takes tens of seconds at this size.
        let dots = ".".repeat(200_000);
        let data = format!("@prefix ex: <urn:ex:> . ex:a{dots}b ex:p _:b{dots}c.");
        let started = std::time::Instant::now();
        let triples = TurtleParser::new().parse(&data).unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(
            triples[0].subject().to_string(),
            format!("<urn:ex:a{dots}b>")
        );
        assert!(triples[0]
            .object()
            .to_string()
            .ends_with(&format!("b{dots}c")));
    }

    #[test]
    fn test_triples_statement_requires_terminating_dot() {
        for data in [
            "@prefix e: <urn:e:>. <urn:s> <urn:p> 1e:s <urn:p> 2.",
            "<urn:s> <urn:p> <urn:o> <urn:s2> <urn:p> <urn:o> .",
            "<urn:s> <urn:p> <urn:o>",
        ] {
            assert!(TurtleParser::new().parse(data).is_err(), "{data}");
        }
        assert_eq!(
            TurtleParser::new()
                .parse("@prefix e: <urn:e:>. <urn:s> <urn:p> 1. e:s <urn:p> 2.")
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn test_numeric_literals_keep_their_turtle_spelling() {
        let data = r#"
            <urn:s> <urn:p> 01, -0, +0.250, .125, 1.E+03, +9223372036854775808, -9223372036854775809.
        "#;
        let triples = TurtleParser::new().parse(data).unwrap();
        let literals: Vec<_> = triples
            .iter()
            .map(|triple| triple.object().as_literal().unwrap())
            .collect();
        let values: Vec<_> = literals.iter().map(|literal| literal.value()).collect();
        let datatypes: Vec<_> = literals.iter().map(|literal| literal.datatype()).collect();
        assert_eq!(
            values,
            [
                "01",
                "-0",
                "+0.250",
                ".125",
                "1.E+03",
                "+9223372036854775808",
                "-9223372036854775809"
            ]
        );
        assert_eq!(
            datatypes,
            [
                xsd::integer(),
                xsd::integer(),
                xsd::decimal(),
                xsd::decimal(),
                xsd::double(),
                xsd::integer(),
                xsd::integer(),
            ]
        );
    }

    #[test]
    fn test_simple_triple() {
        let mut parser = TurtleParser::new();
        let triples = parser
            .parse("<http://example.org/subject> <http://example.org/predicate> <http://example.org/object> .")
            .unwrap();

        assert_eq!(triples.len(), 1);
        assert_eq!(
            triples[0].subject().as_iri().unwrap().as_str(),
            "http://example.org/subject"
        );
        assert_eq!(
            triples[0].predicate().as_str(),
            "http://example.org/predicate"
        );
        assert!(triples[0].object().is_iri());
    }

    #[test]
    fn test_prefix_declaration() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:predicate ex:object .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 1);
        assert_eq!(
            triples[0].subject().as_iri().unwrap().as_str(),
            "http://example.org/subject"
        );
    }

    #[test]
    fn test_base_directive() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @base <http://example.org/> .
            <subject> <predicate> <object> .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 1);
        assert_eq!(
            triples[0].subject().as_iri().unwrap().as_str(),
            "http://example.org/subject"
        );
    }

    #[test]
    fn test_a_keyword() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:subject a ex:Type .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 1);
        assert_eq!(triples[0].predicate().as_str(), RDF_TYPE);
    }

    #[test]
    fn test_literal_object() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:name "John Doe" .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 1);
        let lit = triples[0].object().as_literal().unwrap();
        assert_eq!(lit.value(), "John Doe");
    }

    #[test]
    fn test_language_tagged_literal() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:label "Hello"@en .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 1);
        let lit = triples[0].object().as_literal().unwrap();
        assert_eq!(lit.value(), "Hello");
        assert_eq!(lit.language(), Some("en"));
    }

    #[test]
    fn test_typed_literal() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
            ex:subject ex:age "42"^^xsd:integer .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 1);
        let lit = triples[0].object().as_literal().unwrap();
        assert_eq!(lit.value(), "42");
        assert_eq!(
            lit.explicit_datatype().unwrap().as_str(),
            "http://www.w3.org/2001/XMLSchema#integer"
        );
    }

    #[test]
    fn test_numeric_literals() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:count 42 ;
                       ex:ratio 3.14 ;
                       ex:large 1.5e10 .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 3);
        assert_eq!(
            triples[0].object().as_literal().unwrap().as_integer(),
            Some(42)
        );
    }

    #[test]
    fn test_boolean_literal() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:active true .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 1);
        assert_eq!(
            triples[0].object().as_literal().unwrap().as_bool(),
            Some(true)
        );
    }

    #[test]
    fn test_blank_node_label() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            _:node1 ex:predicate ex:object .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 1);
        assert!(triples[0].subject().is_blank_node());
    }

    #[test]
    fn test_semicolon_syntax() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:prop1 "value1" ;
                       ex:prop2 "value2" ;
                       ex:prop3 "value3" .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 3);
    }

    #[test]
    fn test_comma_syntax() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:values "a", "b", "c" .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 3);
        // All triples should have the same subject and predicate
        for triple in &triples {
            assert_eq!(
                triple.subject().as_iri().unwrap().as_str(),
                "http://example.org/subject"
            );
            assert_eq!(triple.predicate().as_str(), "http://example.org/values");
        }
    }

    #[test]
    fn test_nested_blank_node() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:address [
                ex:street "123 Main St" ;
                ex:city "Springfield"
            ] .
        "#;
        let triples = parser.parse(input).unwrap();

        // Should have 3 triples:
        // 1. ex:subject ex:address _:b1
        // 2. _:b1 ex:street "123 Main St"
        // 3. _:b1 ex:city "Springfield"
        assert_eq!(triples.len(), 3);
    }

    #[test]
    fn test_empty_blank_node() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:related [] .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 1);
        assert!(triples[0].object().is_blank_node());
    }

    #[test]
    fn test_collection() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:list ("a" "b" "c") .
        "#;
        let triples = parser.parse(input).unwrap();

        // Collection ("a" "b" "c") generates:
        // ex:subject ex:list _:b1
        // _:b1 rdf:first "a"
        // _:b1 rdf:rest _:b2
        // _:b2 rdf:first "b"
        // _:b2 rdf:rest _:b3
        // _:b3 rdf:first "c"
        // _:b3 rdf:rest rdf:nil
        assert_eq!(triples.len(), 7);
    }

    #[test]
    fn test_empty_collection() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:list () .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 1);
        assert_eq!(triples[0].object().as_iri().unwrap().as_str(), RDF_NIL);
    }

    #[test]
    fn test_sparql_style_prefix() {
        let mut parser = TurtleParser::new();
        let input = r#"
            PREFIX ex: <http://example.org/>
            ex:subject ex:predicate ex:object .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 1);
    }

    #[test]
    fn test_sparql_style_base() {
        let mut parser = TurtleParser::new();
        let input = r#"
            BASE <http://example.org/>
            <subject> <predicate> <object> .
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 1);
        assert_eq!(
            triples[0].subject().as_iri().unwrap().as_str(),
            "http://example.org/subject"
        );
    }

    #[test]
    fn test_comments() {
        let mut parser = TurtleParser::new();
        let input = r#"
            # This is a comment
            @prefix ex: <http://example.org/> .
            # Another comment
            ex:subject ex:predicate ex:object . # inline comment
        "#;
        let triples = parser.parse(input).unwrap();

        assert_eq!(triples.len(), 1);
    }

    #[test]
    fn test_blank_node_as_subject() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            [
                ex:name "Anonymous" ;
                ex:type ex:Person
            ] ex:knows ex:someone .
        "#;
        let triples = parser.parse(input).unwrap();

        // Should have:
        // _:b1 ex:name "Anonymous"
        // _:b1 ex:type ex:Person
        // _:b1 ex:knows ex:someone
        assert_eq!(triples.len(), 3);
    }

    #[test]
    fn test_deeply_nested_blank_nodes() {
        let mut parser = TurtleParser::new();
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:outer [
                ex:inner [
                    ex:value "deep"
                ]
            ] .
        "#;
        let triples = parser.parse(input).unwrap();

        // ex:subject ex:outer _:b1
        // _:b1 ex:inner _:b2
        // _:b2 ex:value "deep"
        assert_eq!(triples.len(), 3);
    }

    #[test]
    fn test_deep_nesting_needs_no_recursion() {
        let depth = 100_000;
        for (open, close) in [("[ <urn:p> ", "]"), ("( ", ")")] {
            let data = format!(
                "<urn:s> <urn:p> {}1{} .",
                open.repeat(depth),
                close.repeat(depth)
            );
            assert!(TurtleParser::new().parse(&data).unwrap().len() > depth);
        }
    }

    /// Without a space, `1.e` could start a double. It is an error and never another number.
    #[test]
    fn test_number_and_name_need_a_space_if_they_look_like_a_double() {
        let data = "@prefix e: <urn:e:>. <urn:s> <urn:p> 1.e:s <urn:p> 2 .";
        assert!(TurtleParser::new().parse(data).is_err());
    }

    #[test]
    fn test_moderate_nesting_allowed() {
        let mut parser = TurtleParser::new();

        // Generate nested blank nodes within limits (10 levels is fine)
        let mut input = String::from("@prefix ex: <http://example.org/> .\nex:subject ex:prop ");
        for i in 0..10 {
            input.push_str(&format!("[ ex:level{} ", i));
        }
        input.push_str("\"deep\"");
        for _ in 0..10 {
            input.push_str(" ]");
        }
        input.push_str(" .");

        let result = parser.parse(&input);
        assert!(result.is_ok());
    }
}
