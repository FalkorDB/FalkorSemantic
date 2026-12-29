//! `FalkorSemantic` Mapper
//!
//! This crate provides mapping functionality for transforming semantic data
//! (RDF triples/quads) to `FalkorDB` graph structures (nodes, edges, Cypher).

#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]

pub mod graph;
pub mod query;

use thiserror::Error;

/// Mapper error types
#[derive(Debug, Error)]
pub enum MapperError {
    #[error("Mapping error: {0}")]
    MappingError(String),
    #[error("Invalid transformation: {0}")]
    InvalidTransformation(String),
    #[error(
        "ATOMIC insert is too large for one transaction ({lines} query lines, limit {limit}); \
         nothing was written. Split the input or omit ATOMIC"
    )]
    AtomicTooLarge { lines: usize, limit: usize },
    #[error(
        "RDF subject write is too large ({lines} query lines, limit {limit}); split the input or use a smaller bulk BATCH"
    )]
    SubjectTooLarge { lines: usize, limit: usize },
}

/// Result type for mapper operations
pub type Result<T> = std::result::Result<T, MapperError>;

/// Mapper for converting semantic data to graph structures
pub struct Mapper {
    cypher_gen: graph::CypherGenerator,
    delete_gen: graph::DeleteGenerator,
}

impl Mapper {
    /// Create a new mapper instance
    #[must_use]
    pub fn new() -> Self {
        Self {
            cypher_gen: graph::CypherGenerator::new(),
            delete_gen: graph::DeleteGenerator::new(),
        }
    }

    /// Create a mapper that maps a subject with more than `max` triples to several statements
    #[must_use]
    pub fn with_max_subject_triples(max: usize) -> Self {
        Self {
            cypher_gen: graph::CypherGenerator::new().with_max_subject_triples(max),
            delete_gen: graph::DeleteGenerator::new(),
        }
    }

    /// Create a mapper with custom delete options
    #[must_use]
    pub fn with_delete_options(options: graph::DeleteOptions) -> Self {
        Self {
            cypher_gen: graph::CypherGenerator::new(),
            delete_gen: graph::DeleteGenerator::with_options(options),
        }
    }

    /// Map a triple to Cypher statements
    pub fn map_triple(&self, triple: &falkorsemantic_parser::rdf::Triple) -> Result<Vec<String>> {
        self.cypher_gen.generate_triple(triple)
    }

    /// Map a quad to Cypher statements
    pub fn map_quad(&self, quad: &falkorsemantic_parser::rdf::Quad) -> Result<Vec<String>> {
        self.cypher_gen.generate_quad(quad)
    }

    /// Map multiple triples to Cypher statements
    pub fn map_triples(
        &self,
        triples: &[falkorsemantic_parser::rdf::Triple],
    ) -> Result<Vec<String>> {
        self.cypher_gen.generate_batch(triples)
    }

    /// Map triples, keeping as triples every RDF list that reaches one of the `keep` blank nodes
    /// (`_:label`), for nodes that statements outside these triples also use.
    pub fn map_triples_keeping_lists(
        &self,
        triples: &[falkorsemantic_parser::rdf::Triple],
        keep: &std::collections::HashSet<String>,
    ) -> Result<Vec<String>> {
        self.cypher_gen.generate_batch_keeping_lists(triples, keep)
    }

