//! Live cases for the SPARQL HTTP endpoint (`falkorsemantic-http`). The
//! endpoint runs in-process against the suite's server, as a shared Valkey
//! account that may read both datasets, so only the endpoint's own grants can
//! keep the callers apart.

use std::collections::HashMap;

use base64::Engine;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Barrier, Mutex};
use std::thread::{JoinHandle, ScopedJoinHandle};
use std::time::Duration;

use falkorsemantic_e2e_tests::{
    cases,
    endpoints::Response,
    results::{ask as ask_result, diff, select, turtle_triples, RowOrder, SparqlResults},
    suite::{check_eq, Case, CheckedConnection, Live},
};
use falkorsemantic_http::{Config, Dataset, Endpoint, User};
use redis::RedisResult;
use sha2::{Digest, Sha256};

use super::{Failure, Outcome};

pub const BEHAVIOUR: &[Case] = cases![Behaviour:
    test_http_query_forms_match_rdf_query_per_dataset,
    test_http_dataset_grants_are_enforced_before_execution,
    test_http_graphs_can_be_fetched_and_changed,
    test_http_concurrent_writes_create_a_graph_once,
    test_http_failed_graph_writes_say_what_happened,
    test_http_graph_grants_are_enforced,
    test_http_graph_writes_need_the_setting,
    test_http_requests_choose_their_dataset,
    test_http_updates_work_in_both_forms,
    test_http_updates_choose_their_dataset,
    test_http_updates_need_the_setting_and_both_grants,
    test_http_failed_updates_say_what_happened,
    test_http_load_only_gets_allowed_documents,
    test_http_queries_do_not_wait_for_a_service,
];

const RESULTS_JSON: &str = "application/sparql-results+json";
const KNOWS: &str = "SELECT ?s ?o WHERE { ?s <http://example.org/knows> ?o }";
const ALL: &str = "SELECT ?s ?p ?o WHERE { ?s ?p ?o }";

struct Reply {
    status: u16,
    headers: HashMap<String, Vec<String>>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(name)
            .and_then(|values| values.first())
            .map(String::as_str)
    }
}

/// Two datasets, a shared read-only Valkey account and a running endpoint.
struct Fixture<'a, 'server> {
    live: &'a Live<'server>,
    admin: CheckedConnection,
    graphs: [String; 2],
    service_user: String,
    address: SocketAddr,
    tokens: HashMap<&'static str, String>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    server: Option<JoinHandle<std::io::Result<()>>>,
}

impl<'a, 'server> Fixture<'a, 'server> {
    fn new(live: &'a Live<'server>) -> Result<Self, Failure> {
        Self::with_writes(live, false)
    }

    fn with_writes(live: &'a Live<'server>, allow_writes: bool) -> Result<Self, Failure> {
        let graphs = [
            format!("{}_one", live.graph()),
            format!("{}_two", live.graph()),
        ];
        let service_user = format!("sparql_http_{}", live.graph());
        let mut fixture = Self {
            live,
            admin: live.connect()?,
            graphs: graphs.clone(),
            service_user: service_user.clone(),
            address: SocketAddr::from(([127, 0, 0, 1], 0)),
            tokens: HashMap::new(),
            shutdown: None,
            server: None,
        };
        let setup = |error: redis::RedisError| Failure::from(error).in_setup();
        for (graph, data) in graphs.iter().zip([
            "@prefix ex: <http://example.org/> . ex:alice ex:knows ex:carol .",
            "@prefix ex: <http://example.org/> . ex:bob ex:knows ex:dave .",
        ]) {
            let counts: [i64; 3] = redis::cmd("RDF.INSERT")
                .arg(graph)
                .arg(data)
                .arg("FORMAT")
                .arg("turtle")
                .query(&mut fixture.admin)
                .map_err(setup)?;
            check_eq("fixture insert counts", &[1, 1, 0], &counts).map_err(Failure::in_setup)?;
        }
        let password: String = redis::cmd("ACL")
            .arg("GENPASS")
            .query(&mut fixture.admin)
            .map_err(setup)?;
        let _: String = redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&service_user)
            .arg("reset")
            .arg("on")
            .arg(format!(">{password}"))
            // FalkorDB declares GRAPH.RO_QUERY's key as read-write, so key
            // access stays full; the command list keeps the account read-only.
            .arg(format!("~{}", graphs[0]))
            .arg(format!("~{}", graphs[1]))
            .arg("+rdf.query")
            .arg("+graph.ro_query")
            .query(&mut fixture.admin)
            .map_err(setup)?;
        if allow_writes {
            let _: String = redis::cmd("ACL")
                .arg("SETUSER")
                .arg(&service_user)
                .arg("~rdf:graphs")
                .arg(&["+rdf.update", "+graph.query", "+sismember", "+sadd"])
                .arg(&["+multi", "+exec", "+exists"])
                .query(&mut fixture.admin)
                .map_err(setup)?;
        }

        let user = |token: &str| User {
            token_sha256: Some(
                Sha256::digest(token)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
            ),
        };
        for name in ["alice", "bob", "writer", "both", "nobody"] {
            fixture.tokens.insert(
                name,
                format!(
                    "{name}-{}-0123456789abcdef0123456789abcdef",
                    live.run_token()
                ),
            );
        }
        let users = fixture
            .tokens
            .iter()
            .map(|(name, token)| ((*name).to_owned(), user(token)))
            .collect();
        let dataset = |graph: &str, read: &[&str], write: &[&str]| Dataset {
            graph: graph.to_owned(),
            read: read.iter().map(|&user| user.to_owned()).collect(),
            write: write.iter().map(|&user| user.to_owned()).collect(),
        };
        let config = Config {
            bind: fixture.address,
            redis_url: format!(
                "redis://{service_user}:{password}@127.0.0.1:{}/",
                live.port()
            ),
            users,
            trusted_proxy: None,
            datasets: [
                (
                    "one".to_owned(),
                    dataset(&graphs[0], &["alice", "both"], &["writer", "both"]),
                ),
                (
                    "two".to_owned(),
                    dataset(&graphs[1], &["bob", "both"], &["both"]),
                ),
            ]
            .into_iter()
            .collect(),
            max_request_bytes: 64 * 1024,
            query_timeout_ms: 60_000,
            max_concurrent_queries: 4,
            max_concurrent_uploads: 4,
            max_connections: 16,
            tls: None,
            public_url: None,
            allow_writes,
        };
        let endpoint = Endpoint::new(config)
            .map_err(|error| Failure::Broken(format!("endpoint configuration: {error}")))?;
        let listener = std::net::TcpListener::bind(fixture.address)
            .and_then(|listener| listener.set_nonblocking(true).map(|()| listener))
            .map_err(|error| Failure::Broken(format!("bind endpoint: {error}")))?;
        fixture.address = listener
            .local_addr()
            .map_err(|error| Failure::Broken(error.to_string()))?;
        let (shutdown, signal) = tokio::sync::oneshot::channel::<()>();
        fixture.shutdown = Some(shutdown);
        fixture.server = Some(std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?;
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener)?;
                endpoint
                    .serve(listener, async {
                        let _ = signal.await;
                    })
                    .await
            })
        }));
        Ok(fixture)
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Result<Reply, Failure> {
        request(self.address, method, path, headers, body)
    }

    fn bearer(&self, user: &str) -> String {
        format!("Bearer {}", self.tokens[user])
    }

    /// The three SPARQL protocol query forms for `sparql` on `dataset`.
    fn query_forms(
        &self,
        dataset: &str,
        sparql: &str,
        auth: &[(&str, &str)],
        accept: &str,
    ) -> Result<Vec<Reply>, Failure> {
        let encoded = url_encode(sparql);
        let path = format!("/datasets/{dataset}/sparql");
        let mut headers = auth.to_vec();
        headers.push(("Accept", accept));
        let mut form = headers.clone();
        form.push(("Content-Type", "application/x-www-form-urlencoded"));
        let mut direct = headers.clone();
        direct.push(("Content-Type", "application/sparql-query"));
        Ok(vec![
            self.request("GET", &format!("{path}?query={encoded}"), &headers, "")?,
            self.request("POST", &path, &form, &format!("query={encoded}"))?,
            self.request("POST", &path, &direct, sparql)?,
        ])
    }

    fn rdf_query(&mut self, graph: usize, sparql: &str, format: &str) -> Result<String, Failure> {
        Ok(redis::cmd("RDF.QUERY")
            .arg(&self.graphs[graph])
            .arg(sparql)
            .arg("FORMAT")
            .arg(format)
            .query(&mut self.admin)?)
    }
}

