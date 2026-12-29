//! The W3C evaluation tests that do not pass today. They follow the rules of
//! `known_failures.rs`: a listed test that passes fails the run.
//!
//! After a change here, refresh `COMPLIANCE.md`:
//! `UPDATE_COMPLIANCE=1 ./scripts/run-e2e-tests.sh w3c/`

use falkorsemantic_e2e_tests::w3c::{Expectations, Failing, Unsupported};

const DIRECTION_IN_DATA: &str =
    "The data has texts with a base direction, which is not supported (#275)";

pub const EXPECTATIONS: Expectations = Expectations {
    failing: &[
        Failing {
            reason: "values in triple terms are compared by their text",
            issues: &[275],
            cases: &[
                "w3c/sparql12/eval-triple-terms/op-2",
                "w3c/sparql12/eval-triple-terms/order-2",
            ],
        },
        Failing {
            reason: "the truth of texts with a language and of invalid booleans follows SPARQL 1.1",
            issues: &[275],
            cases: &["w3c/sparql12/expression/not-not"],
        },
    ],
    // Only features that docs/reference/SPARQL.md or the README lists as not implemented.
    // A feature that gives a wrong answer belongs above, even if it is documented.
    unsupported: &[
        Unsupported {
            feature: "`SERVICE` with a variable (#58)",
            error: "SERVICE with a variable is not supported",
            cases: &["w3c/sparql11/service/service5"],
        },
        Unsupported {
            feature: "`MD5` and the `SHA` functions (#221)",
            error: "The hash function ",
            cases: &[
                "w3c/sparql11/functions/md5-01",
                "w3c/sparql11/functions/md5-02",
                "w3c/sparql11/functions/sha1-01",
                "w3c/sparql11/functions/sha1-02",
                "w3c/sparql11/functions/sha256-01",
                "w3c/sparql11/functions/sha256-02",
                "w3c/sparql11/functions/sha384-01",
                "w3c/sparql11/functions/sha384-02",
                "w3c/sparql11/functions/sha512-01",
                "w3c/sparql11/functions/sha512-02",
            ],
        },
        Unsupported {
            feature: "`ENCODE_FOR_URI` (#221)",
            error: "ENCODE_FOR_URI is not supported",
            cases: &[
                "w3c/sparql11/functions/encode01",
                "w3c/sparql11/functions/encode01-non-bmp",
            ],
        },
        Unsupported {
            feature: "`CONSTRUCT` with `GROUP BY` (#220)",
            error: "parse error",
            cases: &["w3c/sparql11/bindings/values-construct-group-by"],
        },
        Unsupported {
            feature: "The base direction of texts (#275)",
            error: "The base direction of texts",
            cases: &[
                "w3c/sparql12/expression/triple-on-str-literals",
                "w3c/sparql12/lang-basedir/concat",
                "w3c/sparql12/lang-basedir/contains",
                "w3c/sparql12/lang-basedir/datatype",
                "w3c/sparql12/lang-basedir/langdir-literal",
            ],
        },
        Unsupported {
            feature: "`STRLANGDIR` (#275)",
            error: "STRLANGDIR is not supported",
            cases: &["w3c/sparql12/lang-basedir/strlangdir"],
        },
        Unsupported {
            feature: "The alias of an aggregate in a later expression of `SELECT` (#276)",
            error: "an expression with a variable that is unbound",
            cases: &["w3c/sparql12/grouping/select-variable-reuse"],
        },
    ],
    skipped: &[
        (
            "w3c/sparql11/cast/cast-decimal",
            "The expected file writes stored numbers differently than the data: `0.0` for `0E1`",
        ),
        ("w3c/sparql12/lang-basedir/haslang", DIRECTION_IN_DATA),
        ("w3c/sparql12/lang-basedir/haslangdir", DIRECTION_IN_DATA),
        ("w3c/sparql12/lang-basedir/lang", DIRECTION_IN_DATA),
        ("w3c/sparql12/lang-basedir/langdir", DIRECTION_IN_DATA),
    ],
};