    /// Map triples and quads of named graphs to few queries, see
    /// [`graph::CypherGenerator::generate_grouped`]
    #[must_use]
    pub fn map_grouped<'a>(
        &self,
        triples: &[falkorsemantic_parser::rdf::Triple],
        keep: &std::collections::HashSet<String>,
        named: impl IntoIterator<Item = &'a falkorsemantic_parser::rdf::Quad>,
    ) -> Option<Vec<graph::GroupedQuery>> {
        self.cypher_gen.generate_grouped(triples, keep, named)
    }

    /// Join mapped statements into one query that runs as a single transaction
    pub fn compose_atomic(&self, statements: &[String]) -> Result<String> {
        self.cypher_gen.compose_atomic(statements)
    }

    /// Generate DELETE Cypher for a specific triple
    pub fn delete_triple(
        &self,
        triple: &falkorsemantic_parser::rdf::Triple,
    ) -> Result<Vec<String>> {
        self.delete_gen.generate_delete_triple(triple)
    }

    /// Generate DELETE Cypher for a triple pattern
    pub fn delete_pattern(
        &self,
        pattern: &falkorsemantic_parser::rdf::TriplePattern,
        graph_scope: falkorsemantic_parser::rdf::GraphScope,
    ) -> Result<Vec<String>> {
        self.delete_gen
            .generate_delete_pattern(pattern, graph_scope)
    }

    /// Generate DELETE Cypher for a quad pattern
    pub fn delete_quad_pattern(
        &self,
        pattern: &falkorsemantic_parser::rdf::QuadPattern,
    ) -> Result<Vec<String>> {
        self.delete_gen.generate_delete_quad_pattern(pattern)
    }

    /// Generate DELETE Cypher for multiple patterns
    pub fn delete_patterns(
        &self,
        patterns: &[falkorsemantic_parser::rdf::TriplePattern],
        graph_scope: falkorsemantic_parser::rdf::GraphScope,
    ) -> Result<Vec<String>> {
        self.delete_gen.generate_batch_delete(patterns, graph_scope)
    }

    /// Get a reference to the Cypher generator for advanced usage
    #[must_use]
    pub const fn cypher_generator(&self) -> &graph::CypherGenerator {
        &self.cypher_gen
    }

    /// Get a reference to the delete generator for advanced usage
    #[must_use]
    pub const fn delete_generator(&self) -> &graph::DeleteGenerator {
        &self.delete_gen
    }

    /// Get a mutable reference to the delete generator
    pub fn delete_generator_mut(&mut self) -> &mut graph::DeleteGenerator {
        &mut self.delete_gen
    }
}

impl Default for Mapper {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use falkorsemantic_parser::rdf::{GraphScope, Iri, Literal, Triple, TriplePattern};

    fn test_iri(s: &str) -> Iri {
        Iri::new(s).unwrap()
    }

    #[test]
    fn test_mapper_creation() {
        let _mapper = Mapper::new();
    }

    #[test]
    fn test_mapper_triple() {
        let mapper = Mapper::new();
        let triple = Triple::new(
            test_iri("http://example.org/s"),
            test_iri("http://example.org/p"),
            Literal::new("value"),
        );
        let result = mapper.map_triple(&triple);
        assert!(result.is_ok());
        assert!(!result.unwrap().is_empty());
    }

    #[test]
    fn test_mapper_delete_triple() {
        let mapper = Mapper::new();
        let triple = Triple::new(
            test_iri("http://example.org/s"),
            test_iri("http://example.org/p"),
            Literal::new("42"),
        );
        let result = mapper.delete_triple(&triple);
        assert!(result.is_ok());
        let statements = result.unwrap();
        assert!(!statements.is_empty());
        assert!(statements[0].contains("DELETE"));
        assert!(statements[0].contains("o.value = '42' AND o.datatype = 'http://www.w3.org/2001/XMLSchema#string' AND o.language IS NULL"));
        let typed = Triple::new(
            test_iri("http://example.org/s"),
            test_iri("http://example.org/p"),
            Literal::with_datatype("42", test_iri("http://www.w3.org/2001/XMLSchema#integer")),
        );
        let pattern = TriplePattern::from_triple(&typed);
        let statements = mapper
            .delete_pattern(&pattern, GraphScope::Default)
            .unwrap();
        assert!(statements[0].contains("o.value = '42' AND o.datatype = 'http://www.w3.org/2001/XMLSchema#integer' AND o.language IS NULL"));
    }

    #[test]
    fn test_mapper_delete_pattern() {
        let mapper = Mapper::new();
        let pattern = TriplePattern::with_subject(test_iri("http://example.org/s"));
        let result = mapper.delete_pattern(&pattern, GraphScope::Default);
        assert!(result.is_ok());
        let statements = result.unwrap();
        assert!(statements[0].contains("MATCH"));
        assert!(statements[0].contains("DELETE"));
    }

    #[test]
    fn test_mapper_with_delete_options() {
        let mapper = Mapper::with_delete_options(graph::DeleteOptions::new().with_cascade_all());
        let pattern = TriplePattern::with_subject(test_iri("http://example.org/s"));
        let result = mapper.delete_pattern(&pattern, GraphScope::Default);
        assert!(result.is_ok());
        let statements = result.unwrap();
        // Should include cleanup queries
        assert!(statements.len() >= 2);
    }

