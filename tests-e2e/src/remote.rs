//! Documents that the server gets from other servers: `LOAD` and JSON-LD contexts

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use falkorsemantic_e2e_tests::cases;
use falkorsemantic_e2e_tests::endpoints::Response;
use falkorsemantic_e2e_tests::results::ask;
use falkorsemantic_e2e_tests::suite::{check_eq, Case, Failure, Live};

use super::service::expect_error;
use super::Outcome;

pub const BEHAVIOUR: &[Case] = cases![Behaviour:
    test_load_stores_documents_in_each_format,
    test_load_follows_redirects_to_allowed_documents,
    test_load_failures_change_nothing,
    test_load_stops_at_the_timeout,
    test_load_only_gets_allowed_documents,
    test_a_dataset_is_never_downloaded,
    test_load_uses_the_permissions_after_the_download,
    test_load_does_not_block_other_clients,
    test_load_waits_while_writes_are_paused,
    test_load_does_not_write_to_a_replica,
    test_load_uses_the_database_of_the_client,
    test_load_is_refused_in_transactions_and_scripts,
    test_contexts_are_fetched_once,
    test_contexts_are_fetched_for_files_and_loaded_documents,
    test_contexts_that_cannot_be_fetched_are_errors,
    test_contexts_are_only_fetched_for_users_who_can_write,
];

const LOAD: &str = "LOAD <http://example.org/data>";
const TURTLE: &str = "text/turtle;charset=utf-8";

fn update(graph: &str, update: &str) -> redis::Cmd {
    let mut command = redis::cmd("RDF.UPDATE");
    command.arg(graph).arg(update);
    command
}

fn serve(live: &Live, media_type: &'static str, body: &str) {
    let body = body.to_owned();
    live.endpoints()
        .set(move |_| Response::document(media_type, body.clone()));
}

/// The method and the IRI of each request
#[derive(Default)]
struct Requests(Arc<Mutex<Vec<String>>>);

