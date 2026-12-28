//! `SERVICE`: queries that need the results of other endpoints. The W3C cases also test it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::endpoints::{Request, Response};
use falkorsemantic_e2e_tests::results::{ask, diff, select, RowOrder, SparqlResults};
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

use super::Outcome;

pub const BEHAVIOUR: &[Case] = cases![Behaviour:
    test_service_sends_its_group_and_joins_the_answer,
    test_service_failures_are_errors_unless_silent,
    test_service_limits_all_answers_of_a_query,
    test_service_stops_at_the_query_timeout,
    test_service_only_asks_allowed_endpoints,
    test_service_uses_the_permissions_after_the_answer,
    test_service_does_not_block_other_clients,
    test_service_uses_the_database_of_the_client,
    test_service_is_refused_in_transactions_and_scripts,
];

const ENDPOINT: &str = "http://example.org/sparql";
const DATA: &str = "<urn:a> <urn:p> 1 . <urn:b> <urn:p> 2 .";
const JOIN: &str = "SELECT ?s ?o ?n { ?s <urn:p> ?o SERVICE <http://example.org/sparql> \
                    { ?s <urn:name> ?n } }";
const NAMES: &str = r#"{"head": {"vars": ["s", "n"]}, "results": {"bindings": [
    {"s": {"type": "uri", "value": "urn:b"},
     "n": {"type": "literal", "value": "it's \"B\"", "xml:lang": "en"}},
    {"s": {"type": "uri", "value": "urn:c"}, "n": {"type": "literal", "value": "C"}}]}}"#;

const INTEGER: &str = "<http://www.w3.org/2001/XMLSchema#integer>";

