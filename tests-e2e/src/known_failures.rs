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
        case: "order_by_literal",
        issues: &[],
        reason: "ORDER BY on a literal variable sorts by stored node, not by value",
    },
    KnownFailure {
        case: "test_insert_turtle_escaped_local_name",
        issues: &[],
        reason: "the Turtle lexer rejects escaped characters in local names",
    },
    KnownFailure {
        case: "orphans_removes_a_subject_with_no_statement_left",
        issues: &[],
        reason: "ORPHANS keeps the node of a subject that had a literal or a type",
    },
    KnownFailure {
        case: "turtle_number_shorthand_keeps_its_lexical_form",
        issues: &[174],
        reason: "the Turtle lexer stores bare numbers by value: 01 becomes 1",
    },
    KnownFailure {
        case: "trig_default_graph_query_sees_only_the_default_graph",
        issues: &[177],
        reason: "named graphs are flattened into the default graph",
    },
    KnownFailure {
        case: "trig_graph_variable_binds_each_named_graph",
        issues: &[177, 122],
        reason: "named graphs are flattened into the default graph, and GRAPH is ignored",
    },
    KnownFailure {
        case: "trig_graph_iri_scopes_the_query",
        issues: &[177, 122],
        reason: "named graphs are flattened into the default graph, and GRAPH is ignored",
    },
    KnownFailure {
        case: "trig_absent_graph_is_empty",
        issues: &[177, 122],
        reason: "named graphs are flattened into the default graph, and GRAPH is ignored",
    },
    KnownFailure {
        case: "trig_delete_in_one_graph_keeps_the_other",
        issues: &[177, 122],
        reason: "named graphs are flattened into the default graph, and GRAPH is ignored",
    },
    KnownFailure {
        case: "nquads_insert_keeps_graphs_apart",
        issues: &[177, 122],
        reason: "N-Quads go through the N-Triples reader, which rejects the graph term",
    },
    KnownFailure {
        case: "nquads_bulk_insert_keeps_graphs_apart",
        issues: &[177, 122],
        reason: "N-Quads go through the N-Triples reader, which rejects the graph term",
    },
    KnownFailure {
        case: "atomic_insert_keeps_subjects_apart",
        issues: &[179],
        reason: "statements that share one query reuse its variables, so one is stored repeatedly",
    },
    KnownFailure {
        case: "atomic_insert_keeps_a_shared_target",
        issues: &[179],
        reason: "statements that share one query reuse its variables, so one is stored repeatedly",
    },
    KnownFailure {
        case: "bulk_turtle_batch_2_keeps_subjects_apart",
        issues: &[179],
        reason: "statements that share one query reuse its variables, so one is stored repeatedly",
    },
    KnownFailure {
        case: "bulk_ntriples_batch_2_keeps_subjects_apart",
        issues: &[179],
        reason: "statements that share one query reuse its variables, so one is stored repeatedly",
    },
    KnownFailure {
        case: "projected_decimal_keeps_its_datatype",
        issues: &[180],
        reason: "a projected scalar loses its datatype",
    },
    KnownFailure {
        case: "projected_boolean_keeps_its_datatype",
        issues: &[180],
        reason: "a projected scalar loses its datatype",
    },
];
