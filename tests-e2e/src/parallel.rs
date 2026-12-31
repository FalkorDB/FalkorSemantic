//! Queries that run while other clients work.

use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::{diff, select, RowOrder, SparqlResults};
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

use super::Outcome;

pub const BEHAVIOUR: &[Case] = cases![Behaviour:
    test_slow_queries_do_not_block_other_clients,
    test_queries_with_several_steps_do_not_block_other_clients,
    test_busy_clients_do_not_hold_up_queries_with_several_steps,
    test_steps_of_a_query_see_the_same_graph,
    test_queries_see_all_changes_of_a_command_or_none,
    test_parallel_queries_have_the_permissions_of_the_client,
    test_parallel_queries_use_the_database_of_the_client,
    test_queries_work_in_transactions_and_scripts,
    test_more_queries_than_threads_get_their_own_results,
    test_clients_can_leave_during_a_query,
    test_a_timeout_of_zero_is_an_error,
    test_a_timeout_can_end_while_another_client_works,
    test_a_timeout_of_an_update_pattern_has_a_code,
    test_a_timeout_of_any_step_has_a_code,
];

/// This takes much longer than its timeout.
const SLOW: &str = "SELECT (COUNT(*) AS ?n) { ?a ?p ?x . ?b ?p ?y . ?c ?p ?z . ?d ?p ?w \
                    FILTER(?x < ?y && ?y < ?z && ?z < ?w) }";
const OBJECTS: &str = "SELECT ?o { <urn:s> <urn:p> ?o }";
/// The same with several queries of `FalkorDB`
const OBJECTS_IN_STEPS: &str = "SELECT ?o { <urn:s> <urn:p>+ ?o FILTER(MD5(?o) != '') }";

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

/// The time of a slow query, and the longest time that another client waits for an answer meanwhile, if it
/// got one. If the slow one blocks the server, the other client waits as long.
fn longest_wait(
    live: &Live,
    slow: &redis::Cmd,
    fast: &redis::Cmd,
) -> Result<(Duration, Option<Duration>), Failure> {
    let (mut connection, mut other) = (live.connect()?, live.connect()?);
    let is_over = AtomicBool::new(false);
    let has_started = Barrier::new(2);
    thread::scope(|scope| {
        let other = scope.spawn(|| {
            let first = fast.query::<redis::Value>(&mut other);
            has_started.wait();
            first?;
            let mut longest = None;
            while !is_over.load(Ordering::Relaxed) {
                let start = Instant::now();
                fast.query::<redis::Value>(&mut other)?;
                longest = longest.max(Some(start.elapsed()));
            }
            Ok(longest)
        });
        has_started.wait();
        let start = Instant::now();
        let result = slow.query::<String>(&mut connection);
        let time = start.elapsed();
        is_over.store(true, Ordering::Relaxed);
        let longest = joined(other)?;
        result?;
        Ok((time, longest))
    })
}

/// The size of the circle of [`load_circle`]
const NODES: usize = 20_000;

/// The nodes `<urn:s0>`, `<urn:s1>` and so on in a circle, each with a number
fn load_circle(live: &mut Live) -> Outcome {
    let data: String = (0..NODES)
        .map(|index| {
            format!(
                "<urn:s{index}> <urn:next> <urn:s{}> .\n<urn:s{index}> <urn:p> \"{index}\" .\n",
                (index + 1) % NODES
            )
        })
        .collect();
    live.load(&data)
}

const LONG_PATH: &str = "SELECT (COUNT(*) AS ?n) { <urn:s0> <urn:next>* ?b }";

/// Each of these needs several queries of `FalkorDB`.
fn test_queries_with_several_steps_do_not_block_other_clients(live: &mut Live) -> Outcome {
    load_circle(live)?;
    let graph = live.graph().to_owned();
    // Changes of other graphs do not matter, except for a few names that share a counter with this graph.
    let others: Vec<String> = (0..3).map(|index| format!("{graph}_{index}")).collect();
    let inserts = others.iter().map(|other| {
        let mut insert = redis::cmd("RDF.INSERT");
        insert.arg(other).arg("<urn:s> <urn:p> 1 .");
        insert
    });
    let inserts: Vec<_> = inserts.collect();
    for sparql in [
        LONG_PATH,
        "SELECT (MAX(SHA256(?o)) AS ?n) { ?s <urn:p> ?o }",
        "DESCRIBE ?s { ?s <urn:p> ?o }",
    ] {
        let slow = query(&graph, sparql);
        for commands in [&[redis::cmd("PING")][..], &inserts] {
            let mut waits = Vec::new();
            let is_free = |(time, longest): &(Duration, Option<Duration>)| {
                longest.is_some_and(|longest| longest < *time / 2)
            };
            for fast in commands {
                waits.push(longest_wait(live, &slow, fast)?);
                if waits.last().is_some_and(is_free) {
                    break;
                }
            }
            check_eq(
                &format!("other clients work during {sparql}: {waits:?}"),
                &true,
                &waits.iter().any(is_free),
            )?;
        }
    }
    live.send::<()>(redis::cmd("DEL").arg(&others))
}

