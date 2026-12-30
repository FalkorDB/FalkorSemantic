//! Changes after a restart and on a replica. These cases start their own servers.

use std::thread;
use std::time::{Duration, Instant};

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::results::{ask, select};
use falkorsemantic_e2e_tests::server::TestRedisServer;
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

use super::{change_namespaces, expect_namespaces, Outcome, RDF_TYPE};

pub const BEHAVIOUR: &[Case] = cases![Behaviour:
    test_prefixes_survive_restarts_and_reach_replicas,
    test_changes_of_all_commands_survive_restarts_and_reach_replicas,
    test_failed_atomic_updates_leave_nothing_after_restarts_and_on_replicas,
];

const TIMEOUT: Duration = Duration::from_secs(60);

/// Run `write` on a server with a replica. Then run `check` there, on the replica, and after each of
/// them restarted: the server from its append-only file, and the replica from a snapshot.
///
/// `change` runs after the restarts, on servers that accept writes.
fn check_everywhere(
    live: &Live,
    write: fn(&mut Live) -> Outcome,
    check: fn(&mut Live) -> Outcome,
    change: fn(&mut Live) -> Outcome,
) -> Outcome {
    let (server, replica) = thread::scope(|scope| {
        let replica = scope.spawn(|| TestRedisServer::start_restartable(&["--appendonly", "no"]));
        let server = TestRedisServer::start_restartable(&["--appendonly", "yes"]);
        (server, replica.join().expect("no panic"))
    });
    let mut server = server.map_err(Failure::Broken)?;
    let mut replica = replica.map_err(Failure::Broken)?;
    let address = server.address().map_err(Failure::Broken)?;
    replicate(&mut live.on(&replica)?, &[&address, "6379"])?;
    // Else the replica could get the changes as a snapshot.
    wait_for_replica(live, &server, &replica)?;

    write(&mut live.on(&server)?)?;
    check(&mut live.on(&server)?).map_err(|e| at("before a restart", e))?;
    wait_for_replica(live, &server, &replica)?;
    check(&mut live.on(&replica)?).map_err(|e| at("on the replica", e))?;
    check_writes_are_rejected(&mut live.on(&replica)?)?;

    replicate(&mut live.on(&replica)?, &["NO", "ONE"])?;
    thread::scope(|scope| {
        let restarted = scope.spawn(|| replica.restart(true));
        server.restart(false)?;
        restarted.join().expect("no panic")
    })
    .map_err(Failure::Broken)?;
    for (place, server) in [("the append-only file", &server), ("a snapshot", &replica)] {
        let mut live = live.on(server)?;
        check(&mut live)
            .and_then(|()| change(&mut live))
            .map_err(|e| at(&format!("after a restart from {place}"), e))?;
    }
    Ok(())
}

/// The commands for reading must not allow a replica to change something.
fn check_writes_are_rejected(replica: &mut Live) -> Outcome {
    let graph = replica.graph().to_owned();
    for (name, args) in [
        ("RDF.GRAPH", &["CREATE", &graph][..]),
        ("RDF.GRAPH", &["DROP", &graph]),
        ("RDF.GRAPH", &["CLEAR", &graph]),
        ("RDF.NAMESPACES", &[&graph, "ADD", "no", "http://no/"]),
        ("RDF.NAMESPACES", &[&graph, "REMOVE", "ex"]),
    ] {
        for (suffix, expected) in [("", "read only replica"), ("_RO", "only supports LIST")] {
            let mut command = redis::cmd(&format!("{name}{suffix}"));
            command.arg(args);
            match replica.send::<redis::Value>(&command) {
                Err(error) if format!("{error:?}").contains(expected) => {}
                other => {
                    let text = format!("{name}{suffix} {args:?} on a replica: {other:?}");
                    return Err(Failure::Wrong(text));
                }
            }
        }
    }
    Ok(())
}

fn at(place: &str, failure: Failure) -> Failure {
    match failure {
        Failure::Wrong(message) => Failure::Wrong(format!("{place}: {message}")),
        Failure::Unsupported(message) => Failure::Unsupported(format!("{place}: {message}")),
        Failure::Broken(message) => Failure::Broken(format!("{place}: {message}")),
    }
}

fn replicate(live: &mut Live, source: &[&str]) -> Outcome {
    live.send::<()>(redis::cmd("REPLICAOF").arg(source))
        .map_err(Failure::in_setup)
}

