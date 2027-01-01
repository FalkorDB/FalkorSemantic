//! More rows than `FalkorDB` returns. The setting is for the whole server, and cases run one by one.

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

use super::Outcome;

pub const BEHAVIOUR: &[Case] = cases![Behaviour:
    test_results_are_never_cut_off_without_an_error,
];

const STATEMENTS: usize = 30;
const LIMIT: usize = 20;

const SELECT: &str = "SELECT ?s { ?s <urn:p> ?o }";
const CONSTRUCT: &str = "CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }";
const UPDATE: &str = "DELETE { ?s <urn:p> ?o } INSERT { ?s <urn:q> ?o } WHERE { ?s <urn:p> ?o }";

fn config(live: &mut Live, args: &[&str]) -> Result<redis::Value, Failure> {
    live.send(redis::cmd("GRAPH.CONFIG").arg(args))
}

fn set_limit(live: &mut Live, limit: usize) -> Outcome {
    config(live, &["SET", "RESULTSET_SIZE", &limit.to_string()]).map(drop)
}

fn rows(live: &mut Live, query: &str) -> Result<usize, Failure> {
    let mut command = redis::cmd("RDF.QUERY");
    command.arg(live.graph()).arg(query).arg("FORMAT");
    let is_graph = query.starts_with("CONSTRUCT");
    command.arg(if is_graph { "turtle" } else { "csv" });
    let text: String = live.send(&command)?;
    Ok(text.lines().filter(|line| line.contains("urn:s")).count())
}

fn expect_limit_error(live: &mut Live, command: &redis::Cmd) -> Outcome {
    match live.send::<redis::Value>(command) {
        Err(Failure::Wrong(error)) if error.contains("RESULTSET_SIZE") => Ok(()),
        other => Err(Failure::Wrong(format!("no error for the limit: {other:?}"))),
    }
}

fn expect_statements(live: &mut Live, predicate: &str, expected: usize) -> Outcome {
    let query = format!("MATCH ()-[r]->() WHERE r.predicate = '{predicate}' RETURN count(r)");
    let count = live.cypher::<usize>(&query)?;
    check_eq(predicate, &vec![vec![expected]], &count)
}

fn test_results_are_never_cut_off_without_an_error(live: &mut Live) -> Outcome {
    let result = check_limits(live);
    // The next cases need all rows, even if this one failed.
    config(live, &["SET", "RESULTSET_SIZE", "-1"])?;
    result?;
    check_eq("rows", &STATEMENTS, &rows(live, SELECT)?)?;
    check_eq("statements", &STATEMENTS, &rows(live, CONSTRUCT)?)?;
    live.update(UPDATE)?;
    expect_statements(live, "urn:p", 0)?;
    expect_statements(live, "urn:q", STATEMENTS)
}

fn check_limits(live: &mut Live) -> Outcome {
    let statements: String = (0..STATEMENTS)
        .map(|n| format!("<urn:s{n}> <urn:p> <urn:o{n}> .\n"))
        .collect();
    live.load(&statements)?;

    set_limit(live, LIMIT)?;
    let larger = format!("{SELECT} LIMIT {}", LIMIT + 1);
    for query in [SELECT, CONSTRUCT, &larger] {
        let mut command = redis::cmd("RDF.QUERY");
        expect_limit_error(live, command.arg(live.graph()).arg(query))?;
        // In a transaction, the query runs in the main thread.
        let mut pipe = redis::pipe();
        pipe.atomic().cmd("RDF.QUERY").arg(live.graph()).arg(query);
        let result = pipe.query::<redis::Value>(&mut live.connect()?);
        let is_error =
            matches!(&result, Err(error) if error.to_string().contains("RESULTSET_SIZE"));
        check_eq(
            &format!("error in a transaction, {result:?}"),
            &true,
            &is_error,
        )?;
    }
    for atomic in [&[][..], &["ATOMIC"]] {
        let mut update = redis::cmd("RDF.UPDATE");
        update.arg(live.graph()).arg(UPDATE).arg(atomic);
        expect_limit_error(live, &update)?;
        expect_statements(live, "urn:p", STATEMENTS)?;
        expect_statements(live, "urn:q", 0)?;
    }
    // These results are complete.
    let union = "SELECT ?s { { ?s <urn:p> ?o } UNION { ?s <urn:q> ?o } }";
    let name_with_union = "SELECT ?UNIONED ?s { ?s <urn:p> ?UNIONED }";
    for query in [SELECT, union, name_with_union] {
        let limited = format!("{query} LIMIT {LIMIT}");
        check_eq(&limited, &LIMIT, &rows(live, &limited)?)?;
    }
    let count = live.query("SELECT (COUNT(*) AS ?n) { ?s ?p ?o }")?;
    check_eq("count", &true, &format!("{count:?}").contains("30"))?;

    // FalkorDB then returns no rows at all.
    set_limit(live, 0)?;
    let mut command = redis::cmd("RDF.QUERY");
    expect_limit_error(live, command.arg(live.graph()).arg(SELECT))
}