/// If other clients always run slow commands, a query must not wait for them before each of its steps.
fn test_busy_clients_do_not_hold_up_queries_with_several_steps(live: &mut Live) -> Outcome {
    const CLIENTS: usize = 2;
    load_circle(live)?;
    let slow = query(live.graph(), LONG_PATH);
    let mut connection = live.connect()?;
    let expected = format!("\"{NODES}\"^^<http://www.w3.org/2001/XMLSchema#integer>");
    let expected = select(&["n"], &[[&expected]]);
    check_answer(&slow.query::<String>(&mut connection)?, &expected)?;
    // These copy a graph and rename the copy.
    let others: Vec<String> = (0..CLIENTS)
        .map(|index| format!("{}_{index}", live.graph()))
        .collect();
    let is_over = AtomicBool::new(false);
    let started = Barrier::new(CLIENTS + 1);
    // Without one of them, the others would wait at the barrier forever.
    let connections = others.iter().map(|_| live.connect());
    let connections = connections.collect::<Result<Vec<_>, _>>()?;
    let result = thread::scope(|scope| {
        let mut writers = Vec::new();
        for (other, mut writer) in others.iter().zip(connections) {
            let (is_over, started) = (&is_over, &started);
            let mut update = redis::cmd("RDF.UPDATE");
            update
                .arg(other)
                .arg("DELETE WHERE { <urn:s> <urn:p> ?o } ; INSERT DATA { <urn:s> <urn:p> 2 }")
                .arg("ATOMIC");
            writers.push(scope.spawn(move || {
                started.wait();
                while !is_over.load(Ordering::Relaxed) {
                    update.query::<redis::Value>(&mut writer)?;
                }
                Ok(())
            }));
        }
        started.wait();
        // With a wait for each step, this reaches the time limit.
        let result = slow.query::<String>(&mut connection);
        is_over.store(true, Ordering::Relaxed);
        for writer in writers {
            joined(writer)?;
        }
        result.map_err(Failure::from)
    })?;
    check_answer(&result, &expected)?;
    live.send::<()>(redis::cmd("DEL").arg(&others))
}

