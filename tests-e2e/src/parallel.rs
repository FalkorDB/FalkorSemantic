//! Queries that run while other clients work.

use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::{select, SparqlResults};
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

use super::Outcome;

pub const BEHAVIOUR: &[Case] = cases![Behaviour:
    test_slow_queries_do_not_block_other_clients,
    test_queries_see_all_changes_of_a_command_or_none,
    test_parallel_queries_have_the_permissions_of_the_client,
    test_parallel_queries_use_the_database_of_the_client,
    test_queries_work_in_transactions_and_scripts,
    test_more_queries_than_threads_get_their_own_results,
    test_clients_can_leave_during_a_query,
];

/// This takes much longer than its timeout.
const SLOW: &str = "SELECT (COUNT(*) AS ?n) { ?a ?p ?x . ?b ?p ?y . ?c ?p ?z . ?d ?p ?w \
                    FILTER(?x < ?y && ?y < ?z && ?z < ?w) }";
const OBJECTS: &str = "SELECT ?o { <urn:s> <urn:p> ?o }";

fn query(graph: &str, sparql: &str) -> redis::Cmd {
    let mut command = redis::cmd("RDF.QUERY");
    command.arg(graph).arg(sparql);
    command
}

fn subjects(count: usize, value: &str) -> String {
    (0..count)
        .map(|index| format!("<urn:s{index}> <urn:p> \"{value}\" .\n"))
        .collect()
}

fn objects(value: &str) -> SparqlResults {
    select(&["o"], &[[format!("\"{value}\"")]])
}

fn joined<T>(thread: thread::ScopedJoinHandle<'_, Result<T, Failure>>) -> Result<T, Failure> {
    thread
        .join()
        .map_err(|_| Failure::Broken("a client panicked".into()))?
}

fn load_slow_data(live: &mut Live) -> Outcome {
    let data: String = (0..500)
        .map(|index| format!("<urn:s{index}> <urn:p> \"{index}\" .\n"))
        .collect();
    live.load(&data)
}

fn test_slow_queries_do_not_block_other_clients(live: &mut Live) -> Outcome {
    load_slow_data(live)?;
    live.load("<urn:s> <urn:p> \"fast\" .")?;
    let mut slow = query(live.graph(), SLOW);
    slow.arg("TIMEOUT").arg(3_000);
    let fast = query(live.graph(), OBJECTS);
    let (mut connection, mut other) = (live.connect()?, live.connect()?);
    let is_over = AtomicBool::new(false);
    let answers = thread::scope(|scope| {
        let other = scope.spawn(|| {
            thread::sleep(Duration::from_millis(200));
            let mut answers = 0;
            while !is_over.load(Ordering::Relaxed) {
                let answer: String = fast.query(&mut other)?;
                if !answer.contains("\"fast\"") {
                    return Err(Failure::Wrong(answer));
                }
                answers += 1;
            }
            Ok(answers)
        });
        let error = connection.expect_timeout(&slow);
        is_over.store(true, Ordering::Relaxed);
        error?;
        joined(other)
    })?;
    // One of them can have waited for the slow query.
    check_eq("answers during the slow query", &true, &(answers > 10))
}

/// An update deletes and inserts with several queries, and so does a transaction.
fn test_queries_see_all_changes_of_a_command_or_none(live: &mut Live) -> Outcome {
    const SUBJECTS: usize = 20;
    const COUNT: &str = "SELECT (COUNT(*) AS ?n) (COUNT(DISTINCT ?o) AS ?values) { ?s <urn:p> ?o }";
    live.load(&subjects(SUBJECTS, "a"))?;
    let graph = live.graph().to_owned();
    let integer = |n| format!("\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
    let expected = select(&["n", "values"], &[[integer(SUBJECTS), integer(1)]]);
    let mut writer = live.connect()?;
    thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let end = Instant::now() + Duration::from_secs(4);
            let mut values = ["a", "b"];
            for round in 0.. {
                if Instant::now() > end {
                    break;
                }
                let [old, new] = values;
                if round % 2 == 0 {
                    redis::cmd("RDF.UPDATE")
                        .arg(&graph)
                        .arg(format!(
                            "DELETE {{ ?s <urn:p> \"{old}\" }} INSERT {{ ?s <urn:p> \"{new}\" }} \
                             WHERE {{ ?s <urn:p> \"{old}\" }}"
                        ))
                        .query::<redis::Value>(&mut writer)?;
                } else {
                    let mut transaction = redis::pipe();
                    transaction.atomic();
                    transaction.cmd("RDF.DELETE").arg(&[
                        &graph,
                        "*",
                        "<urn:p>",
                        &format!("\"{old}\""),
                    ]);
                    transaction
                        .cmd("RDF.INSERT")
                        .arg(&graph)
                        .arg(subjects(SUBJECTS, new));
                    transaction.query::<redis::Value>(&mut writer)?;
                }
                values.reverse();
            }
            Ok::<_, Failure>(())
        });
        while !writer.is_finished() {
            live.expect(COUNT, &expected)?;
        }
        joined(writer)
    })
}