fn request(
    address: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Result<Reply, Failure> {
    let broken = |error: std::io::Error| Failure::Broken(format!("HTTP {method} {path}: {error}"));
    let mut stream = TcpStream::connect(address).map_err(broken)?;
    stream
        .set_read_timeout(Some(Duration::from_secs(120)))
        .map_err(broken)?;
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes()).map_err(broken)?;
    let mut response = String::new();
    stream.read_to_string(&mut response).map_err(broken)?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| Failure::Broken(format!("malformed HTTP response: {response}")))?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| Failure::Broken(format!("malformed status line: {head}")))?;
    let mut headers: HashMap<String, Vec<String>> = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers
                .entry(name.trim().to_ascii_lowercase())
                .or_default()
                .push(value.trim().to_owned());
        }
    }
    Ok(Reply {
        status,
        headers,
        body: body.to_owned(),
    })
}

impl Drop for Fixture<'_, '_> {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(server) = self.server.take() {
            match server.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self
                    .live
                    .record_broken("SPARQL endpoint", &error.to_string()),
                Err(_) => self
                    .live
                    .record_broken("SPARQL endpoint", "thread panicked"),
            }
        }
        self.admin.probe();
        let result: RedisResult<()> = redis::cmd("ACL")
            .arg("DELUSER")
            .arg(&self.service_user)
            .query(&mut self.admin);
        if let Err(error) = result {
            self.live
                .record_cleanup_error("remove endpoint ACL user", error);
        }
        for graph in &self.graphs {
            let result: RedisResult<()> = redis::cmd("RDF.GRAPH")
                .arg("DROP")
                .arg(graph)
                .query(&mut self.admin);
            if let Err(error) = result {
                self.live
                    .record_cleanup_error(&format!("drop endpoint graph {graph}"), error);
            }
        }
    }
}

fn url_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn expect_status(what: &str, expected: u16, reply: &Reply) -> Outcome {
    if reply.status == expected {
        Ok(())
    } else {
        Err(Failure::Wrong(format!(
            "{what}: expected HTTP {expected}, got {} with body {:?}",
            reply.status, reply.body
        )))
    }
}

fn results(what: &str, reply: &Reply) -> Result<SparqlResults, Failure> {
    expect_status(what, 200, reply)?;
    check_eq(
        &format!("{what} content type"),
        &Some(RESULTS_JSON),
        &reply.header("content-type"),
    )?;
    SparqlResults::from_json(&reply.body)
        .map_err(|error| Failure::Wrong(format!("{what}: invalid SPARQL results: {error}")))
}

fn expect_same(what: &str, expected: &SparqlResults, actual: &SparqlResults) -> Outcome {
    diff(expected, actual, RowOrder::Any).map_or(Ok(()), |mismatch| {
        Err(Failure::Wrong(format!("{what}:\n{mismatch}")))
    })
}