impl Requests {
    fn seen(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

fn count_requests(live: &Live, response: Response) -> Requests {
    let requests = Requests::default();
    let seen = Arc::clone(&requests.0);
    live.endpoints().set(move |request| {
        let request = format!("{} {}", request.method, request.endpoint);
        seen.lock().unwrap().push(request);
        response.clone()
    });
    requests
}

fn expect_true(live: &mut Live, pattern: &str) -> Outcome {
    live.expect(&format!("ASK {{ {pattern} }}"), &ask(true))
}

fn test_load_stores_documents_in_each_format(live: &mut Live) -> Outcome {
    let rdfxml = r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:u="urn:">
        <rdf:Description rdf:about="s"><u:p rdf:nodeID="b"/></rdf:Description></rdf:RDF>"#;
    // Relative IRIs use the IRI of the document. Its blank nodes are not those of another load.
    for (source, media_type, body) in [
        ("data", TURTLE, "<s> <urn:p> _:b ."),
        ("data", "application/rdf+xml", rdfxml),
        (
            "data",
            "application/n-triples",
            "<http://example.org/s> <urn:p> _:b .",
        ),
        (
            "data.nt",
            "text/plain",
            "<http://example.org/s> <urn:p> _:b .",
        ),
        ("data", "application/trig", "{ <s> <urn:p> _:b }"),
        (
            "data",
            "application/ld+json",
            r#"{"@id": "s", "urn:p": {"@id": "_:b"}}"#,
        ),
        ("data", "text/n3", "<s> <urn:p> _:b ."),
        (
            "data",
            "text/html",
            r#"<html><body about="s"><a rel="urn:p" resource="_:b"></a></body></html>"#,
        ),
    ] {
        serve(live, media_type, body);
        let load = format!("LOAD <http://example.org/{source}>");
        let counts = live.update(&format!("{load} ; {load} INTO GRAPH <urn:g>"))?;
        check_eq(media_type, &[2, 0, 2], &counts)?;
        expect_true(
            live,
            "<http://example.org/s> <urn:p> ?a GRAPH <urn:g> { <http://example.org/s> <urn:p> ?b } \
             FILTER(isBlank(?a) && isBlank(?b) && ?a != ?b)",
        )?;
        check_eq("deleted", &[1, 2, 0], &live.update("DROP ALL")?)?;
    }

    // A dataset keeps its graphs. A statement that is there twice counts once.
    serve(
        live,
        "application/trig",
        "<s> <urn:p> 1 , 1 . <g> { <s> <urn:p> 2 }",
    );
    check_eq("dataset", &[1, 0, 2], &live.update(LOAD)?)?;
    expect_true(
        live,
        "<http://example.org/s> <urn:p> 1 \
         GRAPH <http://example.org/g> { <http://example.org/s> <urn:p> 2 }",
    )?;
    let graph = live.graph().to_owned();
    let into = update(&graph, &format!("{LOAD} INTO GRAPH <urn:g>"));
    expect_error(live, &into, "has named graphs")?;

    // The operations run in order, and `ATOMIC` works too.
    serve(live, TURTLE, "<urn:new> <urn:p> 3 .");
    let mut replace = update(&graph, &format!("DROP ALL ; {LOAD} ; {LOAD}"));
    replace.arg("ATOMIC");
    check_eq("replaced", &[3, 2, 1], &live.send(&replace)?)?;
    live.expect_statements(&[[
        "<urn:new>",
        "<urn:p>",
        "\"3\"^^<http://www.w3.org/2001/XMLSchema#integer>",
    ]])?;
    let listed = live.send(redis::cmd("SISMEMBER").arg("rdf:graphs").arg(&graph))?;
    check_eq("listed", &1, &listed)
}

fn test_load_follows_redirects_to_allowed_documents(live: &mut Live) -> Outcome {
    live.endpoints().set(|request| match &*request.endpoint {
        "http://example.org/moved" => Response::redirect("303 See Other", "/data"),
        "http://example.org/loop" => Response::redirect("302 Found", "loop"),
        "http://example.org/astray" => {
            Response::redirect("301 Moved Permanently", "http://127.0.0.1:6379/")
        }
        "http://example.org/data" => Response::document(TURTLE, "<#s> <urn:p> 1 ."),
        other => Response::status(&format!("500 unexpected {other}")),
    });
    live.update("LOAD <http://example.org/moved>")?;
    expect_true(live, "<http://example.org/data#s> <urn:p> 1")?;
    let graph = live.graph().to_owned();
    for (source, error) in [
        ("loop", "more than 6 requests"),
        ("astray", "<http://127.0.0.1:6379/> is not allowed"),
    ] {
        let load = update(&graph, &format!("LOAD <http://example.org/{source}>"));
        expect_error(live, &load, error)?;
    }
    Ok(())
}

fn test_load_failures_change_nothing(live: &mut Live) -> Outcome {
    live.create()?;
    let graph = live.graph().to_owned();
    for (response, error) in [
        (Response::status("404 Not Found"), "the status is 404"),
        (Response::status("204 No Content"), "the status is 204"),
        (Response::status("302 Found"), "without a Location"),
        (
            Response::document("text/plain", "<urn:s> <urn:p> 1 ."),
            "neither its type 'text/plain'",
        ),
        (
            Response::document(TURTLE, "<urn:s> <urn:p>"),
            "Unexpected end",
        ),
        (
            Response::document(TURTLE, " ".repeat((64 << 20) + 1)),
            "larger than",
        ),
    ] {
        live.endpoints().set(move |_| response.clone());
        let failing = update(
            &graph,
            &format!("INSERT DATA {{ <urn:a> <urn:p> 1 }} ; {LOAD}"),
        );
        expect_error(live, &failing, error)?;
        live.expect("ASK { ?s ?p ?o }", &ask(false))?;
        let silent = "INSERT DATA { <urn:a> <urn:p> 1 } ; LOAD SILENT <http://example.org/data> ; \
                      DELETE DATA { <urn:a> <urn:p> 1 }";
        check_eq("silent", &[3, 1, 1], &live.update(silent)?)?;
    }
    // Each statement has the name of the graph, so a short document can need much memory.
    let many: String = (0..1_000)
        .map(|i| format!("<urn:s> <urn:p> {i} . "))
        .collect();
    serve(live, TURTLE, &many);
    let name = |size: usize| format!("<urn:{}>", "g".repeat(size));
    let long = format!("{LOAD} INTO GRAPH {}", name(300_000));
    expect_error(live, &update(&graph, &long), "at most 256 MiB")?;
    // All documents of a request share the limit.
    let half = format!("{LOAD} INTO GRAPH {}", name(150_000));
    let both = update(&graph, &format!("{half} ; {half}"));
    expect_error(live, &both, "at most 256 MiB")?;
    // So do their statements, also those that are left out.
    serve(live, "text/n3", &"?a <urn:p> 1 . ".repeat(600_000));
    live.update(LOAD)?;
    let both = update(&graph, &format!("{LOAD} ; {LOAD}"));
    expect_error(live, &both, "too many statements")?;
    live.expect("ASK { GRAPH ?g { ?s ?p ?o } }", &ask(false))
}

fn test_load_stops_at_the_timeout(live: &mut Live) -> Outcome {
    live.endpoints().set(|_| {
        thread::sleep(Duration::from_secs(5));
        Response::document(TURTLE, "<urn:s> <urn:p> 1 .")
    });
    let start = Instant::now();
    let mut command = update(live.graph(), LOAD);
    command.arg(&["TIMEOUT", "300"]);
    let error = live.connect()?.expect_timeout(&command)?;
    check_eq("the code of the error", &Some("TIMEOUT"), &error.code())?;
    let check_wait = |start: Instant| {
        let waited = start.elapsed();
        let in_time = waited < Duration::from_secs(4);
        check_eq(&format!("the end after {waited:?}"), &true, &in_time)
    };
    check_wait(start)?;
    // The time for a context counts too.
    let document = with_context("slow", "s");
    live.endpoints().set(move |request| {
        if request.endpoint != "http://example.org/data" {
            thread::sleep(Duration::from_secs(5));
        }
        Response::document(JSON_LD, document.clone())
    });
    let start = Instant::now();
    let error = live.connect()?.expect_timeout(&command)?;
    check_eq("the code for a context", &Some("TIMEOUT"), &error.code())?;
    check_wait(start)?;
    // The context is only a text here, so another error of the document is the reason.
    let document = r#"{"urn:p": {"@type": "@json",
        "@value": {"@context": "http://example.org/context/slow"}}, "@id": 1}"#;
    live.endpoints().set(move |request| {
        if request.endpoint != "http://example.org/data" {
            thread::sleep(Duration::from_secs(5));
        }
        Response::document(JSON_LD, document)
    });
    expect_error(live, &command, "@id value must be a string")
}

