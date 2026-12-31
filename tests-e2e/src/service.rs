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
    test_service_works_in_expressions,
    test_service_answers_can_have_blank_nodes,
    test_service_finds_endpoints_in_a_variable,
    test_service_checks_the_endpoints_in_a_variable,
    test_service_checks_the_endpoints_again_after_the_answer,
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
pub fn expect_error(live: &mut Live, command: &redis::Cmd, message: &str) -> Outcome {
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

/// An endpoint gets one request, also if the clause is compared with many solutions.
fn test_service_works_in_expressions(live: &mut Live) -> Outcome {
    live.load(DATA)?;
    let requests = Arc::new(Mutex::new(0));
    let seen = Arc::clone(&requests);
    live.endpoints().set(move |_| {
        *seen.lock().unwrap() += 1;
        Response::ok(NAMES)
    });
    let service = "SERVICE <http://example.org/sparql> { ?s <urn:name> ?n }";
    let (a, b) = (["<urn:a>"], ["<urn:b>"]);
    let queries = [
        (
            format!("?s <urn:p> ?o FILTER EXISTS {{ {service} }}"),
            &[b][..],
        ),
        (
            format!("?s <urn:p> ?o FILTER NOT EXISTS {{ {service} }}"),
            &[a],
        ),
        (
            format!(
                "FILTER(?o = 1 || EXISTS {{ {service} FILTER(LANG(?n) = 'en') }}) ?s <urn:p> ?o"
            ),
            &[a, b],
        ),
        (
            format!("?s <urn:p> ?o FILTER EXISTS {{ {service} FILTER(LANG(?n) = 'de') }}"),
            &[],
        ),
        (
            // The variable of the clause also has a value outside.
            format!("?s <urn:p> ?o BIND('C' AS ?n) FILTER EXISTS {{ {service} }}"),
            &[],
        ),
        (
            format!("?s <urn:p> ?o FILTER EXISTS {{ ?s <urn:p> ?z {service} FILTER(?z > 1) }}"),
            &[b],
        ),
    ];
    for (pattern, expected) in &queries {
        live.expect(
            &format!("SELECT ?s {{ {pattern} }}"),
            &select(&["s"], expected),
        )?;
    }
    check_eq("requests", &queries.len(), &requests.lock().unwrap())?;

    live.endpoints()
        .set(|_| Response::status("500 Internal Server Error"));
    let failing = |silent: &str| {
        let service = service.replace("SERVICE", &format!("SERVICE {silent}"));
        format!("SELECT ?s {{ ?s <urn:p> ?o FILTER EXISTS {{ {service} }} }}")
    };
    expect_error(
        live,
        &query(&live.graph().to_owned(), &failing("")),
        "the status is 500",
    )?;
    // The clause has one solution without values, which fits to each one outside.
    live.expect(&failing("SILENT"), &select(&["s"], &[a, b]))
}

fn test_service_answers_can_have_blank_nodes(live: &mut Live) -> Outcome {
    const ANSWER: &str = r#"{"head": {"vars": ["x", "y"]}, "results": {"bindings": [
        {"x": {"type": "bnode", "value": "b"}, "y": {"type": "bnode", "value": "b"}},
        {"x": {"type": "bnode", "value": "c d"}, "y": {"type": "bnode", "value": "b"}},
        {"x": {"type": "uri", "value": "urn:a"}, "y": {"type": "bnode", "value": "b"}},
        {"x": {"type": "triple", "value": {"subject": {"type": "bnode", "value": "b"},
            "predicate": {"type": "uri", "value": "urn:q"},
            "object": {"type": "bnode", "value": "c d"}}}}]}}"#;
    live.load("_:b <urn:p> _:c . <urn:a> <urn:p> _:b .")?;
    live.endpoints().set(|_| Response::ok(ANSWER));
    let first = "SERVICE <http://example.org/sparql> { ?x <urn:q> ?y }";
    let all = "<<( _:1 <urn:q> _:2 )>>";
    live.expect(
        &format!("SELECT ?x ?y {{ {first} }}"),
        &select(
            &["x", "y"],
            &[
                ["_:1", "_:1"],
                ["_:2", "_:1"],
                ["<urn:a>", "_:1"],
                [all, ""],
            ],
        ),
    )?;
    live.expect(
        &format!(
            "SELECT ?x {{ {first} FILTER(ISBLANK(?x) && !ISIRI(?x) && ?x != ?y \
             && !SAMETERM(?x, ?y)) }}"
        ),
        &select(&["x"], &[["_:1"]]),
    )?;
    let part = format!(
        "SELECT ?s ?o {{ {first} BIND(SUBJECT(?x) AS ?s) BIND(OBJECT(?x) AS ?o) \
                        FILTER(ISTRIPLE(?x) && ISBLANK(SUBJECT(?x)) && ISBLANK(OBJECT(?x))) }}"
    );
    live.expect(&part, &select(&["s", "o"], &[["_:1", "_:2"]]))?;
    // Neither the graph nor another answer has the same nodes, also with the same labels.
    live.expect(
        &format!("SELECT ?x ?z {{ ?x <urn:p> ?z {first} }}"),
        &select(&["x", "z"], &[["<urn:a>", "_:1"]]),
    )?;
    live.expect(
        &format!(
            "SELECT ?x {{ {first} SERVICE <http://example1.org/sparql> {{ ?x <urn:q> ?z }} }}"
        ),
        &select(&["x"], &[["<urn:a>"]]),
    )?;
    let text = format!("CONSTRUCT {{ ?y <urn:r> ?x }} WHERE {{ {first} FILTER(!ISTRIPLE(?x)) }}");
    let turtle: String = live.send(&query(live.graph(), &text))?;
    let mut statements: Vec<_> = turtle.lines().collect();
    statements.sort_unstable();
    check_eq(
        "CONSTRUCT with blank nodes",
        &vec![
            "_:bound_0 <urn:r> <urn:a> .",
            "_:bound_0 <urn:r> _:bound_0 .",
            "_:bound_0 <urn:r> _:bound_1 .",
        ],
        &statements,
    )
}

