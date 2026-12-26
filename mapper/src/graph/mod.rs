//! Graph Mapping Module
//!
//! Provides functionality for mapping RDF triples to `FalkorDB` graph structures.

mod cypher;
mod delete;
mod schema;

pub(crate) use cypher::NAMED_STATEMENT_TYPE;
pub use cypher::{CypherGenerator, GraphBuilder};
pub use delete::{DeleteGenerator, DeleteOptions};
pub use schema::{
    escape_cypher_identifier, escape_cypher_literal, escape_cypher_string, is_reserved_property,
    literal_match_condition, rdf_predicates, sanitize_identifier, Edge, GraphElement, LiteralNode,
    NodeType, PropertyValue, ResourceNode,
};
