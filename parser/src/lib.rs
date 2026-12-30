//! `FalkorSemantic` Parser
//!
//! This crate provides parsing functionality for semantic data,
//! including core RDF data types (IRIs, literals, triples, etc.)
//! and parsers for RDF serialization formats (N-Triples, Turtle, etc.),
//! as well as SPARQL query parsing, result serialization, and RDF export.

#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]

mod base;
pub mod export;
pub mod formats;
pub mod rdf;
pub mod results;
pub mod shacl;
pub mod sparql;

// Re-export commonly used types
pub use formats::turtle::TurtleParser;
pub use sparql::{parse_sparql, Query, SparqlParser};

use thiserror::Error;

/// Parser error types
#[derive(Debug, Error)]
pub enum ParserError {
    #[error("Parse error: {0}")]
    ParseError(String),
    #[error("Invalid input: {0}")]
    InvalidInput(String),
}

/// Result type for parser operations
pub type Result<T> = std::result::Result<T, ParserError>;
