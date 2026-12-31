//! SPARQL Parser Module
//!
//! This module provides SPARQL query parsing using the spargebra crate,
//! with AST wrapper types for internal use.
//!
//! # Supported Query Types
//!
//! - SELECT queries
//! - CONSTRUCT queries
//! - ASK queries
//! - DESCRIBE queries
//!
//! `SparqlParser::parse_update` reads SPARQL Update requests.
//!
//! # Example
//!
//! ```
//! use falkorsemantic_parser::sparql::{SparqlParser, Query};
//!
//! let parser = SparqlParser::new();
//!
//! // Parse a SELECT query
//! let query = parser.parse("SELECT ?s ?p ?o WHERE { ?s ?p ?o }").unwrap();
//! assert!(query.is_select());
//!
//! // Parse with a base IRI
//! let query = parser.parse_with_base(
//!     "SELECT * WHERE { <subject> ?p ?o }",
//!     "http://example.org/"
//! ).unwrap();
//! ```

mod ast;
mod booleans;
mod correlated;
mod error;
mod limits;
mod parser;
mod prefixes;
mod service;
mod text_calls;
mod triple_terms;
mod update;
mod validation;

pub use ast::{
    AskQuery, ConstructQuery, DescribeQuery, Expression, GraphPattern, LiteralPattern, NamedNode,
    OrderCondition, Query, QueryDataset, SelectQuery, TermPattern, TriplePattern, Variable,
};
pub use error::{SparqlError, SparqlErrorKind, SparqlResult};
pub use limits::{is_within_limits, MAX_DEPTH};
pub use parser::{parse_sparql, parse_sparql_with_base, QueryType, SparqlParser};
pub use prefixes::PrefixMap;
pub use service::{
    has_load, has_service, ServiceCall, ServiceResults, MAX_SERVICES, MAX_SERVICE_CELLS,
    MAX_SERVICE_ROWS,
};
pub use text_calls::{has_random_value, TextCall, MAX_CALL_TEXTS, TEXT_OF_CALL, VALUE_OF_CALL};
pub use update::{QuadTemplate, UpdateOperation, UpdateTarget};
pub use validation::{QueryValidator, ValidationError};
