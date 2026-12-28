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
const OTHER_CODE: &str = "refused as required, but as another kind of error";
const DOTS: &str = "dots in the path of an IRI are kept, #260";

/// How a test fails
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// The document should be an error.
    Accepted,
    /// The document is an error, but should be another one.
    OtherCode,
    /// The document should not be an error.
    Refused,
    WrongStatements,
    /// The document is accepted, but the expected statements cannot be read.
    ResultNotRdf,
    /// The parser failed internally. This is never expected.
    Crashed,
}

/// Tests that do not pass, with the way in which they fail and the reason
const EXPECTED_FAILURES: [(&str, Failure, &str); 28] = [
    ("#ter02", Failure::OtherCode, OTHER_CODE),
    ("#ter03", Failure::OtherCode, OTHER_CODE),
    ("#tpi01", Failure::OtherCode, OTHER_CODE),
    ("#tc029", Failure::Accepted, ONLY_1_0),
    ("#te115", Failure::Accepted, ONLY_1_0),
    ("#te116", Failure::Accepted, ONLY_1_0),
    ("#tep02", Failure::Accepted, ONLY_1_0),
    ("#ter21", Failure::Accepted, ONLY_1_0),
    ("#ter24", Failure::Accepted, ONLY_1_0),
    ("#ter32", Failure::Accepted, ONLY_1_0),
    ("#ter42", Failure::Accepted, ONLY_1_0),
    ("#ttn01", Failure::Accepted, ONLY_1_0),
    ("#te026", Failure::Refused, "a rule of JSON-LD 1.0 only"),
    ("#te071", Failure::Refused, "a rule of JSON-LD 1.0 only"),
    ("#t0118", Failure::ResultNotRdf, GENERALIZED),
    ("#te075", Failure::ResultNotRdf, GENERALIZED),
    ("#tdi09", Failure::WrongStatements, DIRECTION),
    ("#tdi10", Failure::WrongStatements, DIRECTION),
    ("#tdi11", Failure::WrongStatements, DIRECTION),
    ("#tdi12", Failure::WrongStatements, DIRECTION),
    ("#tdi13", Failure::WrongStatements, DIRECTION),
    (
        "#te077",
        Failure::WrongStatements,
        "needs the option expandContext, which the commands do not have",
    ),
    (
        "#tli12",
        Failure::Refused,
        "the base IRI is invalid, which is an error here",
    ),
    ("#t0122", Failure::WrongStatements, DOTS),
    ("#t0123", Failure::WrongStatements, DOTS),
    ("#te062", Failure::WrongStatements, DOTS),
    ("#te091", Failure::WrongStatements, DOTS),
    (
        "#tc013",
        Failure::WrongStatements,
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

/// The file of the suite with the IRI of a context
fn load(iri: &str) -> Result<String, String> {
    read(iri.strip_prefix(BASE).ok_or("not in the suite")?)
}

/// The code of `error` in the specification. The parser returns only the message of `oxjsonld`, so
/// this gets the error with that message from there.
fn error_code(input: &str, base: &str, error: &str) -> String {
    // These come from the parser itself, which loads all contexts first.
    if error.starts_with("The JSON-LD context ") {
        let was_loaded = error.ends_with(": the document has no @context");
        let code = if was_loaded {
            "invalid remote context"
        } else {
            "loading remote context failed"
        };
        return code.to_owned();
    }
    let parser = oxjsonld::JsonLdParser::new().with_base_iri(base).unwrap();
    let quads = parser
        .for_slice(input)
        .with_load_document_callback(|url, _| {
            Ok(oxjsonld::JsonLdRemoteDocument {
                document: load(url)?.into_bytes(),
                document_url: url.to_owned(),
            })
        });
    // A document can have several errors, and their order changes.
    let errors: Vec<_> = quads.filter_map(Result::err).collect();
    let same = errors.iter().find(|other| other.to_string() == error);
    match same.map(|other| other.code()) {
        Some(Some(code)) => code.to_string(),
        Some(None) => "not JSON".to_owned(),
        None => format!("unknown, as oxjsonld has {errors:?}"),
    }
}

/// How the test fails, if it does, with details
fn failure(test: &Value) -> Option<(Failure, String)> {
    let text = |key: &str| test[key].as_str();
    let name = text("input").expect("an input");
    let input = read(name).unwrap();
    let default_base = format!("{BASE}{name}");
    let base = test["option"]["base"].as_str().unwrap_or(&default_base);
    let actual = parse_jsonld(&input, Some(base), None, load);

    if let Err(error) = &actual {
        if error.message == "The JSON-LD parser failed" {
            return Some((Failure::Crashed, String::new()));
        }
    }
    let is_kind = |kind: &str| {
        let kinds = test["@type"].as_array().expect("a list of types");
        kinds.iter().any(|value| value.as_str() == Some(kind))
    };
    if is_kind("jld:NegativeEvaluationTest") {
        let Err(error) = actual else {
            return Some((Failure::Accepted, String::new()));
        };
        let expected = text("expectErrorCode").expect("an error code");
        let code = error_code(&input, base, &error.message);
        let details = format!("{}: {code} instead of {expected}", error.message);
        return (code != expected).then_some((Failure::OtherCode, details));
    }
    let actual = match actual {
        Ok(actual) => actual,
        Err(error) => return Some((Failure::Refused, error.message)),
    };
    if is_kind("jld:PositiveSyntaxTest") {
        return None;
    }
    assert!(is_kind("jld:PositiveEvaluationTest"), "{test}");
    let expected = parse_nquads(&read(text("expect").expect("a result")).unwrap());
    match expected {
        Ok(expected) if canonical(&actual) == canonical(&expected) => None,
        Ok(_) => Some((Failure::WrongStatements, String::new())),
        Err(error) => Some((Failure::ResultNotRdf, error.to_string())),
    }
}

#[test]
fn w3c_jsonld_tests_pass() {
    let manifest: Value = serde_json::from_str(&read("toRdf-manifest.jsonld").unwrap()).unwrap();
    let tests = manifest["sequence"].as_array().unwrap();
    let entries = EXPECTED_FAILURES.map(|(id, failure, _)| (id, failure));
    let mut expected = HashMap::from(entries);
    let mut problems = Vec::new();
    for test in tests {
        let id = test["@id"].as_str().unwrap();
        match (failure(test), expected.remove(id)) {
            (Some((failure, _)), Some(expected))
                if failure == expected && failure != Failure::Crashed => {}
            (Some((failure, details)), _) => problems.push(format!("{id}: {failure:?} {details}")),
            (None, Some(_)) => problems.push(format!("{id}: passes, so remove its entry")),
            (None, None) => {}
        }
    }
    problems.extend(expected.keys().map(|id| format!("{id}: no such test")));
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert_eq!(tests.len(), 468);
}