/// Answer with the endpoint as `?o` and `?w`, and keep the endpoints of all requests.
fn answer_with_endpoint(live: &Live) -> Arc<Mutex<Vec<String>>> {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    live.endpoints().set(move |request| {
        seen.lock().unwrap().push(request.endpoint.clone());
        thread::sleep(Duration::from_millis(5));
        let value = format!(r#"{{"type": "literal", "value": "{}"}}"#, request.endpoint);
        Response::ok(format!(
            r#"{{"results": {{"bindings": [{{"o": {value}, "w": {value}}}]}}}}"#
        ))
    });
    requests
}

fn test_service_finds_endpoints_in_a_variable(live: &mut Live) -> Outcome {
    const FIRST: &str = "http://example1.org/sparql";
    const SECOND: &str = "http://example2.org/sparql";
    live.load(&format!(
        "<urn:a> <urn:e> <{FIRST}> . <urn:b> <urn:e> <{SECOND}> . <urn:c> <urn:e> <{FIRST}> .
         <urn:a> <urn:n> 1 . <urn:d> <urn:other> <http://not-allowed.org/> ."
    ))?;
    live.update(&format!(
        "INSERT DATA {{ GRAPH <urn:g> {{ <urn:g> <urn:e> <{SECOND}> }} }}"
    ))?;
    let requests = answer_with_endpoint(live);
    let (one, two) = (format!("\"{FIRST}\""), format!("\"{SECOND}\""));
    let (a, b, c) = (
        ["<urn:a>", one.as_str()],
        ["<urn:b>", two.as_str()],
        ["<urn:c>", one.as_str()],
    );
    let all = [FIRST, SECOND];
    let service = "SERVICE ?e { ?z <urn:p> ?o }";
    let cases: [(String, &[[&str; 2]], &[&str]); 11] = [
        (format!("?x <urn:e> ?e {service}"), &[a, b, c], &all),
        (format!("{service} ?x <urn:e> ?e"), &[a, b, c], &all),
        (format!("?x <urn:e> ?e ; <urn:n> 1 {service}"), &[a], &[FIRST]),
        (
            format!("?x <urn:e> ?e OPTIONAL {{ ?x <urn:n> ?n {service} FILTER(?n = 1) }}"),
            &[a, ["<urn:b>", ""], ["<urn:c>", ""]],
            &all,
        ),
        (
            format!("BIND(IRI('{SECOND}') AS ?e) {service} ?x <urn:e> ?e"),
            &[b],
            &[SECOND],
        ),
        (format!("GRAPH <urn:g> {{ ?x <urn:e> ?e {service} }}"), &[["<urn:g>", &two]], &[SECOND]),
        (
            format!("BIND(IRI('/sparql') AS ?e) {service} ?x <urn:e> ?e"),
            &[b],
            &[SECOND],
        ),
        (format!("?x <urn:n> 2 ; <urn:e> ?e {service}"), &[], &[]),
        (
            // The endpoint is in the answer, too.
            "?x <urn:e> ?e SERVICE ?e { ?e <urn:p> ?o }".into(),
            &[a, b, c],
            &all,
        ),
        (
            // An answer for one clause has the endpoint for the next one.
            format!(
                "SERVICE <{ENDPOINT}> {{ ?y ?q ?o }} BIND(IRI(REPLACE(?o, 'example', 'example1')) AS ?e) \
                 SERVICE ?e {{ ?z <urn:p> ?w }} BIND(?w AS ?x)"
            ),
            &[],
            &[ENDPOINT, FIRST],
        ),
        (
            format!("?x <urn:e> ?e BIND('' AS ?o) FILTER EXISTS {{ {} }}", service.replace("?o", "?w")),
            &[["<urn:a>", "\"\""], ["<urn:b>", "\"\""], ["<urn:c>", "\"\""]],
            &all,
        ),
    ];
    for (pattern, expected, endpoints) in cases {
        let rows = select(&["x", "o"], expected);
        let row = [[one.as_str(), &format!("\"{ENDPOINT}\"")]];
        let rows = if pattern.contains("REPLACE") {
            select(&["x", "o"], &row)
        } else {
            rows
        };
        live.expect(
            &format!("BASE <{SECOND}> SELECT ?x ?o {{ {pattern} }}"),
            &rows,
        )?;
        let mut asked = std::mem::take(&mut *requests.lock().unwrap());
        asked.sort_unstable();
        check_eq(
            &pattern,
            &endpoints.to_vec(),
            &asked.iter().map(String::as_str).collect(),
        )?;
    }
    Ok(())
}

fn test_service_checks_the_endpoints_in_a_variable(live: &mut Live) -> Outcome {
    let graph = live.graph().to_owned();
    live.load("<urn:a> <urn:e> <http://not-allowed.org/> , 'text' . _:b <urn:e> _:b .")?;
    let requests = answer_with_endpoint(live);
    for (kind, value, message) in [
        (
            "ISIRI",
            "<http://not-allowed.org/>",
            "<http://not-allowed.org/> is not allowed",
        ),
        ("ISLITERAL", "\"text\"", "is no IRI"),
        ("ISBLANK", "_:b", "is no IRI"),
    ] {
        let group = |silent: &str| {
            format!(
                "SELECT ?e ?o {{ {{ ?x <urn:e> ?e FILTER({kind}(?e)) }} \
                 SERVICE {silent} ?e {{ ?z <urn:p> ?o }} }}"
            )
        };
        expect_error(live, &query(&graph, &group("")), message)?;
        live.expect(&group("SILENT"), &select(&["e", "o"], &[[value, ""]]))?;
    }
    // Without a value, the solution would get the answers of all endpoints.
    for silent in ["", "SILENT"] {
        let unbound = format!(
            "ASK {{ ?x <urn:e> ?y OPTIONAL {{ ?x <urn:none> ?e }} SERVICE {silent} ?e {{ ?s ?p ?o }} }}"
        );
        expect_error(live, &query(&graph, &unbound), "?e has no value")?;
    }
    // All requests of a query count, also those for other clauses.
    // The first endpoint is allowed, but gets no request either.
    let values: Vec<_> = (1..8).map(|index| format!("<urn:e{index}>")).collect();
    let values = format!("<http://example1.org/sparql> {}", values.join(" "));
    let many =
        format!("ASK {{ VALUES ?e {{ {values} <urn:e8> }} SERVICE SILENT ?e {{ ?s ?p ?o }} }}");
    expect_error(live, &query(&graph, &many), "at most 8 endpoints")?;
    let more = format!(
        "ASK {{ VALUES ?e {{ {values} }} SERVICE SILENT ?e {{ ?s ?p ?o }} \
         SERVICE <{ENDPOINT}> {{ ?s ?p ?o }} }}"
    );
    expect_error(live, &query(&graph, &more), "at most 8 endpoints")?;
    check_eq("requests", &Vec::<String>::new(), &requests.lock().unwrap())?;
    let triple =
        "ASK { BIND(<<( <urn:a> <urn:b> <urn:c> )>> AS ?e) SERVICE SILENT ?e { ?s ?p ?o } }";
    expect_error(live, &query(&graph, triple), "triple term")?;
    let random = "ASK { BIND(UUID() AS ?e) SERVICE SILENT ?e { ?s ?p ?o } }";
    expect_error(live, &query(&graph, random), "random value")?;
    let outer = "ASK { VALUES ?w { <http://example1.org/sparql> } FILTER EXISTS { \
                 BIND(COALESCE(?w, <http://example2.org/sparql>) AS ?e) SERVICE ?e { ?s ?p ?o } } }";
    expect_error(live, &query(&graph, outer), "around the EXISTS")?;
    let later = format!("ASK {{ SERVICE ?e {{ ?s ?p ?o }} SERVICE <{ENDPOINT}> {{ ?x ?y ?e }} }}");
    expect_error(live, &query(&graph, &later), "from a later one")?;
    check_eq("requests", &Vec::<String>::new(), &requests.lock().unwrap())?;
    // The time stays the same while an endpoint answers.
    live.expect(
        &format!(
            "SELECT ?o {{ BIND(NOW() AS ?e) SERVICE SILENT ?e {{ ?s ?p ?x }} \
             SERVICE <{ENDPOINT}> {{ ?y ?z ?o }} }}"
        ),
        &select(&["o"], &[[&format!("\"{ENDPOINT}\"")]]),
    )
}

fn test_service_checks_the_endpoints_again_after_the_answer(live: &mut Live) -> Outcome {
    live.load("<urn:a> a <urn:T> ; <urn:e> <http://example1.org/sparql> .")?;
    let graph = live.graph().to_owned();
    let text = "SELECT ?x ?n { ?x a <urn:T> OPTIONAL { ?x <urn:e> ?e } SERVICE ?e { ?s ?p ?n } }";
    let optional =
        "SELECT ?x ?n { ?x a <urn:T> ; <urn:e> ?e OPTIONAL { SERVICE ?e { ?s ?p ?n } } }";
    let one = format!("\"1\"^^{INTEGER}");
    const OTHER: Option<&str> = Some("?e got another endpoint");
    for (text, added, error) in [
        (
            optional,
            "<urn:a> <urn:q> 1 . <urn:b> <urn:e> <http://example1.org/sparql>",
            None,
        ),
        (
            optional,
            "<urn:c> a <urn:T> ; <urn:e> <http://example2.org/sparql>",
            OTHER,
        ),
        (
            text,
            "<urn:d> a <urn:T> ; <urn:e> <http://example.org/sparql>",
            OTHER,
        ),
        (text, "<urn:f> a <urn:T>", Some("?e has no value")),
    ] {
        let mut update = redis::cmd("RDF.UPDATE");
        update.arg(&graph).arg(format!("INSERT DATA {{ {added} }}"));
        let other = Mutex::new(live.connect()?);
        let failure = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&failure);
        live.endpoints().set(move |_| {
            let changed = update.query::<redis::Value>(&mut *other.lock().unwrap());
            *seen.lock().unwrap() = changed.err();
            Response::ok(r#"{"results": {"bindings": [{"n": {"type": "literal", "value": "1", "datatype": "http://www.w3.org/2001/XMLSchema#integer"}}]}}"#)
        });
        match error {
            Some(error) => expect_error(live, &query(&graph, text), error)?,
            None => live.expect(text, &select(&["x", "n"], &[["<urn:a>", &one]]))?,
        }
        let failure = failure.lock().unwrap().take();
        if let Some(error) = failure {
            return Err(error.into());
        }
    }
    Ok(())
}

fn test_service_failures_are_errors_unless_silent(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> 1 .")?;
    let one = format!("\"1\"^^{INTEGER}");
    let mut redirect = Response::status("302 Found");
    redirect
        .headers
        .push("Location: http://example1.org/sparql".into());
    let invalid = r#"{"results": {"bindings": [{"n": {"type": "bnode"}}]}}"#;
    for (response, message) in [
        (Response::status("500 Internal Server Error"), "500"),
        (redirect, "302"),
        (Response::ok("<html>"), "not a table in SPARQL JSON"),
        (Response::ok(invalid), "a term has no value"),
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
    let mut command = query(live.graph(), JOIN);
    command.arg(&["TIMEOUT", "300"]);
    let error = live.connect()?.expect_timeout(&command)?;
    check_eq("the code of the error", &Some("TIMEOUT"), &error.code())?;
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
    // An update cannot ask an endpoint.
    let mut update = redis::cmd("RDF.UPDATE");
    update
        .arg(&graph)
        .arg("INSERT { ?s <urn:n> ?n } WHERE { SERVICE <http://example.org/sparql> { ?s ?p ?n } }");
    expect_error(live, &update, "only supported in RDF.QUERY")?;
    let exists = "ASK { ?s ?p ?o FILTER EXISTS { SERVICE <http://other.org/> { ?s ?p 1 } } }";
    expect_error(live, &query(&graph, exists), "is not allowed")?;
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