fn joined() -> SparqlResults {
    let two = format!("\"2\"^^{INTEGER}");
    select(&["s", "o", "n"], &[["<urn:b>", &two, r#""it's \"B\""@en"#]])
}

fn query(graph: &str, query: &str) -> redis::Cmd {
    let mut command = redis::cmd("RDF.QUERY");
    command.arg(graph).arg(query);
    command
}

/// Check that a command fails with this text.
fn expect_error(live: &mut Live, command: &redis::Cmd, message: &str) -> Outcome {
    match live.send::<redis::Value>(command) {
        Err(Failure::Wrong(error)) if error.contains(message) => Ok(()),
        Err(Failure::Wrong(error)) => Err(Failure::Wrong(format!(
            "expected an error with {message:?}, got {error}"
        ))),
        Err(broken) => Err(broken),
        Ok(reply) => Err(Failure::Wrong(format!(
            "expected an error with {message:?}, got {reply:?}"
        ))),
    }
}

fn test_service_sends_its_group_and_joins_the_answer(live: &mut Live) -> Outcome {
    live.load(DATA)?;
    let requests = Arc::new(Mutex::new(Vec::<Request>::new()));
    let seen = Arc::clone(&requests);
    live.endpoints().set(move |request| {
        seen.lock().unwrap().push(request.clone());
        Response::ok(NAMES)
    });
    live.expect(JOIN, &joined())?;
    let requests = std::mem::take(&mut *requests.lock().unwrap());
    let [request] = requests.as_slice() else {
        return Err(Failure::Wrong(format!("not one request: {requests:?}")));
    };
    check_eq("endpoint", &ENDPOINT, &request.endpoint.as_str())?;
    check_eq("method", &"POST", &request.method.as_str())?;
    check_eq(
        "query",
        &"SELECT * { ?s <urn:name> ?n }",
        &request.query.trim(),
    )?;
    let accept = "accept: application/sparql-results+json".to_owned();
    check_eq("Accept", &true, &request.headers.contains(&accept))?;

    let one = format!("\"1\"^^{INTEGER}");
    live.expect(
        "SELECT ?s ?o ?n { ?s <urn:p> ?o OPTIONAL { SERVICE <http://example.org/sparql> \
         { ?s <urn:name> ?n } } FILTER(!BOUND(?n)) }",
        &select(&["s", "o", "n"], &[["<urn:a>", &one, ""]]),
    )
}

fn test_service_failures_are_errors_unless_silent(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> 1 .")?;
    let one = format!("\"1\"^^{INTEGER}");
    let mut redirect = Response::status("302 Found");
    redirect
        .headers
        .push("Location: http://example1.org/sparql".into());
    let blank = r#"{"results": {"bindings": [{"n": {"type": "bnode", "value": "b"}}]}}"#;
    for (response, message) in [
        (Response::status("500 Internal Server Error"), "500"),
        (redirect, "302"),
        (Response::ok("<html>"), "not a table in SPARQL JSON"),
        (Response::ok(blank), "blank nodes"),
        (
            Response::ok(format!(
                r#"{{"results": {{"bindings": [{}{{}}]}}}}"#,
                "{},".repeat(10_000)
            )),
            "more than 10000 solutions",
        ),
        (Response::ok(" ".repeat(17 << 20)), "larger than"),
    ] {
        live.endpoints().set(move |request| {
            // A redirect that is followed would succeed here.
            if request.endpoint == ENDPOINT {
                response.clone()
            } else {
                Response::ok(NAMES)
            }
        });
        let graph = live.graph().to_owned();
        expect_error(live, &query(&graph, JOIN), message)?;
        live.expect(
            &JOIN.replace("SERVICE", "SERVICE SILENT"),
            &select(&["s", "o", "n"], &[["<urn:a>", &one, ""]]),
        )?;
    }
    Ok(())
}

fn test_service_limits_all_answers_of_a_query(live: &mut Live) -> Outcome {
    live.load(DATA)?;
    let graph = live.graph().to_owned();
    live.endpoints().set(|request| {
        if request.endpoint == ENDPOINT {
            Response::ok(" ".repeat(17 << 20))
        } else {
            Response::ok(NAMES)
        }
    });
    let after_silent = "ASK { SERVICE SILENT <http://example.org/sparql> { ?s ?p ?n } \
                        SERVICE <http://example1.org/sparql> { ?s ?q ?n } }";
    expect_error(live, &query(&graph, after_silent), "larger than")?;

    // A short answer for a wide table
    live.endpoints().set(|_| {
        let rows = "{},".repeat(9_999);
        Response::ok(format!(r#"{{"results": {{"bindings": [{rows}{{}}]}}}}"#))
    });
    let variables: Vec<_> = (0..11).map(|i| format!("<urn:p> ?v{i}")).collect();
    let wide = format!(
        "ASK {{ SERVICE <{ENDPOINT}> {{ <urn:s> {} }} }}",
        variables.join("; ")
    );
    expect_error(live, &query(&graph, &wide), "more than 100000 values")
}

fn test_service_stops_at_the_query_timeout(live: &mut Live) -> Outcome {
    live.load(DATA)?;
    live.endpoints().set(|_| {
        thread::sleep(Duration::from_secs(10));
        Response::ok(NAMES)
    });
    let start = Instant::now();
    // A connection of the suite would report the timeout as a broken run.
    let mut client = redis::Client::open(("127.0.0.1", live.port()))?.get_connection()?;
    let reply = query(live.graph(), JOIN)
        .arg(&["TIMEOUT", "300"])
        .query::<String>(&mut client);
    if !matches!(&reply, Err(error) if error.code() == Some("TIMEOUT")) {
        return Err(Failure::Wrong(format!("no timeout: {reply:?}")));
    }
    let waited = start.elapsed();
    check_eq(
        &format!("the end after {waited:?}"),
        &true,
        &(waited < Duration::from_secs(5)),
    )
}

fn test_service_only_asks_allowed_endpoints(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> 1 .")?;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    live.endpoints().set(move |request| {
        let target = format!("{} {}", request.method, request.endpoint);
        seen.lock().unwrap().push(target);
        Response::ok(NAMES)
    });
    let graph = live.graph().to_owned();
    for endpoint in [
        "http://example.org/sparql2",
        "http://example.org/sparql?query=x",
        "http://EXAMPLE.org/sparql",
        "http://127.0.0.1:6379/",
        "file:///etc/passwd",
    ] {
        let text = JOIN.replace(ENDPOINT, endpoint);
        expect_error(live, &query(&graph, &text), "is not allowed")?;
        // No request is sent, but `SILENT` ignores this too.
        let silent = text.replace("SERVICE", "SERVICE SILENT");
        live.send::<String>(&query(&graph, &silent))?;
    }
    // An update cannot ask an endpoint, and one in `EXISTS` would run for each solution.
    let mut update = redis::cmd("RDF.UPDATE");
    update
        .arg(&graph)
        .arg("INSERT { ?s <urn:n> ?n } WHERE { SERVICE <http://example.org/sparql> { ?s ?p ?n } }");
    expect_error(live, &update, "only supported in RDF.QUERY")?;
    let exists =
        "ASK { ?s ?p ?o FILTER EXISTS { SERVICE <http://example.org/sparql> { ?s ?p 1 } } }";
    expect_error(live, &query(&graph, exists), "not supported in EXISTS")?;
    check_eq("requests", &Vec::<String>::new(), &requests.lock().unwrap())?;

    // For HTTPS, the proxy sees no more than the name of the host.
    let secure = JOIN.replace("http://example.org", "https://example.org");
    expect_error(
        live,
        &query(&graph, &secure),
        "<https://example.org/sparql>: ",
    )?;
    let expected = vec!["CONNECT example.org:443".to_owned()];
    let requests = requests.lock().unwrap().clone();
    check_eq("requests", &expected, &requests)
}

fn test_service_uses_the_permissions_after_the_answer(live: &mut Live) -> Outcome {
    live.load(DATA)?;
    let graph = live.graph().to_owned();
    let user = format!("{graph}_user");
    let connect = || live.connect();
    let mut admin = connect()?;
    let password: String = redis::cmd("ACL").arg("GENPASS").query(&mut admin)?;
    let result = (|| {
        // What changes while the endpoint works, and the error it must cause.
        for (change, error) in [
            (&[][..], None),
            (&["resetkeys"], Some("No permissions to access a key")),
            (&["-graph.ro_query"], Some("has no permissions to run")),
        ] {
            redis::cmd("ACL")
                .arg(&["SETUSER", &user, "reset", "on"])
                .arg(format!(">{password}"))
                .arg(format!("~{graph}"))
                .arg(&["+rdf.query", "+graph.ro_query"])
                .query::<()>(&mut admin)?;
            let mut client = connect()?;
            redis::cmd("AUTH")
                .arg(&user)
                .arg(&password)
                .query::<()>(&mut client)?;
            let other = connect()?;
            let other = Mutex::new(other);
            let name = user.clone();
            live.endpoints().set(move |_| {
                let changed = redis::cmd("ACL")
                    .arg(&["SETUSER", &name])
                    .arg(change)
                    .query::<()>(&mut *other.lock().unwrap());
                match changed {
                    Ok(()) => Response::ok(NAMES),
                    Err(error) => Response::status(&format!("500 {error}")),
                }
            });
            let reply = query(&graph, JOIN).query::<String>(&mut client);
            match (reply, error) {
                (Ok(json), None) => {
                    let actual = SparqlResults::from_json(&json).map_err(Failure::Wrong)?;
                    if let Some(text) = diff(&joined(), &actual, RowOrder::Any) {
                        return Err(Failure::Wrong(text));
                    }
                }
                (Err(reply), Some(error)) if reply.to_string().contains(error) => {}
                (reply, _) => {
                    return Err(Failure::Wrong(format!("after {change:?}: {reply:?}")));
                }
            }
        }
        // Without the permission to read graphs, no endpoint gets a request.
        redis::cmd("ACL")
            .arg(&["SETUSER", &user, "-graph.ro_query"])
            .query::<()>(&mut admin)?;
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        live.endpoints().set(move |_| {
            count.fetch_add(1, Ordering::Relaxed);
            Response::ok(NAMES)
        });
        let mut client = connect()?;
        redis::cmd("AUTH")
            .arg(&user)
            .arg(&password)
            .query::<()>(&mut client)?;
        let reply = query(&graph, JOIN).query::<String>(&mut client);
        if !matches!(&reply, Err(error) if error.code() == Some("NOPERM")) {
            return Err(Failure::Wrong(format!("without permission: {reply:?}")));
        }
        check_eq("requests", &0, &requests.load(Ordering::Relaxed))
    })();
    redis::cmd("ACL")
        .arg(&["DELUSER", &user])
        .query::<()>(&mut admin)?;
    result
}

fn test_service_does_not_block_other_clients(live: &mut Live) -> Outcome {
    live.load(DATA)?;
    let graph = live.graph().to_owned();
    let other = Mutex::new(live.connect()?);
    // This runs while the query waits, so it would fail if the server waited too.
    live.endpoints().set(move |_| {
        let other = &mut *other.lock().unwrap();
        let reply = query(&graph, "ASK { <urn:a> <urn:p> 1 }").query::<String>(other);
        match reply.as_deref().map(SparqlResults::from_json) {
            Ok(Ok(answer)) if diff(&ask(true), &answer, RowOrder::Any).is_none() => {
                Response::ok(NAMES)
            }
            reply => Response::status(&format!("500 {reply:?}")),
        }
    });
    live.expect(JOIN, &joined())
}

fn test_service_uses_the_database_of_the_client(live: &mut Live) -> Outcome {
    live.load("<urn:b> <urn:p> 3 .")?;
    live.endpoints().set(|_| Response::ok(NAMES));
    live.send::<()>(redis::cmd("SELECT").arg(1))?;
    live.load(DATA)?;
    live.expect(JOIN, &joined())?;
    let graph = live.graph().to_owned();
    live.send::<()>(redis::cmd("DEL").arg(graph))
}

fn test_service_is_refused_in_transactions_and_scripts(live: &mut Live) -> Outcome {
    live.load(DATA)?;
    live.endpoints().set(|_| Response::ok(NAMES));
    let graph = live.graph().to_owned();
    let message = "not supported in transactions and scripts";
    let mut script = redis::cmd("EVAL");
    script
        .arg("return redis.call('RDF.QUERY', KEYS[1], ARGV[1])")
        .arg(1)
        .arg(&graph)
        .arg(JOIN);
    expect_error(live, &script, message)?;
    live.send::<()>(&redis::cmd("MULTI"))?;
    live.send::<()>(&query(&graph, JOIN))?;
    expect_error(live, &redis::cmd("EXEC"), message)?;
    live.expect(JOIN, &joined())
}
