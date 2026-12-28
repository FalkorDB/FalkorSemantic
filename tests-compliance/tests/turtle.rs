//! The W3C tests for RDF 1.1 Turtle.

use std::fs;
use std::path::Path;

use falkorsemantic_parser::formats::ntriples::parse_ntriples;
use falkorsemantic_parser::rdf::{Iri, Triple};
use falkorsemantic_parser::TurtleParser;
use oxrdf::graph::CanonicalizationAlgorithm;
use oxrdf::Graph;

const BASE: &str = "https://w3c.github.io/rdf-tests/rdf/rdf11/rdf-turtle/";
const MF: &str = "http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#";
const RDFT: &str = "http://www.w3.org/ns/rdftest#";

fn read(iri: &str) -> String {
    let name = iri.strip_prefix(BASE).expect("a file of the suite");
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("w3c/rdf11/rdf-turtle");
    fs::read_to_string(directory.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn parse(iri: &str) -> Result<Vec<Triple>, String> {
    TurtleParser::with_base(Iri::new_unchecked(iri))
        .parse(&read(iri))
        .map_err(|e| e.to_string())
}

/// The statements with blank node labels that depend only on the graph.
fn canonical(triples: &[Triple]) -> Graph {
    let mut graph = Graph::new();
    for triple in triples {
        graph.insert(&triple.to_string().parse().expect("a valid triple"));
    }
    graph.canonicalize(CanonicalizationAlgorithm::Unstable);
    graph
}

#[test]
fn w3c_turtle_tests_pass() {
    let manifest = parse(&format!("{BASE}manifest.ttl")).unwrap();
    let object = |subject: &str, predicate: String| {
        manifest
            .iter()
            .find(|t| t.subject().to_string() == subject && t.predicate().as_str() == predicate)
            .and_then(|t| t.object().as_iri())
            .map(|iri| iri.as_str().to_string())
    };
    let mut counts = [0; 3];
    let mut failures = Vec::new();
    for entry in &manifest {
        let kind = match entry.object().as_iri().map(Iri::as_str) {
            Some(kind) if kind.starts_with(&format!("{RDFT}Test")) => &kind[RDFT.len()..],
            _ => continue,
        };
        let test = entry.subject().to_string();
        let Some(action) = object(&test, format!("{MF}action")) else {
            continue;
        };
        let actual = parse(&action);
        let failure = match kind {
            "TestTurtleEval" => {
                counts[0] += 1;
                let result = object(&test, format!("{MF}result")).unwrap();
                let expected = parse_ntriples(&read(&result)).unwrap();
                match actual {
                    Ok(actual) if canonical(&actual) == canonical(&expected) => None,
                    Ok(_) => Some("wrong statements".to_string()),
                    Err(error) => Some(error),
                }
            }
            "TestTurtlePositiveSyntax" => {
                counts[1] += 1;
                actual.err()
            }
            "TestTurtleNegativeSyntax" | "TestTurtleNegativeEval" => {
                counts[2] += 1;
                actual.is_ok().then(|| "accepted".to_string())
            }
            other => panic!("unknown kind of test: {other}"),
        };
        if let Some(failure) = failure {
            failures.push(format!("{test}: {failure}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(counts.iter().sum::<i32>(), 313, "{counts:?}");
}
