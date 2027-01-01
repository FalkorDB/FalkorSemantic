//! Cases for `RDF.INFER`.

use std::fmt::Write;

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::{ask, select, SparqlResults};
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

type Outcome = Result<(), Failure>;

pub const CASES: &[Case] = cases![Behaviour:
    rdfs_rules_find_types_and_properties,
    owl_rules_work_without_rdfs,
    owl_same_as_merges_statements,
    owl_same_as_can_have_another_name,
    rdfs_and_owl_rules_use_the_results_of_each_other,
    inference_reads_and_writes_the_default_graph_only,
    inference_errors_change_nothing,
    inference_changes_nothing_if_a_later_rule_fails,
    inference_registers_the_graph,
    inference_into_a_graph_leaves_the_default_graph,
    inference_into_a_graph_replaces_old_results,
    inference_into_a_graph_keeps_statements_of_users,
    inferred_graph_can_be_restored_from_an_export,
];

const PREFIXES: &str = "\
    PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>\n\
    PREFIX owl: <http://www.w3.org/2002/07/owl#>\n\
    PREFIX : <http://example.org/>\n";

fn infer(live: &mut Live, options: &[&str]) -> Result<i64, Failure> {
    let mut command = redis::cmd("RDF.INFER");
    command.arg(live.graph()).arg(options);
    let [_, inserted]: [i64; 2] = live.send(&command)?;
    Ok(inserted)
}

/// The number of statements in the default graph
fn count(live: &mut Live) -> Result<i64, Failure> {
    match live.query("SELECT ?s ?p ?o { ?s ?p ?o }")? {
        SparqlResults::Select { rows, .. } => Ok(rows.len() as i64),
        SparqlResults::Ask(_) => Err(Failure::Wrong("expected rows".into())),
    }
}

/// Insert `before`, run the rules, and expect only `added` as new statements.
fn check(live: &mut Live, options: &[&str], before: &str, added: &str) -> Outcome {
    live.insert(&format!("{PREFIXES}{before}"), &["FORMAT", "turtle"])?;
    let old = count(live)?;
    let expected = added.matches(" .").count() as i64;
    check_eq("new statements", &expected, &infer(live, options)?)?;
    live.expect(&format!("{PREFIXES}ASK {{ {added} }}"), &ask(true))?;
    check_eq("all statements", &(old + expected), &count(live)?)?;
    check_eq("statements of a second run", &0, &infer(live, options)?)
}

fn rdfs_rules_find_types_and_properties(live: &mut Live) -> Outcome {
    check(
        live,
        &[],
        ":Dog rdfs:subClassOf :Mammal . :Mammal rdfs:subClassOf :Animal . :Rex a :Dog .
         :owns rdfs:subPropertyOf :has . :has rdfs:subPropertyOf :knows .
         :owns rdfs:domain :Person ; rdfs:range :Pet . :Ann :owns :Rex .
         :name rdfs:range :Name . :Ann :name 'Ann' .",
        ":Dog rdfs:subClassOf :Animal . :Rex a :Mammal . :Rex a :Animal .
         :owns rdfs:subPropertyOf :knows . :Ann :has :Rex . :Ann :knows :Rex .
         :Ann a :Person . :Rex a :Pet .",
    )?;
    // The label of a type is there for Cypher too.
    let mut command = redis::cmd("GRAPH.QUERY");
    command
        .arg(live.graph())
        .arg("MATCH (n:Animal {uri: 'http://example.org/Rex'}) RETURN n.uri");
    let reply: redis::Value = live.send(&command)?;
    check_eq(
        "label",
        &true,
        &format!("{reply:?}").contains("http://example.org/Rex"),
    )
}

fn owl_rules_work_without_rdfs(live: &mut Live) -> Outcome {
    check(
        live,
        &["OWL"],
        ":parent owl:inverseOf :child . :A :parent :B . :C :child :D .
         :part a owl:TransitiveProperty . :x :part :y . :y :part :z . :z :part :w .
         :near a owl:SymmetricProperty . :x :near :y . :x :near 1 .
         :Human owl:equivalentClass :Person . :E a :Human . :F a :Person .
         :label owl:equivalentProperty :title . :E :label 'e' .
         :Person rdfs:subClassOf :Animal .",
        ":B :child :A . :D :parent :C .
         :x :part :z . :x :part :w . :y :part :w .
         :y :near :x .
         :Human rdfs:subClassOf :Person . :Person rdfs:subClassOf :Human .
         :E a :Person . :F a :Human .
         :label rdfs:subPropertyOf :title . :title rdfs:subPropertyOf :label . :E :title 'e' .",
    )
}

