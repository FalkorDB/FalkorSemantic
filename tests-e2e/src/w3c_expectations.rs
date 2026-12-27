//! The W3C evaluation tests that do not pass today. They follow the rules of
//! `known_failures.rs`: a listed test that passes fails the run.
//!
//! After a change here, refresh `COMPLIANCE.md`:
//! `UPDATE_COMPLIANCE=1 ./scripts/run-e2e-tests.sh w3c/`

use falkorsemantic_e2e_tests::w3c::{Expectations, Failing, Unsupported};

pub const EXPECTATIONS: Expectations = Expectations {
    failing: &[
        Failing {
            reason: "`FROM` and `FROM NAMED` are ignored, so the query reads the stored graphs",
            issues: &[56],
            cases: &[
                "w3c/sparql10/dataset/dawg-dataset-01",
                "w3c/sparql10/dataset/dawg-dataset-02",
                "w3c/sparql10/dataset/dawg-dataset-03",
                "w3c/sparql10/dataset/dawg-dataset-04",
                "w3c/sparql10/dataset/dawg-dataset-05",
                "w3c/sparql10/dataset/dawg-dataset-06",
                "w3c/sparql10/dataset/dawg-dataset-07",
                "w3c/sparql10/dataset/dawg-dataset-08",
                "w3c/sparql10/dataset/dawg-dataset-11",
                "w3c/sparql10/dataset/dawg-dataset-12b",
                "w3c/sparql11/bindings/graph-from-named-1",
                "w3c/sparql11/bindings/graph-from-named-2",
                "w3c/sparql11/bindings/graph-from-named-3",
            ],
        },
        Failing {
            reason: "Property paths other than sequences and inverse paths match any path",
            issues: &[77],
            cases: &[
                "w3c/sparql11/property-path/nps_a",
                "w3c/sparql11/property-path/nps_a_inverse",
                "w3c/sparql11/property-path/nps_direct_and_inverse",
                "w3c/sparql11/property-path/nps_inverse",
                "w3c/sparql11/property-path/pp02",
                "w3c/sparql11/property-path/pp10",
                "w3c/sparql11/property-path/pp12",
                "w3c/sparql11/property-path/pp14",
                "w3c/sparql11/property-path/pp16",
                "w3c/sparql11/property-path/pp21",
                "w3c/sparql11/property-path/pp23",
                "w3c/sparql11/property-path/pp25",
                "w3c/sparql11/property-path/pp28a",
                "w3c/sparql11/property-path/pp30",
                "w3c/sparql11/property-path/pp32",
                "w3c/sparql11/property-path/pp33",
                "w3c/sparql11/property-path/pp34",
                "w3c/sparql11/property-path/pp35",
                "w3c/sparql11/property-path/pp36",
                "w3c/sparql11/property-path/pp37",
                "w3c/sparql11/property-path/zero_or_more_set_end",
                "w3c/sparql11/property-path/zero_or_more_set_start",
                "w3c/sparql11/property-path/zero_or_one_set_end",
                "w3c/sparql11/property-path/zero_or_one_set_start",
            ],
        },
        Failing {
            reason: "A simple collection in the default graph is stored only as an array",
            issues: &[215],
            cases: &[
                "w3c/sparql10/basic/list-2",
                "w3c/sparql10/basic/list-3",
                "w3c/sparql10/basic/list-4",
            ],
        },
        Failing {
            reason: "A cast to `xsd:integer` or `xsd:string` gives a wrong value",
            issues: &[217],
            cases: &[
                "w3c/sparql11/cast/cast-int",
                "w3c/sparql11/cast/cast-string",
            ],
        },
        Failing {
            reason: "`=` and `!=` are wrong for unknown datatypes and ill-typed numbers",
            issues: &[218],
            cases: &[
                "w3c/sparql10/open-world/open-eq-08",
                "w3c/sparql10/open-world/open-eq-10",
                "w3c/sparql10/open-world/open-eq-11",
                "w3c/sparql10/open-world/open-eq-12",
            ],
        },
        Failing {
            reason: "`IRI` ignores `BASE`, and `COALESCE()` is an error",
            issues: &[219],
            cases: &[
                "w3c/sparql11/functions/coalesce-empty",
                "w3c/sparql11/functions/iri01",
            ],
        },
        Failing {
            reason: "The parser rejects `TRUE` and `False`",
            issues: &[220],
            cases: &["w3c/sparql10/expr-builtin/case-insensitive-booleans"],
        },
    ],
    // Only features that docs/reference/SPARQL.md or the README lists as not implemented.
    // A feature that gives a wrong answer belongs above, even if it is documented.
    unsupported: &[
        Unsupported {
            feature: "`SERVICE` (#58)",
            error: "SERVICE clause not supported",
            cases: &[
                "w3c/sparql11/service/service1",
                "w3c/sparql11/service/service2",
                "w3c/sparql11/service/service3",
                "w3c/sparql11/service/service4a",
                "w3c/sparql11/service/service5",
                "w3c/sparql11/service/service6",
                "w3c/sparql11/service/service7",
            ],
        },
        Unsupported {
            feature: "`MD5` and the `SHA` functions (#221)",
            error: " is not supported",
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
            feature: "`NOW` and `TIMEZONE` (#221)",
            error: " is not supported",
            cases: &[
                "w3c/sparql11/functions/now01",
                "w3c/sparql11/functions/timezone",
            ],
        },
        Unsupported {
            feature: "`BNODE` (#221)",
            error: "BNODE is not supported",
            cases: &[
                "w3c/sparql11/functions/bnode01",
                "w3c/sparql11/functions/bnode02",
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
            feature: "`REPLACE` with captured groups (#221)",
            error: "REPLACE with a captured group is not supported",
            cases: &["w3c/sparql11/functions/replace03"],
        },
        Unsupported {
            feature: "The `q` flag of `REGEX` (#221)",
            error: "A regular expression flag other than a constant i, m, s or x is not supported",
            cases: &[
                "w3c/sparql10/regex/regex-no-metacharacters",
                "w3c/sparql10/regex/regex-no-metacharacters-case-insensitive",
            ],
        },
        Unsupported {
            feature: "`CONSTRUCT` with `FROM` (#56)",
            error: "not yet supported for CONSTRUCT",
            cases: &["w3c/sparql11/construct/constructwhere04"],
        },
        Unsupported {
            feature: "`CONSTRUCT` with `GROUP BY` (#220)",
            error: "parse error",
            cases: &["w3c/sparql11/bindings/values-construct-group-by"],
        },
    ],
    skipped: &[(
        "w3c/sparql11/cast/cast-decimal",
        "The expected file writes stored numbers differently than the data: `0.0` for `0E1`",
    )],
};
