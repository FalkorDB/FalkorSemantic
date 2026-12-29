//! Compliance Report Generation
//!
//! `COMPLIANCE.md` is the output of [`generate_markdown_report`]. The live suite fails if
//! the file does not match.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::{ComplianceReport, GapSeverity, Outcome, TestResult};

/// Commit of <https://github.com/w3c/rdf-tests> that the files in `w3c` come from
pub const W3C_REVISION: &str = "d50a26826f57e04c356d5c30f47fc03125d2a370";

const HEADER: &str = "\
# Compliance Report

<!-- Generated. To refresh it, see \"Refreshing this report\" below. -->

A SPARQL query can be accepted by the parser and still fail or give a wrong answer, so
syntax and execution are reported separately.

- **Passed**: ran and gave the right answer.
- **Failed**: ran and gave a wrong answer, or an error on a feature the project claims.
- **Unsupported**: needs a feature that the project documents as not implemented.
- **Skipped**: not run.
- **Passed %**: passed tests as a percentage of passed, failed and unsupported ones
  together. A dash means that nothing was executed.
";

const SYNTAX: &str = "\
## Syntax

These are the project's own short parser cases. They are not a W3C test suite, and passing
them does not mean that a query can be executed. All 993 W3C tests
for Turtle, TriG, N-Triples, N-Quads and RDF/XML run as unit tests and pass. Of the 468 W3C tests
that convert JSON-LD 1.1 to RDF, 440 pass. `tests-compliance/tests/jsonld11.rs` lists the others with
the reasons. Of the 269 W3C tests that RDF 1.2 adds to the formats, 268 pass; the other one is in
`tests-compliance/tests/rdf12.rs`. All 170 tests of RDFa 1.1 in HTML5 and all 98 W3C tests of SHACL
Core pass, too.
";

const QUERY_FORMS: &str = "\
### Accepted by the parser is not the same as executed

| Feature | Parser | Execution |
|---------|--------|-----------|
| `SELECT`, `ASK` | Accepted | Executed |
| `CONSTRUCT` | Accepted without `GROUP BY` | Executed |
| `DESCRIBE` | Accepted | Executed. The W3C evaluation tests do not cover it |
| `SERVICE` | Accepted | Executed for the endpoints that the server allows. An error with a variable or in `EXISTS` |
| `GRAPH` | Accepted | Executed on the stored named graphs |
| `FROM`, `FROM NAMED` | Accepted | Executed on the stored named graphs of the queried key |
| Property paths | Accepted | Executed. The `*`, `+` and `?` paths of a query can connect at most 1,000,000 pairs of nodes |
| SPARQL Update | Accepted | Executed by `RDF.UPDATE`. `LOAD` gets the documents that the server allows |
";

const REFRESH: &str = "\
## Refreshing this report

```bash
# Run the W3C evaluation tests, or one of them (requires Docker)
./scripts/run-e2e-tests.sh w3c/
./scripts/run-e2e-tests.sh w3c/sparql11/bind/bind01

# Run them all and write this file
UPDATE_COMPLIANCE=1 ./scripts/run-e2e-tests.sh w3c/
```

Every pull request runs the evaluation tests against its own build. The run fails if a case
that passed before now fails, if a case listed as failing or unsupported now passes, or if
this file does not match the results. The expected failures are in
`tests-e2e/src/w3c_expectations.rs`.
";

/// Generate `COMPLIANCE.md`: the syntax suites, and the execution of the W3C evaluation
/// tests, whose names are `version/area/test`
#[must_use]
pub fn generate_markdown_report(
    syntax: &[ComplianceReport],
    execution: &ComplianceReport,
) -> String {
    let mut md = format!("{HEADER}\n{SYNTAX}\n");
    table_header(&mut md, "Cases");
    for report in syntax {
        table_row(&mut md, report);
    }
    for report in syntax {
        reasons(&mut md, report, Outcome::Failed, "failed");
        gaps(&mut md, report);
    }

    let _ = write!(
        md,
        "\n## SPARQL query execution\n\n\
         These are official W3C SPARQL 1.0, 1.1 and 1.2 query and update evaluation tests, unmodified, from\n\
         [w3c/rdf-tests](https://github.com/w3c/rdf-tests/tree/{W3C_REVISION}/sparql)\n\
         at revision `{W3C_REVISION}`.\n\
         They run against the module loaded in FalkorDB.\n\n"
    );
    let mut areas: BTreeMap<&str, ComplianceReport> = BTreeMap::new();
    for result in &execution.results {
        let area = result.name.rsplit_once('/').map_or("", |(area, _)| area);
        areas
            .entry(area)
            .or_insert_with(|| ComplianceReport::new(area))
            .add_result(result.clone());
    }
    table_header(&mut md, "Area");
    for report in areas.values() {
        table_row(&mut md, report);
    }
    let mut total = ComplianceReport::new("**All**");
    total.results.clone_from(&execution.results);
    table_row(&mut md, &total);
    md.push_str(SUBSET);
    let _ = write!(md, "\n{QUERY_FORMS}");
    reasons(&mut md, execution, Outcome::Failed, "failed");
    reasons(&mut md, execution, Outcome::Unsupported, "unsupported");
    reasons(&mut md, execution, Outcome::Skipped, "skipped");
    let _ = write!(md, "\n{REFRESH}");
    md
}

const SUBSET: &str = "
The subset is every area of the W3C query and update evaluation tests except:

- `entailment`, which needs queries that infer. `RDF.INFER` stores the results of some rules instead.
- `csv-tsv-res` and `json-res`, which test result formats and not evaluation.

No test was left out because it fails. Computed numbers are compared by value, because SPARQL
does not say how to write them and the W3C files use several forms. All other terms must
match exactly.
";