fn owl_same_as_merges_statements(live: &mut Live) -> Outcome {
    check(
        live,
        &["owl"],
        ":a owl:sameAs :b . :a :name 'A' . :c :knows :b .",
        ":b owl:sameAs :a . :b :name 'A' . :c :knows :a .",
    )
}

fn owl_same_as_can_have_another_name(live: &mut Live) -> Outcome {
    let turtle = format!("{PREFIXES} owl:sameAs owl:sameAs :identity . :a owl:sameAs :b .");
    live.insert(&turtle, &["FORMAT", "turtle"])?;
    infer(live, &["OWL"])?;
    live.expect(
        &format!("{PREFIXES} ASK {{ :a :identity :b . :b :identity :a }}"),
        &ask(true),
    )?;
    check_eq("statements of a second run", &0, &infer(live, &["OWL"])?)
}

fn rdfs_and_owl_rules_use_the_results_of_each_other(live: &mut Live) -> Outcome {
    check(
        live,
        &["RDFS", "OWL"],
        ":Human owl:equivalentClass :Person . :Person rdfs:subClassOf :Animal . :a a :Human .
         :son rdfs:subPropertyOf :child . :child owl:inverseOf :parent . :a :son :b .",
        ":Human rdfs:subClassOf :Person . :Person rdfs:subClassOf :Human .
         :Human rdfs:subClassOf :Animal . :a a :Person . :a a :Animal .
         :a :child :b . :b :parent :a .",
    )
}

fn inference_reads_and_writes_the_default_graph_only(live: &mut Live) -> Outcome {
    let trig = format!(
        "{PREFIXES} :g {{ :Dog rdfs:subClassOf :Animal . :Rex a :Dog }} :Tom a :Dog . \
         :Cat rdfs:subClassOf :Animal . :g {{ :Kit a :Cat }}"
    );
    live.insert(&trig, &["FORMAT", "trig"])?;
    check_eq("new statements", &0, &infer(live, &["RDFS", "OWL"])?)
}

fn inference_errors_change_nothing(live: &mut Live) -> Outcome {
    let mut missing = redis::cmd("RDF.INFER");
    missing.arg(live.graph());
    live.expect_error(&missing)?;

    let turtle = format!("{PREFIXES} :Dog rdfs:subClassOf :Animal . :Rex a :Dog .");
    live.insert(&turtle, &["FORMAT", "turtle"])?;
    for options in [
        &["SHACL"][..],
        &["TIMEOUT"],
        &["TIMEOUT", "x"],
        &["TIMEOUT", "-1"],
    ] {
        let mut command = redis::cmd("RDF.INFER");
        command.arg(live.graph()).arg(options);
        live.expect_error(&command)?;
    }
    live.expect(
        "SELECT ?c { <http://example.org/Rex> a ?c }",
        &select(&["c"], &[["<http://example.org/Dog>"]]),
    )
}

fn inference_changes_nothing_if_a_later_rule_fails(live: &mut Live) -> Outcome {
    // The class of :Rex is found at once, but the 320,000 statements about :next take long.
    let mut turtle = format!(
        "{PREFIXES} :Dog rdfs:subClassOf :Animal . :Rex a :Dog . \
         :next a owl:TransitiveProperty ."
    );
    for i in 0..800 {
        let _ = write!(turtle, " :n{i} :next :n{} .", i + 1);
    }
    live.insert(&turtle, &["FORMAT", "turtle"])?;
    let mut command = redis::cmd("RDF.INFER");
    command.arg(live.graph());
    command.arg(&["RDFS", "OWL", "TIMEOUT", "2000"]);
    let error = live.connect()?.expect_timeout(&command)?.to_string();
    let discarded = error.split_once("nothing is changed (");
    let discarded = discarded.and_then(|(_, text)| text.split(' ').next()?.parse::<i64>().ok());
    if discarded.is_none_or(|count| count < 1) {
        return Err(Failure::Wrong(format!("no error after a rule: {error}")));
    }
    let types = "SELECT ?c { <http://example.org/Rex> a ?c }";
    live.expect(types, &select(&["c"], &[["<http://example.org/Dog>"]]))?;
    // The rule for classes does work, and comes first.
    check_eq("new statements", &1, &infer(live, &["RDFS"])?)
}

