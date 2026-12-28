//! Cases for RDFa in HTML, and for the option `BASE`.

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::{ask, select};
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

type Outcome = Result<(), Failure>;

pub const CASES: &[Case] = cases![Behaviour:
    rdfa_is_read_from_html,
    rdfa_is_read_from_files,
    rdfa_errors_store_nothing,
    base_resolves_relative_iris_in_all_formats,
    html_can_be_an_iri_in_turtle,
];

const PAGE: &str = r#"<!doctype html>
<html lang="en">
<head><title>Alice</title><link rel="license" href="/license"></head>
<body vocab="https://schema.org/">
<div typeof="Person" resource="/alice">
  <h1 property="name">Alice &amp; <em>Co</em></h1>
  <a property="knows" href="bob">Bob</a>
  <time property="birthDate">1990-01-02</time>
</div>"#;

const CHECK: &str = r#"PREFIX s: <https://schema.org/>
    PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
    ASK {
        <http://e.org/alice> a s:Person ; s:name "Alice & Co"@en ;
            s:knows <http://e.org/people/bob> ; s:birthDate "1990-01-02"^^xsd:date .
        <http://e.org/people/> <http://www.w3.org/1999/xhtml/vocab#license> <http://e.org/license>
    }"#;

fn rdfa_is_read_from_html(live: &mut Live) -> Outcome {
    for options in [
        &["BASE", "http://e.org/people/"][..],
        &["base", "http://e.org/people/", "FORMAT", "rdfa"],
        &["FORMAT", "html", "ATOMIC", "BASE", "http://e.org/people/"],
    ] {
        let [statements, _, errors] = live.insert(PAGE, options)?;
        check_eq("statements and errors", &(6, 0), &(statements, errors))?;
        live.expect(CHECK, &ask(true))?;
        live.send::<()>(redis::cmd("RDF.UPDATE").arg(live.graph()).arg("CLEAR ALL"))?;
    }
    Ok(())
}

fn rdfa_is_read_from_files(live: &mut Live) -> Outcome {
    let page = PAGE.replace("<title>", "<base href='http://e.org/people/'><title>");
    for extension in ["html", "htm", "xhtml"] {
        live.bulk_insert(extension, &page, 2)?;
        live.expect(CHECK, &ask(true))?;
        let mut clear = redis::cmd("GRAPH.QUERY");
        clear.arg(live.graph()).arg("MATCH (n) DETACH DELETE n");
        live.send::<redis::Value>(&clear)?;
        live.expect(CHECK, &ask(false))?;
    }
    let path = live.write_fixture(&format!("{}-base.html", live.graph()), PAGE)?;
    let mut command = redis::cmd("RDF.BULK_INSERT");
    command.arg(live.graph()).arg(path);
    live.expect_error(&command)?;
    let [statements, _, errors, ..]: [i64; 5] =
        live.send(command.arg("BASE").arg("http://e.org/people/"))?;
    check_eq("statements and errors", &(6, 0), &(statements, errors))?;
    live.expect(CHECK, &ask(true))
}

fn rdfa_errors_store_nothing(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> 1 .")?;
    let deep = "<div>".repeat(1_000);
    for (html, options) in [
        (PAGE, &["FORMAT", "rdfa"][..]),
        (PAGE, &[]),
        (PAGE, &["BASE", "people/"]),
        (
            "<urn:a> <urn:b> <urn:c> .",
            &["FORMAT", "ntriples", "BASE", "../a:b"],
        ),
        (PAGE, &["BASE"]),
        (&deep, &["FORMAT", "rdfa"]),
    ] {
        let mut command = redis::cmd("RDF.INSERT");
        command.arg(live.graph()).arg(html).arg(options);
        live.expect_error(&command)?;
    }
    let all = "SELECT ?s { ?s ?p ?o }";
    live.expect(all, &select(&["s"], &[["<urn:a>"]]))
}