fn test_load_only_gets_allowed_documents(live: &mut Live) -> Outcome {
    live.create()?;
    let document = Response::document(TURTLE, "<urn:s> <urn:p> 1 .");
    let requests = count_requests(live, document);
    let graph = live.graph().to_owned();
    for source in [
        "http://example.org/data2",
        "http://example.org/data?x",
        "http://EXAMPLE.org/data",
        // This is allowed for `SERVICE` only.
        "http://example.org/sparql",
        "http://127.0.0.1:6379/",
        "file:///etc/passwd",
    ] {
        let load = update(&graph, &format!("LOAD <{source}>"));
        expect_error(live, &load, "RDF_REMOTE_DOCUMENTS must have this exact IRI")?;
        let counts = live.update(&format!("LOAD SILENT <{source}>"))?;
        check_eq(source, &[1, 0, 0], &counts)?;
    }
    check_eq("requests", &Vec::<String>::new(), &requests.seen())?;
    live.update(LOAD)?;
    let expected = vec!["GET http://example.org/data".to_owned()];
    check_eq("requests", &expected, &requests.seen())
}

fn test_a_dataset_is_never_downloaded(live: &mut Live) -> Outcome {
    live.create()?;
    live.update(
        "INSERT DATA { GRAPH <urn:g1> { <urn:a> <urn:p> 1 } GRAPH <urn:g2> { <urn:b> <urn:p> 2 } }",
    )?;
    let document = Response::document(TURTLE, "<urn:s> <urn:p> 1 .");
    let requests = count_requests(live, document);
    let mut ask = |query: &str, options: &[&str]| -> Result<String, Failure> {
        let mut command = redis::cmd("RDF.QUERY");
        command.arg(live.graph()).arg(query);
        command.arg(&["FORMAT", "tsv"]).arg(options);
        let rows: String = live.send(&command)?;
        Ok(rows.lines().skip(1).collect::<Vec<_>>().join(" "))
    };
    // `LOAD` could get this document.
    let data = "http://example.org/data";
    let from = format!("SELECT ?s FROM <{data}> {{ ?s ?p ?o }}");
    check_eq("clause", &"", &ask(&from, &[])?.as_str())?;
    for option in ["FROM", "FROM_NAMED"] {
        let query = "SELECT ?s { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } }";
        check_eq(option, &"", &ask(query, &[option, data])?.as_str())?;
        let rows = ask(query, &["from", "urn:g1", option, data])?;
        check_eq(option, &"<urn:a>", &rows.as_str())?;
    }
    // The options replace the clauses of the query.
    let rows = ask("SELECT ?s FROM <urn:g1> { ?s ?p ?o }", &["FROM", "urn:g2"])?;
    check_eq("replaced clause", &"<urn:b>", &rows.as_str())?;
    check_eq("requests", &Vec::<String>::new(), &requests.seen())?;
    for (options, message) in [
        (&["FROM"][..], "requires an IRI"),
        (&["FROM_NAMED"], "requires an IRI"),
        (&["FROM", "g1"], "Invalid graph IRI"),
    ] {
        let mut command = redis::cmd("RDF.QUERY");
        command.arg(live.graph()).arg("ASK {}").arg(options);
        expect_error(live, &command, message)?;
    }
    Ok(())
}