/// `RDF.BULK_INSERT` and `GRAPH.COPY` do not register a graph.
fn inference_registers_the_graph(live: &mut Live) -> Outcome {
    let turtle = format!("{PREFIXES} :Dog rdfs:subClassOf :Animal . :Rex a :Dog .");
    live.insert(&turtle, &["FORMAT", "turtle"])?;
    let graph = live.graph().to_owned();
    let is_listed = |live: &mut Live| -> Result<bool, Failure> {
        live.send(redis::cmd("SISMEMBER").arg("rdf:graphs").arg(&graph))
    };
    let _: i64 = live.send(redis::cmd("SREM").arg("rdf:graphs").arg(&graph))?;
    check_eq("listed before", &false, &is_listed(live)?)?;
    check_eq("new statements", &1, &infer(live, &[])?)?;
    check_eq("listed after", &true, &is_listed(live)?)
}

const INFERRED: &str = "http://example.org/inferred";

/// The statements in the default graph or a named one, sorted
fn statements(live: &mut Live, graph: Option<&str>) -> Result<Vec<String>, Failure> {
    let pattern = graph.map_or_else(
        || "?s ?p ?o".to_owned(),
        |graph| format!("GRAPH <{graph}> {{ ?s ?p ?o }}"),
    );
    match live.query(&format!("SELECT ?s ?p ?o {{ {pattern} }}"))? {
        SparqlResults::Select { rows, .. } => {
            let mut rows: Vec<_> = rows.iter().map(|row| format!("{row:?}")).collect();
            rows.sort();
            Ok(rows)
        }
        SparqlResults::Ask(_) => Err(Failure::Wrong("expected rows".into())),
    }
}

/// All nodes and the relationships of the default graph, with their labels and properties
fn stored(live: &mut Live) -> Result<Vec<String>, Failure> {
    [
        "MATCH (n) RETURN n ORDER BY id(n)",
        "MATCH ()-[r]->() WHERE type(r) <> 'rdf:named' RETURN r ORDER BY id(r)",
    ]
    .into_iter()
    .map(|query| {
        let mut command = redis::cmd("GRAPH.RO_QUERY");
        command.arg(live.graph()).arg(query);
        // The last part has the time of the query.
        let (_, rows, _): (redis::Value, redis::Value, redis::Value) = live.send(&command)?;
        Ok(format!("{rows:?}"))
    })
    .collect()
}

/// Rules that use the results of each other, with literals, lists and blank nodes
const FAMILY: &str = "\
    :Dog rdfs:subClassOf :Mammal . :Mammal rdfs:subClassOf :Animal . :Rex a :Dog .
    :owns rdfs:subPropertyOf :has ; rdfs:domain :Person ; rdfs:range :Pet . :Ann :owns :Rex, _:cat .
    :name rdfs:subPropertyOf :title . :Ann :name 'Ann' . :Rex :name 'Rex' ; :title 'Sir' .
    :toys rdfs:subPropertyOf :things . :Rex :toys ( 1 'b' ) .
    :near a owl:SymmetricProperty . :Ann :near :Rex . :Rex a :Pet .";

