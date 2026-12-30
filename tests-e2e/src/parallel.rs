//! Queries that run while other clients work.

use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::{diff, select, RowOrder, SparqlResults};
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
    test_a_timeout_of_zero_is_an_error,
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

fn objects(value: &str) -> SparqlResults {
    select(&["o"], &[[format!("\"{value}\"")]])
}

/// Check the answer that another connection got.
fn check_answer(json: &str, expected: &SparqlResults) -> Outcome {
    let actual = SparqlResults::from_json(json).map_err(Failure::Wrong)?;
    diff(expected, &actual, RowOrder::Any).map_or(Ok(()), |text| Err(Failure::Wrong(text)))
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
                check_answer(&answer, &objects("fast"))?;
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

/// A long query needs some time before it reads the graph. Meanwhile, a script deletes the
/// statement, and inserts another one later.
fn test_queries_see_all_changes_of_a_command_or_none(live: &mut Live) -> Outcome {
    const SCRIPT: &str = "redis.call('RDF.DELETE', KEYS[1], '*', '<urn:p>', '*') \
                          local start = os.clock() \
                          while os.clock() < start + 0.3 do end \
                          redis.call('RDF.INSERT', KEYS[1], '<urn:s> <urn:p> \"x\" .')";
    live.load("<urn:s> <urn:p> \"x\" .")?;
    let mut script = redis::cmd("EVAL");
    script.arg(SCRIPT).arg(1).arg(live.graph());
    let mut writer = live.connect()?;
    for (round, delay) in [2, 5, 10, 20].repeat(3).into_iter().enumerate() {
        // `FalkorDB` keeps the plans of queries that it knows.
        let parts: String = (0..60)
            .map(|index| format!(" OPTIONAL {{ <urn:s> <urn:q{round}_{index}> ?v{index} }}"))
            .collect();
        let sparql = format!("SELECT ?o {{ <urn:s> <urn:p> ?o{parts} }}");
        thread::scope(|scope| {
            let writer = scope.spawn(|| {
                thread::sleep(Duration::from_millis(delay));
                Ok(script.query::<()>(&mut writer)?)
            });
            live.expect(&sparql, &objects("x"))?;
            joined(writer)
        })?;
    }
    Ok(())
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
                (Ok(answer), None) => check_answer(answer, &objects("x")).is_ok(),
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
    answers
        .iter()
        .try_for_each(|answer| check_answer(answer, &objects("one")))
}

fn test_queries_work_in_transactions_and_scripts(live: &mut Live) -> Outcome {
    live.load("<urn:s> <urn:p> \"x\" .")?;
    let graph = live.graph().to_owned();
    let command = query(&graph, OBJECTS);
    let mut script = redis::cmd("EVAL");
    script
        .arg("return redis.call('RDF.QUERY', KEYS[1], ARGV[1])")
        .arg(1)
        .arg(&graph)
        .arg(OBJECTS);
    check_answer(&live.send::<String>(&script)?, &objects("x"))?;
    live.send::<()>(&redis::cmd("MULTI"))?;
    live.send::<()>(&command)?;
    let answers: Vec<String> = live.send(&redis::cmd("EXEC"))?;
    check_eq("answers", &1, &answers.len())?;
    check_answer(&answers[0], &objects("x"))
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
                    let value = format!("value {index}");
                    for _ in 0..20 {
                        let answer: String = query(graph, &sparql).query(&mut connection)?;
                        check_answer(&answer, &objects(&value))?;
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

/// Without a check, 300 slow queries would run although nobody waits for them.
fn test_clients_can_leave_during_a_query(live: &mut Live) -> Outcome {
    load_slow_data(live)?;
    live.load("<urn:s> <urn:p> \"x\" .")?;
    let mut slow = query(live.graph(), SLOW);
    slow.arg("TIMEOUT").arg(1_000);
    let clients = (0..300)
        .map(|_| {
            let mut client = TcpStream::connect(("127.0.0.1", live.port()))?;
            client.write_all(&slow.get_packed_command())?;
            Ok(client)
        })
        .collect::<Result<Vec<_>, std::io::Error>>()
        .map_err(|error| Failure::Broken(format!("a client failed: {error}")))?;
    thread::sleep(Duration::from_millis(300));
    drop(clients);
    let start = Instant::now();
    live.expect(OBJECTS, &objects("x"))?;
    check_eq(
        "the abandoned queries do not run",
        &true,
        &(start.elapsed() < Duration::from_secs(4)),
    )
}

fn test_a_timeout_of_zero_is_an_error(live: &mut Live) -> Outcome {
    live.load("<urn:s> <urn:p> \"x\" .")?;
    let mut command = query(live.graph(), OBJECTS);
    command.arg("TIMEOUT").arg(0);
    live.connect()?.expect_timeout(&command).map(drop)
}