    #[test]
    fn test_rdf_collection_end_to_end() {
        use falkorsemantic_parser::formats::turtle::TurtleParser;

        let mapper = Mapper::new();

        // Parse Turtle with RDF collection
        let turtle_input = r#"
            @prefix ex: <http://example.org/> .
            @prefix foaf: <http://xmlns.com/foaf/0.1/> .
            
            ex:alice a foaf:Person ;
                     foaf:name "Alice" ;
                     ex:favoriteCourses (
                         "Databases"
                         "AI"
                         "DistributedSystems"
                     ) .
        "#;

        let mut parser = TurtleParser::new();
        let triples = parser.parse(turtle_input).expect("Failed to parse Turtle");

        // Map to Cypher
        let statements = mapper.map_triples(&triples).expect("Failed to map triples");

        // Verify: should generate statements with array property
        assert!(!statements.is_empty(), "Should generate statements");

        let combined = statements.join("\n");

        // Check that alice is created
        assert!(
            combined.contains("alice") || combined.contains("example.org/alice"),
            "Should contain alice"
        );

        // Check that Person type is assigned
        assert!(combined.contains("Person"), "Should contain Person type");

        // Check that name is assigned
        assert!(
            combined.contains("name") && combined.contains("Alice"),
            "Should contain name property"
        );

        // Check that favoriteCourses is stored as array
        assert!(
            combined.contains("favoriteCourses"),
            "Should contain favoriteCourses property"
        );

        // Check that all course values appear in order
        assert!(
            combined.contains("Databases"),
            "Should contain 'Databases': {}",
            combined
        );
        assert!(combined.contains("AI"), "Should contain 'AI': {}", combined);
        assert!(
            combined.contains("DistributedSystems"),
            "Should contain 'DistributedSystems': {}",
            combined
        );

        let pos_db = combined.find("Databases").expect("Databases not found");
        let pos_ai = combined.find("AI").expect("AI not found");
        let pos_ds = combined
            .find("DistributedSystems")
            .expect("DistributedSystems not found");
        assert!(
            pos_db < pos_ai && pos_ai < pos_ds,
            "Course values should appear in order: Databases, AI, DistributedSystems"
        );

        // The statements of the list are stored next to the array.
        assert_eq!(combined.matches("22-rdf-syntax-ns#first'").count(), 3);
        assert_eq!(combined.matches("22-rdf-syntax-ns#rest'").count(), 3);
    }

    #[test]
    fn test_rdf_collection_with_iris() {
        use falkorsemantic_parser::formats::turtle::TurtleParser;

        let mapper = Mapper::new();

        // Parse Turtle with RDF collection of IRIs
        let turtle_input = r#"
            @prefix ex: <http://example.org/> .
            
            ex:alice ex:knows (ex:bob ex:charlie ex:david) .
        "#;

        let mut parser = TurtleParser::new();
        let triples = parser.parse(turtle_input).expect("Failed to parse Turtle");

        // Map to Cypher
        let statements = mapper.map_triples(&triples).expect("Failed to map triples");

        // Verify: should generate statements with array property of IRIs
        assert!(!statements.is_empty(), "Should generate statements");

        let combined = statements.join("\n");

        // Check that knows is stored as array
        assert!(combined.contains("knows"), "Should contain knows property");

        // Check that all expected IRIs are present in the correct order
        assert!(
            combined.contains("http://example.org/bob"),
            "Should contain bob IRI: {}",
            combined
        );
        assert!(
            combined.contains("http://example.org/charlie"),
            "Should contain charlie IRI: {}",
            combined
        );
        assert!(
            combined.contains("http://example.org/david"),
            "Should contain david IRI: {}",
            combined
        );

        // Ensure the IRIs appear in the correct order
        let bob_pos = combined
            .find("http://example.org/bob")
            .expect("bob IRI not found");
        let charlie_pos = combined
            .find("http://example.org/charlie")
            .expect("charlie IRI not found");
        let david_pos = combined
            .find("http://example.org/david")
            .expect("david IRI not found");
        assert!(
            bob_pos < charlie_pos && charlie_pos < david_pos,
            "IRIs should appear in order [bob, charlie, david]: {}",
            combined
        );
    }
}
