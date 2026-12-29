//! Runs the W3C tests of the RDF 1.2 formats. See `w3c/README.md`.

//! The official W3C tests of the RDF 1.2 formats in `w3c/rdf12`.

use std::fs;
use std::path::Path;

use falkorsemantic_parser::formats::{parse_nquads, parse_ntriples, parse_rdfxml, TriGReader};
use falkorsemantic_parser::rdf::{Iri, Quad};
use falkorsemantic_parser::TurtleParser;
use oxrdf::dataset::CanonicalizationAlgorithm;
use oxrdf::Dataset;
use oxttl::NQuadsParser;

const BASE: &str = "https://w3c.github.io/rdf-tests/rdf/rdf12/";
const MF: &str = "http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#";
const RDFT: &str = "http://www.w3.org/ns/rdftest#";

const DIRECTION: &str = "The base direction of texts is not supported";

/// The tests that do not pass, with a part of the error. One that passes fails the run.
const NOT_PASSING: &[(&str, &str)] = &[
    ("rdf-n-triples/syntax#ntriples-langdir-1", DIRECTION),
    ("rdf-n-triples/syntax#ntriples-langdir-2", DIRECTION),
    ("rdf-n-quads/syntax#nquads-langdir-1", DIRECTION),
    ("rdf-n-quads/syntax#nquads-langdir-2", DIRECTION),
    ("rdf-turtle/syntax#nt-ttl12-langdir-1", DIRECTION),
    ("rdf-turtle/syntax#nt-ttl12-langdir-2", DIRECTION),
    ("rdf-trig/syntax#trig12-base-1", DIRECTION),
    ("rdf-trig/syntax#trig12-base-2", DIRECTION),
    ("rdf-xml/eval#rdf12-xml-dir-01", DIRECTION),
    ("rdf-xml/eval#rdf12-xml-dir-03", DIRECTION),
    ("rdf-xml/eval#rdf12-xml-dir-04", DIRECTION),
    ("rdf-xml/eval#rdf12-xml-dir-05", DIRECTION),
    // `oxttl` reads `VERSION` in Turtle and TriG only.
    (
        "rdf-n-triples/syntax#ntriples-version-1",
        "Parser error at line 1",
    ),
];

/// The text of the file of a suite with this IRI
fn read(iri: &str) -> String {
    let name = iri.strip_prefix(BASE).expect("a file of a suite");
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("w3c/rdf12")
        .join(name);
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// The expected statements in this N-Triples or N-Quads file. Our own parsers do not read it, since
/// their errors would look like those of the parser under test.
fn expected(iri: &str) -> Dataset {
    let data = read(iri);
    let quads = NQuadsParser::new().for_slice(&data);
    let mut dataset: Dataset = quads
        .map(|quad| quad.unwrap_or_else(|e| panic!("{iri}: {e}")))
        .collect();
    dataset.canonicalize(CanonicalizationAlgorithm::Unstable);
    dataset
}

/// Parse the file of a suite with this IRI. Its name says which format it has.
fn parse(iri: &str) -> Result<Vec<Quad>, String> {
    let data = read(iri);
    let extension = iri.rsplit('.').next().unwrap();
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
            let expected = expected(&object(&test, "result").unwrap());
            match actual {
                Ok(actual) if canonical(&actual) == expected => None,
                Ok(_) => Some("wrong statements".to_string()),
                Err(error) => Some(error),
            }
        } else {
            panic!("unknown kind of test: {kind}")
        };
        let name = test.trim_matches(['<', '>']).trim_start_matches(BASE);
        let known = NOT_PASSING.iter().find(|(test, _)| *test == name);
        match (failure, known) {
            (Some(failure), Some((_, reason))) if failure.contains(reason) => {}
            (Some(failure), _) => failures.push(format!("{name}: {failure}")),
            (None, Some(_)) => failures.push(format!("{name}: passes, so remove its entry")),
            (None, None) => {}
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(count, expected_count);
}

#[test]
fn rdf_turtle_eval() {
    run_suite("rdf-turtle/eval", 32);
}

#[test]
fn rdf_turtle_syntax() {
    run_suite("rdf-turtle/syntax", 77);
}

#[test]
fn rdf_trig_eval() {
    run_suite("rdf-trig/eval", 26);
}

#[test]
fn rdf_trig_syntax() {
    run_suite("rdf-trig/syntax", 38);
}

#[test]
fn rdf_n_triples_syntax() {
    run_suite("rdf-n-triples/syntax", 34);
}

#[test]
fn rdf_n_quads_syntax() {
    run_suite("rdf-n-quads/syntax", 31);
}

#[test]
fn rdf_xml_eval() {
    run_suite("rdf-xml/eval", 31);
}