/// Run a check as a user with some permissions, and remove the user.
fn as_user(
    live: &mut Live,
    permissions: &[&str],
    check: impl FnOnce(
        &mut Live,
        &str,
        &mut dyn FnMut(&redis::Cmd) -> redis::RedisResult<redis::Value>,
    ) -> Outcome,
) -> Outcome {
    let user = format!("{}_user", live.graph());
    let password: String = live.send(redis::cmd("ACL").arg("GENPASS"))?;
    let mut create = redis::cmd("ACL");
    create.arg(&["SETUSER", &user, "reset", "on"]);
    create.arg(format!(">{password}")).arg(permissions);
    live.send::<()>(&create)?;
    let mut client = live.connect()?;
    let login = redis::cmd("AUTH")
        .arg(&user)
        .arg(&password)
        .query::<()>(&mut client);
    let result = match login {
        Ok(()) => check(live, &user, &mut |command| command.query(&mut client)),
        Err(error) => Err(error.into()),
    };
    // The server closes the connections of a user that is removed.
    drop(client);
    live.send::<()>(redis::cmd("ACL").arg(&["DELUSER", &user]))?;
    result
}

fn is_denied(reply: &redis::RedisResult<redis::Value>) -> bool {
    matches!(reply, Err(error) if format!("{error:?}").to_lowercase().contains("perm"))
}

fn test_load_uses_the_permissions_after_the_download(live: &mut Live) -> Outcome {
    let graph = live.graph().to_owned();
    let keys = [format!("~{graph}"), "~rdf:graphs".to_owned()];
    let permissions = [
        &keys[0],
        &keys[1],
        "+rdf.update",
        "+graph.query",
        "+sismember",
        "+sadd",
    ];
    as_user(live, &permissions, |live, user, send| {
        for (change, is_allowed) in [
            ("+graph.query", true),
            ("-graph.query", false),
            ("resetkeys", false),
            ("off", true),
        ] {
            let mut restore = redis::cmd("ACL");
            restore
                .arg(&["SETUSER", user, "on", "+graph.query"])
                .arg(&keys);
            live.send::<()>(&restore)?;
            let other = Mutex::new(live.connect()?);
            let name = user.to_owned();
            live.endpoints().set(move |_| {
                let changed = redis::cmd("ACL")
                    .arg(&["SETUSER", &name, change])
                    .query::<()>(&mut *other.lock().unwrap());
                match changed {
                    Ok(()) => Response::document(TURTLE, "<urn:s> <urn:p> 1 ."),
                    Err(error) => Response::status(&format!("500 {error}")),
                }
            });
            let reply = send(&update(&graph, LOAD));
            if is_allowed != reply.is_ok() || !is_allowed && !is_denied(&reply) {
                return Err(Failure::Wrong(format!("after {change}: {reply:?}")));
            }
            if is_allowed {
                live.update("DROP ALL")?;
            } else {
                live.expect("ASK { ?s ?p ?o }", &ask(false))?;
            }
        }
        // Without the permission to write, no server gets a request.
        let mut restore = redis::cmd("ACL");
        restore
            .arg(&["SETUSER", user, "on", "-graph.query"])
            .arg(&keys);
        live.send::<()>(&restore)?;
        let requests = count_requests(live, Response::status("404 Not Found"));
        let reply = send(&update(&graph, LOAD));
        check_eq(&format!("denied {reply:?}"), &true, &is_denied(&reply))?;
        check_eq("requests", &0, &requests.seen().len())
    })
}

