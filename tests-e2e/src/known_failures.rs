//! Cases that give a wrong answer today.
//!
//! Their expected results state what RDF and SPARQL require. When a fix makes a
//! case pass, the suite fails until its entry here is removed. See "Live
//! behaviour gate" in `CONTRIBUTING.md`.

use falkorsemantic_e2e_tests::suite::KnownFailure;

pub const KNOWN_FAILURES: &[KnownFailure] = &[
    KnownFailure {
        case: "orphans_removes_a_subject_with_no_statement_left",
        issues: &[],
        reason: "ORPHANS keeps the node of a subject that had a literal or a type",
    },
    KnownFailure {
        case: "oxigraph_agrees_on_collections",
        issues: &[215],
        reason: "a simple collection in the default graph is stored only as an array",
    },
    KnownFailure {
        case: "oxigraph_agrees_on_alternative_paths",
        issues: &[77],
        reason: "a property path matches any path between two nodes",
    },
    KnownFailure {
        case: "oxigraph_agrees_on_repeated_paths",
        issues: &[77],
        reason: "a property path matches any path between two nodes",
    },
];