fn inference_into_a_graph_leaves_the_default_graph(live: &mut Live) -> Outcome {
    live.insert(&format!("{PREFIXES}{FAMILY}"), &["FORMAT", "turtle"])?;
    // Properties have the last value that was written, and deletions could restore another one.
    for value in ["'old'", "'current'", "( 1 2 )", "( 3 )"] {
        live.insert(
            &format!("{PREFIXES} :Ann :title {value} ; :things {value} . :Rex :things {value} ."),
            &["FORMAT", "turtle"],
        )?;
    }
    let (before, stored_before) = (statements(live, None)?, stored(live)?);
    let options = ["RDFS", "OWL", "INTO", INFERRED];
    let inserted = infer(live, &options)?;
    let inferred = statements(live, Some(INFERRED))?;
    check_eq("number of results", &(inferred.len() as i64), &inserted)?;
    check_eq("default graph", &before, &statements(live, None)?)?;
    check_eq("nodes and relationships", &stored_before, &stored(live)?)?;
    live.expect(
        &format!(
            "{PREFIXES} ASK {{ GRAPH <{INFERRED}> {{
                :Rex a :Animal . :Ann a :Person . :Rex :near :Ann . :Rex :title 'Rex' }}
             FILTER NOT EXISTS {{ GRAPH <{INFERRED}> {{ :Rex a :Pet }} }} }}"
        ),
        &ask(true),
    )?;
    check_eq("the same results again", &inserted, &infer(live, &options)?)?;
    check_eq("second run", &inferred, &statements(live, Some(INFERRED))?)?;
    check_eq("nodes and relationships", &stored_before, &stored(live)?)?;

    // Both graphs together, as documented
    live.update("COPY DEFAULT TO <http://example.org/data>")?;
    let animals = "{ ?x a :Animal }";
    for query in [
        format!("SELECT ?x {{ {animals} UNION {{ GRAPH <{INFERRED}> {animals} }} }}"),
        format!("SELECT ?x FROM <http://example.org/data> FROM <{INFERRED}> {animals}"),
    ] {
        live.expect(
            &format!("{PREFIXES} {query}"),
            &select(&["x"], &[["<http://example.org/Rex>"]]),
        )?;
    }

    // Without `INTO`, the default graph has both.
    check_eq("new statements", &inserted, &infer(live, &["RDFS", "OWL"])?)?;
    let mut both = [before, inferred].concat();
    both.sort();
    check_eq("both graphs", &both, &statements(live, None)?)
}

fn inference_into_a_graph_replaces_old_results(live: &mut Live) -> Outcome {
    live.insert(&format!("{PREFIXES}{FAMILY}"), &["FORMAT", "turtle"])?;
    let options = ["INTO", INFERRED];
    infer(live, &options)?;
    live.update(&format!(
        "{PREFIXES} DELETE DATA {{ :Mammal rdfs:subClassOf :Animal }} ; \
         INSERT DATA {{ :Dog rdfs:subClassOf :Friend }}"
    ))?;
    infer(live, &options)?;
    live.expect(
        &format!("{PREFIXES} SELECT ?c {{ GRAPH <{INFERRED}> {{ :Rex a ?c }} }}"),
        &select(
            &["c"],
            &[
                ["<http://example.org/Mammal>"],
                ["<http://example.org/Friend>"],
            ],
        ),
    )?;
    // A run without results leaves an empty graph.
    live.update(&format!(
        "{PREFIXES} DELETE WHERE {{ ?s rdfs:subClassOf ?o }} ; DELETE WHERE {{ ?s rdfs:subPropertyOf ?o }} ; \
         DELETE WHERE {{ ?s rdfs:domain ?o }} ; DELETE WHERE {{ ?s rdfs:range ?o }}"
    ))?;
    let before = statements(live, None)?;
    check_eq("no results", &0, &infer(live, &options)?)?;
    check_eq("empty graph", &0, &statements(live, Some(INFERRED))?.len())?;
    check_eq("default graph", &before, &statements(live, None)?)
}