fn test_parallel_queries_have_the_permissions_of_the_client(live: &mut Live) -> Outcome {
    live.load("<urn:s> <urn:p> \"x\" .")?;
    let graph = live.graph().to_owned();
    let user = format!("{graph}_user");
    let mut admin = live.connect()?;
    let password: String = redis::cmd("ACL").arg("GENPASS").query(&mut admin)?;
    let result = (|| {
        for (change, error) in [
            (&[][..], None),
            (&["-graph.ro_query"], Some("has no permissions to run")),
        ] {
            redis::cmd("ACL")
                .arg(&["SETUSER", &user, "reset", "on"])
                .arg(format!(">{password}"))
                .arg(format!("~{graph}"))
                .arg(&["+rdf.query", "+graph.ro_query"])
                .arg(change)
                .query::<()>(&mut admin)?;
            let mut client = live.connect()?;
            redis::cmd("AUTH")
                .arg(&[&user, &password])
                .query::<()>(&mut client)?;
            let result = query(&graph, OBJECTS).query::<String>(&mut client);
            let is_expected = match (&result, error) {
                (Ok(answer), None) => answer.contains("\"x\""),
                (Err(actual), Some(error)) => actual.to_string().contains(error),
                _ => false,
            };
            // The test user cannot run the check of the connection at the end.
            redis::cmd("ACL")
                .arg(&["SETUSER", &user, "+@all", "~*"])
                .query::<()>(&mut admin)?;
            if !is_expected {
                return Err(Failure::Wrong(format!("{change:?}: {result:?}")));
            }
        }
        Ok(())
    })();
    redis::cmd("ACL")
        .arg(&["DELUSER", &user])
        .query::<()>(&mut admin)?;
    result
}

fn test_parallel_queries_use_the_database_of_the_client(live: &mut Live) -> Outcome {
    live.load("<urn:s> <urn:p> \"zero\" .")?;
    let mut other = live.connect()?;
    let graph = live.graph().to_owned();
    redis::cmd("SELECT").arg(1).query::<()>(&mut other)?;
    redis::cmd("RDF.INSERT")
        .arg(&graph)
        .arg("<urn:s> <urn:p> \"one\" .")
        .query::<redis::Value>(&mut other)?;
    let command = query(&graph, OBJECTS);
    let answers = thread::scope(|scope| {
        let other = scope.spawn(|| {
            let answers: Result<Vec<String>, _> =
                (0..200).map(|_| command.query(&mut other)).collect();
            redis::cmd("DEL").arg(&graph).query::<()>(&mut other)?;
            Ok::<_, Failure>(answers?)
        });
        for _ in 0..200 {
            live.expect(OBJECTS, &objects("zero"))?;
        }
        joined(other)
    })?;
    let is_right = answers.iter().all(|answer| answer.contains("\"one\""));
    check_eq("answers of database 1", &true, &is_right)
}

fn test_queries_work_in_transactions_and_scripts(live: &mut Live) -> Outcome {
    live.load("<urn:s> <urn:p> \"x\" .")?;
    let graph = live.graph().to_owned();
    let command = query(&graph, OBJECTS);
    let expected: String = live.send(&command)?;
    let mut script = redis::cmd("EVAL");
    script
        .arg("return redis.call('RDF.QUERY', KEYS[1], ARGV[1])")
        .arg(1)
        .arg(&graph)
        .arg(OBJECTS);
    check_eq("script", &expected, &live.send::<String>(&script)?)?;
    live.send::<()>(&redis::cmd("MULTI"))?;
    live.send::<()>(&command)?;
    let answers: Vec<String> = live.send(&redis::cmd("EXEC"))?;
    check_eq("transaction", &vec![expected], &answers)
}

/// `FalkorDB` rejects queries of a missing graph at once, while others wait for a thread.
fn test_more_queries_than_threads_get_their_own_results(live: &mut Live) -> Outcome {
    const CLIENTS: usize = 80;
    live.load(
        &(0..CLIENTS)
            .map(|index| format!("<urn:s> <urn:p{index}> \"value {index}\" .\n"))
            .collect::<String>(),
    )?;
    let graph = live.graph().to_owned();
    let missing = format!("{graph}_missing");
    let connections = (0..CLIENTS)
        .map(|_| live.connect())
        .collect::<Result<Vec<_>, _>>()?;
    thread::scope(|scope| {
        let (graph, missing) = (&graph, &missing);
        let clients: Vec<_> = connections
            .into_iter()
            .enumerate()
            .map(|(index, mut connection)| {
                scope.spawn(move || {
                    let sparql = format!("SELECT ?o {{ <urn:s> <urn:p{index}> ?o }}");
                    let value = format!("\"value {index}\"");
                    for _ in 0..20 {
                        let answer: String = query(graph, &sparql).query(&mut connection)?;
                        if !answer.contains(&value) {
                            return Err(Failure::Wrong(format!("{value}: {answer}")));
                        }
                        let error = query(missing, &sparql).query::<String>(&mut connection);
                        if !matches!(&error, Err(error) if error.to_string().contains("empty key"))
                        {
                            return Err(Failure::Wrong(format!("missing graph: {error:?}")));
                        }
                    }
                    Ok(())
                })
            })
            .collect();
        clients.into_iter().try_for_each(joined)
    })
}

fn test_clients_can_leave_during_a_query(live: &mut Live) -> Outcome {
    load_slow_data(live)?;
    live.load("<urn:s> <urn:p> \"x\" .")?;
    let mut slow = query(live.graph(), SLOW);
    slow.arg("TIMEOUT").arg(500);
    for _ in 0..30 {
        let mut client = TcpStream::connect(("127.0.0.1", live.port()))
            .map_err(|error| Failure::Broken(format!("no connection: {error}")))?;
        client
            .write_all(&slow.get_packed_command())
            .map_err(|error| Failure::Broken(format!("cannot send: {error}")))?;
    }
    live.expect(OBJECTS, &objects("x"))?;
    // This one waits until some of them have ended.
    live.connect()?.expect_timeout(&slow).map(drop)
}
