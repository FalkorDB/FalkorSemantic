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
    // `live.send` would report the time limit as a broken run.
    let mut client = live.connect()?;
    let reply = redis::cmd("RDF.INFER")
        .arg(live.graph())
        .arg(&["RDFS", "OWL", "TIMEOUT", "2000"])
        .query::<Vec<i64>>(&mut client);
    let error = reply.map_or_else(|error| error.to_string(), |reply| format!("{reply:?}"));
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
