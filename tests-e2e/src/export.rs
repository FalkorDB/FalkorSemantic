//! Cases for `RDF.EXPORT`.

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::{diff, RowOrder, SparqlResults};
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};
use std::collections::HashSet;

type Outcome = Result<(), Failure>;

pub const CASES: &[Case] = cases![Behaviour:
    export_and_import_give_the_same_dataset,
    export_returns_more_statements_than_a_query,
    export_limits_the_size_of_a_page,
    export_has_each_statement_that_stays_once,
    export_leaves_out_other_relationships,
    export_refuses_what_is_not_rdf,
    export_writes_every_label_of_a_blank_node,
    export_errors_are_clear,
];

/// All kinds of terms. The blank nodes are shared between graphs, and are names of graphs.
const DATASET: &str = r#"
    PREFIX : <http://example.org/>
    PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
    :a :knows _:b , :a , <http://example.org/%C3%A9/é> .
    _:b :name "B" , "b"@en , "ب"@ar--rtl , "line\nbreak \"quoted\" \\ \t 😀" , "" ;
        :age 42 , 042 , 4.20 , 1e3 , true , "2024-02-29"^^xsd:date , "x"^^:type .
    :a :says <<( _:b :age <<( :x :y "z"@en )>> )>> .
    :list :items ( 1 _:b "three" ) .
    :g1 { _:b :knows :a . :a :knows _:b . }
    :g2 { _:b :knows :a . _:c :in :g2 }
    _:g { _:g :contains _:b }
"#;

/// Export the dataset in pages of `count` statements.
fn export(live: &mut Live, key: &str, count: usize) -> Result<Vec<String>, Failure> {
    let mut statements = Vec::new();
    let mut cursor = "0".to_owned();
    loop {
        let (next, page) = page(live, key, &cursor, count)?;
        let lines = page.lines().count();
        if lines > count {
            return Err(Failure::Wrong(format!(
                "{lines} statements for COUNT {count}"
            )));
        }
        statements.extend(page.lines().map(str::to_owned));
        if next == "0" {
            return Ok(statements);
        }
        cursor = next;
    }
}

fn page(
    live: &mut Live,
    key: &str,
    cursor: &str,
    count: usize,
) -> Result<(String, String), Failure> {
    let mut command = redis::cmd("RDF.EXPORT");
    command.arg(key).arg("CURSOR").arg(cursor);
    live.send(command.arg("COUNT").arg(count))
}

fn export_and_import_give_the_same_dataset(live: &mut Live) -> Outcome {
    live.insert(DATASET, &["FORMAT", "trig"])?;
    let all = "SELECT ?g ?s ?p ?o { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } }";
    let expected = live.query(all)?;
    let key = live.graph().to_owned();
    let mut first = export(live, &key, 1000)?;
    check_eq("statements", &28, &first.len())?;
    first.sort();
    for count in [1, 3, 27, 28, 29] {
        let mut pages = export(live, &key, count)?;
        pages.sort();
        check_eq(&format!("export with COUNT {count}"), &first, &pages)?;
    }
    // Each import gives blank nodes new names, also if it writes the statements in batches.
    let document = first.join("\n") + "\n";
    let mut import = redis::cmd("RDF.INSERT");
    import.arg(&key).arg(&document);
    let mut bulk = redis::cmd("RDF.BULK_INSERT");
    bulk.arg(&key)
        .arg(live.write_fixture("export.nq", &document)?);
    bulk.arg(&["BATCH", "3"]);
    for command in [import, bulk].iter_mut() {
        live.update("CLEAR ALL")?;
        let _: Vec<i64> = live.send(command.arg(&["FORMAT", "nquads"]))?;
        let actual = live.query(all)?;
        if let Some(mismatch) = diff(&expected, &actual, RowOrder::Any) {
            return Err(Failure::Wrong(format!(
                "dataset after the import:\n{mismatch}"
            )));
        }
    }
    Ok(())
}