fn test_http_query_forms_match_rdf_query_per_dataset(live: &mut Live) -> Outcome {
    let mut fixture = Fixture::new(live)?;
    let expected = [
        select(
            &["s", "o"],
            &[["<http://example.org/alice>", "<http://example.org/carol>"]],
        ),
        select(
            &["s", "o"],
            &[["<http://example.org/bob>", "<http://example.org/dave>"]],
        ),
    ];
    for (index, (dataset, user)) in [("one", "alice"), ("two", "bob")].into_iter().enumerate() {
        let direct = fixture.rdf_query(index, KNOWS, "json")?;
        let direct = SparqlResults::from_json(&direct)
            .map_err(|error| Failure::Wrong(format!("RDF.QUERY results: {error}")))?;
        expect_same(
            &format!("RDF.QUERY on dataset {dataset}"),
            &expected[index],
            &direct,
        )?;
        let bearer = fixture.bearer(user);
        let replies =
            fixture.query_forms(dataset, KNOWS, &[("Authorization", &bearer)], RESULTS_JSON)?;
        for (form, reply) in ["GET", "form POST", "direct POST"].iter().zip(&replies) {
            let what = format!("{form} on dataset {dataset}");
            expect_same(&what, &direct, &results(&what, reply)?)?;
        }
    }

    // Basic authentication carries the same token as its password.
    let basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD
            .encode(format!("alice:{}", fixture.tokens["alice"]))
    );
    let reply = fixture.request(
        "GET",
        &format!("/datasets/one/sparql?query={}", url_encode(KNOWS)),
        &[("Authorization", &basic)],
        "",
    )?;
    expect_same(
        "Basic authentication",
        &expected[0],
        &results("Basic authentication", &reply)?,
    )?;

    // CONSTRUCT and DESCRIBE return the matching triple of dataset one, and
    // the same graph as RDF.QUERY.
    let construct = "CONSTRUCT WHERE { ?s <http://example.org/knows> ?o }";
    let triples = |what: &str, turtle: &str| {
        turtle_triples(turtle)
            .map(|triples| triples.iter().map(ToString::to_string).collect::<Vec<_>>())
            .map_err(|error| Failure::Wrong(format!("{what}: invalid Turtle: {error}\n{turtle}")))
    };
    let expected_graph = vec![
        "<http://example.org/alice> <http://example.org/knows> <http://example.org/carol>"
            .to_owned(),
    ];
    let bearer = fixture.bearer("alice");
    // RDF/XML cannot represent this predicate, so the client gets its next choice.
    let unnamed = "CONSTRUCT { ?s <http://example.org/1> ?o } \
                   WHERE { ?s <http://example.org/knows> ?o }";
    for (accept, status, content_type) in [
        (
            "application/rdf+xml, text/turtle;q=0.5, */*;q=0.1",
            200,
            "text/turtle; charset=utf-8",
        ),
        ("application/rdf+xml", 406, "text/plain; charset=utf-8"),
    ] {
        for reply in fixture.query_forms("one", unnamed, &[("Authorization", &bearer)], accept)? {
            expect_status(accept, status, &reply)?;
            check_eq(accept, &Some(content_type), &reply.header("content-type"))?;
            if status == 200 {
                let graph = triples(accept, &reply.body)?;
                check_eq("graph is not empty", &false, &graph.is_empty())?;
            }
        }
    }
    for (form, query) in [
        ("CONSTRUCT", construct),
        ("DESCRIBE", "DESCRIBE <http://example.org/alice>"),
    ] {
        let direct = fixture.rdf_query(0, query, "turtle")?;
        check_eq(
            &format!("RDF.QUERY {form}"),
            &expected_graph,
            &triples(form, &direct)?,
        )?;
        for (media, content_type) in [
            ("text/turtle", "text/turtle; charset=utf-8"),
            ("application/rdf+json", "application/rdf+json"),
            ("application/rdf+xml", "application/rdf+xml"),
        ] {
            for reply in fixture.query_forms("one", query, &[("Authorization", &bearer)], media)? {
                expect_status(form, 200, &reply)?;
                check_eq(
                    &format!("{form} content type"),
                    &Some(content_type),
                    &reply.header("content-type"),
                )?;
                if media == "text/turtle" {
                    let graph = triples(form, &reply.body)?;
                    check_eq(&format!("{form} graph"), &expected_graph, &graph)?;
                } else if media == "application/rdf+xml" {
                    let graph: Vec<_> = oxrdfxml::RdfXmlParser::new()
                        .for_slice(reply.body.as_bytes())
                        .map(|triple| triple.map(|triple| triple.to_string()))
                        .collect::<Result<_, _>>()
                        .map_err(|error| Failure::Wrong(format!("{form}: {error}")))?;
                    check_eq(&format!("{form} RDF/XML"), &expected_graph, &graph)?;
                } else {
                    let graph: serde_json::Value = serde_json::from_str(&reply.body)
                        .map_err(|error| Failure::Wrong(format!("{form}: {error}")))?;
                    let expected = serde_json::json!({ "http://example.org/alice": {
                        "http://example.org/knows":
                            [{ "type": "uri", "value": "http://example.org/carol" }]
                    } });
                    check_eq(&format!("{form} RDF/JSON"), &expected, &graph)?;
                }
            }
        }
    }

    // ASK honours Accept, and dataset two cannot see dataset one's data.
    let ask = format!(
        "/datasets/two/sparql?query={}",
        url_encode("ASK { <http://example.org/alice> ?p ?o }")
    );
    let bob = fixture.bearer("bob");
    for (media, read) in [
        (
            RESULTS_JSON,
            SparqlResults::from_json as fn(&str) -> Result<SparqlResults, String>,
        ),
        ("application/sparql-results+xml", SparqlResults::from_xml),
    ] {
        let reply = fixture.request(
            "GET",
            &ask,
            &[("Authorization", &bob), ("Accept", media)],
            "",
        )?;
        expect_status(&format!("ASK as {media}"), 200, &reply)?;
        check_eq(
            "ASK content type",
            &Some(media),
            &reply.header("content-type"),
        )?;
        let answer = read(&reply.body)
            .map_err(|error| Failure::Wrong(format!("ASK as {media}: {error}")))?;
        expect_same(&format!("ASK as {media}"), &ask_result(false), &answer)?;
    }

    // Valid SPARQL that RDF.QUERY cannot translate is the client's error.
    let service = fixture.request(
        "GET",
        &format!(
            "/datasets/two/sparql?query={}",
            url_encode("SELECT * WHERE { SERVICE ?e { ?s ?p ?o } }")
        ),
        &[("Authorization", &bob)],
        "",
    )?;
    expect_status("untranslatable query", 400, &service)?;
    // Only the backend's classification says this; the endpoint's own parser
    // must accept the query.
    if !service.body.starts_with("Unsupported SPARQL query: ") {
        return Err(Failure::Wrong(format!(
            "untranslatable query: expected RDF.QUERY's rejection, got {:?}",
            service.body
        )));
    }

    let missing = fixture.request(
        "GET",
        &format!("/datasets/missing/sparql?query={}", url_encode(KNOWS)),
        &[("Authorization", &fixture.bearer("alice"))],
        "",
    )?;
    expect_status("unknown dataset", 404, &missing)
}

fn test_http_dataset_grants_are_enforced_before_execution(live: &mut Live) -> Outcome {
    let mut fixture = Fixture::new(live)?;
    let before = [
        fixture
            .rdf_query(0, ALL, "json")
            .map_err(Failure::in_setup)?,
        fixture
            .rdf_query(1, ALL, "json")
            .map_err(Failure::in_setup)?,
    ];
    let alice = fixture.bearer("alice");
    let bob = fixture.bearer("bob");
    let writer = fixture.bearer("writer");

    for (what, dataset, auth, status) in [
        ("missing credentials", "one", vec![], 401),
        (
            "unknown token",
            "one",
            vec![("Authorization", "Bearer not-a-token")],
            401,
        ),
        (
            "reader of another dataset",
            "two",
            vec![("Authorization", alice.as_str())],
            403,
        ),
        (
            "reader of another dataset",
            "one",
            vec![("Authorization", bob.as_str())],
            403,
        ),
        (
            "write-only caller",
            "one",
            vec![("Authorization", writer.as_str())],
            403,
        ),
    ] {
        for (form, reply) in ["GET", "form POST", "direct POST"]
            .iter()
            .zip(fixture.query_forms(dataset, KNOWS, &auth, RESULTS_JSON)?)
        {
            expect_status(&format!("{what}, {form}"), status, &reply)?;
            if status == 401 && !reply.headers.contains_key("www-authenticate") {
                return Err(Failure::Wrong(format!("{what}: 401 without a challenge")));
            }
        }
    }

    // The graphs of a request cannot be those of another dataset, or its key.
    let other = url_encode(&fixture.graphs[1]);
    let knows = url_encode(KNOWS);
    for path in [
        format!("/datasets/one/sparql?query={knows}&default-graph-uri={other}"),
        format!("/datasets/one/sparql?query={knows}&named-graph-uri={other}"),
    ] {
        let reply = fixture.request("GET", &path, &[("Authorization", &alice)], "")?;
        expect_status(&format!("a key as graph {path}"), 400, &reply)?;
    }

    // Updates are refused in every form.
    let insert =
        "INSERT DATA { <http://example.org/x> <http://example.org/knows> <http://example.org/y> }";
    let path = "/datasets/one/sparql";
    for (auth, content_type, body, status) in [
        // A write grant gives no access to the query endpoint at all.
        (&writer, "application/sparql-update", insert.to_owned(), 403),
        (&alice, "application/sparql-update", insert.to_owned(), 415),
        (
            &alice,
            "application/x-www-form-urlencoded",
            format!("update={}", url_encode(insert)),
            400,
        ),
        (&alice, "application/sparql-query", insert.to_owned(), 400),
    ] {
        let reply = fixture.request(
            "POST",
            path,
            &[("Authorization", auth), ("Content-Type", content_type)],
            &body,
        )?;
        expect_status(&format!("update as {content_type}"), status, &reply)?;
    }
    let reply = fixture.request(
        "GET",
        &format!("{path}?update={}", url_encode(insert)),
        &[("Authorization", &alice)],
        "",
    )?;
    expect_status("update in a GET", 400, &reply)?;

    for (index, before) in before.iter().enumerate() {
        let after = fixture.rdf_query(index, ALL, "json")?;
        let parse = |json: &str| {
            SparqlResults::from_json(json)
                .map_err(|error| Failure::Wrong(format!("RDF.QUERY results: {error}")))
        };
        expect_same(
            &format!("dataset {index} after refused requests"),
            &parse(before)?,
            &parse(&after)?,
        )?;
    }
    Ok(())
}

/// A request for a graph of a dataset. `graph` is the query string.
fn graph_request(
    fixture: &Fixture,
    user: &str,
    method: &str,
    (dataset, graph): (&str, &str),
    headers: &[(&str, &str)],
    body: &str,
) -> Result<Reply, Failure> {
    let bearer = fixture.bearer(user);
    let mut all = vec![("Authorization", bearer.as_str())];
    all.extend(headers);
    fixture.request(
        method,
        &format!("/datasets/{dataset}/data?{graph}"),
        &all,
        body,
    )
}

