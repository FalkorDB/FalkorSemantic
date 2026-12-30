//! Command handlers for the `FalkorSemantic` Redis module

mod indexes;
mod jsonld_contexts;
mod rdf_bulk_insert;
mod rdf_delete;
mod rdf_graph;
mod rdf_infer;
mod rdf_insert;
mod rdf_namespaces;
mod rdf_query;
mod rdf_update;
mod rdf_validate;
mod remote;
mod service;
mod utils;
pub use utils::set_falkordb_version;

pub use rdf_bulk_insert::rdf_bulk_insert;
pub use rdf_delete::rdf_delete;
pub use rdf_graph::rdf_graph;
pub use rdf_infer::rdf_infer;
pub use rdf_insert::rdf_insert;
pub use rdf_namespaces::rdf_namespaces;
pub use rdf_query::rdf_query;
pub use rdf_update::rdf_update;
pub use rdf_validate::rdf_validate;