fn export_returns_more_statements_than_a_query(live: &mut Live) -> Outcome {
    // One subject has more statements than a page, and most nodes are not a subject.
    let one = (0..11_000).map(|n| format!("<urn:s> <urn:p> {n} .\n"));
    let many = (0..1_500).map(|n| format!("<urn:s{n}> <urn:p> <urn:s> .\n"));
    let statements: Vec<_> = one.chain(many).collect();
    // An insert has a limit for the statements of one subject.
    for part in statements.chunks(300) {
        live.insert(&part.concat(), &["FORMAT", "turtle"])?;
    }
    let key = live.graph().to_owned();
    let mut exported = Vec::new();
    for count in [997, 10_000] {
        exported = export(live, &key, count)?;
        let different: HashSet<_> = exported.iter().collect();
        let counts = (exported.len(), different.len());
        check_eq(&format!("COUNT {count}"), &(12_500, 12_500), &counts)?;
    }
    // The import that the documentation shows
    live.update("CLEAR ALL")?;
    let mut import = redis::cmd("RDF.BULK_INSERT");
    import
        .arg(&key)
        .arg(live.write_fixture("large.nq", &(exported.join("\n") + "\n"))?);
    let _: Vec<i64> = live.send(import.arg(&["FORMAT", "nquads", "BATCH", "200"]))?;
    let mut imported = export(live, &key, 10_000)?;
    imported.sort();
    exported.sort();
    check_eq("same after the import", &true, &(imported == exported))
}

fn export_limits_the_size_of_a_page(live: &mut Live) -> Outcome {
    let text = "x".repeat(9 * 1024 * 1024);
    for name in ["a", "b"] {
        live.insert(
            &format!("<urn:{name}> <urn:p> \"{text}\" ."),
            &["FORMAT", "turtle"],
        )?;
    }
    let key = live.graph().to_owned();
    let (next, first) = page(live, &key, "0", 1000)?;
    check_eq("statements of the first page", &1, &first.lines().count())?;
    let (_, second) = page(live, &key, &next, 1000)?;
    check_eq("statements of the second page", &1, &second.lines().count())?;
    check_eq("different statements", &true, &(first != second))
}

fn export_has_each_statement_that_stays_once(live: &mut Live) -> Outcome {
    let stays: Vec<_> = (0..300)
        .map(|n| format!("<urn:s{n}> <urn:p> <urn:stays> ."))
        .collect();
    let goes = |n: usize| format!("<urn:s{n}> <urn:p> <urn:goes> .");
    let gone: Vec<_> = (0..300).map(goes).collect();
    live.insert(
        &(stays.join("\n") + &gone.join("\n")),
        &["FORMAT", "turtle"],
    )?;
    let key = live.graph().to_owned();
    let mut found = Vec::new();
    let mut cursor = "0".to_owned();
    for n in 0.. {
        let (next, text) = page(live, &key, &cursor, 20)?;
        found.extend(
            text.lines()
                .filter(|line| line.contains("stays"))
                .map(str::to_owned),
        );
        if next == "0" {
            break;
        }
        cursor = next;
        // Other changes before and after the cursor
        for subject in [n, 299 - n] {
            live.update(&format!(
                "DELETE DATA {{ {} }} ; INSERT DATA {{ <urn:new{n}> <urn:p> <urn:s{subject}> }}",
                goes(subject)
            ))?;
        }
    }
    let mut stays = stays;
    stays.sort();
    found.sort();
    check_eq("statements that stay", &stays, &found)
}

fn export_leaves_out_other_relationships(live: &mut Live) -> Outcome {
    live.insert("<urn:a> <urn:p> 1 .", &["FORMAT", "turtle"])?;
    live.cypher_setup("MATCH (a:Resource) CREATE (a)-[:OTHER {since: 1}]->(:Person {name: 'x'})")?;
    let key = live.graph().to_owned();
    let expected = "<urn:a> <urn:p> \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> .";
    check_eq(
        "export",
        &vec![expected.to_owned()],
        &export(live, &key, 10)?,
    )
}

