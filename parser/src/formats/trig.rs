//! TriG Parser
//!
//! Parser for the TriG RDF format. `oxttl` reads the grammar.
//! TriG extends Turtle with support for named graphs via `GRAPH <iri> { ... }` blocks.

use oxiri::Iri;

use super::common::{check_term_depth, ending_kept, prefixed, Converter, ParseErrorInfo};
use crate::rdf::Quad;

/// TriG format parser
#[derive(Debug, Default)]
pub struct TriGReader {
    /// Blank node prefix for scoping
    blank_node_prefix: Option<String>,
    /// Base IRI for resolving relative IRIs
    base_iri: Option<Iri<String>>,
}

impl TriGReader {
    /// Create a new TriG reader
    #[must_use]
    pub const fn new() -> Self {
        Self {
            blank_node_prefix: None,
            base_iri: None,
        }
    }

    /// Set a prefix for blank node identifiers
    ///
    /// This is useful when parsing multiple documents to ensure
    /// blank node IDs don't collide.
    pub fn with_blank_node_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.blank_node_prefix = Some(prefix.into());
        self
    }

    /// Set a base IRI for resolving relative IRIs
    pub fn with_base_iri(mut self, base: Iri<String>) -> Self {
        self.base_iri = Some(base);
        self
    }

    /// Parse all quads from a string into a vector
    ///
    /// Returns an error on the first parse failure.
    pub fn parse_all_str(&self, input: &str) -> Result<Vec<Quad>, ParseErrorInfo> {
        check_term_depth(input)?;
        let converter = Converter::with_prefixes(
            input,
            self.base_iri.as_deref(),
            prefixed(self.blank_node_prefix.as_deref()),
        )?;
        let mut parser = oxttl::TriGParser::new();
        if let Some(base) = &self.base_iri {
            parser = parser
                .with_base_iri(base.as_str())
                .map_err(|e| ParseErrorInfo::new(e.to_string()))?;
        }
        parser
            .for_slice(ending_kept(input).as_ref())
            .map(|quad| {
                let quad = quad.map_err(|e| ParseErrorInfo::new(e.to_string()))?;
                Ok(converter.quad(quad)?)
            })
            .collect()
    }
}