/// All statements of both datasets, as sorted `dataset graph s p o`.
fn stored(fixture: &mut Fixture) -> Result<Vec<String>, Failure> {
    let mut statements = Vec::new();
    for dataset in 0..2 {
        let query = "SELECT ?g ?s ?p ?o { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } }";
        let rows = fixture.rdf_query(dataset, query, "tsv")?;
        statements.extend(rows.lines().skip(1).map(|row| format!("{dataset} {row}")));
    }
    statements.sort();
    Ok(statements)
}

const TURTLE: (&str, &str) = ("Content-Type", "text/turtle");
const G1: &str = "graph=http%3A%2F%2Fe.org%2Fg1";
const G2: &str = "graph=http%3A%2F%2Fe.org%2Fg2";

fn test_http_graphs_can_be_fetched_and_changed(live: &mut Live) -> Outcome {
    let mut fixture = Fixture::with_writes(live, true)?;
    let send = |fixture: &Fixture, method: &str, target, headers: &[_], body: &str, status| {
        let reply = graph_request(fixture, "both", method, target, headers, body)?;
        expect_status(&format!("{method} {target:?} {body}"), status, &reply)?;
        Ok::<_, Failure>(reply)
    };
    let statements = |turtle: &str| {
        let mut triples: Vec<_> = turtle_triples(turtle)
            .map_err(|error| Failure::Wrong(format!("invalid Turtle: {error}\n{turtle}")))?
            .iter()
            .map(ToString::to_string)
            .collect();
        triples.sort();
        Ok::<_, Failure>(triples)
    };
    let one = |graph| ("one", graph);

    // Create two named graphs, one of them with the same name in both datasets.
    send(&fixture, "GET", one(G1), &[], "", 404)?;
    send(&fixture, "HEAD", one(G1), &[], "", 404)?;
    send(&fixture, "DELETE", one(G1), &[], "", 404)?;
    let first = "<a> <http://e.org/p> 1 .";
    send(&fixture, "PUT", one(G1), &[TURTLE], first, 201)?;
    send(&fixture, "PUT", ("two", G1), &[TURTLE], first, 201)?;
    let ntriples = ("Content-Type", "application/n-triples; charset=utf-8");
    let second = "<urn:x> <urn:p> \"caf\\u00e9\\n\"@en .";
    send(&fixture, "POST", one(G2), &[ntriples], second, 201)?;
    let others = |all: Vec<String>| -> Vec<String> {
        all.into_iter()
            .filter(|row| !row.starts_with("0 <http://e.org/g1>"))
            .collect()
    };
    let untouched = others(stored(&mut fixture)?);
    check_eq("statements outside of g1", &4, &untouched.len())?;

    // Relative IRIs resolve against the IRI of the graph.
    let expected = vec![
        "<http://e.org/a> <http://e.org/p> \"1\"^^<http://www.w3.org/2001/XMLSchema#integer>"
            .to_owned(),
    ];
    for (accept, content_type) in [
        ("*/*", "text/turtle; charset=utf-8"),
        ("application/n-triples", "application/n-triples"),
    ] {
        let headers = [("Accept", accept)];
        let reply = send(&fixture, "GET", one(G1), &headers, "", 200)?;
        check_eq("type", &Some(content_type), &reply.header("content-type"))?;
        check_eq("g1", &expected, &statements(&reply.body)?)?;
        let head = send(&fixture, "HEAD", one(G1), &headers, "", 200)?;
        check_eq("body of HEAD", &"", &head.body.as_str())?;
        for name in ["content-type", "content-length"] {
            check_eq(name, &reply.header(name), &head.header(name))?;
        }
    }
    let reply = send(&fixture, "GET", one(G2), &[], "", 200)?;
    check_eq(
        "g2",
        &vec!["<urn:x> <urn:p> \"café\\n\"@en".to_owned()],
        &statements(&reply.body)?,
    )?;

    // Append, then replace, then fail to replace.
    send(
        &fixture,
        "POST",
        one(G1),
        &[TURTLE],
        "<b> <urn:p> _:n .",
        204,
    )?;
    let reply = send(&fixture, "GET", one(G1), &[], "", 200)?;
    check_eq("appended", &2, &statements(&reply.body)?.len())?;
    let third = "<c> <urn:p> ( 1 2 ) .";
    send(&fixture, "PUT", one(G1), &[TURTLE], third, 204)?;
    let replaced = stored(&mut fixture)?;
    check_eq("replaced", &(4 + 5), &replaced.len())?;
    check_eq("others", &untouched, &others(replaced.clone()))?;
    for (headers, body, status) in [
        (&[TURTLE][..], "<c> <urn:p> .", 400),
        (&[TURTLE], &"#".repeat(70_000), 413),
        (&[("Content-Type", "application/rdf+xml")], "<rdf", 400),
        (&[("Content-Type", "application/ld+json")], "{}", 415),
        (&[], third, 415),
    ] {
        send(&fixture, "PUT", one(G1), headers, body, status)?;
        send(&fixture, "POST", one(G1), headers, body, status)?;
    }
    let xml = "<r:RDF xmlns:r=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:u=\"urn:\">\
               <r:Description r:about=\"c\"><u:p>1 &amp; 2</u:p></r:Description></r:RDF>";
    let rdf_xml = ("Content-Type", "application/rdf+xml; charset=utf-8");
    send(
        &fixture,
        "PUT",
        one("graph=http%3A%2F%2Fe.org%2Fa%2Fb"),
        &[rdf_xml],
        xml,
        201,
    )?;
    let reply = send(
        &fixture,
        "GET",
        one("graph=http%3A%2F%2Fe.org%2Fa%2Fb"),
        &[],
        "",
        200,
    )?;
    let expected = "<http://e.org/a/c> <urn:p> \"1 & 2\" .";
    check_eq("RDF/XML", &statements(expected)?, &statements(&reply.body)?)?;
    send(
        &fixture,
        "DELETE",
        one("graph=http%3A%2F%2Fe.org%2Fa%2Fb"),
        &[],
        "",
        204,
    )?;
    // RDF/XML allows labels that SPARQL does not.
    let xml = "<r:RDF xmlns:r=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:u=\"urn:\">\
               <r:Description r:nodeID=\"b.\"><u:p r:nodeID=\"b\"/><u:q r:nodeID=\"b.\"/>\
               </r:Description></r:RDF>";
    let labels = "graph=urn:labels";
    for (method, status) in [("PUT", 201), ("PUT", 204), ("POST", 204)] {
        send(&fixture, method, one(labels), &[rdf_xml], xml, status)?;
        let query = "SELECT ?a ?b { GRAPH <urn:labels> { ?a <urn:p> ?b ; <urn:q> ?a } \
                     FILTER(?a != ?b) }";
        let rows = fixture.rdf_query(0, query, "tsv")?.lines().count() - 1;
        let expected = if method == "PUT" { 1 } else { 2 };
        check_eq(&format!("{method} of labels"), &expected, &rows)?;
    }
    send(&fixture, "DELETE", one(labels), &[], "", 204)?;
    for (method, graph, status) in [
        ("GET", "", 400),
        ("GET", "graph=relative", 400),
        ("DELETE", "default&graph=urn:g", 400),
        ("PATCH", G1, 405),
    ] {
        send(&fixture, method, one(graph), &[], "", status)?;
    }
    send(
        &fixture,
        "GET",
        one(G1),
        &[("Accept", "image/png")],
        "",
        406,
    )?;
    send(&fixture, "GET", ("three", G1), &[], "", 404)?;
    // The reply does not wait for a body that these methods must not have.
    for method in ["GET", "HEAD", "DELETE"] {
        let broken = |error: std::io::Error| Failure::Broken(format!("HTTP {method}: {error}"));
        let mut stream = TcpStream::connect(fixture.address).map_err(broken)?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(broken)?;
        let request = format!(
            "{method} /datasets/one/data?{G1} HTTP/1.1\r\nHost: localhost\r\n\
             Authorization: {}\r\nContent-Length: 5\r\n\r\n",
            fixture.bearer("both")
        );
        stream.write_all(request.as_bytes()).map_err(broken)?;
        let mut status = [0; 12];
        stream.read_exact(&mut status).map_err(broken)?;
        check_eq(method, &"HTTP/1.1 400", &&*String::from_utf8_lossy(&status))?;
    }
    check_eq("after errors", &replaced, &stored(&mut fixture)?)?;

    // The query endpoint sees the same data.
    let query = "SELECT ?s { GRAPH <http://e.org/g1> { ?s <urn:p> ?l } }";
    let reply = fixture.request(
        "GET",
        &format!("/datasets/one/sparql?query={}", url_encode(query)),
        &[("Authorization", &fixture.bearer("alice"))],
        "",
    )?;
    expect_same(
        "query endpoint",
        &select(&["s"], &[["<http://e.org/c>"]]),
        &results("query endpoint", &reply)?,
    )?;

    // Delete the named graph, and replace and empty the default graph.
    send(&fixture, "DELETE", one(G1), &[], "", 204)?;
    check_eq("deleted", &untouched, &stored(&mut fixture)?)?;
    send(&fixture, "GET", one(G1), &[], "", 404)?;
    send(&fixture, "PUT", one("default"), &[TURTLE], first, 204)?;
    let reply = send(&fixture, "GET", one("default"), &[], "", 200)?;
    check_eq("default graph", &1, &statements(&reply.body)?.len())?;
    send(&fixture, "DELETE", one("default"), &[], "", 204)?;
    let reply = send(&fixture, "GET", one("default"), &[], "", 200)?;
    check_eq("empty default graph", &"", &reply.body.as_str())?;
    send(&fixture, "GET", one(G2), &[], "", 200)?;

    // Text that looks like an escape or like the end of the request stays as it is.
    let text = r#""\\u0022 . } } ; DROP ALL ; INSERT DATA { <urn:x> <urn:y> \\u0022 \" \\""#;
    let document = format!("<urn:x> <urn:p> {text} .");
    send(&fixture, "PUT", one(G2), &[ntriples], &document, 204)?;
    let reply = send(&fixture, "GET", one(G2), &[], "", 200)?;
    let expected_text = vec![format!("<urn:x> <urn:p> {text}")];
    check_eq("text", &expected_text, &statements(&reply.body)?)?;

    // The graph key of a dataset does not have to exist.
    let key = fixture.graphs[0].clone();
    for (method, graph) in [
        ("PUT", G1),
        ("POST", G1),
        ("PUT", "default"),
        ("POST", "default"),
    ] {
        let _: i64 = redis::cmd("DEL")
            .arg(&key)
            .query(&mut fixture.admin)
            .map_err(|error| Failure::Broken(format!("delete the graph key: {error}")))?;
        for missing in [G1, "default"] {
            send(&fixture, "GET", one(missing), &[], "", 404)?;
            send(&fixture, "DELETE", one(missing), &[], "", 404)?;
        }
        send(&fixture, method, one(graph), &[TURTLE], first, 201)?;
        send(&fixture, method, one(graph), &[TURTLE], first, 204)?;
        let reply = send(&fixture, "GET", one(graph), &[], "", 200)?;
        check_eq("new key", &1, &statements(&reply.body)?.len())?;
    }
    // An empty document creates the default graph, and no named graph. The dataset can be new, or
    // still registered without its key.
    for method in ["PUT", "POST"] {
        for registered in [true, false] {
            let mut remove = redis::pipe();
            remove.del(&key).ignore();
            if !registered {
                remove.srem("rdf:graphs", &key).ignore();
            }
            let _: () = remove
                .query(&mut fixture.admin)
                .map_err(|error| Failure::Broken(format!("delete the graph key: {error}")))?;
            send(&fixture, method, one(G1), &[TURTLE], "", 204)?;
            send(&fixture, "GET", one("default"), &[], "", 404)?;
            send(&fixture, method, one("default"), &[TURTLE], "", 201)?;
            let reply = send(&fixture, "GET", one("default"), &[], "", 200)?;
            check_eq("new empty graph", &"", &reply.body.as_str())?;
            send(&fixture, method, one("default"), &[TURTLE], "", 204)?;
            let listed: bool = redis::cmd("SISMEMBER")
                .arg("rdf:graphs")
                .arg(&key)
                .query(&mut fixture.admin)
                .map_err(|error| Failure::Broken(format!("read the registry: {error}")))?;
            check_eq("registered", &true, &listed)?;
        }
    }
    // The default graph exists without statements.
    send(&fixture, "DELETE", one("default"), &[], "", 204)?;
    send(&fixture, "PUT", one("default"), &[TURTLE], first, 204)?;

    // This has more than 16 MiB as text, in less than 100,000 statements.
    let long = "x".repeat(900_000);
    for i in 0..20 {
        let _: redis::Value = redis::cmd("RDF.INSERT")
            .arg(&key)
            .arg(format!("<urn:{i}> <urn:p> \"{long}\" <http://e.org/g2> ."))
            .arg("FORMAT")
            .arg("nquads")
            .query(&mut fixture.admin)
            .map_err(|error| Failure::Broken(format!("insert long values: {error}")))?;
    }
    let reply = send(&fixture, "GET", one(G2), &[], "", 500)?;
    check_eq(
        "too large",
        &true,
        &reply.body.contains("too large to return"),
    )?;
    Ok(())
}

