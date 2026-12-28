//! The official W3C tests of the RDF 1.1 formats in `w3c/rdf11`.

use std::fs;
use std::path::Path;

use falkorsemantic_parser::formats::{parse_nquads, parse_ntriples, parse_rdfxml, TriGReader};
use falkorsemantic_parser::rdf::{Iri, Quad};
use falkorsemantic_parser::TurtleParser;
use oxrdf::dataset::CanonicalizationAlgorithm;
use oxrdf::Dataset;

const BASE: &str = "https://w3c.github.io/rdf-tests/rdf/rdf11/";
const MF: &str = "http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#";
const RDFT: &str = "http://www.w3.org/ns/rdftest#";

/// Parse the file of a suite with this IRI. Its name says which format it has.
fn parse(iri: &str) -> Result<Vec<Quad>, String> {
    let name = iri.strip_prefix(BASE).expect("a file of a suite");
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("w3c/rdf11")
        .join(name);
    let data = fs::read_to_string(path).map_err(|e| format!("{name}: {e}"))?;
    let extension = name.rsplit('.').next().unwrap();
    let triples = match extension {
        "ttl" => TurtleParser::with_base(Iri::new_unchecked(iri))
            .parse(&data)
            .map_err(|e| e.to_string())?,
        "nt" => parse_ntriples(&data).map_err(|e| e.to_string())?,
        "rdf" => parse_rdfxml(&data, Some(iri)).map_err(|e| e.to_string())?,
        "nq" => return parse_nquads(&data).map_err(|e| e.to_string()),
        "trig" => {
            return TriGReader::new()
                .with_base_iri(iri.parse().unwrap())
                .parse_all_str(&data)
                .map_err(|e| e.to_string())
        }
        other => panic!("unknown format: {other}"),
    };
    Ok(triples
        .into_iter()
        .map(|triple| Quad::new(triple, None))
        .collect())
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

fn run_suite(name: &str, expected_count: usize) {
    let manifest = parse(&format!("{BASE}{name}/manifest.ttl")).unwrap();
    let object = |subject: &str, predicate: &str| {
        let predicate = format!("{MF}{predicate}");
        manifest
            .iter()
            .map(|quad| &quad.triple)
            .find(|t| t.subject().to_string() == subject && t.predicate().as_str() == predicate)
            .and_then(|t| t.object().as_iri())
            .map(|iri| iri.as_str().to_string())
    };
    let mut count = 0;
    let mut failures = Vec::new();
    for entry in &manifest {
        let kind = match entry.triple.object().as_iri().map(Iri::as_str) {
            Some(kind) if kind.starts_with(&format!("{RDFT}Test")) => &kind[RDFT.len()..],
            _ => continue,
        };
        let test = entry.triple.subject().to_string();
        let Some(action) = object(&test, "action") else {
            continue;
        };
        count += 1;
        let actual = parse(&action);
        let failure = if kind.contains("Negative") {
            actual.is_ok().then(|| "accepted".to_string())
        } else if kind.ends_with("PositiveSyntax") {
            actual.err()
        } else if kind.ends_with("Eval") {
            let expected = parse(&object(&test, "result").unwrap()).unwrap();
            match actual {
                Ok(actual) if canonical(&actual) == canonical(&expected) => None,
                Ok(_) => Some("wrong statements".to_string()),
                Err(error) => Some(error),
            }
        } else {
            panic!("unknown kind of test: {kind}")
        };
        if let Some(failure) = failure {
            failures.push(format!("{test}: {failure}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(count, expected_count);
}

#[test]
fn w3c_turtle_tests_pass() {
    run_suite("rdf-turtle", 313);
}

#[test]
fn w3c_trig_tests_pass() {
    run_suite("rdf-trig", 357);
}

#[test]
fn w3c_rdfxml_tests_pass() {
    run_suite("rdf-xml", 166);
}

#[test]
fn w3c_ntriples_tests_pass() {
    run_suite("rdf-n-triples", 70);
}

#[test]
fn w3c_nquads_tests_pass() {
    run_suite("rdf-n-quads", 87);
}