/// Parse TriG from a string
///
/// Convenience function for simple parsing.
pub fn parse_trig(input: &str) -> Result<Vec<Quad>, ParseErrorInfo> {
    TriGReader::new().parse_all_str(input)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::rdf::GraphName;
    use crate::TurtleParser;

    #[test]
    fn test_escaped_dot_at_the_end_is_kept() {
        for end in [".", ". ", ".\n", " .", ".#", ""] {
            for (open, close) in [("", ""), ("{", "}"), ("<urn:g> {", " }")] {
                if end.is_empty() && close.is_empty() || end == ".#" && !close.is_empty() {
                    continue;
                }
                let input = format!("@prefix e: <urn:e:> . {open} e:s e:p e:a\\.{end}{close}");
                let quads = parse_trig(&input).unwrap();
                assert_eq!(quads[0].object().to_string(), "<urn:e:a.>", "{input:?}");
            }
        }
    }

    #[test]
    fn test_words_in_long_literals_are_not_declarations() {
        let long = "x".repeat(100_000);
        let words = "database prefix: ".repeat(2_000);
        for text in [
            format!("<u:s> <u:p> \" base <{long}> {words}\" ."),
            format!("<u:s> <u:p> \"{}{long}>\" .", "base<".repeat(2_000)),
        ] {
            assert_eq!(TriGReader::new().parse_all_str(&text).unwrap().len(), 1);
            assert_eq!(TurtleParser::new().parse(&text).unwrap().len(), 1);
        }
    }

    #[test]
    fn test_a_long_blank_node_prefix_counts() {
        let reader = TriGReader::new().with_blank_node_prefix("x".repeat(100_000));
        let data = "_:g { _:a <u:p> _:b } ";
        assert_eq!(reader.parse_all_str(data).unwrap().len(), 1);
        assert!(reader.parse_all_str(&data.repeat(100)).is_err());
    }

    #[test]
    fn test_a_long_prefix_cannot_be_kept_often() {
        // No triple is complete before the innermost bracket.
        let nested = |length: usize, depth: usize| {
            format!(
                "@prefix e: <u:{}> . [] e:p {} 1 {} .",
                "x".repeat(length),
                "[ e:p".repeat(depth),
                "]".repeat(depth)
            )
        };
        let long = nested(100_000, 3_000);
        let error = TriGReader::new().parse_all_str(&long).unwrap_err();
        assert!(
            error.to_string().contains("Use shorter prefixes"),
            "{error}"
        );
        assert!(TurtleParser::new().parse(&long).is_err());
        let usual = nested(100, 3_000);
        let quads = TriGReader::new().parse_all_str(&usual).unwrap();
        assert_eq!(quads.len(), 3_001);
        assert_eq!(TurtleParser::new().parse(&usual).unwrap().len(), 3_001);
    }

    #[test]
    fn test_a_long_prefix_cannot_be_used_often() {
        let long = "x".repeat(100_000);
        let data = |uses: usize| {
            [
                format!(
                    "@prefix e: <urn:{long}> . e:s e:p {} 1 .",
                    "1,".repeat(uses)
                ),
                format!("@base <urn:x/{long}/> . {}", "<a> <b> <c> .".repeat(uses)),
                format!("<urn:{long}> {{ {} }}", "<urn:a> a 1 .".repeat(uses)),
                format!("_:{long} {{ {} }}", "<urn:a> a 1 .".repeat(uses)),
            ]
        };
        for (few, many) in data(20).iter().zip(&data(2_000)) {
            assert!(parse_trig(few).is_ok());
            let error = parse_trig(many).unwrap_err().to_string();
            assert!(error.contains("200 times larger"), "{error}");
        }
        let prefixes = |base: &str| {
            let prefixes: String = (0..2_000).map(|i| format!("@prefix a{i}: <> . ")).collect();
            parse_trig(&format!("{base} {prefixes}")).map(|quads| quads.len())
        };
        assert_eq!(prefixes("@base <urn://a/> .").unwrap(), 0);
        for base in [
            format!("@base <urn://a/{long}/> ."),
            format!("@base <urn://a/{}/> .", "\\u0078".repeat(100_000)),
            format!(
                "@base <urn://a/> . {}",
                format!("@base <{}/> . ", &long[..4_000]).repeat(25)
            ),
        ] {
            assert!(prefixes(&base).is_err());
        }
        // Short names expand a lot, but not that much.
        let short = format!(
            "@prefix e: <http://www.example.org/ontology/2026/> . e:s e:p {} 1 .",
            "1,".repeat(500_000)
        );
        assert_eq!(parse_trig(&short).unwrap().len(), 500_001);
    }

    #[test]
    fn test_escapes_in_the_last_name_are_read() {
        for (name, expected) in [
            (r"\-", "-"),
            (r"a\_b", "a_b"),
            (r"\.a", ".a"),
            (r"\#", "#"),
            ("\\.\u{1680}b", ".\u{1680}b"),
        ] {
            let quads = parse_trig(&format!("@prefix e: <urn:e:> . e:s e:p e:{name}.")).unwrap();
            assert_eq!(quads[0].object().to_string(), format!("<urn:e:{expected}>"));
        }
    }

    #[test]
    fn test_parse_named_graph() {
        let input = r#"
            <http://example.org/s> <http://example.org/p> <http://example.org/o> .

            GRAPH <http://example.org/graph1> {
                <http://example.org/s1> <http://example.org/p1> <http://example.org/o1> .
            }
        "#;
        let quads = parse_trig(input).unwrap();

        assert_eq!(quads.len(), 2);

        // First triple is in default graph
        assert!(quads[0].is_default_graph());

        // Second triple is in named graph
        assert!(!quads[1].is_default_graph());
        match quads[1].graph().unwrap() {
            GraphName::Iri(iri) => assert_eq!(iri.as_str(), "http://example.org/graph1"),
            _ => panic!("Expected IRI graph name"),
        }
    }

    #[test]
    fn test_parse_with_prefixes() {
        let input = r#"
            @prefix ex: <http://example.org/> .

            ex:s ex:p ex:o .

            GRAPH ex:g1 {
                ex:s1 ex:p1 "value1" .
                ex:s2 ex:p2 "value2" .
            }
        "#;
        let quads = parse_trig(input).unwrap();

        assert_eq!(quads.len(), 3);
        assert!(quads[0].is_default_graph());
        assert!(!quads[1].is_default_graph());
        assert!(!quads[2].is_default_graph());

        // Both named graph quads should share the same graph
        let g1 = quads[1].graph().unwrap();
        let g2 = quads[2].graph().unwrap();
        match (g1, g2) {
            (GraphName::Iri(iri1), GraphName::Iri(iri2)) => {
                assert_eq!(iri1.as_str(), "http://example.org/g1");
                assert_eq!(iri2.as_str(), "http://example.org/g1");
            }
            _ => panic!("Expected IRI graph names"),
        }
    }

    #[test]
    fn test_parse_multiple_named_graphs() {
        let input = r#"
            @prefix ex: <http://example.org/> .

            GRAPH ex:g1 {
                ex:s1 ex:p "in g1" .
            }

            GRAPH ex:g2 {
                ex:s2 ex:p "in g2" .
            }
        "#;
        let quads = parse_trig(input).unwrap();

        assert_eq!(quads.len(), 2);

        match quads[0].graph().unwrap() {
            GraphName::Iri(iri) => assert_eq!(iri.as_str(), "http://example.org/g1"),
            _ => panic!("Expected IRI graph name"),
        }
        match quads[1].graph().unwrap() {
            GraphName::Iri(iri) => assert_eq!(iri.as_str(), "http://example.org/g2"),
            _ => panic!("Expected IRI graph name"),
        }
    }

    #[test]
    fn test_parse_default_graph_only() {
        let input = r#"
            @prefix ex: <http://example.org/> .
            ex:s1 ex:p1 ex:o1 .
            ex:s2 ex:p2 ex:o2 .
        "#;
        let quads = parse_trig(input).unwrap();

        assert_eq!(quads.len(), 2);
        assert!(quads[0].is_default_graph());
        assert!(quads[1].is_default_graph());
    }

    #[test]
    fn test_parse_mixed_default_and_named() {
        let input = r#"
            @prefix ex: <http://example.org/> .

            ex:default1 ex:p "default" .

            GRAPH ex:g1 {
                ex:named1 ex:p "named" .
            }

            ex:default2 ex:p "also default" .
        "#;
        let quads = parse_trig(input).unwrap();

        assert_eq!(quads.len(), 3);
        assert!(quads[0].is_default_graph());
        assert!(!quads[1].is_default_graph());
        assert!(quads[2].is_default_graph());
    }

    #[test]
    fn test_parse_empty_graph() {
        let input = r#"
            @prefix ex: <http://example.org/> .

            GRAPH ex:empty {
            }

            ex:s ex:p ex:o .
        "#;
        let quads = parse_trig(input).unwrap();

        assert_eq!(quads.len(), 1);
        assert!(quads[0].is_default_graph());
    }

    #[test]
    fn test_parse_blank_node_graph_name() {
        let input = r#"
            @prefix ex: <http://example.org/> .

            GRAPH _:g {
                ex:s ex:p ex:o .
            }
        "#;
        let quads = parse_trig(input).unwrap();

        assert_eq!(quads.len(), 1);
        match quads[0].graph().unwrap() {
            GraphName::BlankNode(bn) => assert_eq!(bn.label(), "g"),
            _ => panic!("Expected blank node graph name"),
        }
    }

    #[test]
    fn test_parse_literal_types() {
        let input = r#"
            @prefix ex: <http://example.org/> .
            @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .

            GRAPH ex:g {
                ex:s ex:age "42"^^xsd:integer .
                ex:s ex:name "Alice"@en .
                ex:s ex:desc "A person" .
            }
        "#;
        let quads = parse_trig(input).unwrap();

        assert_eq!(quads.len(), 3);

        let lit0 = quads[0].object().as_literal().unwrap();
        assert_eq!(lit0.value(), "42");
        assert_eq!(
            lit0.datatype().as_str(),
            "http://www.w3.org/2001/XMLSchema#integer"
        );

        let lit1 = quads[1].object().as_literal().unwrap();
        assert_eq!(lit1.value(), "Alice");
        assert_eq!(lit1.language(), Some("en"));

        let lit2 = quads[2].object().as_literal().unwrap();
        assert_eq!(lit2.value(), "A person");
    }

    #[test]
    fn test_parse_blank_nodes_in_triples() {
        let input = r#"
            @prefix ex: <http://example.org/> .

            GRAPH ex:g {
                _:s ex:p _:o .
                _:s ex:name "blank" .
            }
        "#;
        let quads = parse_trig(input).unwrap();

        assert_eq!(quads.len(), 2);
        assert!(quads[0].subject().is_blank_node());
        assert!(quads[0].object().is_blank_node());
    }

    #[test]
    fn test_parse_predicate_object_list() {
        let input = r#"
            @prefix ex: <http://example.org/> .

            GRAPH ex:g {
                ex:s ex:p1 "v1" ;
                     ex:p2 "v2" ;
                     ex:p3 "v3" .
            }
        "#;
        let quads = parse_trig(input).unwrap();
        assert_eq!(quads.len(), 3);

        // All should be in the same graph
        for quad in &quads {
            match quad.graph().unwrap() {
                GraphName::Iri(iri) => assert_eq!(iri.as_str(), "http://example.org/g"),
                _ => panic!("Expected IRI graph name"),
            }
        }
    }

    #[test]
    fn test_parse_object_list() {
        let input = r#"
            @prefix ex: <http://example.org/> .

            GRAPH ex:g {
                ex:s ex:p "a", "b", "c" .
            }
        "#;
        let quads = parse_trig(input).unwrap();
        assert_eq!(quads.len(), 3);
    }

    #[test]
    fn test_parse_collections() {
        let input = r#"
            @prefix ex: <http://example.org/> .

            GRAPH ex:g {
                ex:s ex:list ( "a" "b" "c" ) .
            }
        "#;
        let quads = parse_trig(input).unwrap();

        // Collections expand to rdf:first/rdf:rest triples
        assert!(quads.len() > 1);

        // All should be in the same named graph
        for quad in &quads {
            assert!(!quad.is_default_graph());
        }
    }

    #[test]
    fn test_parse_empty_input() {
        let input = "";
        let quads = parse_trig(input).unwrap();
        assert!(quads.is_empty());
    }

    #[test]
    fn test_parse_comments_only() {
        let input = "# Just comments\n# Nothing else\n";
        let quads = parse_trig(input).unwrap();
        assert!(quads.is_empty());
    }

    #[test]
    fn test_parse_error() {
        let input = r#"
            GRAPH <http://example.org/g> {
                <http://example.org/s> <http://example.org/p> "unclosed .
            }
        "#;
        let result = parse_trig(input);
        assert!(result.is_err());
    }

    #[test]
    fn test_blank_node_prefix() {
        let input = r#"
            @prefix ex: <http://example.org/> .

            GRAPH ex:g {
                _:s ex:p _:o .
            }
        "#;

        let reader = TriGReader::new().with_blank_node_prefix("doc1");
        let quads = reader.parse_all_str(input).unwrap();

        let subject_bn = quads[0].subject().as_blank_node().unwrap();
        assert!(subject_bn.label().starts_with("doc1_"));

        let object_bn = quads[0].object().as_blank_node().unwrap();
        assert!(object_bn.label().starts_with("doc1_"));
    }

    #[test]
    fn test_parse_unicode() {
        let input = r#"
            @prefix ex: <http://example.org/> .

            GRAPH ex:g {
                ex:s ex:p "日本語" .
            }
        "#;
        let quads = parse_trig(input).unwrap();
        let lit = quads[0].object().as_literal().unwrap();
        assert_eq!(lit.value(), "日本語");
    }

    #[test]
    fn test_full_iri_graph_name() {
        let input = r#"
            GRAPH <http://example.org/my-graph> {
                <http://example.org/s> <http://example.org/p> <http://example.org/o> .
            }
        "#;
        let quads = parse_trig(input).unwrap();

        assert_eq!(quads.len(), 1);
        match quads[0].graph().unwrap() {
            GraphName::Iri(iri) => assert_eq!(iri.as_str(), "http://example.org/my-graph"),
            _ => panic!("Expected IRI graph name"),
        }
    }

    #[test]
    fn test_names_with_many_dots_are_parsed_in_linear_time() {
        let name = format!("a{}b", ".".repeat(1_000_000));
        let input = format!("@prefix e: <urn:e:> . GRAPH <urn:g> {{ e:{name} e:p _:x..y }}");
        let quads = parse_trig(&input).unwrap();
        assert_eq!(quads[0].subject().to_string(), format!("<urn:e:{name}>"));
    }
}
