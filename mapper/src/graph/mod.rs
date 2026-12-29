//! Graph Mapping Module
//!
//! Provides functionality for mapping RDF triples to `FalkorDB` graph structures.

mod cypher;
mod delete;
mod grouped;
mod schema;

pub use cypher::NAMED_STATEMENT_TYPE;
pub use cypher::{CypherGenerator, GraphBuilder};
pub use delete::{DeleteGenerator, DeleteOptions};
pub use grouped::GroupedQuery;
pub use schema::{
    escape_cypher_identifier, escape_cypher_literal, escape_cypher_string, is_reserved_property,
    literal_key, literal_match_condition, rdf_predicates, sanitize_identifier, uri_key, Edge,
    GraphElement, LiteralNode, NodeType, PropertyValue, ResourceNode, MAX_INDEXED_BYTES,
    MAX_NAME_BYTES, NODE_KEY,
};
