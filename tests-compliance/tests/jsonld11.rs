//! The official W3C tests that convert JSON-LD 1.1 to RDF, in `w3c/json-ld11`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use falkorsemantic_parser::formats::{parse_jsonld, parse_nquads};
use falkorsemantic_parser::rdf::Quad;
use oxrdf::dataset::CanonicalizationAlgorithm;
use oxrdf::Dataset;
use serde_json::Value;

const BASE: &str = "https://w3c.github.io/json-ld-api/tests/";

const ONLY_1_0: &str = "only JSON-LD 1.0 forbids it, and the parser reads JSON-LD 1.1";
const GENERALIZED: &str = "expects blank nodes as predicates, which are not RDF";
const DIRECTION: &str = "needs the option rdfDirection, which the commands do not have";
const DOTS: &str = "dots in the path of an IRI are kept, #260";

/// Tests that do not pass, with the reason
const EXPECTED_FAILURES: [(&str, &str); 25] = [
    ("#tc029", ONLY_1_0),
    ("#te115", ONLY_1_0),
    ("#te116", ONLY_1_0),
    ("#tep02", ONLY_1_0),
    ("#ter21", ONLY_1_0),
    ("#ter24", ONLY_1_0),
    ("#ter32", ONLY_1_0),
    ("#ter42", ONLY_1_0),
    ("#ttn01", ONLY_1_0),
    ("#te026", "a rule of JSON-LD 1.0 only"),
    ("#te071", "a rule of JSON-LD 1.0 only"),
    ("#t0118", GENERALIZED),
    ("#te075", GENERALIZED),
    ("#tdi09", DIRECTION),
    ("#tdi10", DIRECTION),
    ("#tdi11", DIRECTION),
    ("#tdi12", DIRECTION),
    ("#tdi13", DIRECTION),
    (
        "#te077",
        "needs the option expandContext, which the commands do not have",
    ),
    ("#tli12", "the base IRI is invalid, which is an error here"),
    ("#t0122", DOTS),
    ("#t0123", DOTS),
    ("#te062", DOTS),
    ("#te091", DOTS),
    (
        "#tc013",
        "the context of a type in a type map is ignored, #260",
    ),
];

/// Read the file of the suite with this path.
fn read(name: &str) -> Result<String, String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("w3c/json-ld11")
        .join(name);
    fs::read_to_string(path).map_err(|e| format!("{name}: {e}"))
}

/// The statements with blank node labels that depend only on the dataset.
fn canonical(quads: &[Quad]) -> Dataset {
    let mut dataset = Dataset::new();
    for quad in quads {
        dataset.insert(&quad.to_string().parse().expect("a valid quad"));
    }
    dataset.canonicalize(CanonicalizationAlgorithm::Unstable);
    dataset
}

/// Why the test fails, if it does
fn failure(test: &Value) -> Option<String> {
    let text = |key: &str| test[key].as_str();
    let input = text("input").expect("an input");
    let default_base = format!("{BASE}{input}");
    let base = test["option"]["base"].as_str().unwrap_or(&default_base);
    let load = |iri: &str| read(iri.strip_prefix(BASE).ok_or("not in the suite")?);
    let actual = parse_jsonld(&read(input).unwrap(), Some(base), None, load);

    let is_kind = |kind: &str| {
        let kinds = test["@type"].as_array().expect("a list of types");
        kinds.iter().any(|value| value.as_str() == Some(kind))
    };
    if is_kind("jld:NegativeEvaluationTest") {
        return actual.is_ok().then(|| "accepted".to_owned());
    }
    let actual = match actual {
        Ok(actual) => actual,
        Err(error) => return Some(error.message),
    };
    if is_kind("jld:PositiveSyntaxTest") {
        return None;
    }
    assert!(is_kind("jld:PositiveEvaluationTest"), "{test}");
    let expected = parse_nquads(&read(text("expect").expect("a result")).unwrap());
    match expected {
        Ok(expected) if canonical(&actual) == canonical(&expected) => None,
        Ok(_) => Some("wrong statements".to_owned()),
        Err(error) => Some(format!("the expected result is not RDF: {error}")),
    }
}

#[test]
fn w3c_jsonld_tests_pass() {
    let manifest: Value = serde_json::from_str(&read("toRdf-manifest.jsonld").unwrap()).unwrap();
    let tests = manifest["sequence"].as_array().unwrap();
    let mut expected = HashMap::from(EXPECTED_FAILURES);
    let mut problems = Vec::new();
    for test in tests {
        let id = test["@id"].as_str().unwrap();
        match (failure(test), expected.remove(id)) {
            (Some(failure), None) => problems.push(format!("{id}: {failure}")),
            (None, Some(_)) => problems.push(format!("{id}: passes, so remove its entry")),
            _ => {}
        }
    }
    problems.extend(expected.keys().map(|id| format!("{id}: no such test")));
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert_eq!(tests.len(), 468);
}