/// Of several requests for a new graph at the same time, only one creates it.
fn test_http_concurrent_writes_create_a_graph_once(live: &mut Live) -> Outcome {
    const CLIENTS: usize = 4;
    let mut fixture = Fixture::with_writes(live, true)?;
    let key = fixture.graphs[0].clone();
    let bearer = fixture.bearer("both");
    let headers = [("Authorization", bearer.as_str()), TURTLE];
    let address = fixture.address;
    for round in 0..20 {
        for (method, is_default) in [
            ("POST", true),
            ("PUT", true),
            ("POST", false),
            ("PUT", false),
        ] {
            let graph = if is_default {
                let _: i64 = redis::cmd("DEL").arg(&key).query(&mut fixture.admin)?;
                "default".to_owned()
            } else {
                format!("graph=urn:{method}:{round}")
            };
            let path = format!("/datasets/one/data?{graph}");
            let start = Barrier::new(CLIENTS);
            let mut statuses = std::thread::scope(|scope| {
                let clients: Vec<_> = (0..CLIENTS)
                    .map(|client| {
                        let (start, path) = (&start, &path);
                        scope.spawn(move || {
                            let body = format!("<urn:s> <urn:p> {client} .");
                            start.wait();
                            request(address, method, path, &headers, &body)
                        })
                    })
                    .collect();
                let status = |client: ScopedJoinHandle<'_, Result<Reply, Failure>>| {
                    Ok(client.join().expect("client thread panicked")?.status)
                };
                clients
                    .into_iter()
                    .map(status)
                    .collect::<Result<Vec<_>, Failure>>()
            })?;
            statuses.sort_unstable();
            check_eq(
                &format!("round {round}: {method} {graph}"),
                &vec![201, 204, 204, 204],
                &statuses,
            )?;
        }
    }
    Ok(())
}

