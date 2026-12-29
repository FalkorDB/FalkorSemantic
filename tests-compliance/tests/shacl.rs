//! Runs the W3C tests of SHACL Core.

//! Runs the W3C tests of SHACL Core. See `w3c/README.md`.

#![cfg(test)]

use std::fs;
use std::path::{Path, PathBuf};

use falkorsemantic_parser::rdf::{BlankNode, Literal, Object, Subject, Triple};
use falkorsemantic_parser::shacl::validate;
use falkorsemantic_parser::TurtleParser;
use oxrdf::dataset::CanonicalizationAlgorithm;
use oxrdf::Dataset;

const SH: &str = "http://www.w3.org/ns/shacl#";
const SHT: &str = "http://www.w3.org/ns/shacl-test#";
const MF: &str = "http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

/// The statements about a result that are compared, with `resultMessage` and the type
const RESULT: [&str; 7] = [
    "focusNode",
    "resultPath",
    "resultSeverity",
    "sourceConstraint",
    "sourceConstraintComponent",
    "sourceShape",
    "value",
];

fn read(path: &Path) -> Vec<Triple> {
    let text = fs::read_to_string(path).unwrap();
    let base = format!("@base <file://{}> .\n", path.display());
    TurtleParser::new()
        .parse(&format!("{base}{text}"))
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn is(subject: &Subject, node: &Object) -> bool {
    subject.to_string() == node.to_string()
}

fn objects<'a>(graph: &'a [Triple], node: &Object, predicate: &str) -> Vec<&'a Object> {
    let matching = graph
        .iter()
        .filter(|triple| triple.predicate.as_str() == predicate && is(&triple.subject, node));
    matching.map(|triple| &triple.object).collect()
}

/// The statements of a report that the test suite compares, in a form that does not depend on the
/// labels of blank nodes, nor on whether results share the blank nodes of a path. `messages` are
/// those of the expected report; others are left out.
fn comparable(graph: &[Triple], report: &Object, messages: &[&Object]) -> Dataset {
    let mut dataset = Dataset::new();
    let mut copies = 0;
    let mut prefix = "path".to_owned();
    while graph.iter().any(|triple| {
        let starts = |text: String| text.starts_with(&format!("_:{prefix}"));
        starts(triple.subject.to_string()) || starts(triple.object.to_string())
    }) {
        prefix.push('x');
    }
    let mut open = vec![(report, report.clone(), &["conforms", "result"][..])];
    while let Some((node, name_of_node, names)) = open.pop() {
        for triple in graph.iter().filter(|triple| is(&triple.subject, node)) {
            let predicate = triple.predicate.as_str();
            let name = predicate.strip_prefix(SH).unwrap_or_default();
            let is_path = names.is_empty() || name == "resultPath";
            let is_compared = match name {
                _ if is_path => true,
                "resultMessage" => messages.contains(&&triple.object),
                _ => names.contains(&name) || predicate == format!("{RDF}type"),
            };
            if !is_compared {
                continue;
            }
            let mut object = triple.object.clone();
            if is_path && matches!(object, Object::BlankNode(_)) {
                copies += 1;
                assert!(copies < 10_000, "a path contains itself");
                object = BlankNode::new(format!("{prefix}{copies}")).into();
                open.push((&triple.object, object.clone(), &[]));
            } else if name == "result" {
                open.push((&triple.object, object.clone(), &RESULT[..]));
            }
            let quad = format!("{name_of_node} <{predicate}> {object} .");
            dataset.insert(&quad.parse().expect("a valid quad"));
        }
    }
    dataset.canonicalize(CanonicalizationAlgorithm::Unstable);
    dataset
}

