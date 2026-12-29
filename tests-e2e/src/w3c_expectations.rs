//! The W3C evaluation tests that do not pass today. They follow the rules of
//! `known_failures.rs`: a listed test that passes fails the run.
//!
//! After a change here, refresh `COMPLIANCE.md`:
//! `UPDATE_COMPLIANCE=1 ./scripts/run-e2e-tests.sh w3c/`

use falkorsemantic_e2e_tests::w3c::{Expectations, Failing, Unsupported};

pub const EXPECTATIONS: Expectations = Expectations {
    failing: &[Failing {
        reason: "the truth of texts with a language and of invalid booleans follows SPARQL 1.1",
        issues: &[275],
        cases: &["w3c/sparql12/expression/not-not"],
    }],
    // Only features that docs/reference/SPARQL.md or the README lists as not implemented.
    // A feature that gives a wrong answer belongs above, even if it is documented.
    unsupported: &[
        Unsupported {
            feature: "`SERVICE` with a variable (#58)",
            error: "SERVICE with a variable is not supported",
            cases: &["w3c/sparql11/service/service5"],
        },
        Unsupported {
            feature: "`CONSTRUCT` with `GROUP BY` (#220)",
            error: "parse error",
            cases: &["w3c/sparql11/bindings/values-construct-group-by"],
        },
        Unsupported {
            feature: "The alias of an aggregate in a later expression of `SELECT` (#276)",
            error: "an expression with a variable that is unbound",
            cases: &["w3c/sparql12/grouping/select-variable-reuse"],
        },
    ],
    skipped: &[(
        "w3c/sparql11/cast/cast-decimal",
        "The expected file writes stored numbers differently than the data: `0.0` for `0E1`",
    )],
};