/// The account of the endpoint has too few permissions.
fn test_http_failed_graph_writes_say_what_happened(live: &mut Live) -> Outcome {
    let mut fixture = Fixture::with_writes(live, true)?;
    let set = |fixture: &mut Fixture, sign: &str, command: &str| -> RedisResult<()> {
        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&fixture.service_user)
            .arg(format!("{sign}{command}"))
            .query(&mut fixture.admin)
    };
    let mut expected = stored(&mut fixture)?;
    for (command, message, is_written) in [
        // Without these, the server runs no part of the transaction.
        ("rdf.update", "Query execution failed", false),
        ("multi", "Query execution failed", false),
        ("exec", "Query execution failed", false),
        ("exists", "Query execution failed", false),
        // This one fails after the check.
        ("graph.query", "Query execution failed", false),
        // Only the check needs this.
        ("graph.ro_query", "The write completed", true),
    ] {
        set(&mut fixture, "-", command)?;
        let body = format!("<urn:s> <urn:p> \"{command}\" .");
        // The check for the default graph is `EXISTS`, which is done at once. If the update could run
        // without the transaction, it would.
        let graph = if ["multi", "exists"].contains(&command) {
            "default"
        } else {
            G1
        };
        let reply = graph_request(&fixture, "both", "POST", ("one", graph), &[TURTLE], &body);
        set(&mut fixture, "+", command)?;
        let reply = reply?;
        expect_status(command, 502, &reply)?;
        check_eq(command, &true, &reply.body.contains(message))?;
        // The failed request leaves no connection in a transaction for the next one.
        let reply = graph_request(&fixture, "both", "GET", ("one", "default"), &[], "")?;
        expect_status(&format!("GET after {command}"), 200, &reply)?;
        check_eq(
            "statement",
            &true,
            &reply.body.contains("example.org/knows"),
        )?;
        if is_written {
            expected.push(format!(
                "0 <http://e.org/g1>\t<urn:s>\t<urn:p>\t\"{command}\""
            ));
            expected.sort();
        }
        check_eq(command, &expected, &stored(&mut fixture)?)?;
    }
    Ok(())
}

fn test_http_graph_grants_are_enforced(live: &mut Live) -> Outcome {
    let mut fixture = Fixture::with_writes(live, true)?;
    let before = stored(&mut fixture)?;
    let data = "<urn:a> <urn:p> 1 .";
    // Whether a user can read and write the datasets.
    for (user, read, write) in [
        ("alice", [true, false], [false, false]),
        ("writer", [false, false], [true, false]),
        ("both", [true, true], [true, true]),
        ("nobody", [false, false], [false, false]),
    ] {
        for (index, dataset) in ["one", "two"].into_iter().enumerate() {
            for graph in ["default", G1] {
                let target = (dataset, graph);
                for method in ["GET", "HEAD", "PUT", "POST", "DELETE"] {
                    let is_read = matches!(method, "GET" | "HEAD");
                    let allowed = if is_read { read } else { write }[index];
                    let body = if matches!(method, "PUT" | "POST") {
                        data
                    } else {
                        ""
                    };
                    if allowed && !is_read {
                        continue;
                    }
                    let reply = graph_request(&fixture, user, method, target, &[TURTLE], body)?;
                    let status = match (allowed, graph) {
                        (false, _) => 403,
                        (true, "default") => 200,
                        (true, _) => 404,
                    };
                    expect_status(&format!("{user} {method} {target:?}"), status, &reply)?;
                }
            }
            let reply = fixture.request(
                "GET",
                &format!("/datasets/{dataset}/sparql?query={}", url_encode(KNOWS)),
                &[("Authorization", &fixture.bearer(user))],
                "",
            )?;
            let status = if read[index] { 200 } else { 403 };
            expect_status(&format!("{user} queries {dataset}"), status, &reply)?;
        }
    }
    for method in ["GET", "HEAD", "PUT", "POST", "DELETE"] {
        let reply = fixture.request(method, "/datasets/one/data?default", &[TURTLE], "")?;
        expect_status(&format!("anonymous {method}"), 401, &reply)?;
    }
    check_eq("statements", &before, &stored(&mut fixture)?)?;

    let target = ("one", G1);
    let reply = graph_request(&fixture, "writer", "PUT", target, &[TURTLE], data)?;
    expect_status("write grant", 201, &reply)?;
    let reply = graph_request(&fixture, "writer", "DELETE", target, &[], "")?;
    expect_status("write grant", 204, &reply)?;
    check_eq("statements", &before, &stored(&mut fixture)?)
}

fn test_http_requests_choose_their_dataset(live: &mut Live) -> Outcome {
    let mut fixture = Fixture::new(live)?;
    for (dataset, graphs) in [
        (
            0,
            "GRAPH <urn:g1> { <urn:a> <urn:p> 1 } GRAPH <urn:g2> { <urn:b> <urn:p> 2 }",
        ),
        // Only the other dataset has these.
        (
            1,
            "GRAPH <urn:g1> { <urn:x> <urn:p> 8 } GRAPH <urn:secret> { <urn:y> <urn:p> 9 }",
        ),
    ] {
        redis::cmd("RDF.UPDATE")
            .arg(&fixture.graphs[dataset])
            .arg(format!("INSERT DATA {{ {graphs} }}"))
            .query::<redis::Value>(&mut fixture.admin)
            .map_err(|error| Failure::from(error).in_setup())?;
    }
    let bearer = fixture.bearer("alice");
    let auth = ("Authorization", bearer.as_str());
    let accept = ("Accept", RESULTS_JSON);
    let default = "?s ?p ?o";
    let named = "GRAPH ?g { ?s ?p ?o }";
    let base = "http://example.org/";
    let alice = format!("<{base}alice>");
    let (a, b, none): (&[&str], &[&str], &[&str]) = (&["<urn:a>"], &["<urn:b>"], &[]);
    for (clauses, params, pattern, expected) in [
        // Without a dataset, the query reads the default graph and all named graphs.
        ("", "", default, &[alice.as_str()][..]),
        ("", "", named, &["<urn:a>", "<urn:b>"]),
        // The clauses of the query
        ("FROM <urn:g1>", "", default, a),
        ("FROM <urn:g1>", "", named, none),
        ("FROM NAMED <urn:g2>", "", named, b),
        ("FROM NAMED <urn:g2>", "", default, none),
        // The parameters of the request
        ("", "default-graph-uri=urn:g1", default, a),
        ("", "default-graph-uri=urn:g1", named, none),
        (
            "",
            "default-graph-uri=urn:g1&default-graph-uri=urn%3Ag2",
            default,
            &["<urn:a>", "<urn:b>"],
        ),
        ("", "named-graph-uri=urn:g2", named, b),
        ("", "named-graph-uri=urn:g2", default, none),
        (
            "",
            "default-graph-uri=urn:g1&named-graph-uri=urn:g2",
            named,
            b,
        ),
        // The parameters replace all clauses, not only those of the same kind.
        ("FROM <urn:g1>", "default-graph-uri=urn:g2", default, b),
        ("FROM <urn:g1>", "named-graph-uri=urn:g2", default, none),
        (
            "FROM NAMED <urn:g1>",
            "default-graph-uri=urn:g2",
            named,
            none,
        ),
        // Graphs that only another dataset has
        ("FROM <urn:secret>", "", default, none),
        ("FROM NAMED <urn:secret>", "", named, none),
        ("", "default-graph-uri=urn:secret", default, none),
        ("", "named-graph-uri=urn:secret", named, none),
    ] {
        let query = format!("SELECT ?s {clauses} {{ {pattern} }}");
        let encoded = format!("query={}", url_encode(&query));
        let path = "/datasets/one/sparql";
        let form = [
            auth,
            accept,
            ("Content-Type", "application/x-www-form-urlencoded"),
        ];
        let direct = [auth, accept, ("Content-Type", "application/sparql-query")];
        let rows: Vec<[&str; 1]> = expected.iter().map(|subject| [*subject]).collect();
        let expected = select(&["s"], &rows);
        for (kind, reply) in [
            (
                "GET",
                fixture.request("GET", &format!("{path}?{encoded}&{params}"), &form[..2], "")?,
            ),
            (
                "form",
                fixture.request("POST", path, &form, &format!("{params}&{encoded}"))?,
            ),
            (
                "direct",
                fixture.request("POST", &format!("{path}?{params}"), &direct, &query)?,
            ),
        ] {
            let what = format!("{kind} {query} {params}");
            expect_status(&what, 200, &reply)?;
            let actual = SparqlResults::from_json(&reply.body)
                .map_err(|error| Failure::Wrong(format!("{what}: {error}")))?;
            expect_same(&what, &expected, &actual)?;
        }
    }
    Ok(())
}

