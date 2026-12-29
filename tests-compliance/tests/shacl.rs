//! Runs the W3C tests of SHACL Core.

//! Runs the W3C tests of SHACL Core. See `w3c/README.md`.

#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use falkorsemantic_parser::rdf::{Literal, Object, Subject, Triple};
use falkorsemantic_parser::shacl::validate;
use falkorsemantic_parser::TurtleParser;

const SH: &str = "http://www.w3.org/ns/shacl#";
const SHT: &str = "http://www.w3.org/ns/shacl-test#";
const MF: &str = "http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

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

/// A node with the statements below it, if it is blank and has some
fn describe(graph: &[Triple], node: &Object, keep_labels: bool) -> String {
    if !matches!(node, Object::BlankNode(_)) {
        return node.to_string();
    }
    let below = graph.iter().filter(|triple| is(&triple.subject, node));
    let mut below: Vec<_> = below
        .map(|triple| {
            let object = describe(graph, &triple.object, keep_labels);
            format!("{} {object}", triple.predicate)
        })
        .collect();
    below.sort();
    match (below.is_empty(), keep_labels) {
        (false, _) => format!("[{}]", below.join("; ")),
        (true, true) => node.to_string(),
        (true, false) => "[]".to_owned(),
    }
}

fn types(graph: &[Triple], node: &Object) -> Vec<String> {
    let types = objects(graph, node, &format!("{RDF}type"));
    types.into_iter().map(ToString::to_string).collect()
}

/// The results of a report, as the test suite compares them
fn results(graph: &[Triple], report: &Object, messages: bool, keep_labels: bool) -> Vec<String> {
    let mut results = Vec::new();
    for result in objects(graph, report, &format!("{SH}result")) {
        let mut fields = BTreeMap::new();
        for name in [
            "focusNode",
            "resultPath",
            "value",
            "resultSeverity",
            "sourceConstraintComponent",
            "sourceShape",
            "resultMessage",
        ] {
            let values = objects(graph, result, &format!("{SH}{name}"));
            if name == "resultMessage" && !messages {
                continue;
            }
            let values: Vec<_> = values
                .into_iter()
                .map(|value| match value {
                    Object::BlankNode(_) if name == "resultPath" => {
                        describe(graph, value, keep_labels)
                    }
                    Object::BlankNode(_) if !keep_labels => "[]".to_owned(),
                    value => value.to_string(),
                })
                .collect();
            fields.insert(name, values);
        }
        fields.insert("type", types(graph, result));
        results.push(format!("{fields:?}"));
    }
    results.sort();
    results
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
        let keep_labels = data.is_none() && shapes.is_none();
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
                let messages = manifest
                    .iter()
                    .any(|triple| triple.predicate.as_str() == format!("{SH}resultMessage"));
                let expected_results = results(&manifest, expected, messages, keep_labels);
                let actual = results(&report.triples, &actual_report, messages, keep_labels);
                let summary = |graph: &[Triple], node: &Object| {
                    let conforms = objects(graph, node, &format!("{SH}conforms"));
                    let conforms: Vec<_> = conforms.into_iter().map(ToString::to_string).collect();
                    (conforms, types(graph, node))
                };
                let expected_summary = summary(&manifest, expected);
                let is_same = expected_results == actual
                    && expected_summary == summary(&report.triples, &actual_report)
                    && expected_summary.0
                        == [Object::from(Literal::boolean(report.conforms)).to_string()];
                if is_same {
                    Ok(())
                } else {
                    Err(format!(
                        "expected\n  {}\nactual\n  {}",
                        expected_results.join("\n  "),
                        actual.join("\n  ")
                    ))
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