/// Run the tests of a file, which is its own manifest, shapes and data unless it names others.
fn run(path: &Path) -> Vec<(String, Result<(), String>)> {
    let manifest = read(path);
    let mut outcomes = Vec::new();
    let tests = manifest.iter().filter(|triple| {
        triple.predicate.as_str() == format!("{RDF}type")
            && triple.object.to_string() == format!("<{SHT}Validate>")
    });
    for test in tests {
        let test = match &test.subject {
            Subject::Iri(iri) => Object::Iri(iri.clone()),
            Subject::BlankNode(node) => Object::BlankNode(node.clone()),
        };
        let action = objects(&manifest, &test, &format!("{MF}action"))[0];
        let load = |name: &str| {
            let file = objects(&manifest, action, &format!("{SHT}{name}"))[0].to_string();
            let file = PathBuf::from(file.trim_matches(['<', '>']).trim_start_matches("file://"));
            // Blank nodes must have the same labels in the shapes and in the expected report.
            (file != path).then(|| read(&file))
        };
        let (data, shapes) = (load("dataGraph"), load("shapesGraph"));
        let expected = objects(&manifest, &test, &format!("{MF}result"))[0];
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let report = validate(
            data.as_ref().unwrap_or(&manifest),
            Some(shapes.as_ref().unwrap_or(&manifest)),
            None,
        );
        let outcome = match report {
            Ok(report) => {
                let actual_report = Object::from(match &report.triples[0].subject {
                    Subject::BlankNode(node) => node.clone(),
                    Subject::Iri(_) => panic!("the report is no blank node"),
                });
                let messages: Vec<_> = objects(&manifest, expected, &format!("{SH}result"))
                    .into_iter()
                    .flat_map(|result| objects(&manifest, result, &format!("{SH}resultMessage")))
                    .collect();
                let expected = comparable(&manifest, expected, &messages);
                let actual = comparable(&report.triples, &actual_report, &messages);
                let conforms = Literal::boolean(report.conforms);
                let conforms = objects(&report.triples, &actual_report, &format!("{SH}conforms"))
                    == [&Object::from(conforms)];
                if expected == actual && conforms {
                    Ok(())
                } else {
                    Err(format!("expected\n{expected}\nactual\n{actual}"))
                }
            }
            Err(error) => Err(format!("{error:?}")),
        };
        outcomes.push((name, outcome));
    }
    outcomes
}

#[test]
fn shacl_core() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("w3c/shacl/core");
    let mut count = 0;
    let mut failed = Vec::new();
    for area in fs::read_dir(root).unwrap() {
        let area = area.unwrap().path();
        if !area.is_dir() {
            continue;
        }
        for file in fs::read_dir(area).unwrap() {
            let file = file.unwrap().path();
            for (name, outcome) in run(&file) {
                count += 1;
                if let Err(error) = outcome {
                    failed.push(format!("{name}: {error}"));
                }
            }
        }
    }
    assert!(
        failed.is_empty(),
        "{} of {count} failed:\n{}",
        failed.len(),
        failed.join("\n\n")
    );
    assert_eq!(count, 98);
}

#[test]
fn reports_can_share_paths() {
    let report = |paths: &str| {
        let text = format!(
            "@prefix sh: <{SH}> . _:path1 sh:result [ sh:value 1 ; sh:resultPath _:a ],
             [ sh:value 2 ; sh:resultPath {paths}"
        );
        let graph = TurtleParser::new().parse(&text).unwrap();
        let node = graph
            .iter()
            .find(|triple| triple.predicate.as_str() == format!("{SH}result"))
            .map(|triple| match &triple.subject {
                Subject::BlankNode(node) => Object::from(node.clone()),
                Subject::Iri(_) => panic!("the report is no blank node"),
            });
        comparable(&graph, &node.unwrap(), &[])
    };
    let shared = report("_:a ] . _:a sh:inversePath <urn:p> .");
    let separate = report("_:b ] . _:a sh:inversePath <urn:p> . _:b sh:inversePath <urn:p> .");
    let other = report("_:b ] . _:a sh:inversePath <urn:p> . _:b sh:inversePath <urn:q> .");
    assert_eq!(shared, separate);
    assert_ne!(shared, other);
}
