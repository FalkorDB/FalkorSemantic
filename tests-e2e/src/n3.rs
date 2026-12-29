//! Cases for Notation3, of which only what RDF can represent is stored.

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::{ask, select};
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

type Outcome = Result<(), Failure>;

pub const CASES: &[Case] = cases![Behaviour:
    n3_formulas_are_named_graphs,
    n3_reports_what_it_leaves_out,
    n3_is_read_from_files,
];

const RULE: &str = "@prefix : <http://e.org/> .
    :a = :b . :c is :parent of :d .
    { :a :p 1 . :b :p 'x'@en } => { :a :q (1 2) } .";

const CHECK: &str = "PREFIX : <http://e.org/>
    PREFIX log: <http://www.w3.org/2000/10/swap/log#>
    PREFIX owl: <http://www.w3.org/2002/07/owl#>
    PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
    ASK {
        ?if log:implies ?then . :a owl:sameAs :b . :d :parent :c .
        GRAPH ?if { :a :p 1 . :b :p 'x'@en }
        GRAPH ?then { :a :q ?list . ?list rdf:rest*/rdf:first 2 }
        FILTER NOT EXISTS { :a :p ?value }
    }";

fn insert(live: &mut Live, data: &str, options: &[&str]) -> Result<Vec<i64>, Failure> {
    let mut command = redis::cmd("RDF.INSERT");
    command.arg(live.graph()).arg(data).arg(options);
    live.send(&command)
}

fn n3_formulas_are_named_graphs(live: &mut Live) -> Outcome {
    for options in [&["FORMAT", "n3"][..], &["FORMAT", "N3", "ATOMIC"]] {
        let reply = insert(live, RULE, options)?;
        check_eq("statements", &10, &reply[0])?;
        check_eq("errors and left out", &vec![0, 0], &reply[2..].to_vec())?;
        live.expect(CHECK, &ask(true))?;
        live.send::<()>(redis::cmd("RDF.UPDATE").arg(live.graph()).arg("CLEAR ALL"))?;
    }
    Ok(())
}

fn n3_reports_what_it_leaves_out(live: &mut Live) -> Outcome {
    let data = "@prefix : <http://e.org/> .
        :a a :Man . { ?x a :Man . :Man :is :T } => { ?x a :Mortal } .
        :b :list (1 ?y) . :c :p 3 .";
    let reply = insert(live, data, &["FORMAT", "n3"])?;
    check_eq("reply", &(2, 0, 9), &(reply[0], reply[2], reply[3]))?;
    live.expect_ordered(
        "SELECT ?s { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } } ORDER BY ?s",
        &select(&["s"], &[["<http://e.org/a>"], ["<http://e.org/c>"]]),
    )?;
    // The example of `COMMANDS.md`
    let data = "@prefix : <http://example.org/> .
        :alice a :Woman .
        { :alice a :Woman } => { :alice a :Person } .
        { ?x a :Woman } => { ?x a :Person } .";
    let reply = insert(live, data, &["FORMAT", "n3"])?;
    check_eq("reply", &vec![4, 4, 0, 3], &reply)?;
    let only_rules = "{ ?x ?p ?y } => { ?y ?p ?x } .";
    let reply = insert(live, only_rules, &["FORMAT", "n3"])?;
    check_eq("reply", &vec![0, 0, 0, 3], &reply)?;
    // Without `FORMAT`, this is an error as before.
    let mut command = redis::cmd("RDF.INSERT");
    command.arg(live.graph()).arg(only_rules);
    live.expect_error(&command)?;
    let mut command = redis::cmd("RDF.INSERT");
    command.arg(live.graph()).arg("{ <a> <b> <c> } .");
    command.arg("FORMAT").arg("n3");
    live.expect_error(&command)
}

fn n3_is_read_from_files(live: &mut Live) -> Outcome {
    let path = live.write_fixture(&format!("{}.n3", live.graph()), RULE)?;
    let mut command = redis::cmd("RDF.BULK_INSERT");
    command.arg(live.graph()).arg(&path);
    let reply: Vec<i64> = live.send(&command)?;
    check_eq("statements", &10, &reply[0])?;
    check_eq("errors", &0, &reply[2])?;
    check_eq("left out", &Some(&0), &reply.get(5))?;
    live.expect(CHECK, &ask(true))
}
