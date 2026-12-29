//! RDF Data Model
//!
//! This module provides core RDF data types including IRIs, literals,
//! blank nodes, triples, quads, and namespace management.

mod blank_node;
mod iri;
mod literal;
mod namespace;
pub mod serializer;
mod skolem;
mod triple;

pub use blank_node::{BlankNode, BlankNodeScope};
pub use iri::Iri;
pub use literal::{
    language_datatype, language_tag_of, split_language_tag, xsd, Literal, RDF_DIR_LANG_STRING,
    RDF_LANG_STRING,
};
pub use namespace::{well_known, NamespaceRegistry, PrefixedName};
pub use serializer::{
    GraphSerializer, JsonLdSerializer, NQuadsSerializer, NTriplesSerializer, QuadSerializer,
    SerializerError, SerializerResult, TriGSerializer, TripleSerializer, TurtleSerializer,
};
pub use skolem::Skolemizer;
pub use triple::{
    GraphName, GraphScope, Object, Predicate, Quad, QuadPattern, Subject, Triple, TriplePattern,
    MAX_TERM_DEPTH,
};
