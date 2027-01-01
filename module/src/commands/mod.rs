//! Command handlers for the `FalkorSemantic` Redis module

mod changes;
mod indexes;
mod jsonld_contexts;
mod paths;
mod rdf_bulk_insert;
mod rdf_delete;
mod rdf_export;
mod rdf_graph;
mod rdf_infer;
mod rdf_insert;
mod rdf_namespaces;
mod rdf_parse;
mod rdf_query;
mod rdf_update;
mod rdf_validate;
mod remote;
mod scheduling;
mod service;
mod utils;

use valkey_module::{Context, ValkeyResult, ValkeyString};

pub use rdf_export::rdf_export;
pub use rdf_graph::rdf_graph_ro;
pub use rdf_namespaces::{rdf_namespaces, rdf_namespaces_ro};
pub use rdf_parse::rdf_parse;
pub use rdf_query::rdf_query;
pub use rdf_validate::rdf_validate;
pub use scheduling::stop_query_threads;
pub use utils::set_falkordb_version;

pub fn rdf_bulk_insert(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    utils::single_command(|| rdf_bulk_insert::rdf_bulk_insert(ctx, args))
}

pub fn rdf_delete(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    utils::single_command(|| rdf_delete::rdf_delete(ctx, args))
}

pub fn rdf_graph(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    utils::single_command(|| rdf_graph::rdf_graph(ctx, args))
}

pub fn rdf_infer(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    utils::single_command(|| rdf_infer::rdf_infer(ctx, args))
}

pub fn rdf_insert(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    utils::single_command(|| rdf_insert::rdf_insert(ctx, args))
}

pub fn rdf_update(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    utils::single_command(|| rdf_update::rdf_update(ctx, args))
}
