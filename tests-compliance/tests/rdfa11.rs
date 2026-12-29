//! The official tests that read RDFa 1.1 in HTML5, in `w3c/rdfa11`.

use std::fs;
use std::path::Path;

use falkorsemantic_parser::formats::parse_rdfa;
use falkorsemantic_parser::rdf::{Object, Quad, Triple};
use falkorsemantic_parser::TurtleParser;
use oxrdf::dataset::CanonicalizationAlgorithm;
use oxrdf::Dataset;

const BASE: &str = "http://rdfa.info/test-suite/test-cases/rdfa1.1/html5/";

/// Tests with a query that must find nothing: the predicate or the text that it asks for
const NEGATIVE: [(&str, &str, &str); 4] = [
    ("0107", "http://www.w3.org/1999/xhtml/vocab#next", ""),
    ("0122", "http://www.w3.org/1999/xhtml/vocab#up", ""),
    ("0140", "", "Test"),
    ("0311", "", ""),
];

fn canonical(quads: &[Quad]) -> Dataset {
    let mut dataset = Dataset::new();
    for quad in quads {
        dataset.insert(&quad.to_string().parse().expect("a valid quad"));
    }
    dataset.canonicalize(CanonicalizationAlgorithm::Unstable);
    dataset
}

fn quads(triples: Vec<Triple>) -> Vec<Quad> {
    triples.into_iter().map(Quad::from).collect()
}

fn check(directory: &Path, name: &str) -> Result<(), String> {
    let html = fs::read_to_string(directory.join(format!("{name}.html"))).unwrap();
    let base = format!("{BASE}{name}.html");
    let actual = parse_rdfa(&html, Some(&base)).map_err(|error| error.to_string())?;
    let details = |actual: &[Triple]| {
        let lines: Vec<_> = actual.iter().map(ToString::to_string).collect();
        format!("got\n  {}", lines.join("\n  "))
    };
    if let Some((_, predicate, text)) = NEGATIVE.iter().find(|(test, ..)| *test == name) {
        let is_wrong = actual.iter().any(|triple| {
            let has_text = matches!(&triple.object, Object::Literal(l) if l.value() == *text);
            (predicate.is_empty() || triple.predicate.as_str() == *predicate)
                && (text.is_empty() || has_text)
        });
        return if is_wrong {
            Err(details(&actual))
        } else {
            Ok(())
        };
    }
    let turtle = fs::read_to_string(directory.join(format!("{name}.ttl"))).unwrap();
    let expected = TurtleParser::new().parse(&turtle).unwrap();
    let error = details(&actual);
    if canonical(&quads(actual)) == canonical(&quads(expected)) {
        Ok(())
    } else {
        Err(error)
    }
}

#[test]
fn rdfa_tests_pass() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("w3c/rdfa11");
    let mut problems = Vec::new();
    let mut count = 0;
    for file in fs::read_dir(&directory).unwrap() {
        let file = file.unwrap().path();
        if file
            .extension()
            .is_some_and(|extension| extension == "html")
        {
            let name = file.file_stem().unwrap().to_string_lossy();
            count += 1;
            if let Err(error) = check(&directory, &name) {
                problems.push(format!("{name}: {error}"));
            }
        }
    }
    problems.sort();
    let summary = format!("{} of {count} failed", problems.len());
    assert!(problems.is_empty(), "{summary}\n{}", problems.join("\n"));
    assert_eq!(count, 170);
}