fn html_can_be_an_iri_in_turtle(live: &mut Live) -> Outcome {
    let base = &["BASE", "http://e.org/"][..];
    check_eq("statements", &1, &live.insert("<html> <p> <o> .", base)?[0])?;
    live.expect(
        "ASK { <http://e.org/html> <http://e.org/p> <http://e.org/o> }",
        &ask(true),
    )?;
    let page = "<html> <p> No statements. </p>";
    check_eq("statements", &0, &live.insert(page, base)?[0])?;
    let page = "<html/><p property='dc:title'>Title</p>";
    check_eq("statements", &1, &live.insert(page, base)?[0])?;
    // The text has RDFa, but as a whole it is Turtle.
    let turtle = "<html> <p> \"<b property='urn:x'>1</b>\" .";
    check_eq("statements", &1, &live.insert(turtle, base)?[0])?;
    live.expect(
        "SELECT ?o { <http://e.org/html> <http://e.org/p> ?o FILTER(isLITERAL(?o)) }",
        &select(&["o"], &[["\"<b property='urn:x'>1</b>\""]]),
    )?;
    live.expect("ASK { ?s <urn:x> ?o }", &ask(false))?;
    // Turtle has some prefixes here without a declaration.
    check_eq(
        "statements",
        &1,
        &live.insert("<html> rdf:type <o> .", base)?[0],
    )?;
    live.expect("ASK { <http://e.org/html> a <http://e.org/o> }", &ask(true))?;
    // A script that looks like very long prefixes
    let script = format!("@prefix e: <{}> {}", "x".repeat(1 << 16), "[".repeat(2_000));
    let page =
        |start: &str| format!("{start}<p property='dc:title'>Title</p><script>{script}</script>");
    for start in ["<!DOCTYPE html><html>", "<html lang='en'>"] {
        check_eq("statements", &1, &live.insert(&page(start), base)?[0])?;
    }
    let options = &["BASE", "http://e.org/", "FORMAT", "rdfa"];
    check_eq("statements", &1, &live.insert(&page("<html>"), options)?[0])?;
    let mut command = redis::cmd("RDF.INSERT");
    command.arg(live.graph()).arg(page("<html>")).arg(base);
    live.expect_error(&command)?;
    // Turtle without a base is an error, and not a page without statements.
    let mut command = redis::cmd("RDF.INSERT");
    command.arg(live.graph()).arg("<html> <p> <o> .");
    live.expect_error(&command)?;
    // The same is true for one whose terms are too large.
    let long = format!("http://e.org/{}/", "x".repeat(6 << 20));
    command.arg("BASE").arg(&long);
    live.expect_error(&command)?;
    let uses = "<s> e:p 1 . ".repeat(300);
    let long = "x".repeat(1 << 20);
    let turtle = format!("<html> <p> <o> . @prefix e: <http://{long}/> . {uses}");
    let mut command = redis::cmd("RDF.INSERT");
    command.arg(live.graph()).arg(turtle).arg(base);
    live.expect_error(&command)
}

fn base_resolves_relative_iris_in_all_formats(live: &mut Live) -> Outcome {
    let xml = r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:p="urn:p:">
        <rdf:Description rdf:about="a"><p:x rdf:resource="../b"/></rdf:Description></rdf:RDF>"#;
    let json = r#"{"@id": "a", "urn:p:x": {"@id": "../b"}}"#;
    let html = "<p about='a' rel='urn:p:x' resource='../b'></p>";
    for (format, data) in [
        ("turtle", "<a> <urn:p:x> <../b> ."),
        ("trig", "{ <a> <urn:p:x> <../b> }"),
        ("rdfxml", xml),
        ("jsonld", json),
        ("rdfa", html),
    ] {
        live.insert(data, &["FORMAT", format, "BASE", "http://e.org/x/y"])?;
        let expected = [["<http://e.org/x/a>", "<http://e.org/b>"]];
        let all = "SELECT ?s ?o { ?s ?p ?o }";
        live.expect(all, &select(&["s", "o"], &expected))?;
        live.send::<()>(redis::cmd("RDF.UPDATE").arg(live.graph()).arg("CLEAR ALL"))?;
    }
    Ok(())
}
