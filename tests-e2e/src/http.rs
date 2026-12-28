//! Live cases for the SPARQL HTTP endpoint (`falkorsemantic-http`). The
//! endpoint runs in-process against the suite's server, as a shared Valkey
//! account that may read both datasets, so only the endpoint's own grants can
//! keep the callers apart.

use std::collections::HashMap;

use base64::Engine;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread::JoinHandle;
use std::time::Duration;

use falkorsemantic_e2e_tests::{
    cases,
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

        let user = |token: &str| User {
            token_sha256: Some(
                Sha256::digest(token)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
            ),
        };
        for name in ["alice", "bob", "writer"] {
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
                    dataset(&graphs[0], &["alice"], &["writer"]),
                ),
                ("two".to_owned(), dataset(&graphs[1], &["bob"], &[])),
            ]
            .into_iter()
            .collect(),
            max_request_bytes: 64 * 1024,
            query_timeout_ms: 60_000,
            max_concurrent_queries: 4,
            max_concurrent_uploads: 4,
            max_connections: 16,
            public_url: None,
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
        let broken =
            |error: std::io::Error| Failure::Broken(format!("HTTP {method} {path}: {error}"));
        let mut stream = TcpStream::connect(self.address).map_err(broken)?;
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
            url_encode("SELECT * WHERE { SERVICE <http://example.org/sparql> { ?s ?p ?o } }")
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

    // Dataset overrides cannot reach another dataset's graph.
    let other = url_encode(&fixture.graphs[1]);
    let knows = url_encode(KNOWS);
    for path in [
        format!("/datasets/one/sparql?query={knows}&default-graph-uri={other}"),
        format!("/datasets/one/sparql?query={knows}&named-graph-uri={other}"),
        format!(
            "/datasets/one/sparql?query={}",
            url_encode("SELECT * FROM <http://example.org/two> WHERE { ?s ?p ?o }")
        ),
    ] {
        let reply = fixture.request("GET", &path, &[("Authorization", &alice)], "")?;
        expect_status(&format!("dataset override {path}"), 400, &reply)?;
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