fn inference_into_a_graph_keeps_statements_of_users(live: &mut Live) -> Outcome {
    let data = "http://example.org/data";
    let trig = format!("{PREFIXES}{FAMILY} <{data}> {{ :a :b :c }}");
    live.insert(&trig, &["FORMAT", "trig"])?;
    let refused = |live: &mut Live, graph: &str| {
        let before = [statements(live, None)?, statements(live, Some(graph))?];
        let mut command = redis::cmd("RDF.INFER");
        command.arg(live.graph()).arg("INTO").arg(graph);
        match live.send::<redis::Value>(&command) {
            Err(error) if format!("{error:?}").contains("RDF.INFER did not write") => {}
            other => return Err(Failure::Wrong(format!("a graph with data: {other:?}"))),
        }
        let after = [statements(live, None)?, statements(live, Some(graph))?];
        check_eq("nothing changes", &before, &after)
    };
    refused(live, data)?;
    infer(live, &["INTO", INFERRED])?;
    check_eq("other graphs", &1, &statements(live, Some(data))?.len())?;
    // The user adds a statement to the results.
    live.update(&format!(
        "INSERT DATA {{ GRAPH <{INFERRED}> {{ <urn:a> <urn:b> 1 }} }}"
    ))?;
    refused(live, INFERRED)?;
    // The user inserts a statement that is a result, too.
    let result = format!("{PREFIXES} INSERT DATA {{ GRAPH <{INFERRED}> {{ :Rex a :Animal }} }}");
    let copy = format!(
        "{PREFIXES} INSERT {{ GRAPH <{INFERRED}> {{ ?s a :Animal }} }} WHERE {{ ?s :name 'Rex' }}"
    );
    for update in [Some(&result), Some(&copy), None] {
        live.update(&format!("DROP GRAPH <{INFERRED}>"))?;
        infer(live, &["INTO", INFERRED])?;
        match update {
            Some(update) => drop(live.update(update)?),
            None => {
                let trig = format!("{PREFIXES} <{INFERRED}> {{ :Rex a :Animal }}");
                drop(live.insert(&trig, &["FORMAT", "trig"])?);
            }
        }
        refused(live, INFERRED)?;
    }
    live.update(&format!("DROP GRAPH <{INFERRED}>"))?;
    infer(live, &["INTO", INFERRED])?;
    for options in [&["INTO"][..], &["INTO", "a"], &["INTO", "urn:x> { } #"]] {
        let mut command = redis::cmd("RDF.INFER");
        command.arg(live.graph()).arg(options);
        live.expect_error(&command)?;
    }
    Ok(())
}

/// "Restore Inferred Statements" in `COMMANDS.md`
fn inferred_graph_can_be_restored_from_an_export(live: &mut Live) -> Outcome {
    let trig = format!("{PREFIXES}{FAMILY} <http://example.org/data> {{ :a :b :c }}");
    live.insert(&trig, &["FORMAT", "trig"])?;
    let mut command = redis::cmd("RDF.INFER");
    command.arg(live.graph());
    command.arg(&["RDFS", "OWL", "INTO", INFERRED]);
    let [_, inserted]: [i64; 2] = live.send(&command)?;
    let all = "SELECT ?g ?s ?p ?o { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } }";
    let expected = live.query(all)?;

    let mut export = redis::cmd("RDF.EXPORT");
    let (cursor, document): (String, String) = live.send(export.arg(live.graph()))?;
    check_eq("cursor after the only page", &"0", &cursor.as_str())?;
    let file = live.write_fixture("inferred.nq", &document)?;
    live.send::<()>(redis::cmd("GRAPH.DELETE").arg(live.graph()))?;
    let mut import = redis::cmd("RDF.BULK_INSERT");
    import.arg(live.graph()).arg(file);
    live.send::<Vec<i64>>(import.arg(&["FORMAT", "nquads", "BATCH", "200"]))?;
    live.expect(all, &expected)?;

    // The results have lost their marks.
    match live.send::<redis::Value>(&command) {
        Err(error) if format!("{error:?}").contains("RDF.INFER did not write") => {}
        other => return Err(Failure::Wrong(format!("results without marks: {other:?}"))),
    }
    live.expect(all, &expected)?;
    live.update(&format!("DROP GRAPH <{INFERRED}>"))?;
    let [_, restored]: [i64; 2] = live.send(&command)?;
    check_eq("restored results", &inserted, &restored)?;
    live.expect(all, &expected)?;

    // Later runs replace the results again, and keep what the user has written.
    live.update(&format!(
        "{PREFIXES} DELETE DATA {{ :Mammal rdfs:subClassOf :Animal }}"
    ))?;
    let data = "http://example.org/data";
    let before = [statements(live, None)?, statements(live, Some(data))?];
    live.send::<redis::Value>(&command)?;
    for (class, is_result) in [("Animal", false), ("Mammal", true)] {
        live.expect(
            &format!("{PREFIXES} ASK {{ GRAPH <{INFERRED}> {{ :Rex a :{class} }} }}"),
            &ask(is_result),
        )?;
    }
    let after = [statements(live, None)?, statements(live, Some(data))?];
    check_eq("statements of the user", &before, &after)
}
