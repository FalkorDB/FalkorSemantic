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

pub use access::{
    Dataset, Denial, Grant, Policy, TrustedProxy, User, MAX_TOKEN_LEN, MIN_TOKEN_LEN,
};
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
use redis::{
    aio::MultiplexedConnection, AsyncConnectionConfig, ErrorKind, RedisError, ServerErrorKind,
};
use serde::Deserialize;
use tokio::{
    net::TcpListener,
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
    time::Instant,
};
use tower::ServiceExt;

/// How much longer than the query budget a reply may take before the Redis
/// connection is considered stalled and replaced. `RDF.QUERY` stops itself at
/// the budget, so a healthy server answers well within this margin.
const RESPONSE_GRACE: Duration = Duration::from_secs(2);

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
    connection: Mutex<Option<MultiplexedConnection>>,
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
            connection: Mutex::new(None),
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
        self: &Arc<Self>,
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
        let deadline = Instant::now() + self.query_timeout;
        // The body is read before a permit is taken, so slow uploads cannot
        // hold the permits that bound query work.
        let received = tokio::time::timeout_at(deadline, read(request, self.max_request_bytes))
            .await
            .map_err(|_| HttpError::new(StatusCode::REQUEST_TIMEOUT, "Request body timed out"))??;
        let permit = self.permits.clone().try_acquire_owned().map_err(|_| {
            HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Too many concurrent queries",
            )
        })?;
        let (prepared, permit) = plan_within(permit, deadline, move || plan(received)).await?;
        let media_type = prepared.media_type;
        let body = self.execute(graph, prepared, permit, deadline).await?;
        let content_type = if media_type.starts_with("text/") {
            format!("{media_type}; charset=utf-8")
        } else {
            media_type.to_owned()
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

    /// The shared connection, opened on first use and after a failure.
    async fn connection(&self) -> Result<MultiplexedConnection, RedisError> {
        let mut slot = self.connection.lock().await;
        if let Some(connection) = slot.as_ref() {
            return Ok(connection.clone());
        }
        let config = AsyncConnectionConfig::new()
            .set_connection_timeout(Some(self.query_timeout))
            .set_response_timeout(Some(self.query_timeout + RESPONSE_GRACE));
        let connection = self
            .client
            .get_multiplexed_async_connection_with_config(&config)
            .await?;
        *slot = Some(connection.clone());
        Ok(connection)
    }

    /// Run the query. The permit stays with the command until Redis answers or
    /// the connection is given up, even if the caller has already been told
    /// the query timed out, because a sent command cannot be cancelled.
    async fn execute(
        self: &Arc<Self>,
        graph: &str,
        prepared: Prepared,
        permit: OwnedSemaphorePermit,
        deadline: Instant,
    ) -> Result<String, HttpError> {
        let endpoint = Arc::clone(self);
        let graph_key = graph.to_owned();
        let command = tokio::spawn(async move {
            let _permit = permit;
            let connection = tokio::time::timeout_at(deadline, endpoint.connection()).await;
            let mut connection = match connection {
                Err(_) => return Err(None),
                Ok(Err(error)) => return Err(Some(error)),
                Ok(Ok(connection)) => connection,
            };
            // Whatever connecting took is no longer available to the query.
            let remaining = deadline.saturating_duration_since(Instant::now());
            let timeout_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
            if timeout_ms == 0 {
                return Err(None);
            }
            let result = redis::cmd("RDF.QUERY")
                .arg(&graph_key)
                .arg(&prepared.query)
                .arg("FORMAT")
                .arg(prepared.format)
                .arg("TIMEOUT")
                .arg(timeout_ms)
                .query_async::<String>(&mut connection)
                .await;
            if let Err(error) = &result {
                if error.is_timeout() || error.is_io_error() || error.is_unrecoverable_error() {
                    endpoint.connection.lock().await.take();
                }
            }
            result.map_err(Some)
        });
        match tokio::time::timeout_at(deadline, command).await {
            Err(_) | Ok(Ok(Err(None))) => Err(HttpError::timed_out()),
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(Some(error)))) => Err(execution_error(graph, &error)),
            Ok(Err(error)) => {
                eprintln!("RDF.QUERY task on graph {graph} failed: {error}");
                Err(HttpError::new(
                    StatusCode::BAD_GATEWAY,
                    "Query execution failed",
                ))
            }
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

/// Whether a media range parameter (other than `q`) holds for every response.
/// Responses are always UTF-8 and carry no other parameters.
fn parameter_holds(parameter: &str) -> bool {
    parameter.split_once('=').is_some_and(|(name, value)| {
        name.trim().eq_ignore_ascii_case("charset")
            && value.trim().trim_matches('"').eq_ignore_ascii_case("utf-8")
    })
}

/// The offer the client prefers, or `None` if it accepts none of them.
fn negotiate(headers: &HeaderMap, offers: Offers) -> Option<(&'static str, &'static str)> {
    // Media type, number of parameters, whether they all hold, and quality.
    let mut ranges = Vec::new();
    for value in headers.get_all(header::ACCEPT) {
        for range in value.to_str().ok()?.split(',') {
            let mut parts = range.split(';');
            let media = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            if media.is_empty() {
                continue;
            }
            let mut quality = 1.0_f32;
            let mut parameters = 0_usize;
            let mut holds = true;
            for parameter in parts {
                let parameter = parameter.trim();
                if parameter.is_empty() {
                    continue;
                }
                match parameter.split_once('=') {
                    Some((name, value)) if name.trim().eq_ignore_ascii_case("q") => {
                        quality = value.trim().parse().unwrap_or(0.0);
                        // Parameters after q are accept extensions.
                        break;
                    }
                    _ => {
                        parameters += 1;
                        holds &= parameter_holds(parameter);
                    }
                }
            }
            if !(0.0..=1.0).contains(&quality) {
                quality = 0.0;
            }
            ranges.push((media, parameters, holds, quality));
        }
    }
    if ranges.is_empty() {
        return offers.first().copied();
    }
    let mut best: Option<((&'static str, &'static str), f32)> = None;
    for &offer in offers {
        let (kind, _) = offer.0.split_once('/').unwrap_or((offer.0, ""));
        // The most specific matching range decides the quality.
        let mut matched: Option<((u8, usize), f32)> = None;
        for (media, parameters, holds, quality) in &ranges {
            let level = if media == offer.0 {
                2
            } else if media.strip_suffix("/*") == Some(kind) {
                1
            } else if media == "*/*" {
                0
            } else {
                continue;
            };
            if !holds {
                continue;
            }
            let specificity = (level, *parameters);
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

/// A request whose body has been read, before the query is parsed.
struct Received {
    query: String,
    headers: HeaderMap,
}

/// Read the query from a request, within the size limit.
async fn read(request: Request, max_request_bytes: usize) -> Result<Received, HttpError> {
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
    Ok(Received {
        query,
        headers: parts.headers,
    })
}

/// Parse and check the query and choose the response format.
fn plan(received: Received) -> Result<Prepared, HttpError> {
    let Received { query, headers } = received;
    let offers = offers_for(&query)?;
    let (media_type, format) = negotiate(&headers, offers).ok_or_else(|| {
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

/// Run `plan` on a blocking thread, giving up at `deadline`. Parsing cannot
/// be interrupted, so the permit stays with it until it finishes.
async fn plan_within(
    permit: OwnedSemaphorePermit,
    deadline: Instant,
    plan: impl FnOnce() -> Result<Prepared, HttpError> + Send + 'static,
) -> Result<(Prepared, OwnedSemaphorePermit), HttpError> {
    let task = tokio::task::spawn_blocking(move || (plan(), permit));
    match tokio::time::timeout_at(deadline, task).await {
        Err(_) => Err(HttpError::timed_out()),
        Ok(Err(error)) => {
            eprintln!("query planning failed: {error}");
            Err(HttpError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Query planning failed",
            ))
        }
        Ok(Ok((prepared, permit))) => Ok((prepared?, permit)),
    }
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

    fn endpoint() -> Arc<Endpoint> {
        Arc::new(Endpoint::new(config("redis://127.0.0.1:1/".into())).unwrap())
    }

    fn get(uri: &str) -> axum::http::request::Builder {
        Request::builder().uri(uri)
    }

    async fn prepare(request: Request, max_request_bytes: usize) -> Result<Prepared, HttpError> {
        plan(read(request, max_request_bytes).await?)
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
        // Responses are always UTF-8.
        assert_eq!(accept("text/csv; charset=iso-8859-1"), None);
        assert_eq!(accept("text/csv; charset=\"UTF-8\""), Some("text/csv"));
        assert_eq!(accept("text/csv; charset=utf-8;q=0, text/csv;q=1"), None);
        assert_eq!(
            accept("text/csv; charset=utf-8;q=0, text/csv, */*;q=0.1"),
            Some(RESULTS_JSON)
        );
        assert_eq!(
            accept("text/csv;q=0.5;ext=1, text/*;q=0.1"),
            Some("text/csv")
        );
    }

    /// What the fake Redis server does with `RDF.QUERY`.
    #[derive(Clone, Copy)]
    enum Answer {
        /// Never reply.
        Stall,
        /// Reply with `{}` after a delay.
        After(Duration),
    }

    /// A Redis stand-in that accepts the connection handshake after
    /// `handshake` and answers `RDF.QUERY` as told. It counts connections and
    /// records each `TIMEOUT` argument.
    async fn fake_redis(
        handshake: Duration,
        answer: Answer,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::Mutex<Vec<u64>>>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}/", listener.local_addr().unwrap());
        let accepted = Arc::new(AtomicUsize::new(0));
        let timeouts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (count, seen) = (accepted.clone(), timeouts.clone());
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut buffer = [0; 4096];
                    while let Ok(read) = stream.read(&mut buffer).await {
                        if read == 0 {
                            return;
                        }
                        let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
                        if let Some((_, rest)) = text.split_once("TIMEOUT\r\n") {
                            let value = rest.split("\r\n").nth(1).unwrap();
                            seen.lock().unwrap().push(value.parse().unwrap());
                            match answer {
                                Answer::Stall => continue,
                                Answer::After(delay) => {
                                    tokio::time::sleep(delay).await;
                                    let _ = stream.write_all(b"$2\r\n{}\r\n").await;
                                }
                            }
                        } else {
                            tokio::time::sleep(handshake).await;
                            let commands = text
                                .split("\r\n")
                                .filter(|line| line.starts_with('*'))
                                .count();
                            let _ = stream
                                .write_all("+OK\r\n".repeat(commands).as_bytes())
                                .await;
                        }
                    }
                });
            }
        });
        (url, accepted, timeouts)
    }

    fn authorized_ask() -> Request {
        get("/?query=ASK%7B%7D")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap()
    }

    fn fake_endpoint(url: String, query_timeout_ms: u64) -> Arc<Endpoint> {
        let mut config = config(url);
        config.query_timeout_ms = query_timeout_ms;
        Arc::new(Endpoint::new(config).unwrap())
    }

    const PEER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    #[tokio::test]
    async fn queries_may_take_longer_than_the_client_default_response_timeout() {
        let (url, _, _) =
            fake_redis(Duration::ZERO, Answer::After(Duration::from_millis(700))).await;
        let endpoint = fake_endpoint(url, 5000);
        let response = endpoint
            .handle(PEER, "one", authorized_ask())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn the_backend_timeout_excludes_time_spent_connecting() {
        let (url, _, timeouts) =
            fake_redis(Duration::from_millis(400), Answer::After(Duration::ZERO)).await;
        let endpoint = fake_endpoint(url, 1000);
        endpoint
            .handle(PEER, "one", authorized_ask())
            .await
            .unwrap();
        let timeouts = timeouts.lock().unwrap().clone();
        assert_eq!(timeouts.len(), 1);
        assert!(
            timeouts[0] <= 600,
            "TIMEOUT {} ignores the connection time",
            timeouts[0]
        );
    }

    #[tokio::test]
    async fn a_stalled_command_keeps_its_permit_and_its_connection_is_replaced() {
        use std::sync::atomic::Ordering;
        let (url, accepted, _) = fake_redis(Duration::ZERO, Answer::Stall).await;
        let endpoint = fake_endpoint(url, 100);
        let status = |result: Result<Response, HttpError>| match result {
            Ok(response) => response.status(),
            Err(error) => error.status,
        };
        assert_eq!(
            status(endpoint.handle(PEER, "one", authorized_ask()).await),
            StatusCode::GATEWAY_TIMEOUT
        );
        // The command is still outstanding, so the cap of one still applies.
        assert_eq!(
            status(endpoint.handle(PEER, "one", authorized_ask()).await),
            StatusCode::SERVICE_UNAVAILABLE
        );
        tokio::time::sleep(
            Duration::from_millis(100) + RESPONSE_GRACE + Duration::from_millis(300),
        )
        .await;
        assert_eq!(endpoint.permits.available_permits(), 1);
        assert_eq!(
            status(endpoint.handle(PEER, "one", authorized_ask()).await),
            StatusCode::GATEWAY_TIMEOUT
        );
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            2,
            "the stalled connection must be replaced"
        );
    }

    #[tokio::test]
    async fn slow_request_bodies_hold_no_query_permit() {
        let endpoint = endpoint();
        let never_ends = futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
        let request = Request::builder()
            .method("POST")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/sparql-query")
            .body(Body::from_stream(never_ends))
            .unwrap();
        let slow = endpoint.clone();
        let upload = tokio::spawn(async move { slow.handle(PEER, "one", request).await.map(drop) });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(endpoint.permits.available_permits(), 1);
        assert_eq!(
            upload.await.unwrap().unwrap_err().status,
            StatusCode::REQUEST_TIMEOUT
        );
    }

    #[tokio::test]
    async fn planning_past_the_deadline_times_out_but_keeps_its_permit() {
        let permits = Arc::new(Semaphore::new(1));
        let permit = permits.clone().try_acquire_owned().unwrap();
        let started = Instant::now();
        let result = plan_within(permit, started + Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_millis(400));
            Err(HttpError::bad_request("unreachable"))
        })
        .await;
        assert_eq!(result.unwrap_err().status, StatusCode::GATEWAY_TIMEOUT);
        assert!(started.elapsed() < Duration::from_millis(300));
        assert_eq!(permits.available_permits(), 0);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(permits.available_permits(), 1);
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
        let endpoint = Arc::new(Endpoint::new(config).unwrap());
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
