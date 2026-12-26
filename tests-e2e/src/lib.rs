//! Live-test kit for `FalkorSemantic`.
//!
//! - [`server`] starts `FalkorDB` with the module under test.
//! - [`results`] decides whether two SPARQL results are the same.
//! - [`suite`] runs cases against one server and applies the known-failure rule.
//!
//! The cases themselves live in `e2e.rs` and `round_trip.rs`.

pub mod results;
pub mod server;
pub mod suite;
