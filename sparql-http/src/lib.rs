//! Read-only SPARQL 1.1 Protocol endpoint for FalkorSemantic datasets.
//!
//! Every request is authenticated and needs the read grant of its dataset
//! before the query is read or executed. Queries run through `RDF.QUERY`.

mod access;

use std::{
    collections::HashMap,
    future::Future,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

pub use access::{Dataset, Denial, Grant, Policy, TrustedProxy, User, MIN_TOKEN_LEN};
use axum::{
    body::to_bytes,
    extract::{ConnectInfo, Path, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
    Router,
};
use falkorsemantic_parser::{sparql::Query, SparqlParser};
use hyper::{body::Incoming, server::conn::http1};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    server::graceful::GracefulShutdown,
    service::TowerToHyperService,
};
use redis::{aio::ConnectionManager, ErrorKind, RedisError, ServerErrorKind};
use serde::Deserialize;
use tokio::{
    net::TcpListener,
    sync::{OnceCell, Semaphore},
    time::Instant,
};
use tower::ServiceExt;

/// Longest time a client may take to send request headers.
const MAX_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

const RESULTS_JSON: &str = "application/sparql-results+json";
const RESULTS_XML: &str = "application/sparql-results+xml";

/// Media types this endpoint can return, in its order of preference, with
/// the `RDF.QUERY` format that produces each.
type Offers = &'static [(&'static str, &'static str)];
const SELECT_OFFERS: Offers = &[
    (RESULTS_JSON, "json"),
    (RESULTS_XML, "xml"),
    ("text/csv", "csv"),
    ("text/tab-separated-values", "tsv"),
];
const ASK_OFFERS: Offers = &[(RESULTS_JSON, "json"), (RESULTS_XML, "xml")];
const GRAPH_OFFERS: Offers = &[
    ("text/turtle", "turtle"),
    ("application/rdf+json", "rdf+json"),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_bind")]
    pub bind: SocketAddr,
    pub redis_url: String,
    #[serde(default)]
    pub users: HashMap<String, User>,
    #[serde(default)]
    pub trusted_proxy: Option<TrustedProxy>,
    pub datasets: HashMap<String, Dataset>,
    #[serde(default = "default_max_request_bytes")]
    pub max_request_bytes: usize,
    #[serde(default = "default_query_timeout_ms")]
    pub query_timeout_ms: u64,
    #[serde(default = "default_max_concurrent_queries")]
    pub max_concurrent_queries: usize,
}

fn default_bind() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 8080))
}

fn default_max_request_bytes() -> usize {
    1024 * 1024
}

fn default_query_timeout_ms() -> u64 {
    30_000
}

fn default_max_concurrent_queries() -> usize {
    16
}

/// A configured endpoint, ready to serve.
pub struct Endpoint {
    policy: Policy,
    client: redis::Client,
    connection: OnceCell<ConnectionManager>,
    max_request_bytes: usize,
    query_timeout: Duration,
    permits: Arc<Semaphore>,
}

#[derive(Debug, PartialEq, Eq)]
struct HttpError {
    status: StatusCode,
    message: String,
}

impl HttpError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    fn too_large() -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "Request too large")
    }

    fn timed_out() -> Self {
        Self::new(StatusCode::GATEWAY_TIMEOUT, "Query timed out")
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        let mut response = (
            self.status,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            self.message,
        )
            .into_response();
        if self.status == StatusCode::UNAUTHORIZED {
            // Clients such as Apache Jena only answer the first challenge.
            for challenge in [
                "Basic realm=\"falkorsemantic\"",
                "Bearer realm=\"falkorsemantic\"",
            ] {
                response.headers_mut().append(
                    header::WWW_AUTHENTICATE,
                    HeaderValue::from_static(challenge),
                );
            }
        }
        response
    }
}

/// A validated query and how to answer it.
#[derive(Debug, PartialEq, Eq)]
struct Prepared {
    query: String,
    media_type: &'static str,
    format: &'static str,
}

