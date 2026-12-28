//! W3C Compliance Test Suite for `FalkorSemantic`
//!
//! - The project's own syntax cases for the RDF 1.1 and SPARQL 1.1 parsers.
//! - The report that becomes `COMPLIANCE.md`.
//! - The files of the W3C SPARQL query evaluation tests, in `w3c`. They need a server, so
//!   the live suite in `tests-e2e` runs them and passes the outcomes to the report.
//!
//! # Specifications and W3C suites
//!
//! The syntax cases follow these suites but are not copied from them.
//!
//! ## RDF 1.1 Test Suites
//! - Turtle: <https://www.w3.org/2013/TurtleTests>/
//! - N-Triples: <https://www.w3.org/2013/N-TriplesTests>/
//! - N-Quads: <https://www.w3.org/2013/N-QuadsTests>/
//!
//! ## SPARQL 1.1 Test Suites
//! - Query: <https://www.w3.org/2009/sparql/docs/tests>/
//!
//! # Running Tests
//!
//! ```bash
//! # Run all compliance tests
//! cargo test -p falkorsemantic-compliance
//!
//! # Run specific test suite
//! cargo test -p falkorsemantic-compliance turtle
//! cargo test -p falkorsemantic-compliance ntriples
//! cargo test -p falkorsemantic-compliance sparql
//! ```

pub mod rdf;
pub mod report;
pub mod sparql;

use std::path::PathBuf;

/// Result of a single test case
#[derive(Debug, Clone)]
pub struct TestResult {
    /// Test case name/identifier
    pub name: String,
    /// What came out of it
    pub outcome: Outcome,
    /// Test type (positive/negative)
    pub test_type: TestType,
    /// Why it did not pass
    pub error: Option<String>,
    /// Expected result (for comparison tests)
    pub expected: Option<String>,
    /// Actual result
    pub actual: Option<String>,
}

/// Outcome of a test case. Only `Passed` ever counts as passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Ran and gave the right answer.
    Passed,
    /// Ran and gave a wrong answer, or an error on a feature the project claims.
    Failed,
    /// Needs a feature that the project documents as not implemented.
    Unsupported,
    /// Not run.
    Skipped,
}

impl From<bool> for Outcome {
    fn from(passed: bool) -> Self {
        if passed {
            Self::Passed
        } else {
            Self::Failed
        }
    }
}

/// Type of test case
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestType {
    /// Should parse successfully
    PositiveParser,
    /// Should fail to parse
    NegativeParser,
    /// Should produce specific output
    PositiveEval,
    /// Query syntax test
    QuerySyntax,
    /// Query evaluation test
    QueryEval,
    /// Update evaluation test
    UpdateEval,
}

/// Compliance test report
#[derive(Debug, Default)]
pub struct ComplianceReport {
    /// Test suite name
    pub suite_name: String,
    /// Individual test results
    pub results: Vec<TestResult>,
    /// Compliance gaps (documented issues)
    pub gaps: Vec<ComplianceGap>,
}

/// A documented compliance gap
#[derive(Debug, Clone)]
pub struct ComplianceGap {
    /// Feature or test that is not compliant
    pub feature: String,
    /// Reason for non-compliance
    pub reason: String,
    /// Severity (low, medium, high)
    pub severity: GapSeverity,
    /// Related W3C specification section
    pub spec_reference: Option<String>,
}

/// Severity of a compliance gap
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapSeverity {
    Low,
    Medium,
    High,
}

impl ComplianceReport {
    /// Create a new report for a test suite
    pub fn new(suite_name: impl Into<String>) -> Self {
        Self {
            suite_name: suite_name.into(),
            ..Default::default()
        }
    }

    /// Add a test result
    pub fn add_result(&mut self, result: TestResult) {
        self.results.push(result);
    }

    /// Add a test that did not pass for a known reason
    pub fn add_not_passed(
        &mut self,
        name: impl Into<String>,
        test_type: TestType,
        outcome: Outcome,
        reason: impl Into<String>,
    ) {
        self.results.push(TestResult {
            name: name.into(),
            outcome,
            test_type,
            error: Some(reason.into()),
            expected: None,
            actual: None,
        });
    }

    /// Number of tests with this outcome
    #[must_use]
    pub fn count(&self, outcome: Outcome) -> usize {
        self.results.iter().filter(|r| r.outcome == outcome).count()
    }

    /// Add a compliance gap
    pub fn add_gap(&mut self, gap: ComplianceGap) {
        self.gaps.push(gap);
    }

    /// Passed tests as a percentage of all tests that were not skipped. Unsupported
    /// ones count against it. `None` if nothing was executed.
    #[must_use]
    pub fn passed_percentage(&self) -> Option<f64> {
        let passed = self.count(Outcome::Passed);
        let executed = passed + self.count(Outcome::Failed);
        let of = executed + self.count(Outcome::Unsupported);
        (executed > 0).then_some(passed as f64 / of as f64 * 100.0)
    }

    /// Generate a summary string
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "{}: {} passed, {} failed, {} unsupported, {} skipped",
            self.suite_name,
            self.count(Outcome::Passed),
            self.count(Outcome::Failed),
            self.count(Outcome::Unsupported),
            self.count(Outcome::Skipped)
        )
    }
}

/// Get the fixtures directory path
#[must_use]
pub fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures")
}