fn test_load_does_not_block_other_clients(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> 1 .")?;
    let graph = live.graph().to_owned();
    let other = Mutex::new(live.connect()?);
    // This runs while the update waits, so it would fail if the server waited too.
    live.endpoints().set(move |_| {
        let changed = update(&graph, "INSERT DATA { <urn:b> <urn:p> 2 }")
            .query::<Vec<i64>>(&mut *other.lock().unwrap());
        match changed {
            Ok(counts) if counts == [1, 0, 1] => Response::document(TURTLE, "<urn:c> <urn:p> 3 ."),
            reply => Response::status(&format!("500 {reply:?}")),
        }
    });
    live.update(LOAD)?;
    expect_true(
        live,
        "<urn:a> <urn:p> 1 . <urn:b> <urn:p> 2 . <urn:c> <urn:p> 3",
    )
}

/// A failover pauses writes, and the server stops if a module writes then.
fn test_load_waits_while_writes_are_paused(live: &mut Live) -> Outcome {
    let other = Mutex::new(live.connect()?);
    let pause = Arc::new(Mutex::new(None));
    let start = Arc::clone(&pause);
    live.endpoints().set(move |_| {
        // The pause starts after this, so it ends later than 700 ms from here.
        *start.lock().unwrap() = Some(Instant::now());
        let paused = redis::cmd("CLIENT")
            .arg(&["PAUSE", "700", "WRITE"])
            .query::<()>(&mut *other.lock().unwrap());
        match paused {
            Ok(()) => Response::document(TURTLE, "<urn:s> <urn:p> 1 ."),
            Err(error) => Response::status(&format!("500 {error}")),
        }
    });
    live.update(LOAD)?;
    let waited = pause.lock().unwrap().take().map(|start| start.elapsed());
    let is_after = waited >= Some(Duration::from_millis(700));
    check_eq(&format!("the end after {waited:?}"), &true, &is_after)?;
    expect_true(live, "<urn:s> <urn:p> 1")
}

fn test_load_does_not_write_to_a_replica(live: &mut Live) -> Outcome {
    live.load("<urn:a> <urn:p> 1 .")?;
    let other = Mutex::new(live.connect()?);
    let became_replica = Arc::new(Mutex::new(None));
    let setup = Arc::clone(&became_replica);
    live.endpoints().set(move |_| {
        // Nothing listens there, so the server keeps its data.
        let changed = redis::cmd("REPLICAOF")
            .arg(&["127.0.0.1", "1"])
            .query::<()>(&mut *other.lock().unwrap());
        *setup.lock().unwrap() = Some(changed);
        Response::document(TURTLE, "<urn:s> <urn:p> 1 .")
    });
    // The server closes the connection of the waiting client, so this is not a connection of `live`.
    let mut client = redis::Client::open(("127.0.0.1", live.port()))?.get_connection()?;
    let reply = update(live.graph(), LOAD).query::<redis::Value>(&mut client);
    // The server must still be a replica when the update would run.
    thread::sleep(Duration::from_millis(500));
    let info: String = live.send(redis::cmd("INFO").arg("replication"))?;
    live.send::<()>(redis::cmd("REPLICAOF").arg(&["NO", "ONE"]))?;
    let setup = became_replica.lock().unwrap().take();
    check_eq(
        &format!("setup {setup:?}"),
        &true,
        &matches!(setup, Some(Ok(()))),
    )?;
    check_eq("a replica", &true, &info.contains("role:slave"))?;
    check_eq(&format!("on a replica: {reply:?}"), &true, &reply.is_err())?;
    live.expect("ASK { <urn:s> ?p ?o }", &ask(false))
}

