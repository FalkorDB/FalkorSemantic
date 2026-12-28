//! N-Triples Parser
//!
//! Parser for the N-Triples RDF format. `oxttl` reads the grammar.

use super::common::{check_term_depth, prefixed, Converter, ParseErrorInfo};
use crate::rdf::Triple;

/// N-Triples format parser
#[derive(Debug, Default)]
pub struct NTriplesReader {
    /// Blank node prefix for scoping
    blank_node_prefix: Option<String>,
}

impl NTriplesReader {
    /// Create a new N-Triples reader
    #[must_use]
    pub const fn new() -> Self {
        Self {
            blank_node_prefix: None,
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

    /// Parse all triples from a string into a vector
    ///
    /// Returns an error on the first parse failure.
    pub fn parse_all_str(&self, input: &str) -> Result<Vec<Triple>, ParseErrorInfo> {
        check_term_depth(input)?;
        let converter = Converter::new(input, prefixed(self.blank_node_prefix.as_deref()));
        oxttl::NTriplesParser::new()
            .for_slice(input)
            .map(|triple| {
                let triple = triple.map_err(|e| ParseErrorInfo::new(e.to_string()))?;
                Ok(converter.triple(triple)?)
            })
            .collect()
    }
}

/// Parse N-Triples from a string
///
/// Convenience function for simple parsing.
pub fn parse_ntriples(input: &str) -> Result<Vec<Triple>, ParseErrorInfo> {
    NTriplesReader::new().parse_all_str(input)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn test_parse_simple_triple() {
        let input = r#"<http://example.org/subject> <http://example.org/predicate> <http://example.org/object> ."#;
        let triples = parse_ntriples(input).unwrap();

        assert_eq!(triples.len(), 1);
        let triple = &triples[0];

        assert!(triple.subject.is_iri());
        assert_eq!(
            triple.subject.as_iri().unwrap().as_str(),
            "http://example.org/subject"
        );
        assert_eq!(triple.predicate.as_str(), "http://example.org/predicate");
        assert!(triple.object.is_iri());
    }

    #[test]
    fn test_parse_literal_object() {
        let input = r#"<http://example.org/s> <http://example.org/p> "hello world" ."#;
        let triples = parse_ntriples(input).unwrap();

        assert_eq!(triples.len(), 1);
        let triple = &triples[0];

        assert!(triple.object.is_literal());
        let lit = triple.object.as_literal().unwrap();
        assert_eq!(lit.value(), "hello world");
    }

    #[test]
    fn test_parse_typed_literal() {
        let input = r#"<http://example.org/s> <http://example.org/p> "42"^^<http://www.w3.org/2001/XMLSchema#integer> ."#;
        let triples = parse_ntriples(input).unwrap();

        assert_eq!(triples.len(), 1);
        let lit = triples[0].object.as_literal().unwrap();
        assert_eq!(lit.value(), "42");
        assert_eq!(
            lit.datatype().as_str(),
            "http://www.w3.org/2001/XMLSchema#integer"
        );
    }

    #[test]
    fn test_parse_language_tagged_literal() {
        let input = r#"<http://example.org/s> <http://example.org/p> "bonjour"@fr ."#;
        let triples = parse_ntriples(input).unwrap();

        assert_eq!(triples.len(), 1);
        let lit = triples[0].object.as_literal().unwrap();
        assert_eq!(lit.value(), "bonjour");
        assert_eq!(lit.language(), Some("fr"));
    }

    #[test]
    fn test_parse_blank_node() {
        let input = r#"_:b1 <http://example.org/p> _:b2 ."#;
        let triples = parse_ntriples(input).unwrap();

        assert_eq!(triples.len(), 1);
        assert!(triples[0].subject.is_blank_node());
        assert!(triples[0].object.is_blank_node());
    }

    #[test]
    fn test_parse_multiple_triples() {
        let input = r#"<http://example.org/s1> <http://example.org/p> <http://example.org/o1> .
<http://example.org/s2> <http://example.org/p> <http://example.org/o2> .
<http://example.org/s3> <http://example.org/p> "value" ."#;

        let triples = parse_ntriples(input).unwrap();
        assert_eq!(triples.len(), 3);
    }

    #[test]
    fn test_parse_empty_input() {
        let input = "";
        let triples = parse_ntriples(input).unwrap();
        assert!(triples.is_empty());
    }

    #[test]
    fn test_parse_comments() {
        let input = r#"# This is a comment
<http://example.org/s> <http://example.org/p> <http://example.org/o> .
# Another comment"#;

        let triples = parse_ntriples(input).unwrap();
        assert_eq!(triples.len(), 1);
    }

    #[test]
    fn test_parse_escaped_string() {
        let input = r#"<http://example.org/s> <http://example.org/p> "line1\nline2\ttab" ."#;
        let triples = parse_ntriples(input).unwrap();

        let lit = triples[0].object.as_literal().unwrap();
        assert_eq!(lit.value(), "line1\nline2\ttab");
    }

    #[test]
    fn test_blank_node_prefix() {
        let input = r#"_:node1 <http://example.org/p> _:node2 ."#;

        let reader = NTriplesReader::new().with_blank_node_prefix("doc1");
        let triples = reader.parse_all_str(input).unwrap();

        let subject_bn = triples[0].subject.as_blank_node().unwrap();
        assert!(subject_bn.label().starts_with("doc1_"));
    }

    #[test]
    fn test_parse_error() {
        let input = r#"<http://example.org/s> <http://example.org/p> "unclosed string ."#;
        let result = parse_ntriples(input);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_unicode() {
        let input = r#"<http://example.org/s> <http://example.org/p> "日本語テスト" ."#;
        let triples = parse_ntriples(input).unwrap();

        let lit = triples[0].object.as_literal().unwrap();
        assert_eq!(lit.value(), "日本語テスト");
    }

    #[test]
    fn test_real_world_example() {
        let input = r#"<http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/1999/02/22-rdf-syntax-ns#Property> .
<http://www.w3.org/1999/02/22-rdf-syntax-ns#subject> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/1999/02/22-rdf-syntax-ns#Property> .
<http://www.w3.org/1999/02/22-rdf-syntax-ns#predicate> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/1999/02/22-rdf-syntax-ns#Property> .
<http://www.w3.org/1999/02/22-rdf-syntax-ns#object> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/1999/02/22-rdf-syntax-ns#Property> ."#;

        let triples = parse_ntriples(input).unwrap();
        assert_eq!(triples.len(), 4);

        // All subjects should be rdf namespace IRIs
        for triple in &triples {
            let subject_iri = triple.subject.as_iri().unwrap();
            assert!(subject_iri
                .as_str()
                .starts_with("http://www.w3.org/1999/02/22-rdf-syntax-ns#"));
        }
    }

    #[test]
    fn test_blank_node_labels_can_have_dots() {
        for (input, label) in [
            ("_:x..y <urn:p> <urn:o> .", "x..y"),
            ("<urn:s> <urn:p> _:x..y.", "x..y"),
            ("<urn:s> <urn:p> _:x.", "x"),
        ] {
            let triples = parse_ntriples(input).unwrap();
            let triple = triples[0].to_string();
            assert!(
                triple.contains(&format!("_:{label} ")) || triple.ends_with(&format!("_:{label}")),
                "{triple}"
            );
        }
    }
}
