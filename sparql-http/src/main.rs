use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    body::to_bytes,
    extract::{Path, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
    Router,
};
use falkorsemantic_parser::SparqlParser;
use serde::Deserialize;

const RESULTS_JSON: &str = "application/sparql-results+json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default = "default_bind")]
    bind: SocketAddr,
    redis_url: String,
    datasets: HashMap<String, String>,
    #[serde(default = "default_max_request_bytes")]
    max_request_bytes: usize,
    #[serde(default = "default_query_timeout_ms")]
    query_timeout_ms: u64,
}

fn default_bind() -> SocketAddr {
    "127.0.0.1:8080".parse().unwrap()
}

fn default_max_request_bytes() -> usize {
    1024 * 1024
}

fn default_query_timeout_ms() -> u64 {
    30_000
}

struct App {
    client: redis::Client,
    config: Config,
}

type HttpError = (StatusCode, &'static str);

fn bad_request(message: &'static str) -> HttpError {
    (StatusCode::BAD_REQUEST, message)
}

fn accepts_json(headers: &HeaderMap) -> bool {
    let values = headers.get_all(header::ACCEPT);
    if !headers.contains_key(header::ACCEPT) {
        return true;
    }
    let mut best: Option<(u8, f32)> = None;
    for value in values {
        let Ok(value) = value.to_str() else {
            return false;
        };
        for range in value.split(',') {
            let mut parts = range.trim().split(';');
            let media = parts.next().unwrap_or("").trim();
            let specificity = if media.eq_ignore_ascii_case(RESULTS_JSON) {
                2
            } else if media.eq_ignore_ascii_case("application/*") {
                1
            } else if media == "*/*" {
                0
            } else {
                continue;
            };
            let mut quality = 1.0;
            for parameter in parts {
                let Some((name, value)) = parameter.trim().split_once('=') else {
                    continue;
                };
                if name.trim().eq_ignore_ascii_case("q") {
                    quality = value.trim().parse::<f32>().unwrap_or(0.0);
                }
            }
            if !(0.0..=1.0).contains(&quality) {
                quality = 0.0;
            }
            if match best {
                None => true,
                Some((s, q)) => specificity > s || (specificity == s && quality > q),
            } {
                best = Some((specificity, quality));
            }
        }
    }
    best.is_some_and(|(_, quality)| quality > 0.0)
}

fn add_params(input: &[u8], query: &mut Option<String>) -> Result<(), HttpError> {
    for (name, value) in url::form_urlencoded::parse(input) {
        match name.as_ref() {
            "query" => {
                if query.replace(value.into_owned()).is_some() {
                    return Err(bad_request("Exactly one query parameter is required"));
                }
            }
            "default-graph-uri" | "named-graph-uri" => {
                return Err(bad_request("Dataset overrides are not supported"));
            }
            "update" | "using-graph-uri" | "using-named-graph-uri" => {
                return Err(bad_request("SPARQL Update is not supported"));
            }
            _ => return Err(bad_request("Unknown protocol parameter")),
        }
    }
    Ok(())
}

fn validate_query(query: &str) -> Result<(), HttpError> {
    let parsed = SparqlParser::new()
        .parse(query)
        .map_err(|_| bad_request("Invalid or unsupported SPARQL query"))?;
    if parsed.dataset().is_some() {
        return Err(bad_request("Dataset overrides are not supported"));
    }
    if !parsed.is_select() && !parsed.is_ask() {
        return Err(bad_request("Only SELECT and ASK queries are supported"));
    }
    Ok(())
}

async fn query(
    State(app): State<Arc<App>>,
    Path(dataset): Path<String>,
    request: Request,
) -> Response {
    match handle_query(app, dataset, request).await {
        Ok(body) => ([(header::CONTENT_TYPE, RESULTS_JSON)], body).into_response(),
        Err(err) => err.into_response(),
    }
}

async fn handle_query(
    app: Arc<App>,
    dataset: String,
    request: Request,
) -> Result<String, HttpError> {
    let (graph, query) = prepare_query(&app.config, &dataset, request).await?;

    let timeout = Duration::from_millis(app.config.query_timeout_ms);
    let execution = async {
        let mut connection = app.client.get_multiplexed_async_connection().await?;
        redis::cmd("RDF.QUERY")
            .arg(graph)
            .arg(query)
            .arg("FORMAT")
            .arg("json")
            .arg("TIMEOUT")
            .arg(app.config.query_timeout_ms)
            .query_async::<String>(&mut connection)
            .await
    };
    match tokio::time::timeout(timeout, execution).await {
        Err(_) => Err((StatusCode::GATEWAY_TIMEOUT, "Query timed out")),
        Ok(Err(err)) if err.to_string().to_ascii_lowercase().contains("timeout") => {
            Err((StatusCode::GATEWAY_TIMEOUT, "Query timed out"))
        }
        Ok(Err(_)) => Err((StatusCode::BAD_GATEWAY, "Query execution failed")),
        Ok(Ok(result)) => Ok(result),
    }
}

async fn prepare_query<'a>(
    config: &'a Config,
    dataset: &str,
    request: Request,
) -> Result<(&'a str, String), HttpError> {
    let graph = config
        .datasets
        .get(dataset)
        .ok_or((StatusCode::NOT_FOUND, "Unknown dataset"))?;
    if !accepts_json(request.headers()) {
        return Err((
            StatusCode::NOT_ACCEPTABLE,
            "Only SPARQL Results JSON is supported",
        ));
    }
    let (parts, body) = request.into_parts();
    let params = parts.uri.query().unwrap_or("");
    let request_size = parts.headers.iter().fold(
        parts.uri.to_string().len() + parts.method.as_str().len(),
        |size, (name, value)| {
            size.saturating_add(name.as_str().len())
                .saturating_add(value.as_bytes().len())
        },
    );
    if request_size > config.max_request_bytes {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "Request too large"));
    }
    let mut query = None;
    add_params(params.as_bytes(), &mut query)?;
    match parts.method {
        Method::GET => {
            let body = to_bytes(body, config.max_request_bytes - request_size)
                .await
                .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "Request too large"))?;
            if !body.is_empty() {
                return Err(bad_request("GET requests must not have a body"));
            }
        }
        Method::POST => {
            let content_type = parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(';').next())
                .map(str::trim)
                .unwrap_or("");
            let body = to_bytes(body, config.max_request_bytes - request_size)
                .await
                .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "Request too large"))?;
            if content_type.eq_ignore_ascii_case("application/x-www-form-urlencoded") {
                add_params(&body, &mut query)?;
            } else if content_type.eq_ignore_ascii_case("application/sparql-query") {
                if query.is_some() {
                    return Err(bad_request("Query must only be supplied once"));
                }
                query = Some(
                    std::str::from_utf8(&body)
                        .map_err(|_| bad_request("Query must be UTF-8"))?
                        .to_owned(),
                );
            } else {
                return Err((
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "Unsupported Content-Type",
                ));
            }
        }
        _ => {
            return Err((
                StatusCode::METHOD_NOT_ALLOWED,
                "Only GET and POST are supported",
            ))
        }
    }
    let query = query.ok_or_else(|| bad_request("Missing query"))?;
    validate_query(&query)?;
    Ok((graph, query))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("Usage: falkorsemantic-http <config.json>")?;
    let config: Config = serde_json::from_slice(&std::fs::read(path)?)?;
    if config.datasets.is_empty()
        || config
            .datasets
            .iter()
            .any(|(name, graph)| name.is_empty() || graph.is_empty())
        || config.max_request_bytes == 0
        || config.query_timeout_ms == 0
    {
        return Err("Datasets, request limit and timeout must be nonempty and nonzero".into());
    }
    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    let app = Arc::new(App {
        client: redis::Client::open(config.redis_url.as_str())?,
        config,
    });
    let router = Router::new()
        .route("/datasets/{dataset}/sparql", any(query))
        .with_state(app);
    axum::serve(listener, router).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn config() -> Config {
        Config {
            bind: default_bind(),
            redis_url: "redis://127.0.0.1/".into(),
            datasets: [
                ("one".into(), "graph-one".into()),
                ("two".into(), "graph-two".into()),
            ]
            .into_iter()
            .collect(),
            max_request_bytes: 1024,
            query_timeout_ms: 1000,
        }
    }

    async fn http_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        content_type: &str,
        body: &str,
    ) -> (u16, String) {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let response = String::from_utf8(response).unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, body.to_owned())
    }

    #[tokio::test]
    #[ignore = "requires Redis with FalkorDB and FalkorSemantic loaded"]
    async fn http_queries_match_redis_and_preserve_dataset_isolation() {
        let redis_url = std::env::var("FALKORSEMANTIC_TEST_REDIS_URL")
            .unwrap_or_else(|_| "redis://127.0.0.1:6379/".into());
        let client = redis::Client::open(redis_url.as_str()).unwrap();
        let mut connection = client.get_multiplexed_async_connection().await.unwrap();
        let graph_one = format!("sparql-http-one-{}", std::process::id());
        let graph_two = format!("sparql-http-two-{}", std::process::id());
        for (graph, subject, object) in
            [(&graph_one, "alice", "carol"), (&graph_two, "bob", "dave")]
        {
            let turtle =
                format!("@prefix ex: <http://example.org/> . ex:{subject} ex:knows ex:{object} .");
            let _: redis::Value = redis::cmd("RDF.INSERT")
                .arg(graph)
                .arg(turtle)
                .arg("FORMAT")
                .arg("turtle")
                .query_async(&mut connection)
                .await
                .unwrap();
        }
        let mut config = config();
        config.redis_url = redis_url;
        config.datasets = [
            ("one".into(), graph_one.clone()),
            ("two".into(), graph_two.clone()),
        ]
        .into_iter()
        .collect();
        let app = Arc::new(App { client, config });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new()
            .route("/datasets/{dataset}/sparql", any(query))
            .with_state(app);
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let sparql = "SELECT ?s ?o WHERE { ?s <http://example.org/knows> ?o }";
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("query", sparql)
            .finish();
        let direct: String = redis::cmd("RDF.QUERY")
            .arg(&graph_one)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query_async(&mut connection)
            .await
            .unwrap();
        let expected: serde_json::Value = serde_json::from_str(&direct).unwrap();
        for (method, path, media, body) in [
            ("GET", format!("/datasets/one/sparql?{encoded}"), "", ""),
            (
                "POST",
                "/datasets/one/sparql".into(),
                "application/x-www-form-urlencoded",
                encoded.as_str(),
            ),
            (
                "POST",
                "/datasets/one/sparql".into(),
                "application/sparql-query",
                sparql,
            ),
        ] {
            let (status, body) = http_request(addr, method, &path, media, body).await;
            assert_eq!(status, 200);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&body).unwrap(),
                expected
            );
        }
        let (status, other) = http_request(
            addr,
            "GET",
            &format!("/datasets/two/sparql?{encoded}"),
            "",
            "",
        )
        .await;
        assert_eq!(status, 200);
        assert_ne!(
            serde_json::from_str::<serde_json::Value>(&other).unwrap(),
            expected
        );
        assert_eq!(
            http_request(
                addr,
                "GET",
                &format!("/datasets/missing/sparql?{encoded}"),
                "",
                ""
            )
            .await
            .0,
            404
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/datasets/one/sparql",
                "application/sparql-update",
                "CLEAR ALL"
            )
            .await
            .0,
            415
        );
        assert_eq!(
            http_request(
                addr,
                "POST",
                "/datasets/one/sparql",
                "application/sparql-query",
                "CLEAR ALL"
            )
            .await
            .0,
            400
        );
        let after: String = redis::cmd("RDF.QUERY")
            .arg(&graph_one)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query_async(&mut connection)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&after).unwrap(),
            expected
        );
        server.abort();
        for graph in [&graph_one, &graph_two] {
            let _: redis::Value = redis::cmd("GRAPH.DELETE")
                .arg(graph)
                .query_async(&mut connection)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn request_forms_map_only_configured_datasets() {
        let config = config();
        let sparql = "ASK { ?s ?p ?o }";
        let get = Request::builder()
            .uri("/datasets/one/sparql?query=ASK+%7B+%3Fs+%3Fp+%3Fo+%7D")
            .body(Body::empty())
            .unwrap();
        let form = Request::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("query=ASK+%7B+%3Fs+%3Fp+%3Fo+%7D"))
            .unwrap();
        let direct = Request::builder()
            .method("POST")
            .header(
                header::CONTENT_TYPE,
                "application/sparql-query; charset=utf-8",
            )
            .body(Body::from(sparql))
            .unwrap();
        for request in [get, form, direct] {
            assert_eq!(
                prepare_query(&config, "one", request).await.unwrap(),
                ("graph-one", sparql.into())
            );
        }
        let request = Request::builder()
            .uri("/?query=ASK%7B%7D")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            prepare_query(&config, "two", request).await.unwrap().0,
            "graph-two"
        );
        let request = Request::new(Body::empty());
        assert_eq!(
            prepare_query(&config, "missing", request)
                .await
                .unwrap_err()
                .0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn request_validation_rejects_bad_inputs_before_execution() {
        let config = config();
        for (uri, status) in [
            ("/?update=DELETE", StatusCode::BAD_REQUEST),
            (
                "/?default-graph-uri=x&query=ASK%7B%7D",
                StatusCode::BAD_REQUEST,
            ),
            ("/?query=not-a-query", StatusCode::BAD_REQUEST),
        ] {
            let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
            assert_eq!(
                prepare_query(&config, "one", request).await.unwrap_err().0,
                status
            );
        }
        let request = Request::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/sparql-update")
            .body(Body::from("CLEAR ALL"))
            .unwrap();
        assert_eq!(
            prepare_query(&config, "one", request).await.unwrap_err().0,
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        let request = Request::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/sparql-query")
            .body(Body::from("x".repeat(1025)))
            .unwrap();
        assert_eq!(
            prepare_query(&config, "one", request).await.unwrap_err().0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[tokio::test]
    async fn stalled_redis_connection_times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = config();
        config.redis_url = format!("redis://{}/", listener.local_addr().unwrap());
        config.query_timeout_ms = 25;
        let client = redis::Client::open(config.redis_url.as_str()).unwrap();
        let app = Arc::new(App { client, config });
        let stalled = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let request = Request::builder()
            .uri("/?query=ASK%7B%7D")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            handle_query(app, "one".into(), request)
                .await
                .unwrap_err()
                .0,
            StatusCode::GATEWAY_TIMEOUT
        );
        stalled.abort();
    }

    #[test]
    fn query_validation_rejects_updates_and_dataset_overrides() {
        assert!(validate_query("SELECT * WHERE { ?s ?p ?o }").is_ok());
        assert!(validate_query("ASK { ?s ?p ?o }").is_ok());
        assert!(validate_query("INSERT DATA { <http://a> <http://b> <http://c> }").is_err());
        assert!(validate_query("SELECT * FROM <http://example.org/> WHERE { ?s ?p ?o }").is_err());
        assert!(validate_query("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }").is_err());
    }

    #[test]
    fn parameters_reject_duplicates_updates_and_overrides() {
        let mut query = None;
        add_params(b"query=ASK%7B%7D", &mut query).unwrap();
        assert!(add_params(b"query=SELECT", &mut query).is_err());
        assert!(add_params(b"default-graph-uri=x", &mut None).is_err());
        assert!(add_params(b"named-graph-uri=x", &mut None).is_err());
        assert!(add_params(b"update=DELETE", &mut None).is_err());
    }

    #[test]
    fn accept_negotiation_respects_specific_exclusions() {
        let mut headers = HeaderMap::new();
        assert!(accepts_json(&headers));
        headers.insert(
            header::ACCEPT,
            "*/*;q=1, application/sparql-results+json;q=0"
                .parse()
                .unwrap(),
        );
        assert!(!accepts_json(&headers));
        headers.insert(
            header::ACCEPT,
            "text/turtle, application/*;q=0.5".parse().unwrap(),
        );
        assert!(accepts_json(&headers));
    }
}