/// Wait until the replica has everything that the server has now.
fn wait_for_replica(live: &Live, server: &TestRedisServer, replica: &TestRedisServer) -> Outcome {
    let info = |live: &mut Live| live.send::<String>(redis::cmd("INFO").arg("replication"));
    let offset = |info: &str, name: &str| -> Option<u64> {
        let line = info.lines().find_map(|line| line.strip_prefix(name))?;
        line.trim().parse().ok()
    };
    let expected = info(&mut live.on(server)?)?;
    let expected = offset(&expected, "master_repl_offset:");
    let mut replica = live.on(replica)?;
    let start = Instant::now();
    loop {
        let state = info(&mut replica)?;
        if state.contains("master_link_status:up")
            && expected.is_some()
            && offset(&state, "slave_repl_offset:") >= expected
        {
            return Ok(());
        }
        if start.elapsed() > TIMEOUT {
            return Err(Failure::Broken(format!("the replica is behind: {state}")));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn no_change(_: &mut Live) -> Outcome {
    Ok(())
}

fn test_prefixes_survive_restarts_and_reach_replicas(live: &mut Live) -> Outcome {
    check_everywhere(
        live,
        |live| {
            live.load("<http://new/s> <urn:p> 1 . <http://old/s> <urn:p> 2 .")?;
            change_namespaces(live, &["ADD", "ex", "http://old/"])?;
            change_namespaces(live, &["ADD", "ex", "http://new/"])?;
            change_namespaces(live, &["ADD", "gone", "http://gone/"])?;
            change_namespaces(live, &["REMOVE", "gone"])
        },
        |live| {
            let mut command = redis::cmd("RDF.NAMESPACES_RO");
            command.arg(live.graph()).arg("LIST");
            let namespaces: Vec<[String; 2]> = live.send(&command)?;
            check_eq(
                "prefixes",
                &vec![["ex", "http://new/"].map(str::to_owned)],
                &namespaces,
            )
        },
        |live| {
            expect_namespaces(live, &[["ex", "http://new/"]])?;
            check_eq("deleted", &1, &live.delete(["ex:s", "*", "*"])?)?;
            live.expect(
                "SELECT ?s { ?s ?p ?o }",
                &select(&["s"], &[["<http://old/s>"]]),
            )
        },
    )
}

fn test_changes_of_all_commands_survive_restarts_and_reach_replicas(live: &mut Live) -> Outcome {
    check_everywhere(live, change_with_all_commands, check_changes, |live| {
        check_index(live)?;
        // The graph only has marked results, so another run can replace them. The default graph has the
        // same statement now.
        check_eq("inferred", &0, &infer_into_graph(live)?)?;
        live.expect("ASK { GRAPH <urn:inferred> { ?s ?p ?o } }", &ask(false))?;
        // The next change must not use the IDs of nodes that exist.
        live.insert("<urn:new> <urn:p> <urn:b> .", &["FORMAT", "turtle"])?;
        live.expect(
            "SELECT ?s ?o { ?s <urn:p> ?o }",
            &select(
                &["s", "o"],
                &[["<urn:a>", "<urn:b>"], ["<urn:new>", "<urn:b>"]],
            ),
        )
    })
}

/// A command for the graph with this ending
fn graph_command(live: &Live, action: &str, ending: &str) -> redis::Cmd {
    let mut command = redis::cmd("RDF.GRAPH");
    command
        .arg(action)
        .arg(format!("{}{ending}", live.graph()))
        .to_owned()
}

fn change_with_all_commands(live: &mut Live) -> Outcome {
    for (action, ending) in [
        ("CREATE", ""),
        ("CREATE", "_empty"),
        ("CREATE", "_dropped"),
        ("DROP", "_dropped"),
    ] {
        let command = graph_command(live, action, ending);
        live.send::<redis::Value>(&command)?;
    }
    live.insert("<urn:cleared> <urn:p> 1 .", &["FORMAT", "turtle", "ATOMIC"])?;
    let command = graph_command(live, "CLEAR", "");
    live.send::<redis::Value>(&command)?;

    live.insert(
        "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
         <urn:a> <urn:p> <urn:b> ; <urn:text> \"hallo\"@de , 1.50 ; <urn:deleted> 1 .
         <urn:a> a <urn:C> . <urn:C> rdfs:subClassOf <urn:D> .
         <urn:g> { _:x <urn:q> _:x . }",
        &["FORMAT", "trig"],
    )?;
    live.bulk_insert(
        "nq",
        "<urn:a> <urn:bulk> \"1\" <urn:g> .\n<urn:a> <urn:bulk> \"2\" <urn:h> .\n",
        1,
    )?;
    live.update(
        "DELETE { ?s <urn:bulk> ?o } INSERT { ?s <urn:updated> ?o }
         USING <urn:h> WHERE { ?s <urn:bulk> ?o } ;
         INSERT DATA { GRAPH <urn:g> { <urn:a> <urn:updated> \"x\" } } ;
         DROP GRAPH <urn:h>",
    )?;
    check_eq(
        "deleted",
        &1,
        &live.delete(["<urn:a>", "<urn:deleted>", "*"])?,
    )?;
    check_eq("inferred", &1, &infer_into_graph(live)?)?;
    let mut infer = redis::cmd("RDF.INFER");
    live.send::<redis::Value>(infer.arg(live.graph())).map(drop)
}

/// Store the results of `RDF.INFER` in a named graph, and return their number.
fn infer_into_graph(live: &mut Live) -> Result<i64, Failure> {
    let mut infer = redis::cmd("RDF.INFER");
    infer.arg(live.graph()).arg("INTO").arg("urn:inferred");
    Ok(live.send::<[i64; 2]>(&infer)?[1])
}

fn check_changes(live: &mut Live) -> Outcome {
    let decimal = "\"1.50\"^^<http://www.w3.org/2001/XMLSchema#decimal>";
    let subclass = "<http://www.w3.org/2000/01/rdf-schema#subClassOf>";
    live.expect_statements(&[
        ["<urn:a>", "<urn:p>", "<urn:b>"],
        ["<urn:a>", "<urn:text>", "\"hallo\"@de"],
        ["<urn:a>", "<urn:text>", decimal],
        ["<urn:a>", "<urn:updated>", "\"2\""],
        ["<urn:a>", RDF_TYPE, "<urn:C>"],
        ["<urn:a>", RDF_TYPE, "<urn:D>"],
        ["<urn:C>", subclass, "<urn:D>"],
    ])?;
    live.expect(
        "SELECT * { GRAPH ?g { ?s ?p ?o } }",
        &select(
            &["g", "s", "p", "o"],
            &[
                ["<urn:inferred>", "<urn:a>", RDF_TYPE, "<urn:D>"],
                ["<urn:g>", "_:x", "<urn:q>", "_:x"],
                ["<urn:g>", "<urn:a>", "<urn:bulk>", "\"1\""],
                ["<urn:g>", "<urn:a>", "<urn:updated>", "\"x\""],
            ],
        ),
    )?;
    let listed: Vec<(String, i64)> = live.send(redis::cmd("RDF.GRAPH_RO").arg("LIST"))?;
    let mut listed: Vec<_> = listed.into_iter().map(|(graph, _)| graph).collect();
    listed.sort();
    let graph = live.graph().to_owned();
    check_eq("graphs", &vec![graph.clone(), graph + "_empty"], &listed)
}

/// `FalkorDB` can build indexes in the background after a restart.
fn check_index(live: &mut Live) -> Outcome {
    let mut explain = redis::cmd("GRAPH.EXPLAIN");
    explain
        .arg(live.graph())
        .arg("MATCH (n:Resource) WHERE n.uri = 'urn:a' RETURN n");
    let start = Instant::now();
    loop {
        let plan: Vec<String> = live.send(&explain)?;
        if plan.iter().any(|step| step.contains("Index Scan")) {
            return Ok(());
        }
        if start.elapsed() > TIMEOUT {
            return Err(Failure::Wrong(format!("the index is not used: {plan:?}")));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn test_failed_atomic_updates_leave_nothing_after_restarts_and_on_replicas(
    live: &mut Live,
) -> Outcome {
    check_everywhere(
        live,
        |live| {
            live.load("<urn:s> <urn:p> <urn:o> .")?;
            live.update("INSERT DATA { GRAPH <urn:g> { <urn:s> <urn:p> 1 } }")?;
            let mut update = redis::cmd("RDF.UPDATE");
            update
                .arg(live.graph())
                .arg(
                    "DELETE WHERE { ?s ?p ?o } ; INSERT DATA { <urn:new> <urn:p> 2 } ;
                     CREATE GRAPH <urn:g>",
                )
                .arg("ATOMIC");
            live.expect_error(&update)
        },
        |live| {
            live.expect_statements(&[["<urn:s>", "<urn:p>", "<urn:o>"]])?;
            // The command changes a copy of the graph, and deletes it after an error.
            let copy = format!("rdf:copy:{}", live.graph());
            check_eq("copies", &0, &live.send(redis::cmd("EXISTS").arg(copy))?)
        },
        no_change,
    )
}