/// The two forms of an update. `params` are other parameters.
fn update_forms(
    fixture: &Fixture,
    user: &str,
    dataset: &str,
    params: &str,
    updates: [&str; 2],
) -> Result<[Reply; 2], Failure> {
    let bearer = fixture.bearer(user);
    let path = format!("/datasets/{dataset}/update");
    let send = |path: &str, content_type: &str, body: &str| {
        let headers = [
            ("Authorization", bearer.as_str()),
            ("Content-Type", content_type),
        ];
        fixture.request("POST", path, &headers, body)
    };
    let form = format!("{params}&update={}", url_encode(updates[1]));
    Ok([
        send(
            &format!("{path}?{params}"),
            "application/sparql-update",
            updates[0],
        )?,
        send(&path, "application/x-www-form-urlencoded", &form)?,
    ])
}

fn test_http_updates_work_in_both_forms(live: &mut Live) -> Outcome {
    let mut fixture = Fixture::with_writes(live, true)?;
    let other = |stored: &[String]| -> Vec<String> {
        let other = stored.iter().filter(|row| row.starts_with('1'));
        other.cloned().collect()
    };
    let before = other(&stored(&mut fixture)?);
    let updates = [
        "PREFIX e: <urn:> INSERT DATA { e:a e:p 1 GRAPH e:g { e:a e:p 2 } }",
        "DELETE { ?s ?p 1 } INSERT { ?s ?p 3 } WHERE { ?s ?p 1 }; INSERT DATA { <s> <urn:p> 4 }",
    ];
    for reply in update_forms(&fixture, "both", "one", "", updates)? {
        expect_status("update", 204, &reply)?;
        check_eq("body", &"", &reply.body.as_str())?;
    }
    // Relative IRIs refer to the URL of the request.
    let base = "http://127.0.0.1:0/datasets/one/";
    let rows = fixture.rdf_query(0, "SELECT ?s ?o { ?s <urn:p> ?o } ORDER BY ?o", "csv")?;
    check_eq(
        "rows",
        &format!("s,o\nurn:a,3\n{base}s,4\n").as_str(),
        &rows.as_str(),
    )?;
    let rows = fixture.rdf_query(0, "SELECT ?g ?o { GRAPH ?g { ?s ?p ?o } }", "csv")?;
    check_eq("named graph", &"g,o\nurn:g,2\n", &rows.as_str())?;
    check_eq("other dataset", &before, &other(&stored(&mut fixture)?))
}

fn test_http_updates_choose_their_dataset(live: &mut Live) -> Outcome {
    let mut fixture = Fixture::with_writes(live, true)?;
    let data = "INSERT DATA { GRAPH <urn:g1> { <urn:a> <urn:p> 1 } \
                GRAPH <urn:g2> { <urn:b> <urn:p> 2 } }";
    let secret = "INSERT DATA { GRAPH <urn:secret> { <urn:c> <urn:p> 3 } }";
    for (dataset, update) in [("one", data), ("two", secret)] {
        for reply in update_forms(&fixture, "both", dataset, "", [update; 2])? {
            expect_status("data", 204, &reply)?;
        }
    }
    for (params, pattern, expected) in [
        ("", "?s ?p ?o", "http://example.org/alice"),
        ("using-graph-uri=urn:g1", "?s ?p ?o", "urn:a"),
        ("using-graph-uri=urn:g1", "GRAPH ?g { ?s ?p ?o }", ""),
        (
            "using-named-graph-uri=urn%3Ag2",
            "GRAPH ?g { ?s ?p ?o }",
            "urn:b",
        ),
        ("using-named-graph-uri=urn:g2", "?s ?p ?o", ""),
        ("using-graph-uri=urn:secret", "?s ?p ?o", ""),
        (
            "using-named-graph-uri=urn:secret",
            "GRAPH ?g { ?s ?p ?o }",
            "",
        ),
    ] {
        let copy =
            format!("INSERT {{ GRAPH <urn:out> {{ ?s <urn:out> 1 }} }} WHERE {{ {pattern} }}");
        let replies = update_forms(&fixture, "both", "one", params, [&copy, &copy])?;
        for reply in &replies {
            expect_status(params, 204, reply)?;
        }
        let rows = "SELECT ?s { GRAPH <urn:out> { ?s ?p ?o } }";
        let rows = fixture.rdf_query(0, rows, "csv")?;
        let rows: Vec<_> = rows.lines().skip(1).collect();
        check_eq(
            &format!("{params} {pattern}"),
            &expected,
            &rows.join(" ").as_str(),
        )?;
        let clear = ["CLEAR SILENT GRAPH <urn:out>"; 2];
        for reply in update_forms(&fixture, "both", "one", "", clear)? {
            expect_status("clear", 204, &reply)?;
        }
    }
    // The dataset of a request excludes another one in the update.
    let before = stored(&mut fixture)?;
    for (params, update) in [
        ("using-graph-uri=urn:g1", "INSERT { ?s ?p 9 } USING <urn:g2> WHERE { ?s ?p ?o }"),
        ("using-graph-uri=urn:g1", "INSERT { ?s ?p 9 } USING NAMED <urn:g2> WHERE { ?s ?p ?o }"),
        ("using-named-graph-uri=urn:g1", "WITH <urn:g2> DELETE { ?s ?p ?o } WHERE { ?s ?p ?o }"),
        // Also if only a later operation has it
        (
            "using-graph-uri=urn:g1",
            "INSERT DATA { <urn:x> <urn:p> 9 }; WITH <urn:g2> DELETE { ?s ?p ?o } WHERE { ?s ?p ?o }",
        ),
        ("using-graph-uri=urn:g1", "ADD <urn:g2> TO <urn:g3>"),
        ("using-graph-uri=g1", "DELETE WHERE { ?s ?p ?o }"),
        ("default-graph-uri=urn:g1", "DELETE WHERE { ?s ?p ?o }"),
        ("", "SELECT * { ?s ?p ?o }"),
        ("", "DELETE"),
    ] {
        for reply in update_forms(&fixture, "both", "one", params, [update; 2])? {
            expect_status(&format!("{params} {update}"), 400, &reply)?;
        }
    }
    check_eq("statements", &before, &stored(&mut fixture)?)
}

