//! Live-test kit for `FalkorSemantic`.
//!
//! - [`server`] starts `FalkorDB` with the module under test.
//! - [`results`] decides whether two SPARQL results are the same.
//! - [`reference`] answers queries with Oxigraph, an independent SPARQL engine.
//! - [`suite`] runs cases against one server and applies the known-failure rule.
//!
//! The cases themselves live in `e2e.rs` and the modules it declares.

pub mod endpoints;
pub mod reference;
pub mod results;
pub mod server;
pub mod suite;
pub mod w3c;