fn test_load_uses_the_database_of_the_client(live: &mut Live) -> Outcome {
    serve(live, TURTLE, "<urn:s> <urn:p> 1 .");
    live.send::<()>(redis::cmd("SELECT").arg(1))?;
    live.update(LOAD)?;
    expect_true(live, "<urn:s> <urn:p> 1")?;
    let graph = live.graph().to_owned();
    live.send::<()>(redis::cmd("DEL").arg(&graph))?;
    live.send::<()>(redis::cmd("SREM").arg("rdf:graphs").arg(&graph))?;
    live.send::<()>(redis::cmd("SELECT").arg(0))?;
    let exists: i64 = live.send(redis::cmd("EXISTS").arg(&graph))?;
    check_eq("graph in the other database", &0, &exists)
}

fn test_load_is_refused_in_transactions_and_scripts(live: &mut Live) -> Outcome {
    live.create()?;
    let requests = count_requests(live, Response::document(TURTLE, "<urn:s> <urn:p> 1 ."));
    let graph = live.graph().to_owned();
    let message = "LOAD is not supported in transactions and scripts";
    let mut script = redis::cmd("EVAL");
    script
        .arg("return redis.call('RDF.UPDATE', KEYS[1], ARGV[1])")
        .arg(1)
        .arg(&graph)
        .arg(LOAD);
    expect_error(live, &script, message)?;
    live.send::<()>(&redis::cmd("MULTI"))?;
    live.send::<()>(&update(&graph, LOAD))?;
    expect_error(live, &redis::cmd("EXEC"), message)?;
    check_eq("requests", &0, &requests.seen().len())
}

fn with_context(context: &str, subject: &str) -> String {
    format!(
        r#"{{"@context": "http://example.org/context/{context}", "@id": "urn:{subject}", "name": "A"}}"#
    )
}

const CONTEXT: &str = r#"{"@context": {"name": "urn:name"}}"#;
const JSON_LD: &str = "application/ld+json";