/// Cypher can store any text. An export with it could not be imported, or have other statements.
fn export_refuses_what_is_not_rdf(live: &mut Live) -> Outcome {
    let key = live.graph().to_owned();
    for change in [
        "r.predicate = 'relative'",
        "r.predicate = '_:b'",
        "r.predicate = 'urn:p> <urn:x> .\n<urn:s> <urn:p'",
        "r.graph = 'relative'",
        "r.graph = 1",
        "s.uri = 'relative'",
        "s.uri = NULL, s.value = 'text'",
        "o.uri = 'relative'",
        "o.language = 'en-'",
        "o.language = 'en1'",
        "o.language = 'en--up'",
        "o.language = 'en .\n<urn:s> <urn:p> 1'",
        "o.datatype = 'relative'",
        "o.value = NULL",
    ] {
        live.create()?;
        live.update("CLEAR ALL")?;
        live.insert("<urn:s> <urn:p> \"x\"^^<urn:t> .", &["FORMAT", "turtle"])?;
        check_eq("before", &1, &export(live, &key, 10)?.len())?;
        live.cypher_setup(&format!("MATCH (s)-[r]->(o) SET {change}"))?;
        let mut command = redis::cmd("RDF.EXPORT");
        live.expect_error(command.arg(&key))
            .map_err(|failure| match failure {
                Failure::Wrong(text) => Failure::Wrong(format!("{change}: {text}")),
                other => other,
            })?;
        remove(live, &key)?;
    }
    Ok(())
}

fn remove(live: &mut Live, key: &str) -> Outcome {
    let mut command = redis::cmd("RDF.GRAPH");
    live.send(command.arg("DROP").arg(key))
        .map(|_: redis::Value| ())
}

/// RDF/XML allows labels that N-Quads does not.
fn export_writes_every_label_of_a_blank_node(live: &mut Live) -> Outcome {
    let data = r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:e="http://e.org/">
        <rdf:Description rdf:nodeID="b."><e:p rdf:nodeID="b"/><e:q rdf:nodeID="b."/></rdf:Description>
        </rdf:RDF>"#;
    live.insert(data, &["FORMAT", "rdfxml"])?;
    let shape = "ASK { ?a <http://e.org/p> ?b ; <http://e.org/q> ?a FILTER(?a != ?b) }";
    live.expect(shape, &SparqlResults::Ask(true))?;
    let key = live.graph().to_owned();
    let document = export(live, &key, 10)?.join("\n") + "\n";
    live.update("CLEAR ALL")?;
    live.insert(&document, &["FORMAT", "nquads"])?;
    live.expect(shape, &SparqlResults::Ask(true))
}

fn export_errors_are_clear(live: &mut Live) -> Outcome {
    let key = live.graph().to_owned();
    let mut missing = redis::cmd("RDF.EXPORT");
    live.expect_error(missing.arg(&key))?;
    live.create()?;
    check_eq(
        "empty dataset",
        &Vec::<String>::new(),
        &export(live, &key, 10)?,
    )?;
    for options in [
        &["COUNT", "0"][..],
        &["COUNT", "10001"],
        &["COUNT", "x"],
        &["COUNT"],
        &["CURSOR", "1"],
        &["CURSOR", "-1:0"],
        &["CURSOR", "0:-2"],
        &["CURSOR", "9223372036854775807:0"],
        &["CURSOR", "1:2:3"],
        &["CURSOR", "0:0) OR (true"],
        &["FORMAT", "nquads"],
    ] {
        let mut command = redis::cmd("RDF.EXPORT");
        live.expect_error(command.arg(&key).arg(options))?;
    }
    Ok(())
}