fn test_http_updates_need_the_setting_and_both_grants(live: &mut Live) -> Outcome {
    let update = ["INSERT DATA { <urn:a> <urn:p> 1 }"; 2];
    for (allow_writes, user, dataset, status) in [
        (false, "both", "one", 403),
        (true, "alice", "one", 403),
        (true, "nobody", "one", 403),
        (true, "bob", "two", 403),
        // An update can tell what is stored, so the grant to write is not enough.
        (true, "writer", "one", 403),
        (true, "writer", "two", 403),
        (true, "both", "three", 404),
    ] {
        let mut fixture = Fixture::with_writes(live, allow_writes)?;
        let before = stored(&mut fixture)?;
        for reply in update_forms(&fixture, user, dataset, "", update)? {
            let what = format!("{user} updates {dataset}, setting {allow_writes}");
            expect_status(&what, status, &reply)?;
        }
        let update = ("Content-Type", "application/sparql-update");
        let path = "/datasets/one/update";
        let reply = fixture.request("POST", path, &[update], "CLEAR ALL")?;
        expect_status("anonymous update", 401, &reply)?;
        let bearer = fixture.bearer("both");
        let auth = ("Authorization", bearer.as_str());
        let reply = fixture.request("GET", &format!("{path}?update=CLEAR+ALL"), &[auth], "")?;
        expect_status("GET", 405, &reply)?;
        // A form on another site, for which the browser adds the password
        let password = base64::engine::general_purpose::STANDARD
            .encode(format!("both:{}", fixture.tokens["both"]));
        let headers = [
            ("Authorization", &*format!("Basic {password}")),
            ("Origin", "https://evil.example"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ];
        let reply = fixture.request("POST", path, &headers, "update=CLEAR+ALL")?;
        expect_status("form of another site", 403, &reply)?;
        check_eq("statements", &before, &stored(&mut fixture)?)?;
    }
    Ok(())
}

fn test_http_failed_updates_say_what_happened(live: &mut Live) -> Outcome {
    let mut fixture = Fixture::with_writes(live, true)?;
    let mut expected = stored(&mut fixture)?;
    let update = "INSERT DATA { GRAPH <urn:g> { <urn:s> <urn:p> 'first' } } ; \
                  CREATE GRAPH <urn:g> ; \
                  INSERT DATA { <urn:s> <urn:p> 'last' }";
    for reply in update_forms(&fixture, "both", "one", "", [update; 2])? {
        expect_status("CREATE of a graph that exists", 409, &reply)?;
        let message = "Step 2 of 3 failed, and changes before the failure stay: \
                       Graph <urn:g> already exists";
        check_eq("message", &message, &reply.body.as_str())?;
    }
    expected.push("0 <urn:g>\t<urn:s>\t<urn:p>\t\"first\"".into());
    expected.sort();
    check_eq("statements", &expected, &stored(&mut fixture)?)
}

fn test_http_load_only_gets_allowed_documents(live: &mut Live) -> Outcome {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    live.endpoints().set(move |request| {
        seen.lock().unwrap().push(request.endpoint.clone());
        Response::document("text/turtle", "<urn:s> <urn:p> 'loaded' .")
    });
    let mut fixture = Fixture::with_writes(live, true)?;
    let mut expected = stored(&mut fixture)?;
    for source in [
        "http://example.org/other",
        "http://127.0.0.1:6379/",
        "file:///etc/passwd",
    ] {
        // Nothing is changed, because documents are loaded first.
        let update = format!("INSERT DATA {{ <urn:x> <urn:p> 1 }} ; LOAD <{source}>");
        for reply in update_forms(&fixture, "both", "one", "", [&update; 2])? {
            expect_status(source, 400, &reply)?;
        }
    }
    check_eq("statements", &expected, &stored(&mut fixture)?)?;
    check_eq("requests", &Vec::<String>::new(), &requests.lock().unwrap())?;
    // A reader cannot make the server send requests.
    let load = ["LOAD <http://example.org/data> INTO GRAPH <urn:g>"; 2];
    for reply in update_forms(&fixture, "alice", "one", "", load)? {
        expect_status("LOAD as a reader", 403, &reply)?;
    }
    check_eq("requests", &Vec::<String>::new(), &requests.lock().unwrap())?;
    for reply in update_forms(&fixture, "both", "one", "", load)? {
        expect_status("LOAD", 204, &reply)?;
    }
    check_eq("requests", &2, &requests.lock().unwrap().len())?;
    expected.push("0 <urn:g>\t<urn:s>\t<urn:p>\t\"loaded\"".into());
    expected.sort();
    check_eq("statements", &expected, &stored(&mut fixture)?)?;
    // An allowed document that the other server does not have
    live.endpoints().reset();
    for reply in update_forms(&fixture, "both", "one", "", load)? {
        expect_status("LOAD that fails", 502, &reply)?;
        check_eq("message", &true, &reply.body.starts_with("LOAD error: "))?;
    }
    check_eq("statements", &expected, &stored(&mut fixture)?)
}

fn test_http_graph_writes_need_the_setting(live: &mut Live) -> Outcome {
    let mut fixture = Fixture::new(live)?;
    let before = stored(&mut fixture)?;
    for method in ["PUT", "POST", "DELETE"] {
        let body = if method == "DELETE" {
            ""
        } else {
            "<urn:a> <urn:p> 1 ."
        };
        for graph in ["default", G1] {
            let reply = graph_request(&fixture, "both", method, ("one", graph), &[TURTLE], body)?;
            expect_status(&format!("{method} without the setting"), 403, &reply)?;
        }
    }
    let reply = graph_request(&fixture, "both", "GET", ("one", "default"), &[], "")?;
    expect_status("GET without the setting", 200, &reply)?;
    check_eq("statements", &before, &stored(&mut fixture)?)
}

fn test_http_queries_do_not_wait_for_a_service(live: &mut Live) -> Outcome {
    let fixture = Fixture::new(live)?;
    let address = fixture.address;
    let bearer = fixture.bearer("alice");
    let path = |query: &str| format!("/datasets/one/sparql?query={}", url_encode(query));
    let other = format!(
        "GET {} HTTP/1.1\r\nHost: test\r\nAuthorization: {bearer}\r\nConnection: close\r\n\r\n",
        path("ASK {}")
    );
    // This runs while the first query waits. The server answers the commands of a connection in
    // order, so this would fail if both queries used the same one.
    live.endpoints().set(move |_| {
        let ask = || -> std::io::Result<String> {
            let mut stream = TcpStream::connect(address)?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            stream.write_all(other.as_bytes())?;
            let mut reply = String::new();
            stream.read_to_string(&mut reply)?;
            Ok(reply)
        };
        match ask() {
            Ok(reply) if reply.starts_with("HTTP/1.1 200") => {
                Response::ok(r#"{"results": {"bindings": [{}]}}"#)
            }
            reply => {
                eprintln!("other query: {reply:?}");
                Response::status("500 Internal Server Error")
            }
        }
    });
    let service = path("ASK { SERVICE <http://example.org/sparql> { ?s ?p ?o } }");
    let reply = fixture.request("GET", &service, &[("Authorization", &bearer)], "")?;
    expect_status("query with SERVICE", 200, &reply)
}