/// Another client always moves both ends of a path at once, so each query must find one of them.
fn test_steps_of_a_query_see_the_same_graph(live: &mut Live) -> Outcome {
    const ROUNDS: usize = 150;
    let graph = live.graph().to_owned();
    live.load("<urn:a> <urn:next> <urn:b> .\n<urn:b> <urn:end> \"x\" .")?;
    let step = |from: &str, to: &str| {
        let mut rdf = redis::cmd("RDF.UPDATE");
        rdf.arg(&graph).arg(format!(
            "DELETE DATA {{ <urn:a> <urn:next> <{from}> . <{from}> <urn:end> \"x\" }} ; \
             INSERT DATA {{ <urn:a> <urn:next> <{to}> . <{to}> <urn:end> \"x\" }}"
        ));
        let mut cypher = redis::cmd("GRAPH.QUERY");
        cypher.arg(&graph).arg(format!(
            "MATCH (from:Resource {{uri: '{from}'}}) SET from.uri = '{to}'"
        ));
        [rdf, cypher]
    };
    let there = step("urn:b", "urn:c");
    let back = step("urn:c", "urn:b");
    let queries = [
        "SELECT ?o { <urn:a> <urn:next>+ ?m . ?m <urn:end> ?o }",
        "SELECT ?o { <urn:a> <urn:next> ?m . ?m <urn:end> ?o FILTER(SHA1(?o) != SHA1(STR(?m))) }",
    ];
    // Changes with SPARQL, and changes that the module does not see
    for kind in 0..2 {
        let mut writer = live.connect()?;
        let is_over = AtomicBool::new(false);
        thread::scope(|scope| {
            let writes = scope.spawn(|| {
                while !is_over.load(Ordering::Relaxed) {
                    there[kind].query::<redis::Value>(&mut writer)?;
                    back[kind].query::<redis::Value>(&mut writer)?;
                }
                Ok(())
            });
            let result = (0..ROUNDS)
                .try_for_each(|round| live.expect(queries[round % queries.len()], &objects("x")));
            is_over.store(true, Ordering::Relaxed);
            joined(writes)?;
            result
        })?;
    }
    Ok(())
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
            let results = [OBJECTS, OBJECTS_IN_STEPS]
                .map(|sparql| query(&graph, sparql).query::<String>(&mut client));
            let is_expected = results.iter().all(|result| match (result, error) {
                (Ok(answer), None) => check_answer(answer, &objects("x")).is_ok(),
                (Err(actual), Some(error)) => actual.to_string().contains(error),
                _ => false,
            });
            // The test user cannot run the check of the connection at the end.
            redis::cmd("ACL")
                .arg(&["SETUSER", &user, "+@all", "~*"])
                .query::<()>(&mut admin)?;
            if !is_expected {
                return Err(Failure::Wrong(format!("{change:?}: {results:?}")));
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
    let commands = [OBJECTS, OBJECTS_IN_STEPS].map(|sparql| query(&graph, sparql));
    let answers = thread::scope(|scope| {
        let other = scope.spawn(|| {
            let answers: Result<Vec<String>, _> = (0..200)
                .map(|round| commands[round % 2].query(&mut other))
                .collect();
            redis::cmd("DEL").arg(&graph).query::<()>(&mut other)?;
            Ok::<_, Failure>(answers?)
        });
        for _ in 0..100 {
            live.expect(OBJECTS, &objects("zero"))?;
            live.expect(OBJECTS_IN_STEPS, &objects("zero"))?;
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
                    // Each second one needs several queries of `FalkorDB`.
                    let repeat = ["", "+"][index % 2];
                    let sparql = format!("SELECT ?o {{ <urn:s> <urn:p{index}>{repeat} ?o }}");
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

/// `FalkorDB` ends the query of the pattern, or it is over before.
fn test_a_timeout_of_an_update_pattern_has_a_code(live: &mut Live) -> Outcome {
    load_slow_data(live)?;
    let pattern = SLOW.split_once('{').map_or(SLOW, |(_, pattern)| pattern);
    let update = format!(
        "INSERT DATA {{ <urn:new> <urn:q> 1 }} ; INSERT {{ <urn:new> <urn:q> ?x }} WHERE {{ {pattern}"
    );
    let graph = live.graph().to_owned();
    let command = |limit: u32| {
        let mut command = redis::cmd("RDF.UPDATE");
        command.arg(&graph).arg(&update);
        command.arg("TIMEOUT").arg(limit);
        command
    };
    let count = "SELECT (COUNT(*) AS ?n) { <urn:new> <urn:q> ?o }";
    for limit in [0, 300] {
        let error = live
            .connect()?
            .expect_timeout(command(limit).arg("ATOMIC"))?;
        check_eq("code", &Some("TIMEOUT"), &error.code())?;
        let none = "\"0\"^^<http://www.w3.org/2001/XMLSchema#integer>";
        live.expect(count, &select(&["n"], &[[none]]))?;

        let error = live.connect()?.expect_timeout(&command(limit))?;
        check_eq("code", &Some("PARTIAL"), &error.code())?;
        let _: redis::Value = redis::cmd("RDF.UPDATE")
            .arg(live.graph())
            .arg("DELETE WHERE { <urn:new> ?p ?o }")
            .query(&mut live.connect()?)?;
    }
    Ok(())
}

/// The time can be over in each query, between them, or while the result is written.
fn test_a_timeout_of_any_step_has_a_code(live: &mut Live) -> Outcome {
    let data: String = (0..20_000)
        .map(|index| format!("<urn:s{index}> <urn:p> \"{index}\" .\n"))
        .collect();
    live.load(&data)?;
    let mut validation = redis::cmd("RDF.VALIDATE");
    validation.arg(live.graph());
    for command in [
        validation,
        query(live.graph(), "CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }"),
    ] {
        let with_limit = |limit: u128| {
            let mut command = command.clone();
            command.arg("TIMEOUT").arg(limit.to_string());
            command
        };
        let mut connection = live.connect()?;
        let start = Instant::now();
        with_limit(60_000).query::<redis::Value>(&mut connection)?;
        let time = start.elapsed().as_millis();
        for part in 0..10 {
            // The last ones can be fast enough.
            let command = with_limit((time * part / 10).max(1));
            if part < 5 {
                connection.expect_timeout(&command)?;
            } else {
                connection.expect_timeout_or_reply(&command)?;
            }
        }
    }
    Ok(())
}

/// The time that a step waits for the server counts, too.
fn test_a_timeout_can_end_while_another_client_works(live: &mut Live) -> Outcome {
    const SCRIPT: &str = "local start = os.clock() while os.clock() < start + 0.15 do end";
    load_circle(live)?;
    let mut slow = query(live.graph(), LONG_PATH);
    slow.arg("TIMEOUT").arg(100);
    let mut script = redis::cmd("EVAL");
    script.arg(SCRIPT).arg(0);
    let (mut connection, mut other) = (live.connect()?, live.connect()?);
    // The script starts at different points of a step.
    for delay in 5..25 {
        thread::scope(|scope| {
            let other = scope.spawn(|| {
                thread::sleep(Duration::from_millis(delay));
                Ok(script.query::<()>(&mut other)?)
            });
            let error = connection.expect_timeout(&slow);
            joined(other)?;
            error.map(drop)
        })?;
    }
    let mut unlimited = query(live.graph(), LONG_PATH);
    unlimited.arg("TIMEOUT").arg(60_000);
    unlimited.query::<String>(&mut connection)?;
    Ok(())
}