fn test_contexts_are_fetched_once(live: &mut Live) -> Outcome {
    let requests = count_requests(live, Response::document(JSON_LD, CONTEXT));
    let data = with_context("insert", "a");
    check_eq("counts", &[1, 1, 0], &live.insert(&data, &[])?)?;
    expect_true(live, "<urn:a> <urn:name> 'A'")?;
    // With the context, no thread is needed, so this also works in a transaction.
    live.send::<()>(&redis::cmd("MULTI"))?;
    let mut insert = redis::cmd("RDF.INSERT");
    insert.arg(live.graph()).arg(with_context("insert", "b"));
    live.send::<()>(insert.arg(&["FORMAT", "jsonld", "ATOMIC"]))?;
    let counts: Vec<[i64; 3]> = live.send(&redis::cmd("EXEC"))?;
    check_eq("in a transaction", &vec![[1, 1, 0]], &counts)?;
    let expected = vec!["GET http://example.org/context/insert".to_owned()];
    check_eq("requests", &expected, &requests.seen())?;

    // Some pages in HTML only link to their context.
    live.endpoints().set(|request| match &*request.endpoint {
        "http://example.org/context/page" => {
            let mut page = Response::document("text/html", "<html>");
            page.headers
                .push(r#"Link: <linked>; rel="alternate"; type="application/ld+json""#.into());
            page
        }
        "http://example.org/context/linked" => Response::document(JSON_LD, CONTEXT),
        other => Response::status(&format!("500 unexpected {other}")),
    });
    live.insert(&with_context("page", "c"), &[])?;
    expect_true(live, "<urn:c> <urn:name> 'A'")?;

    // A context refers to others from the place where it is after a redirect. This is kept too.
    let requests = Requests::default();
    let seen = Arc::clone(&requests.0);
    live.endpoints().set(move |request| {
        seen.lock().unwrap().push(request.endpoint.clone());
        match &*request.endpoint {
            "http://example.org/context/old" => Response::redirect("302 Found", "/v2/context"),
            "http://example.org/v2/context" => {
                Response::document(JSON_LD, r#"{"@context": "child"}"#)
            }
            "http://example.org/v2/child" => Response::document(JSON_LD, CONTEXT),
            other => Response::status(&format!("500 unexpected {other}")),
        }
    });
    for subject in ["d", "e"] {
        live.insert(&with_context("old", subject), &[])?;
        expect_true(live, &format!("<urn:{subject}> <urn:name> 'A'"))?;
    }
    check_eq("requests after a redirect", &3, &requests.seen().len())
}

fn test_contexts_are_fetched_for_files_and_loaded_documents(live: &mut Live) -> Outcome {
    serve(live, JSON_LD, CONTEXT);
    let counts = live.bulk_insert("jsonld", &with_context("bulk", "a"), 10)?;
    check_eq("file", &[1, 1, 0], &[counts[0], counts[1], counts[2]])?;
    let document = with_context("load", "b");
    live.endpoints().set(move |request| {
        if request.endpoint == "http://example.org/data" {
            Response::document(JSON_LD, document.clone())
        } else {
            Response::document(JSON_LD, CONTEXT)
        }
    });
    check_eq("LOAD", &[1, 0, 1], &live.update(LOAD)?)?;
    expect_true(live, "<urn:a> <urn:name> 'A' . <urn:b> <urn:name> 'A'")
}

fn test_contexts_that_cannot_be_fetched_are_errors(live: &mut Live) -> Outcome {
    live.create()?;
    let requests = count_requests(live, Response::status("404 Not Found"));
    let insert = |live: &Live, context: &str| {
        let mut command = redis::cmd("RDF.INSERT");
        command.arg(live.graph()).arg(with_context(context, "s"));
        command
    };
    let missing = insert(live, "gone");
    expect_error(live, &missing, "the status is 404")?;
    // A failure is not kept.
    expect_error(live, &missing, "the status is 404")?;
    check_eq("requests", &2, &requests.seen().len())?;
    // Neither is a document without a context.
    for body in ["{}", "<html>"] {
        let _ = count_requests(live, Response::document(JSON_LD, body));
        live.expect_error(&missing)?;
    }
    let unknown = insert(live, "unknown");
    expect_error(live, &unknown, "RDF_REMOTE_DOCUMENTS does not have it")?;
    live.send::<()>(&redis::cmd("MULTI"))?;
    live.send::<()>(&missing)?;
    expect_error(live, &redis::cmd("EXEC"), "not supported in transactions")?;
    live.expect("ASK { ?s ?p ?o }", &ask(false))?;
    serve(live, JSON_LD, CONTEXT);
    live.send::<[i64; 3]>(&missing)?;
    expect_true(live, "<urn:s> <urn:name> 'A'")
}

fn test_contexts_are_only_fetched_for_users_who_can_write(live: &mut Live) -> Outcome {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&requests);
    live.endpoints().set(move |_| {
        count.fetch_add(1, Ordering::Relaxed);
        Response::document(JSON_LD, CONTEXT)
    });
    let mut insert = redis::cmd("RDF.INSERT");
    insert.arg(live.graph()).arg(with_context("user", "s"));
    let key = format!("~{}", live.graph());
    let permissions = [&key, "~rdf:graphs", "+rdf.insert", "+sismember", "+sadd"];
    as_user(live, &permissions, |live, user, send| {
        let reply = send(&insert);
        check_eq(&format!("denied {reply:?}"), &true, &is_denied(&reply))?;
        check_eq("requests", &0, &requests.load(Ordering::Relaxed))?;
        live.send::<()>(redis::cmd("ACL").arg(&["SETUSER", user, "+graph.query"]))?;
        let reply = send(&insert);
        check_eq(&format!("allowed {reply:?}"), &true, &reply.is_ok())?;
        check_eq("requests", &1, &requests.load(Ordering::Relaxed))?;
        expect_true(live, "<urn:s> <urn:name> 'A'")
    })
}