impl Endpoint {
    pub fn new(config: Config) -> Result<Self, String> {
        if config.max_request_bytes == 0
            || config.query_timeout_ms == 0
            || config.max_concurrent_queries == 0
        {
            return Err(
                "max_request_bytes, query_timeout_ms and max_concurrent_queries must be nonzero"
                    .into(),
            );
        }
        let client = redis::Client::open(config.redis_url.as_str())
            .map_err(|error| format!("invalid redis_url: {error}"))?;
        Ok(Self {
            policy: Policy::new(config.users, config.trusted_proxy, config.datasets)?,
            client,
            connection: OnceCell::new(),
            max_request_bytes: config.max_request_bytes,
            query_timeout: Duration::from_millis(config.query_timeout_ms),
            permits: Arc::new(Semaphore::new(config.max_concurrent_queries)),
        })
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/datasets/{dataset}/sparql", any(query))
            .with_state(Arc::new(self))
    }

    /// Serve HTTP/1.1 until `shutdown` completes, then wait up to the query
    /// timeout for requests in progress.
    pub async fn serve(
        self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        // axum::serve sets no header deadline, so slow clients could hold
        // connections open indefinitely.
        let header_timeout = self.query_timeout.min(MAX_HEADER_READ_TIMEOUT);
        let drain_timeout = self.query_timeout;
        let router = self.router();
        let graceful = GracefulShutdown::new();
        tokio::pin!(shutdown);
        loop {
            let (stream, peer) = tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        eprintln!("accept failed: {error}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                },
                () = &mut shutdown => break,
            };
            let service =
                router
                    .clone()
                    .map_request(move |mut request: hyper::Request<Incoming>| {
                        request.extensions_mut().insert(ConnectInfo(peer));
                        request
                    });
            let connection = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(header_timeout)
                .serve_connection(TokioIo::new(stream), TowerToHyperService::new(service));
            let connection = graceful.watch(connection);
            tokio::spawn(async move {
                let _ = connection.await;
            });
        }
        drop(listener);
        let _ = tokio::time::timeout(drain_timeout, graceful.shutdown()).await;
        Ok(())
    }

    async fn handle(
        &self,
        peer: IpAddr,
        dataset: &str,
        request: Request,
    ) -> Result<Response, HttpError> {
        let user = self
            .policy
            .authenticate(peer, request.headers())
            .ok_or_else(|| HttpError::new(StatusCode::UNAUTHORIZED, "Authentication required"))?;
        let graph =
            self.policy
                .authorize(user, dataset, Grant::Read)
                .map_err(|denial| match denial {
                    Denial::UnknownDataset => {
                        HttpError::new(StatusCode::NOT_FOUND, "Unknown dataset")
                    }
                    Denial::Forbidden => {
                        HttpError::new(StatusCode::FORBIDDEN, "No read grant for this dataset")
                    }
                })?;
        let _permit = self.permits.clone().try_acquire_owned().map_err(|_| {
            HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Too many concurrent queries",
            )
        })?;
        let deadline = Instant::now() + self.query_timeout;
        let prepared = tokio::time::timeout_at(deadline, prepare(request, self.max_request_bytes))
            .await
            .map_err(|_| HttpError::new(StatusCode::REQUEST_TIMEOUT, "Request body timed out"))??;
        let body = self.execute(graph, &prepared, deadline).await?;
        let content_type = if prepared.media_type.starts_with("text/") {
            format!("{}; charset=utf-8", prepared.media_type)
        } else {
            prepared.media_type.to_owned()
        };
        Ok((
            [
                (header::CONTENT_TYPE, content_type),
                (header::VARY, "Accept, Authorization".into()),
                (header::CACHE_CONTROL, "private, no-store".into()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
            ],
            body,
        )
            .into_response())
    }

