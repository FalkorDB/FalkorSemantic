//! Cases that give a wrong answer today.
//!
//! Their expected results state what RDF and SPARQL require. When a fix makes a
//! case pass, the suite fails until its entry here is removed. See "Live
//! behaviour gate" in `CONTRIBUTING.md`.

use falkorsemantic_e2e_tests::suite::KnownFailure;

pub const KNOWN_FAILURES: &[KnownFailure] = &[
    KnownFailure {
        case: "test_query_addition_filter",
        issues: &[],
        reason: "a variable bound to a literal reaches Cypher expressions as a node",
    },
    KnownFailure {
        case: "test_query_multiplication_filter",
        issues: &[],
        reason: "a variable bound to a literal reaches Cypher expressions as a node",
    },
    KnownFailure {
        case: "test_query_not_in_filter",
        issues: &[],
        reason: "a variable bound to a literal reaches Cypher expressions as a node",
    },
    KnownFailure {
        case: "test_query_bind_ucase",
        issues: &[],
        reason: "a variable bound to a literal reaches Cypher expressions as a node",
    },
    KnownFailure {
        case: "test_query_concat",
        issues: &[],
        reason: "a variable bound to a literal reaches Cypher expressions as a node",
    },
    KnownFailure {
        case: "test_query_replace",
        issues: &[],
        reason: "a variable bound to a literal reaches Cypher expressions as a node",
    },
    KnownFailure {
        case: "test_query_substr",
        issues: &[],
        reason: "a variable bound to a literal reaches Cypher expressions as a node",
    },
    KnownFailure {
        case: "test_query_filter_exists",
        issues: &[],
        reason: "FalkorDB rejects the generated `EXISTS { MATCH ... }`",
    },
    KnownFailure {
        case: "test_query_filter_not_exists",
        issues: &[],
        reason: "FalkorDB rejects the generated `EXISTS { MATCH ... }`",
    },
    KnownFailure {
        case: "orphans_removes_a_subject_with_no_statement_left",
        issues: &[],
        reason: "ORPHANS keeps the node of a subject that had a literal or a type",
    },
    KnownFailure {
        case: "trig_graph_variable_binds_each_named_graph",
        issues: &[122],
        reason: "GRAPH ?g queries the default graph and leaves ?g unbound",
    },
    KnownFailure {
        case: "trig_graph_iri_scopes_the_query",
        issues: &[122],
        reason: "GRAPH <iri> queries the default graph instead of the named graph",
    },
    KnownFailure {
        case: "trig_absent_graph_is_empty",
        issues: &[122],
        reason: "ASK with GRAPH <iri> matches the default graph even if the named graph is absent",
    },
    KnownFailure {
        case: "trig_delete_in_one_graph_keeps_the_other",
        issues: &[122],
        reason: "the post-delete GRAPH ?g query cannot see the statement in the other named graph",
    },
    KnownFailure {
        case: "nquads_insert_keeps_graphs_apart",
        issues: &[122],
        reason: "after N-Quads insertion, GRAPH ?g queries the default graph and leaves ?g unbound",
    },
    KnownFailure {
        case: "nquads_bulk_insert_keeps_graphs_apart",
        issues: &[122],
        reason: "after bulk insertion, GRAPH ?g queries the default graph and leaves ?g unbound",
    },
];