fn table_header(md: &mut String, first: &str) {
    let _ = write!(
        md,
        "| {first} | Passed | Failed | Unsupported | Skipped | Passed % |\n\
         |---|---|---|---|---|---|\n"
    );
}

fn table_row(md: &mut String, report: &ComplianceReport) {
    // Cut, not rounded, so that only a full pass shows 100%.
    let percentage = report.passed_percentage().map_or_else(
        || "–".to_string(),
        |percentage| format!("{:.1}%", (percentage * 10.0).floor() / 10.0),
    );
    let _ = writeln!(
        md,
        "| {} | {} | {} | {} | {} | {percentage} |",
        report.suite_name,
        report.count(Outcome::Passed),
        report.count(Outcome::Failed),
        report.count(Outcome::Unsupported),
        report.count(Outcome::Skipped),
    );
}

/// List the tests with this outcome under the reason they share
fn reasons(md: &mut String, report: &ComplianceReport, outcome: Outcome, title: &str) {
    let mut by_reason: Vec<(&str, Vec<&TestResult>)> = Vec::new();
    for result in report.results.iter().filter(|r| r.outcome == outcome) {
        let reason = result.error.as_deref().unwrap_or("Unknown error");
        match by_reason.iter_mut().find(|(known, _)| *known == reason) {
            Some((_, results)) => results.push(result),
            None => by_reason.push((reason, vec![result])),
        }
    }
    if by_reason.is_empty() {
        return;
    }
    let _ = writeln!(md, "\n### {}: {title}\n", report.suite_name);
    for (reason, results) in by_reason {
        let names: Vec<_> = results.iter().map(|r| format!("`{}`", r.name)).collect();
        let _ = writeln!(md, "- {reason} ({}): {}", results.len(), names.join(", "));
    }
}

fn gaps(md: &mut String, report: &ComplianceReport) {
    if report.gaps.is_empty() {
        return;
    }
    let _ = writeln!(md, "\n### {}: known gaps\n", report.suite_name);
    for gap in &report.gaps {
        let severity = match gap.severity {
            GapSeverity::Low => "low",
            GapSeverity::Medium => "medium",
            GapSeverity::High => "high",
        };
        let spec = gap.spec_reference.as_ref();
        let spec = spec.map_or_else(String::new, |spec| format!(" ({spec})"));
        let _ = writeln!(
            md,
            "- {}, {severity} severity: {}{spec}",
            gap.feature, gap.reason
        );
    }
}

/// Generate a JSON compliance report
#[must_use]
pub fn generate_json_report(reports: &[ComplianceReport]) -> String {
    use serde_json::{json, Value};

    let suites: Vec<Value> = reports
        .iter()
        .map(|r| {
            json!({
                "name": r.suite_name,
                "total": r.results.len(),
                "passed": r.count(Outcome::Passed),
                "failed": r.count(Outcome::Failed),
                "unsupported": r.count(Outcome::Unsupported),
                "skipped": r.count(Outcome::Skipped),
                "passed_percentage": r.passed_percentage(),
                "failed_tests": r.results.iter()
                    .filter(|t| t.outcome == Outcome::Failed)
                    .map(|t| json!({
                        "name": t.name,
                        "error": t.error
                    }))
                    .collect::<Vec<_>>(),
                "gaps": r.gaps.iter().map(|g| json!({
                    "feature": g.feature,
                    "reason": g.reason,
                    "severity": format!("{:?}", g.severity),
                    "spec_reference": g.spec_reference
                })).collect::<Vec<_>>()
            })
        })
        .collect();

    let report = json!({
        "version": "2.0",
        "suites": suites
    });

    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string())
}

/// Run every syntax suite
#[must_use]
pub fn syntax_reports() -> Vec<ComplianceReport> {
    vec![
        crate::rdf::run_turtle_tests(),
        crate::rdf::run_ntriples_tests(),
        crate::rdf::run_nquads_tests(),
        crate::sparql::run_sparql_syntax_tests(),
        crate::sparql::run_sparql_update_tests(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TestType;

    fn execution(outcomes: &[Outcome]) -> ComplianceReport {
        let mut report = ComplianceReport::new("W3C");
        for (i, &outcome) in outcomes.iter().enumerate() {
            report.add_not_passed(format!("v/area/t{i}"), TestType::QueryEval, outcome, "why");
        }
        report
    }

    #[test]
    fn only_passed_tests_count_as_passed() {
        use Outcome::{Failed, Passed, Skipped, Unsupported};
        let report = execution(&[Passed, Failed, Unsupported, Unsupported, Skipped]);
        assert_eq!(report.passed_percentage(), Some(25.0));
        let markdown = generate_markdown_report(&[], &report);
        assert!(
            markdown.contains("| v/area | 1 | 1 | 2 | 1 | 25.0% |"),
            "{markdown}"
        );
        assert!(
            markdown.contains("- why (2): `v/area/t2`, `v/area/t3`"),
            "{markdown}"
        );
        assert_eq!(execution(&[Unsupported, Skipped]).passed_percentage(), None);
    }

    #[test]
    fn a_percentage_is_not_rounded_up_to_a_full_pass() {
        let mut outcomes = vec![Outcome::Passed; 2999];
        outcomes.push(Outcome::Failed);
        let markdown = generate_markdown_report(&[], &execution(&outcomes));
        assert!(markdown.contains("| 99.9% |"), "{markdown}");
    }

    #[test]
    fn reports_every_syntax_suite() {
        let reports = syntax_reports();
        let markdown = generate_markdown_report(&reports, &execution(&[Outcome::Passed]));
        let json = generate_json_report(&reports);
        for report in &reports {
            assert!(markdown.contains(&report.suite_name));
            assert!(json.contains(&report.suite_name));
        }
    }
}