    async fn execute(
        &self,
        graph: &str,
        prepared: &Prepared,
        deadline: Instant,
    ) -> Result<String, HttpError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
        if timeout_ms == 0 {
            return Err(HttpError::timed_out());
        }
        let execution = async {
            let mut connection = self
                .connection
                .get_or_try_init(|| ConnectionManager::new(self.client.clone()))
                .await?
                .clone();
            redis::cmd("RDF.QUERY")
                .arg(graph)
                .arg(&prepared.query)
                .arg("FORMAT")
                .arg(prepared.format)
                .arg("TIMEOUT")
                .arg(timeout_ms)
                .query_async::<String>(&mut connection)
                .await
        };
        match tokio::time::timeout_at(deadline, execution).await {
            Err(_) => Err(HttpError::timed_out()),
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => Err(execution_error(graph, &error)),
        }
    }
}

fn execution_error(graph: &str, error: &RedisError) -> HttpError {
    let message = error.to_string();
    let lower = message.to_ascii_lowercase();
    if error.is_timeout() || lower.contains("timeout") || lower.contains("timed out") {
        return HttpError::timed_out();
    }
    let is_reply = matches!(
        error.kind(),
        ErrorKind::Server(ServerErrorKind::ResponseError) | ErrorKind::Extension
    );
    if is_reply && (message.contains("SPARQL parse error") || message.contains("Translation error"))
    {
        return HttpError::bad_request(format!("Unsupported SPARQL query: {message}"));
    }
    eprintln!("RDF.QUERY on graph {graph} failed: {message}");
    HttpError::new(StatusCode::BAD_GATEWAY, "Query execution failed")
}

async fn query(
    State(endpoint): State<Arc<Endpoint>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(dataset): Path<String>,
    request: Request,
) -> Response {
    endpoint
        .handle(peer.ip(), &dataset, request)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

/// The offer the client prefers, or `None` if it accepts none of them.
fn negotiate(headers: &HeaderMap, offers: Offers) -> Option<(&'static str, &'static str)> {
    let mut ranges = Vec::new();
    for value in headers.get_all(header::ACCEPT) {
        for range in value.to_str().ok()?.split(',') {
            let mut parts = range.split(';');
            let media = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            if media.is_empty() {
                continue;
            }
            let mut quality = 1.0_f32;
            for parameter in parts {
                if let Some((name, value)) = parameter.split_once('=') {
                    if name.trim().eq_ignore_ascii_case("q") {
                        quality = value.trim().parse().unwrap_or(0.0);
                    }
                }
            }
            if !(0.0..=1.0).contains(&quality) {
                quality = 0.0;
            }
            ranges.push((media, quality));
        }
    }
    if ranges.is_empty() {
        return offers.first().copied();
    }
    let mut best: Option<((&'static str, &'static str), f32)> = None;
    for &offer in offers {
        let (kind, _) = offer.0.split_once('/').unwrap_or((offer.0, ""));
        let mut matched: Option<(u8, f32)> = None;
        for (media, quality) in &ranges {
            let specificity = if media == offer.0 {
                2
            } else if media.strip_suffix("/*") == Some(kind) {
                1
            } else if media == "*/*" {
                0
            } else {
                continue;
            };
            if matched.is_none_or(|(s, q)| specificity > s || (specificity == s && *quality > q)) {
                matched = Some((specificity, *quality));
            }
        }
        if let Some((_, quality)) = matched {
            if quality > 0.0 && best.is_none_or(|(_, q)| quality > q) {
                best = Some((offer, quality));
            }
        }
    }
    best.map(|(offer, _)| offer)
}

fn add_params(input: &[u8], query: &mut Option<String>) -> Result<(), HttpError> {
    for (name, value) in url::form_urlencoded::parse(input) {
        match name.as_ref() {
            "query" => {
                if query.replace(value.into_owned()).is_some() {
                    return Err(HttpError::bad_request(
                        "Exactly one query parameter is required",
                    ));
                }
            }
            "default-graph-uri" | "named-graph-uri" => {
                return Err(HttpError::bad_request(
                    "Dataset overrides are not supported",
                ));
            }
            "update" | "using-graph-uri" | "using-named-graph-uri" => {
                return Err(HttpError::bad_request("SPARQL Update is not supported"));
            }
            // The protocol allows other parameters; clients add their own.
            _ => {}
        }
    }
    Ok(())
}

fn offers_for(query: &str) -> Result<Offers, HttpError> {
    let parsed = SparqlParser::new().parse(query).map_err(|_| {
        HttpError::bad_request("Invalid SPARQL query; SPARQL Update is not supported")
    })?;
    if parsed.dataset().is_some() {
        return Err(HttpError::bad_request(
            "Dataset overrides are not supported",
        ));
    }
    match parsed {
        Query::Select(_) => Ok(SELECT_OFFERS),
        Query::Ask(_) => Ok(ASK_OFFERS),
        Query::Construct(_) => Ok(GRAPH_OFFERS),
        Query::Describe(_) => Err(HttpError::bad_request("DESCRIBE queries are not supported")),
    }
}

async fn prepare(request: Request, max_request_bytes: usize) -> Result<Prepared, HttpError> {
    let (parts, body) = request.into_parts();
    let request_size = parts.headers.iter().fold(
        parts
            .uri
            .to_string()
            .len()
            .saturating_add(parts.method.as_str().len()),
        |size, (name, value)| {
            size.saturating_add(name.as_str().len())
                .saturating_add(value.as_bytes().len())
        },
    );
    if request_size > max_request_bytes {
        return Err(HttpError::too_large());
    }
    let body_limit = max_request_bytes - request_size;
    let mut query = None;
    add_params(parts.uri.query().unwrap_or("").as_bytes(), &mut query)?;
    match parts.method {
        Method::GET => {
            let body = to_bytes(body, body_limit)
                .await
                .map_err(|_| HttpError::too_large())?;
            if !body.is_empty() {
                return Err(HttpError::bad_request("GET requests must not have a body"));
            }
        }
        Method::POST => {
            let content_type = parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .map(str::trim)
                .unwrap_or("");
            let is_form = content_type.eq_ignore_ascii_case("application/x-www-form-urlencoded");
            let is_query = content_type.eq_ignore_ascii_case("application/sparql-query");
            if !is_form && !is_query {
                return Err(HttpError::new(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "Unsupported Content-Type",
                ));
            }
            let body = to_bytes(body, body_limit)
                .await
                .map_err(|_| HttpError::too_large())?;
            if is_form {
                add_params(&body, &mut query)?;
            } else {
                if query.is_some() {
                    return Err(HttpError::bad_request("Query must only be supplied once"));
                }
                query = Some(
                    std::str::from_utf8(&body)
                        .map_err(|_| HttpError::bad_request("Query must be UTF-8"))?
                        .to_owned(),
                );
            }
        }
        _ => {
            return Err(HttpError::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "Only GET and POST are supported",
            ))
        }
    }
    let query = query.ok_or_else(|| HttpError::bad_request("Missing query"))?;
    let offers = offers_for(&query)?;
    let (media_type, format) = negotiate(&parts.headers, offers).ok_or_else(|| {
        HttpError::new(
            StatusCode::NOT_ACCEPTABLE,
            format!(
                "Acceptable media types for this query: {}",
                offers
                    .iter()
                    .map(|(media, _)| *media)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )
    })?;
    Ok(Prepared {
        query,
        media_type,
        format,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use sha2::{Digest, Sha256};

    const TOKEN: &str = "reader-0123456789abcdef0123456789abcdef";

    fn config(redis_url: String) -> Config {
        let token_sha256 = Sha256::digest(TOKEN)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Config {
            bind: default_bind(),
            redis_url,
            users: [(
                "reader".to_owned(),
                User {
                    token_sha256: Some(token_sha256),
                },
            )]
            .into_iter()
            .collect(),
            trusted_proxy: None,
            datasets: [(
                "one".to_owned(),
                Dataset {
                    graph: "graph-one".into(),
                    read: vec!["reader".into()],
                    write: vec![],
                },
            )]
            .into_iter()
            .collect(),
            max_request_bytes: 1024,
            query_timeout_ms: 1000,
            max_concurrent_queries: 1,
        }
    }

    fn endpoint() -> Endpoint {
        Endpoint::new(config("redis://127.0.0.1:1/".into())).unwrap()
    }

    fn get(uri: &str) -> axum::http::request::Builder {
        Request::builder().uri(uri)
    }

    async fn prepared(request: Request) -> Result<Prepared, StatusCode> {
        prepare(request, 1024).await.map_err(|error| error.status)
    }

    #[tokio::test]
    async fn all_request_forms_yield_the_same_query() {
        let sparql = "ASK { ?s ?p ?o }";
        let encoded = "query=ASK+%7B+%3Fs+%3Fp+%3Fo+%7D";
        let requests = [
            get(&format!("/?{encoded}&output=json"))
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method("POST")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(encoded))
                .unwrap(),
            Request::builder()
                .method("POST")
                .header(
                    header::CONTENT_TYPE,
                    "application/sparql-query; charset=utf-8",
                )
                .body(Body::from(sparql))
                .unwrap(),
        ];
        for request in requests {
            assert_eq!(
                prepare(request, 1024).await.unwrap(),
                Prepared {
                    query: sparql.into(),
                    media_type: RESULTS_JSON,
                    format: "json",
                }
            );
        }
    }

    #[tokio::test]
    async fn query_form_selects_result_media_type() {
        let construct = get("/?query=CONSTRUCT+WHERE+%7B+%3Fs+%3Fp+%3Fo+%7D")
            .body(Body::empty())
            .unwrap();
        let prepared = prepare(construct, 1024).await.unwrap();
        assert_eq!(
            (prepared.media_type, prepared.format),
            ("text/turtle", "turtle")
        );
        let select = get("/?query=SELECT+*+WHERE+%7B+%3Fs+%3Fp+%3Fo+%7D")
            .header(
                header::ACCEPT,
                "text/csv;q=0.5, application/sparql-results+xml",
            )
            .body(Body::empty())
            .unwrap();
        let prepared = prepare(select, 1024).await.unwrap();
        assert_eq!((prepared.media_type, prepared.format), (RESULTS_XML, "xml"));
        let ask_as_turtle = get("/?query=ASK%7B%7D")
            .header(header::ACCEPT, "text/turtle")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            prepared_status(ask_as_turtle).await,
            StatusCode::NOT_ACCEPTABLE
        );
    }

    async fn prepared_status(request: Request) -> StatusCode {
        prepared(request).await.unwrap_err()
    }

    #[tokio::test]
    async fn invalid_requests_are_rejected_before_execution() {
        for (uri, status) in [
            ("/?update=DELETE", StatusCode::BAD_REQUEST),
            ("/?default-graph-uri=x&query=ASK%7B%7D", StatusCode::BAD_REQUEST),
            ("/?named-graph-uri=x&query=ASK%7B%7D", StatusCode::BAD_REQUEST),
            ("/?query=ASK%7B%7D&query=ASK%7B%7D", StatusCode::BAD_REQUEST),
            ("/?query=not-a-query", StatusCode::BAD_REQUEST),
            ("/", StatusCode::BAD_REQUEST),
            (
                "/?query=INSERT+DATA+%7B%3Chttp%3A%2F%2Fa%3E%3Chttp%3A%2F%2Fb%3E%3Chttp%3A%2F%2Fc%3E%7D",
                StatusCode::BAD_REQUEST,
            ),
            (
                "/?query=SELECT+*+FROM+%3Chttp%3A%2F%2Fx%3E+WHERE+%7B%3Fs+%3Fp+%3Fo%7D",
                StatusCode::BAD_REQUEST,
            ),
            (
                "/?query=DESCRIBE+%3Chttp%3A%2F%2Fx%3E",
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let request = get(uri).body(Body::empty()).unwrap();
            assert_eq!(prepared_status(request).await, status, "{uri}");
        }
        let update = Request::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/sparql-update")
            .body(Body::from("CLEAR ALL"))
            .unwrap();
        assert_eq!(
            prepared_status(update).await,
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        let oversized = Request::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/sparql-query")
            .body(Body::from("x".repeat(1025)))
            .unwrap();
        assert_eq!(
            prepared_status(oversized).await,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let delete = Request::builder()
            .method("DELETE")
            .uri("/?query=ASK%7B%7D")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            prepared_status(delete).await,
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    #[test]
    fn accept_negotiation_honours_quality_and_specificity() {
        let accept = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT, value.parse().unwrap());
            negotiate(&headers, SELECT_OFFERS).map(|(media, _)| media)
        };
        assert_eq!(
            negotiate(&HeaderMap::new(), SELECT_OFFERS).unwrap().0,
            RESULTS_JSON
        );
        assert_eq!(
            accept("*/*;q=1, application/sparql-results+json;q=0"),
            Some(RESULTS_XML)
        );
        assert_eq!(
            accept("text/turtle, application/*;q=0.5"),
            Some(RESULTS_JSON)
        );
        assert_eq!(accept("text/*"), Some("text/csv"));
        assert_eq!(accept("text/turtle"), None);
        assert_eq!(accept("*/*;q=0"), None);
    }

    #[tokio::test]
    async fn access_is_checked_before_the_request_is_read() {
        let endpoint = endpoint();
        let peer = IpAddr::from([127, 0, 0, 1]);
        let status = |result: Result<Response, HttpError>| result.unwrap_err().status;
        // An invalid query must not reveal anything to an unauthorized caller.
        let request = || get("/?query=bad").body(Body::empty()).unwrap();
        let response = endpoint.handle(peer, "one", request()).await.unwrap_err();
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
        let response = response.into_response();
        let challenges: Vec<_> = response
            .headers()
            .get_all(header::WWW_AUTHENTICATE)
            .iter()
            .map(|value| value.to_str().unwrap().split(' ').next().unwrap())
            .collect();
        assert_eq!(challenges, ["Basic", "Bearer"]);
        let authorized = |uri: &str| {
            get(uri)
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            status(
                endpoint
                    .handle(peer, "missing", authorized("/?query=bad"))
                    .await
            ),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status(
                endpoint
                    .handle(peer, "one", authorized("/?query=bad"))
                    .await
            ),
            StatusCode::BAD_REQUEST
        );
        let wrong = get("/?query=bad")
            .header(header::AUTHORIZATION, "Bearer wrong")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            status(endpoint.handle(peer, "one", wrong).await),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn concurrent_queries_beyond_the_limit_are_refused() {
        let endpoint = endpoint();
        let _held = endpoint.permits.clone().try_acquire_owned().unwrap();
        let request = get("/?query=ASK%7B%7D")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            endpoint
                .handle(IpAddr::from([127, 0, 0, 1]), "one", request)
                .await
                .unwrap_err()
                .status,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn stalled_redis_connection_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = config(format!("redis://{}/", listener.local_addr().unwrap()));
        config.query_timeout_ms = 50;
        let endpoint = Endpoint::new(config).unwrap();
        let stalled = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let request = get("/?query=ASK%7B%7D")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            endpoint
                .handle(IpAddr::from([127, 0, 0, 1]), "one", request)
                .await
                .unwrap_err()
                .status,
            StatusCode::GATEWAY_TIMEOUT
        );
        stalled.abort();
    }

    #[tokio::test]
    async fn slow_request_headers_are_cut_off() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut config = config("redis://127.0.0.1:1/".into());
        config.query_timeout_ms = 200;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(Endpoint::new(config).unwrap().serve(listener, async {
            let _ = stopped.await;
        }));
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"GET /datasets/one/sparql HTTP/1.1\r\n")
            .await
            .unwrap();
        let mut rest = Vec::new();
        let closed =
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest)).await;
        assert!(
            closed.is_ok(),
            "the connection must be closed after the header deadline"
        );
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    #[test]
    fn invalid_limits_are_rejected() {
        for change in [
            |c: &mut Config| c.max_request_bytes = 0,
            |c: &mut Config| c.query_timeout_ms = 0,
            |c: &mut Config| c.max_concurrent_queries = 0,
        ] {
            let mut config = config("redis://127.0.0.1/".into());
            change(&mut config);
            assert!(Endpoint::new(config).is_err());
        }
    }
}
