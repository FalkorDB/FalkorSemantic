//! HTTP endpoints for FalkorSemantic datasets: the SPARQL 1.1 Protocol and the
//! SPARQL 1.1 Graph Store HTTP Protocol.
//!
//! Every request is authenticated and needs a grant for its dataset before its
//! body is read. Queries run through `RDF.QUERY`, and updates through `RDF.UPDATE`.

mod access;
mod graph_store;
mod tls;
mod update;

use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
    time::Duration,
};

pub use access::{
    Dataset, Denial, Grant, Policy, TrustedProxy, User, MAX_TOKEN_LEN, MIN_TOKEN_LEN,
};
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{ConnectInfo, Path, Request, State},
    http::{header, request::Parts, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
    Router,
};
use falkorsemantic_parser::{sparql::Query, SparqlParser};
use http_body_util::LengthLimitError;
use hyper::{body::Incoming, server::conn::http1};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    server::graceful::{GracefulShutdown, Watcher},
    service::TowerToHyperService,
};
use redis::{
    aio::MultiplexedConnection, AsyncConnectionConfig, ErrorKind, FromRedisValue, RedisError,
    ServerErrorKind,
};
use serde::Deserialize;
pub use tls::Tls;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpListener,
    sync::{watch, OwnedSemaphorePermit, Semaphore},
    time::Instant,
};
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

/// How much longer than the query budget a reply may take before the Redis
/// connection is considered stalled and replaced. `RDF.QUERY` stops itself at
/// the budget, so a healthy server answers well within this margin.
const RESPONSE_GRACE: Duration = Duration::from_secs(2);

/// Longest time a client may take to send request headers, and longest a
/// response write may wait for the client to read.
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
    (RDF_XML, "rdf+xml"),
];

const RDF_XML: &str = "application/rdf+xml";
/// The part of the errors of `RDF.QUERY` for results without an RDF/XML form.
const NO_RDF_XML: &str = "RDF/XML cannot represent";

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
    #[serde(default = "default_max_concurrent_uploads")]
    pub max_concurrent_uploads: usize,
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    /// Whether the Graph Store endpoint accepts writes. Callers also need the write grant.
    #[serde(default)]
    pub allow_writes: bool,
    /// Serve HTTPS instead of HTTP.
    #[serde(default)]
    pub tls: Option<Tls>,
    /// Public URL of the service, used as the base IRI of queries without a
    /// `BASE` of their own. Defaults to `http://<bind>`, or `https://<bind>` with `tls`.
    #[serde(default)]
    pub public_url: Option<String>,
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

fn default_max_concurrent_uploads() -> usize {
    32
}

fn default_max_connections() -> usize {
    256
}

/// A configured endpoint, ready to serve.
pub struct Endpoint {
    policy: Policy,
    client: redis::Client,
    /// Connections that no command uses. The server runs the commands of a connection one after
    /// the other, so each command has its own, and `permits` limits their number.
    idle: Mutex<Vec<MultiplexedConnection>>,
    max_request_bytes: usize,
    query_timeout: Duration,
    permits: Arc<Semaphore>,
    /// For queries with `SERVICE`, which also need one of `permits`
    service_permits: Arc<Semaphore>,
    uploads: Arc<Semaphore>,
    max_connections: usize,
    public_url: url::Url,
    allow_writes: bool,
    tls: Option<TlsAcceptor>,
}

#[derive(Debug, PartialEq, Eq)]
struct HttpError {
    status: StatusCode,
    message: String,
    /// The methods to name in the `Allow` header
    allow: Option<&'static str>,
}

impl HttpError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            allow: None,
        }
    }

    fn method_not_allowed(methods: &'static str) -> Self {
        Self {
            allow: Some(methods),
            ..Self::new(
                StatusCode::METHOD_NOT_ALLOWED,
                format!("Supported methods: {methods}"),
            )
        }
    }

    fn body_timed_out() -> Self {
        Self::new(StatusCode::REQUEST_TIMEOUT, "Request body timed out")
    }

    fn not_acceptable(what: &str, offers: Offers) -> Self {
        let types: Vec<_> = offers.iter().map(|(media, _)| *media).collect();
        Self::new(
            StatusCode::NOT_ACCEPTABLE,
            format!(
                "Acceptable media types for this {what}: {}",
                types.join(", ")
            ),
        )
    }

    /// A command that failed for a reason the caller cannot change.
    fn execution(graph: &str, command: &str, error: &RedisError) -> Self {
        if is_backend_timeout(error, reply_text(error).as_deref()) {
            return Self::timed_out();
        }
        eprintln!("{command} on graph {graph} failed: {error}");
        Self::new(StatusCode::BAD_GATEWAY, "Query execution failed")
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
        if let Some(methods) = self.allow {
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static(methods));
        }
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

/// Answer the requests of a connection until it closes or `watcher` ends it.
async fn serve_connection(
    stream: impl AsyncRead + AsyncWrite + Unpin + 'static,
    peer: SocketAddr,
    router: Router,
    header_timeout: Duration,
    watcher: Watcher,
) {
    let service = router.map_request(move |mut request: hyper::Request<Incoming>| {
        request.extensions_mut().insert(ConnectInfo(peer));
        request
    });
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout)
        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(service));
    let _ = watcher.watch(connection).await;
}

/// A validated query and how to answer it.
#[derive(Debug, PartialEq, Eq)]
struct Prepared {
    query: String,
    dataset: Vec<String>,
    media_type: &'static str,
    format: &'static str,
    /// The next choice of the client if RDF/XML cannot represent the result.
    fallback: Option<(&'static str, &'static str)>,
}

impl Endpoint {
    pub fn new(config: Config) -> Result<Self, String> {
        if config.max_request_bytes == 0
            || config.query_timeout_ms == 0
            || config.max_concurrent_queries == 0
            || config.max_concurrent_uploads == 0
            || config.max_connections == 0
        {
            return Err(
                "max_request_bytes, query_timeout_ms, max_concurrent_queries, \
                 max_concurrent_uploads and max_connections must be nonzero"
                    .into(),
            );
        }
        let public_url = config.public_url.clone().unwrap_or_else(|| {
            let scheme = if config.tls.is_some() {
                "https"
            } else {
                "http"
            };
            format!("{scheme}://{}", config.bind)
        });
        let public_url = url::Url::parse(&public_url)
            .ok()
            .filter(|url| {
                matches!(url.scheme(), "http" | "https")
                    && !url.cannot_be_a_base()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .ok_or_else(|| {
                format!(
                    "public_url {public_url:?} must be an http(s) URL without a query or fragment"
                )
            })?;
        let client = redis::Client::open(config.redis_url.as_str())
            .map_err(|error| format!("invalid redis_url: {error}"))?;
        Ok(Self {
            policy: Policy::new(config.users, config.trusted_proxy, config.datasets)?,
            client,
            idle: Mutex::default(),
            max_request_bytes: config.max_request_bytes,
            query_timeout: Duration::from_millis(config.query_timeout_ms),
            permits: Arc::new(Semaphore::new(config.max_concurrent_queries)),
            service_permits: Arc::new(Semaphore::new((config.max_concurrent_queries / 2).max(1))),
            uploads: Arc::new(Semaphore::new(config.max_concurrent_uploads)),
            max_connections: config.max_connections,
            public_url,
            allow_writes: config.allow_writes,
            tls: config.tls.as_ref().map(Tls::acceptor).transpose()?,
        })
    }

    /// The URL of an endpoint of a dataset, which is the base IRI of its requests.
    fn dataset_url(&self, dataset: &str, endpoint: &str) -> String {
        let mut url = self.public_url.clone();
        url.path_segments_mut()
            .expect("checked to be a base URL")
            .pop_if_empty()
            .extend(["datasets", dataset, endpoint]);
        url.into()
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/datasets/{dataset}/sparql", any(query))
            .route("/datasets/{dataset}/update", any(update))
            .route("/datasets/{dataset}/data", any(graph))
            .with_state(Arc::new(self))
    }

    /// Serve HTTP/1.1, over TLS if it is configured, until `shutdown` completes, then wait up to the query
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
        let connections = Arc::new(Semaphore::new(self.max_connections));
        let tls = self.tls.clone();
        let router = self.router();
        let graceful = GracefulShutdown::new();
        // Without its sender, the handshakes in progress end.
        let (running, stopping) = watch::channel(());
        tokio::pin!(shutdown);
        loop {
            // At the cap, wait for a connection to close before accepting.
            let slot = tokio::select! {
                slot = connections.clone().acquire_owned() => slot.expect("never closed"),
                () = &mut shutdown => break,
            };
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
            // A client that stops reading its response would otherwise hold
            // its connection slot indefinitely.
            let stream = WriteDeadline::new(stream, header_timeout);
            let (router, watcher) = (router.clone(), graceful.watcher());
            let (tls, mut stopping) = (tls.clone(), stopping.clone());
            tokio::spawn(async move {
                if let Some(tls) = tls {
                    // Other clients must not wait for the handshake, and it must end.
                    let handshake = tokio::select! {
                        done = tokio::time::timeout(header_timeout, tls.accept(stream)) => done,
                        _ = stopping.changed() => return,
                    };
                    if let Ok(Ok(stream)) = handshake {
                        serve_connection(stream, peer, router, header_timeout, watcher).await;
                    }
                } else {
                    serve_connection(stream, peer, router, header_timeout, watcher).await;
                }
                drop(slot);
            });
        }
        drop((listener, running));
        let _ = tokio::time::timeout(drain_timeout, graceful.shutdown()).await;
        Ok(())
    }

    async fn handle(
        self: &Arc<Self>,
        peer: IpAddr,
        dataset: &str,
        request: Request,
    ) -> Result<Response, HttpError> {
        let user = self.authenticated(peer, request.headers())?;
        let graph = self.granted(user, dataset, Grant::Read)?;
        let deadline = Instant::now() + self.query_timeout;
        // The body is read before a permit is taken, so slow uploads cannot
        // hold the permits that bound query work.
        // Uploads have their own cap, which bounds the memory bodies can take.
        let upload = self.upload_permit()?;
        let received =
            tokio::time::timeout_at(deadline, read(request, self.max_request_bytes, &QUERY))
                .await
                .map_err(|_| HttpError::body_timed_out())??;
        drop(upload);
        let permit = self.query_permit()?;
        let base = self.dataset_url(dataset, "sparql");
        let (prepared, permit) = within(permit, deadline, move || plan(received, &base)).await?;
        let mut media_type = prepared.media_type;
        let retry = prepared.fallback.map(|(media_type, format)| Prepared {
            query: prepared.query.clone(),
            dataset: prepared.dataset.clone(),
            media_type,
            format,
            fallback: None,
        });
        let mut result = self.execute(graph, prepared, permit, deadline).await;
        if let (Err(error), Some(retry)) = (&result, retry) {
            if error.status == StatusCode::NOT_ACCEPTABLE {
                media_type = retry.media_type;
                let permit = self.query_permit()?;
                result = self.execute(graph, retry, permit, deadline).await;
            }
        }
        let (body, permit) = result?;
        Ok(result_response(media_type, body, permit))
    }

    fn authenticated(&self, peer: IpAddr, headers: &HeaderMap) -> Result<&str, HttpError> {
        self.policy
            .authenticate(peer, headers)
            .ok_or_else(|| HttpError::new(StatusCode::UNAUTHORIZED, "Authentication required"))
    }

    /// Refuse a request that a page of another site made in the user's name. A browser keeps the
    /// password of Basic authentication, or the session of a trusted proxy, and sends it with every
    /// form. It never adds a Bearer token.
    fn check_origin(&self, peer: IpAddr, headers: &HeaderMap) -> Result<(), HttpError> {
        let own = self.public_url.origin().ascii_serialization();
        let mut origins = headers.get_all(header::ORIGIN).iter();
        if self.policy.uses_token(peer, headers)
            || origins.all(|origin| origin.as_bytes() == own.as_bytes())
        {
            return Ok(());
        }
        Err(HttpError::new(
            StatusCode::FORBIDDEN,
            "Pages of other sites need a Bearer token for this",
        ))
    }

    /// The graph key of `dataset`, if `user` has the grant.
    fn granted(&self, user: &str, dataset: &str, grant: Grant) -> Result<&str, HttpError> {
        self.policy
            .authorize(user, dataset, grant)
            .map_err(|denial| match denial {
                Denial::UnknownDataset => HttpError::new(StatusCode::NOT_FOUND, "Unknown dataset"),
                Denial::Forbidden => {
                    let grant = match grant {
                        Grant::Read => "read",
                        Grant::Write => "write",
                    };
                    HttpError::new(
                        StatusCode::FORBIDDEN,
                        format!("No {grant} grant for this dataset"),
                    )
                }
            })
    }

    fn upload_permit(&self) -> Result<OwnedSemaphorePermit, HttpError> {
        self.uploads.clone().try_acquire_owned().map_err(|_| {
            HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Too many uploads in progress",
            )
        })
    }

    fn query_permit(&self) -> Result<OwnedSemaphorePermit, HttpError> {
        self.permits.clone().try_acquire_owned().map_err(|_| {
            HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Too many concurrent queries",
            )
        })
    }

    async fn new_connection(&self) -> Result<MultiplexedConnection, RedisError> {
        let config = AsyncConnectionConfig::new()
            .set_connection_timeout(Some(self.query_timeout))
            .set_response_timeout(Some(self.query_timeout + RESPONSE_GRACE));
        self.client
            .get_multiplexed_async_connection_with_config(&config)
            .await
    }

    fn idle(&self) -> MutexGuard<'_, Vec<MultiplexedConnection>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A connection that no other command uses.
    async fn connection(&self) -> Result<MultiplexedConnection, RedisError> {
        // The last one used is the least likely to be closed.
        let idle = self.idle().pop();
        match idle {
            Some(connection) => Ok(connection),
            None => self.new_connection().await,
        }
    }

    /// Keep a connection for other commands if `is_reusable` is set and `error` does not mean that
    /// it has no use.
    fn release(
        &self,
        connection: MultiplexedConnection,
        is_reusable: bool,
        error: Option<&RedisError>,
    ) {
        match error {
            // The reply can still come.
            Some(error) if error.is_timeout() => {}
            // The server may have restarted, and then the idle ones are closed too.
            Some(error) if error.is_io_error() || error.is_unrecoverable_error() => {
                self.idle().clear();
            }
            _ if is_reusable => self.idle().push(connection),
            _ => {}
        }
    }

    async fn execute(
        self: &Arc<Self>,
        graph: &str,
        prepared: Prepared,
        permit: OwnedSemaphorePermit,
        deadline: Instant,
    ) -> Result<(String, OwnedSemaphorePermit), HttpError> {
        let mut options = vec!["FORMAT", prepared.format];
        options.extend(prepared.dataset.iter().map(String::as_str));
        let (result, permit) = self
            .command(
                "RDF.QUERY",
                graph,
                &prepared.query,
                &options,
                permit,
                deadline,
            )
            .await?;
        let result = result.map_err(|error| execution_error(graph, &error))?;
        Ok((result, permit))
    }

    /// Run `RDF.QUERY` or `RDF.UPDATE`. The permit stays with the command
    /// until Redis answers or the connection is given up, even if the caller
    /// has already been told the command timed out, because a sent command
    /// cannot be cancelled.
    async fn command<T: FromRedisValue + Send + 'static>(
        self: &Arc<Self>,
        name: &'static str,
        graph: &str,
        text: &str,
        options: &[&str],
        permit: OwnedSemaphorePermit,
        deadline: Instant,
    ) -> Result<(Result<T, RedisError>, OwnedSemaphorePermit), HttpError> {
        let mut command = redis::cmd(name);
        command.arg(graph).arg(text).arg(options);
        let waits_for_others = match name {
            // An update cannot have a `SERVICE`.
            "RDF.UPDATE" => falkorsemantic_parser::sparql::has_load(text),
            _ => falkorsemantic_parser::sparql::has_service(text),
        };
        // Slow endpoints must leave room for other queries.
        let service_permit = if !waits_for_others {
            None
        } else {
            let permit = self.service_permits.clone().try_acquire_owned();
            Some(permit.map_err(|_| {
                HttpError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Too many concurrent requests with SERVICE or LOAD",
                )
            })?)
        };
        let send = |mut connection: MultiplexedConnection, timeout_ms: u64| async move {
            let _service_permit = service_permit;
            command
                .arg("TIMEOUT")
                .arg(timeout_ms)
                .query_async::<T>(&mut connection)
                .await
        };
        self.send(name, graph, true, send, permit, deadline).await
    }

    /// Let `send` use a connection. It gets the milliseconds until the deadline. Other commands
    /// can use the connection afterwards if `is_reusable` is set.
    async fn send<T, F>(
        self: &Arc<Self>,
        name: &'static str,
        graph: &str,
        is_reusable: bool,
        send: impl FnOnce(MultiplexedConnection, u64) -> F + Send + 'static,
        permit: OwnedSemaphorePermit,
        deadline: Instant,
    ) -> Result<(Result<T, RedisError>, OwnedSemaphorePermit), HttpError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, RedisError>> + Send,
    {
        let endpoint = Arc::clone(self);
        let task = tokio::spawn(async move {
            let permit = permit;
            let mut connection =
                match tokio::time::timeout_at(deadline, endpoint.connection()).await {
                    Err(_) => return None,
                    Ok(Err(error)) => return Some((Err(error), permit)),
                    Ok(Ok(connection)) => connection,
                };
            // Whatever connecting took is no longer available to the command.
            let remaining = deadline.saturating_duration_since(Instant::now());
            let timeout_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
            if timeout_ms == 0 {
                return None;
            }
            // A stalled reply holds the permit for at most the grace period
            // past the request's deadline.
            connection.set_response_timeout(remaining + RESPONSE_GRACE);
            let result = send(connection.clone(), timeout_ms).await;
            endpoint.release(connection, is_reusable, result.as_ref().err());
            Some((result, permit))
        });
        match tokio::time::timeout_at(deadline, task).await {
            Err(_) | Ok(Ok(None)) => Err(HttpError::timed_out()),
            Ok(Ok(Some(answer))) => Ok(answer),
            Ok(Err(error)) => {
                eprintln!("{name} task on graph {graph} failed: {error}");
                Err(HttpError::new(
                    StatusCode::BAD_GATEWAY,
                    "Query execution failed",
                ))
            }
        }
    }
}

/// A successful response with the result of a query.
fn result_response(
    media_type: &'static str,
    body: String,
    permit: OwnedSemaphorePermit,
) -> Response {
    let content_type = if media_type.starts_with("text/") {
        format!("{media_type}; charset=utf-8")
    } else {
        media_type.to_owned()
    };
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::VARY, "Accept, Authorization".into()),
            (header::CACHE_CONTROL, "private, no-store".into()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
        ],
        // The result stays buffered until it is sent, so it keeps its
        // permit: buffered results are bounded by the query limit.
        Body::new(PermitBody {
            result: body.into_bytes(),
            sent: 0,
            _permit: permit,
        }),
    )
        .into_response()
}

fn execution_error(graph: &str, error: &RedisError) -> HttpError {
    let reply = reply_text(error);
    // Checked first: these messages quote the query, which may say "timeout".
    if let Some(reply) = reply.as_deref().filter(|reply| {
        reply.starts_with("SPARQL parse error: ") || reply.starts_with("Translation error: ")
    }) {
        return HttpError::bad_request(format!("Unsupported SPARQL query: {reply}"));
    }
    if reply.as_deref().is_some_and(|reply| {
        reply.contains("CONSTRUCT serialization: ") && reply.contains(NO_RDF_XML)
    }) {
        return HttpError::new(
            StatusCode::NOT_ACCEPTABLE,
            "RDF/XML cannot represent this result. Accept text/turtle or application/rdf+json",
        );
    }
    HttpError::execution(graph, "RDF.QUERY", error)
}

/// An error reply as the server sent it, such as `Translation error: ...`.
/// The client splits off the first word as the error code.
fn reply_text(error: &RedisError) -> Option<String> {
    if !matches!(
        error.kind(),
        ErrorKind::Server(ServerErrorKind::ResponseError) | ErrorKind::Extension
    ) {
        return None;
    }
    let code = error.code()?;
    Some(match error.detail() {
        Some(detail) => format!("{code} {detail}"),
        None => code.to_owned(),
    })
}

/// What `RDF.QUERY` puts before a mapper error: its own prefix, then the one
/// in the error's `Display`.
const MAPPER_ERROR: &str = "Query error: Query error: ";

/// The replies `RDF.QUERY` gives when its `TIMEOUT` expires in the mapper.
///
/// Servers since 0.3.0 send the code `TIMEOUT` instead.
const MAPPER_TIMEOUTS: [&str; 6] = [
    "Query error: Query error: Query timeout in a function",
    "Query error: Query error: Query timeout in a property path",
    "Query error: Query error: Query timeout before execution",
    "Query error: Query error: Query timeout during execution",
    "Query error: Query error: Query timeout during CONSTRUCT expansion",
    "ERR CONSTRUCT serialization: IO error: Query timeout during CONSTRUCT serialization",
];

/// Whether `error` is a timeout: the client's own, a `TIMEOUT` reply, or one
/// of the replies `RDF.QUERY` gives when its `TIMEOUT` expires. Other errors
/// may quote query text, such as a variable named `?timeout`, so no other
/// text is taken to mean a timeout.
fn is_backend_timeout(error: &RedisError, reply: Option<&str>) -> bool {
    error.is_timeout()
        || error.code() == Some("TIMEOUT")
        || reply.is_some_and(|reply| {
            // The reason of a failed step has its own code.
            reply.starts_with("TIMEOUT ")
            // The time limit of the server also ends a write.
                || reply == "Query timed out"
                || MAPPER_TIMEOUTS.contains(&reply)
                || reply
                    .strip_prefix(MAPPER_ERROR)
                    .and_then(|error| error.strip_prefix("FalkorDB error: "))
                    .is_some_and(|falkordb| falkordb.contains("Query timed out"))
        })
}

/// Size of each chunk of a query result written to the client.
const RESPONSE_CHUNK: usize = 64 * 1024;

/// A query result as a response body that holds its query's permit until the
/// result is written or the connection closes. Hyper asks for another chunk
/// only when its write buffer has room, so the permit is released once all but
/// that bounded buffer has been sent. Chunks are copies, so the result itself
/// is freed with the body.
struct PermitBody {
    result: Vec<u8>,
    sent: usize,
    _permit: OwnedSemaphorePermit,
}

impl http_body::Body for PermitBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        if this.sent == this.result.len() {
            return Poll::Ready(None);
        }
        let end = this.result.len().min(this.sent + RESPONSE_CHUNK);
        let chunk = Bytes::copy_from_slice(&this.result[this.sent..end]);
        this.sent = end;
        Poll::Ready(Some(Ok(http_body::Frame::data(chunk))))
    }

    fn is_end_stream(&self) -> bool {
        self.sent == self.result.len()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::with_exact((self.result.len() - self.sent) as u64)
    }
}

/// 413 when the body exceeds the limit, 400 when it cannot be read.
fn body_error(error: axum::Error) -> HttpError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(error) = source {
        if error.is::<LengthLimitError>() {
            return HttpError::too_large();
        }
        source = error.source();
    }
    HttpError::bad_request("Request body could not be read")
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

async fn update(
    State(endpoint): State<Arc<Endpoint>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(dataset): Path<String>,
    request: Request,
) -> Response {
    endpoint
        .handle_update(peer.ip(), &dataset, request)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

async fn graph(
    State(endpoint): State<Arc<Endpoint>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(dataset): Path<String>,
    request: Request,
) -> Response {
    endpoint
        .handle_graph(peer.ip(), &dataset, request)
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
fn negotiate(
    headers: &HeaderMap,
    offers: &[(&'static str, &'static str)],
) -> Option<(&'static str, &'static str)> {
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

/// Decode one `application/x-www-form-urlencoded` component, rejecting
/// invalid UTF-8 rather than replacing it.
fn form_component(input: &[u8]) -> Result<String, HttpError> {
    let input: Vec<u8> = input
        .iter()
        .map(|&byte| if byte == b'+' { b' ' } else { byte })
        .collect();
    percent_encoding::percent_decode(&input)
        .decode_utf8()
        .map(std::borrow::Cow::into_owned)
        .map_err(|_| HttpError::bad_request("Parameters must be UTF-8"))
}

/// An operation of the SPARQL Protocol
struct Operation {
    /// The parameter with the text
    text: &'static str,
    /// The parameters for the graphs
    default_graph: &'static str,
    named_graph: &'static str,
    /// The options for these graphs in the command that runs the operation
    options: [&'static str; 2],
    /// The type of a body that is only the text
    media_type: &'static str,
    methods: &'static str,
    /// The parameters of the other operation, and what to tell clients about them
    refused: &'static [&'static str],
    refusal: &'static str,
}

const QUERY: Operation = Operation {
    text: "query",
    default_graph: "default-graph-uri",
    named_graph: "named-graph-uri",
    options: ["FROM", "FROM_NAMED"],
    media_type: "application/sparql-query",
    methods: "GET, POST",
    refused: &["update", "using-graph-uri", "using-named-graph-uri"],
    refusal: "SPARQL Update is not supported here. Send it to /datasets/<dataset>/update",
};

/// The parameters of a request
#[derive(Default)]
struct Params {
    text: Option<String>,
    /// The options for the graphs of the request
    dataset: Vec<String>,
}

fn add_params(input: &[u8], operation: &Operation, params: &mut Params) -> Result<(), HttpError> {
    for pair in input.split(|&byte| byte == b'&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = match pair.iter().position(|&byte| byte == b'=') {
            Some(at) => (&pair[..at], &pair[at + 1..]),
            None => (pair, &[][..]),
        };
        let name = form_component(name)?;
        let value = form_component(value)?;
        let name = name.as_str();
        let [default, named] = operation.options;
        if name == operation.text {
            if params.text.replace(value).is_some() {
                return Err(HttpError::bad_request(format!(
                    "Exactly one {name} parameter is required"
                )));
            }
        } else if name == operation.default_graph || name == operation.named_graph {
            let is_default = name == operation.default_graph;
            graph_store::checked(&value)?;
            let option = if is_default { default } else { named };
            params.dataset.extend([option.to_owned(), value]);
        } else if operation.refused.contains(&name) {
            return Err(HttpError::bad_request(operation.refusal));
        }
        // The protocol allows other parameters; clients add their own.
    }
    Ok(())
}

fn offers_for(query: &str) -> Result<Offers, HttpError> {
    let parsed = SparqlParser::new().parse(query).map_err(|_| {
        HttpError::bad_request("Invalid SPARQL query; SPARQL Update is not supported")
    })?;
    match parsed {
        Query::Select(_) => Ok(SELECT_OFFERS),
        Query::Ask(_) => Ok(ASK_OFFERS),
        Query::Construct(_) | Query::Describe(_) => Ok(GRAPH_OFFERS),
    }
}

/// A request whose body has been read, before the query is parsed.
struct Received {
    text: String,
    dataset: Vec<String>,
    headers: HeaderMap,
}

/// The size of a request without its body.
fn request_size(parts: &Parts) -> usize {
    parts.headers.iter().fold(
        parts
            .uri
            .to_string()
            .len()
            .saturating_add(parts.method.as_str().len()),
        |size, (name, value)| {
            size.saturating_add(name.as_str().len())
                .saturating_add(value.as_bytes().len())
        },
    )
}

/// Read the query or update from a request, within the size limit.
async fn read(
    request: Request,
    max_request_bytes: usize,
    operation: &Operation,
) -> Result<Received, HttpError> {
    let (parts, body) = request.into_parts();
    let mut methods = operation.methods.split(", ");
    if !methods.any(|method| method == parts.method.as_str()) {
        return Err(HttpError::method_not_allowed(operation.methods));
    }
    let request_size = request_size(&parts);
    if request_size > max_request_bytes {
        return Err(HttpError::too_large());
    }
    let body_limit = max_request_bytes - request_size;
    let mut params = Params::default();
    let query = parts.uri.query().unwrap_or("");
    add_params(query.as_bytes(), operation, &mut params)?;
    match parts.method {
        Method::GET => {
            let body = to_bytes(body, body_limit).await.map_err(body_error)?;
            if !body.is_empty() {
                return Err(HttpError::bad_request("GET requests must not have a body"));
            }
        }
        // POST, as checked above.
        _ => {
            let content_type = parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .map(str::trim)
                .unwrap_or("");
            let is_form = content_type.eq_ignore_ascii_case("application/x-www-form-urlencoded");
            if !is_form && !content_type.eq_ignore_ascii_case(operation.media_type) {
                return Err(HttpError::new(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "Unsupported Content-Type",
                ));
            }
            let body = to_bytes(body, body_limit).await.map_err(body_error)?;
            if is_form {
                add_params(&body, operation, &mut params)?;
            } else {
                let text = std::str::from_utf8(&body).map_err(|_| {
                    HttpError::bad_request(format!("The {} must be UTF-8", operation.text))
                })?;
                if params.text.replace(text.to_owned()).is_some() {
                    return Err(HttpError::bad_request(format!(
                        "The {} must only be supplied once",
                        operation.text
                    )));
                }
            }
        }
    }
    let text = params
        .text
        .ok_or_else(|| HttpError::bad_request(format!("Missing {}", operation.text)))?;
    Ok(Received {
        text,
        dataset: params.dataset,
        headers: parts.headers,
    })
}

/// Parse and check the query and choose the response format. Relative IRIs
/// resolve against `base` unless the query declares a `BASE` of its own.
fn plan(received: Received, base: &str) -> Result<Prepared, HttpError> {
    let Received {
        text: query,
        dataset,
        headers,
    } = received;
    // A later BASE in the prologue replaces this one, so an explicit BASE
    // still applies (resolved against this one if it is itself relative).
    let query = format!("BASE <{base}>\n{query}");
    let offers = offers_for(&query)?;
    let (media_type, format) =
        negotiate(&headers, offers).ok_or_else(|| HttpError::not_acceptable("query", offers))?;
    let fallback = (media_type == RDF_XML)
        .then(|| {
            let others: Vec<_> = offers.iter().copied().filter(|o| o.0 != RDF_XML).collect();
            negotiate(&headers, &others)
        })
        .flatten();
    Ok(Prepared {
        query,
        dataset,
        media_type,
        format,
        fallback,
    })
}

/// Run `work` on a blocking thread, giving up at `deadline`. Parsing cannot
/// be interrupted, so the permit stays with it until it finishes.
async fn within<T: Send + 'static>(
    permit: OwnedSemaphorePermit,
    deadline: Instant,
    work: impl FnOnce() -> Result<T, HttpError> + Send + 'static,
) -> Result<(T, OwnedSemaphorePermit), HttpError> {
    let task = tokio::task::spawn_blocking(move || (work(), permit));
    match tokio::time::timeout_at(deadline, task).await {
        Err(_) => Err(HttpError::timed_out()),
        Ok(Err(error)) => {
            eprintln!("query planning failed: {error}");
            Err(HttpError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Query planning failed",
            ))
        }
        Ok(Ok((result, permit))) => Ok((result?, permit)),
    }
}

/// A stream whose writes fail once they have waited `limit` for the peer to
/// read, so that a client cannot hold its connection by not reading.
struct WriteDeadline<S> {
    stream: S,
    limit: Duration,
    stalled: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S> WriteDeadline<S> {
    fn new(stream: S, limit: Duration) -> Self {
        Self {
            stream,
            limit,
            stalled: None,
        }
    }

    fn deadline<T>(
        &mut self,
        cx: &mut Context<'_>,
        poll: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if poll.is_ready() {
            self.stalled = None;
            return poll;
        }
        let limit = self.limit;
        let stalled = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
        match stalled.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "client stopped reading the response",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for WriteDeadline<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for WriteDeadline<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.stream).poll_write(cx, buf);
        this.deadline(cx, poll)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.stream).poll_write_vectored(cx, bufs);
        this.deadline(cx, poll)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.stream).poll_flush(cx);
        this.deadline(cx, poll)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.stream).poll_shutdown(cx);
        this.deadline(cx, poll)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::body::Body;
    use sha2::{Digest, Sha256};

    const TEST_BASE: &str = "http://127.0.0.1:8080/datasets/one/sparql";

    pub(crate) const TOKEN: &str = "reader-0123456789abcdef0123456789abcdef";

    pub(crate) fn config(redis_url: String) -> Config {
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
            max_concurrent_uploads: 1,
            max_connections: 4,
            tls: None,
            public_url: None,
            allow_writes: false,
        }
    }

    fn endpoint() -> Arc<Endpoint> {
        Arc::new(Endpoint::new(config("redis://127.0.0.1:1/".into())).unwrap())
    }

    fn get(uri: &str) -> axum::http::request::Builder {
        Request::builder().uri(uri)
    }

    async fn prepare(request: Request, max_request_bytes: usize) -> Result<Prepared, HttpError> {
        plan(read(request, max_request_bytes, &QUERY).await?, TEST_BASE)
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
                    query: format!("BASE <{TEST_BASE}>\n{sparql}"),
                    dataset: vec![],
                    media_type: RESULTS_JSON,
                    format: "json",
                    fallback: None,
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
            ("/?default-graph-uri=&query=ASK%7B%7D", StatusCode::BAD_REQUEST),
            ("/?named-graph-uri=x&query=ASK%7B%7D", StatusCode::BAD_REQUEST),
            ("/?query=ASK%7B%7D&query=ASK%7B%7D", StatusCode::BAD_REQUEST),
            ("/?query=not-a-query", StatusCode::BAD_REQUEST),
            ("/", StatusCode::BAD_REQUEST),
            (
                "/?query=INSERT+DATA+%7B%3Chttp%3A%2F%2Fa%3E%3Chttp%3A%2F%2Fb%3E%3Chttp%3A%2F%2Fc%3E%7D",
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
    pub(crate) enum Answer {
        /// Never reply.
        Stall,
        /// Reply with this error.
        Error(&'static str),
        /// Reply with `{}` after a delay.
        After(Duration),
        /// Reply at once with this many bytes.
        Large(usize),
    }

    /// The first complete RESP command in `buffer`, as its arguments and the
    /// number of bytes it takes, or `None` if more bytes are needed.
    pub(crate) fn resp_command(buffer: &[u8]) -> Option<(Vec<Vec<u8>>, usize)> {
        fn number(buffer: &[u8], at: usize) -> Option<(usize, usize)> {
            let end = at + buffer.get(at..)?.windows(2).position(|w| w == b"\r\n")?;
            let value = std::str::from_utf8(&buffer[at + 1..end])
                .ok()?
                .parse()
                .ok()?;
            Some((value, end + 2))
        }
        let (count, mut at) = number(buffer, 0)?;
        let mut args = Vec::with_capacity(count);
        for _ in 0..count {
            let (len, start) = number(buffer, at)?;
            let end = start + len;
            args.push(buffer.get(start..end)?.to_vec());
            buffer.get(end..end + 2)?;
            at = end + 2;
        }
        Some((args, at))
    }

    /// A Redis stand-in that accepts the connection handshake after
    /// `handshake` and answers `RDF.QUERY` as told. It counts connections and
    /// records each `TIMEOUT` argument.
    pub(crate) async fn fake_redis(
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
                    let mut buffer = Vec::new();
                    let mut chunk = [0; 4096];
                    let mut handshaken = false;
                    loop {
                        while let Some((args, used)) = resp_command(&buffer) {
                            buffer.drain(..used);
                            if !args[0].to_ascii_uppercase().starts_with(b"RDF.") {
                                if !handshaken {
                                    tokio::time::sleep(handshake).await;
                                    handshaken = true;
                                }
                                let _ = stream.write_all(b"+OK\r\n").await;
                                continue;
                            }
                            let at = args.iter().position(|arg| arg == b"TIMEOUT").unwrap();
                            let value = std::str::from_utf8(&args[at + 1]).unwrap();
                            seen.lock().unwrap().push(value.parse().unwrap());
                            match answer {
                                Answer::Stall => {}
                                Answer::Error(message) => {
                                    let _ = stream
                                        .write_all(format!("-{message}\r\n").as_bytes())
                                        .await;
                                }
                                Answer::After(delay) => {
                                    tokio::time::sleep(delay).await;
                                    let _ = stream.write_all(b"$2\r\n{}\r\n").await;
                                }
                                Answer::Large(size) => {
                                    let mut reply = format!("${size}\r\n").into_bytes();
                                    reply.resize(reply.len() + size, b'x');
                                    reply.extend_from_slice(b"\r\n");
                                    let _ = stream.write_all(&reply).await;
                                }
                            }
                        }
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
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

    pub(crate) fn fake_endpoint(url: String, query_timeout_ms: u64) -> Arc<Endpoint> {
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
        // Uploads in progress are capped separately, bounding buffered bodies.
        assert_eq!(
            endpoint
                .handle(PEER, "one", authorized_ask())
                .await
                .unwrap_err()
                .status,
            StatusCode::SERVICE_UNAVAILABLE
        );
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
        let result = within(permit, started + Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_millis(400));
            Err::<(), _>(HttpError::bad_request("unreachable"))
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
    fn method_not_allowed_lists_the_allowed_methods() {
        let response = HttpError::method_not_allowed("GET, POST").into_response();
        assert_eq!(response.headers()[header::ALLOW], "GET, POST");
    }

    #[tokio::test]
    async fn relative_iris_resolve_against_the_endpoint_unless_the_query_has_a_base() {
        let endpoint = endpoint();
        assert_eq!(
            endpoint.dataset_url("one", "sparql"),
            "http://127.0.0.1:8080/datasets/one/sparql"
        );
        assert_eq!(
            endpoint.dataset_url("a b", "sparql"),
            "http://127.0.0.1:8080/datasets/a%20b/sparql"
        );
        let resolved = |query: &str| {
            let request = Request::builder()
                .method("POST")
                .header(header::CONTENT_TYPE, "application/sparql-query")
                .body(Body::from(query.to_owned()))
                .unwrap();
            async move {
                let prepared = prepare(request, 1024).await.unwrap();
                SparqlParser::new()
                    .parse(&prepared.query)
                    .unwrap()
                    .inner()
                    .to_string()
            }
        };
        assert!(resolved("SELECT * WHERE { <s> ?p ?o }")
            .await
            .contains("<http://127.0.0.1:8080/datasets/one/s>"));
        assert!(
            resolved("BASE <http://example.org/> SELECT * WHERE { <s> ?p ?o }")
                .await
                .contains("<http://example.org/s>")
        );
        assert!(resolved("BASE <x/> SELECT * WHERE { <s> ?p ?o }")
            .await
            .contains("<http://127.0.0.1:8080/datasets/one/x/s>"));
    }

    #[tokio::test]
    async fn unsupported_queries_that_mention_timeout_are_bad_requests() {
        let (url, _, _) = fake_redis(
            Duration::ZERO,
            Answer::Error("Translation error: Unsupported function <urn:timeout>"),
        )
        .await;
        let endpoint = fake_endpoint(url, 5000);
        let error = endpoint
            .handle(PEER, "one", authorized_ask())
            .await
            .unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn queries_run_at_the_same_time_and_reuse_connections() {
        use std::sync::atomic::Ordering;
        let delay = Duration::from_millis(400);
        let (url, accepted, _) = fake_redis(Duration::ZERO, Answer::After(delay)).await;
        let mut config = config(url);
        config.max_concurrent_queries = 3;
        let endpoint = Arc::new(Endpoint::new(config).unwrap());
        let ask = || async {
            let answer = endpoint.handle(PEER, "one", authorized_ask()).await;
            assert_eq!(answer.unwrap().status(), StatusCode::OK);
        };
        for _ in 0..2 {
            let started = Instant::now();
            tokio::join!(ask(), ask(), ask());
            assert!(started.elapsed() < delay * 2, "queries waited for others");
            assert_eq!(accepted.load(Ordering::SeqCst), 3);
        }
    }

    #[tokio::test]
    async fn errors_of_queries_keep_the_connection() {
        use std::sync::atomic::Ordering;
        let (url, accepted, _) = fake_redis(Duration::ZERO, Answer::Error("ERR no")).await;
        let endpoint = fake_endpoint(url, 1000);
        for _ in 0..2 {
            let answer = endpoint.handle(PEER, "one", authorized_ask()).await;
            answer.unwrap_err();
        }
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_lost_connection_discards_the_idle_ones() {
        let (url, _, _) = fake_redis(Duration::ZERO, Answer::After(Duration::ZERO)).await;
        let endpoint = fake_endpoint(url, 1000);
        let (first, second) = (endpoint.connection().await, endpoint.connection().await);
        endpoint.release(first.unwrap(), true, None);
        assert_eq!(endpoint.idle().len(), 1);
        let second = second.unwrap();
        let timeout = std::io::Error::from(std::io::ErrorKind::TimedOut).into();
        endpoint.release(second.clone(), true, Some(&timeout));
        endpoint.release(second.clone(), false, None);
        assert_eq!(endpoint.idle().len(), 1);
        let lost = std::io::Error::from(std::io::ErrorKind::BrokenPipe).into();
        endpoint.release(second, false, Some(&lost));
        assert!(endpoint.idle().is_empty());
    }

    #[tokio::test]
    async fn a_stalled_reply_holds_its_permit_only_briefly_past_the_deadline() {
        let (url, _, _) = fake_redis(Duration::from_millis(800), Answer::Stall).await;
        let endpoint = fake_endpoint(url, 1000);
        let started = Instant::now();
        assert_eq!(
            endpoint
                .handle(PEER, "one", authorized_ask())
                .await
                .unwrap_err()
                .status,
            StatusCode::GATEWAY_TIMEOUT
        );
        // Connecting used 800 ms of the 1 s budget, so the reply may take
        // 200 ms plus the grace, not the full budget plus the grace.
        tokio::time::sleep_until(
            started + Duration::from_millis(1000) + RESPONSE_GRACE + Duration::from_millis(400),
        )
        .await;
        assert_eq!(endpoint.permits.available_permits(), 1);
    }

    #[tokio::test]
    async fn connections_beyond_the_limit_wait_to_be_accepted() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut config = config("redis://127.0.0.1:1/".into());
        config.max_connections = 1;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(Endpoint::new(config).unwrap().serve(listener, async {
            let _ = stopped.await;
        }));
        let idle = tokio::net::TcpStream::connect(address).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut waiting = tokio::net::TcpStream::connect(address).await.unwrap();
        waiting
            .write_all(b"GET /datasets/one/sparql HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut byte = [0; 1];
        let early = tokio::time::timeout(Duration::from_millis(300), waiting.read(&mut byte)).await;
        assert!(
            early.is_err(),
            "a second connection must wait while the first is open"
        );
        drop(idle);
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), waiting.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(
            response.starts_with(b"HTTP/1.1 401"),
            "{}",
            String::from_utf8_lossy(&response)
        );
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_client_that_stops_reading_releases_its_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (url, _, _) = fake_redis(Duration::ZERO, Answer::Large(8 << 20)).await;
        let mut config = config(url);
        config.max_connections = 1;
        // Also the bound on a stalled response write.
        config.query_timeout_ms = 1000;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(Endpoint::new(config).unwrap().serve(listener, async {
            let _ = stopped.await;
        }));
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        let mut stalled = socket.connect(address).await.unwrap();
        stalled
            .write_all(
                format!(
                    "GET /datasets/one/sparql?query=ASK%7B%7D HTTP/1.1\r\nHost: x\r\n\
                     Authorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut next = tokio::net::TcpStream::connect(address).await.unwrap();
        next.write_all(
            b"GET /datasets/one/sparql HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), next.read_to_end(&mut response))
            .await
            .expect("a stalled reader must not keep the only connection slot")
            .unwrap();
        assert!(
            response.starts_with(b"HTTP/1.1 401"),
            "{}",
            String::from_utf8_lossy(&response)
        );
        drop(stalled);
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    #[test]
    fn pages_of_other_sites_need_a_bearer_token() {
        let mut config = config("redis://127.0.0.1:1".into());
        config.public_url = Some("https://example.org/rdf/".into());
        config.trusted_proxy = Some(TrustedProxy {
            header: "x-remote-user".into(),
            addresses: vec![PEER],
        });
        let endpoint = Endpoint::new(config).unwrap();
        for (authorization, origin, is_allowed) in [
            ("Basic YTpi", None, true),
            ("Basic YTpi", Some("https://example.org"), true),
            ("Basic YTpi", Some("http://example.org"), false),
            ("Basic YTpi", Some("https://example.org.evil"), false),
            ("Basic YTpi", Some("null"), false),
            // A trusted proxy has authenticated the user.
            ("", Some("https://evil.example"), false),
            ("bearer x", Some("https://app.example"), true),
        ] {
            let mut headers = HeaderMap::new();
            if !authorization.is_empty() {
                headers.insert(header::AUTHORIZATION, authorization.parse().unwrap());
            }
            if let Some(origin) = origin {
                headers.insert(header::ORIGIN, origin.parse().unwrap());
            }
            let result = endpoint.check_origin(PEER, &headers);
            assert_eq!(result.is_ok(), is_allowed, "{authorization} {origin:?}");

            // The proxy decides who the user is, so a token next to it changes nothing.
            headers.insert("x-remote-user", "reader".parse().unwrap());
            let is_own = matches!(origin, None | Some("https://example.org"));
            assert_eq!(endpoint.check_origin(PEER, &headers).is_ok(), is_own);
        }
    }

    /// Replies as `RDF.QUERY` sends them: the module adds no `ERR` prefix.
    #[tokio::test]
    async fn module_replies_are_classified_by_their_exact_text() {
        for (reply, status) in [
            (
                "Query error: Query error: FalkorDB error: String(\"Query timed out\")",
                StatusCode::GATEWAY_TIMEOUT,
            ),
            (
                "Query error: Query error: Query timeout before execution",
                StatusCode::GATEWAY_TIMEOUT,
            ),
            (
                "Query error: Query error: Query timeout during execution",
                StatusCode::GATEWAY_TIMEOUT,
            ),
            (
                "Query error: Query error: Query timeout during CONSTRUCT expansion",
                StatusCode::GATEWAY_TIMEOUT,
            ),
            (
                "Query error: Query error: Query timeout in a function",
                StatusCode::GATEWAY_TIMEOUT,
            ),
            (
                "Query error: Query error: Query timeout in a property path",
                StatusCode::GATEWAY_TIMEOUT,
            ),
            (
                "ERR CONSTRUCT serialization: IO error: Query timeout during CONSTRUCT serialization",
                StatusCode::GATEWAY_TIMEOUT,
            ),
            ("TIMEOUT Query execution", StatusCode::GATEWAY_TIMEOUT),
            (
                "Translation error: SERVICE is not supported",
                StatusCode::BAD_REQUEST,
            ),
            (
                "SPARQL parse error: unexpected end",
                StatusCode::BAD_REQUEST,
            ),
            (
                "Query error: cannot decode column timeout",
                StatusCode::BAD_GATEWAY,
            ),
            // A single prefix is not how RDF.QUERY reports a timeout.
            (
                "Query error: Query timeout during execution",
                StatusCode::BAD_GATEWAY,
            ),
            (
                "Query error: Query error: Query timeout during execution of ?timeout",
                StatusCode::BAD_GATEWAY,
            ),
            (
                "Query error: Query error: FalkorDB error: Unknown function 'timeout'",
                StatusCode::BAD_GATEWAY,
            ),
        ] {
            let (url, _, _) = fake_redis(Duration::ZERO, Answer::Error(reply)).await;
            let error = fake_endpoint(url, 5000)
                .handle(PEER, "one", authorized_ask())
                .await
                .unwrap_err();
            assert_eq!(error.status, status, "{reply}");
        }
    }

    #[tokio::test]
    async fn queries_with_service_leave_room_for_others() {
        let delay = Duration::from_millis(500);
        let (url, _, _) = fake_redis(Duration::ZERO, Answer::After(delay)).await;
        let mut config = config(url);
        config.max_concurrent_queries = 2;
        let endpoint = Arc::new(Endpoint::new(config).unwrap());
        let service = || {
            let mut request = authorized_ask();
            let query = "ASK%20%7Bservice%3Chttp%3A%2F%2Fe%2F%3E%7B%7D%7D";
            *request.uri_mut() = format!("/?query={query}").parse().unwrap();
            endpoint.handle(PEER, "one", request)
        };
        let (first, second) = tokio::join!(service(), service());
        let failed: Vec<_> = [first, second]
            .into_iter()
            .filter_map(Result::err)
            .collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].status, StatusCode::SERVICE_UNAVAILABLE);
        let ask = endpoint.handle(PEER, "one", authorized_ask());
        let (first, second) = tokio::join!(service(), ask);
        assert!(first.is_ok() && second.is_ok());
    }

    #[tokio::test]
    async fn a_response_keeps_its_query_permit_until_it_is_sent() {
        let (url, _, _) = fake_redis(Duration::ZERO, Answer::After(Duration::ZERO)).await;
        let mut config = config(url);
        config.max_concurrent_queries = 1;
        let endpoint = Arc::new(Endpoint::new(config).unwrap());
        let unsent = endpoint
            .handle(PEER, "one", authorized_ask())
            .await
            .unwrap();
        let refused = endpoint
            .handle(PEER, "one", authorized_ask())
            .await
            .unwrap_err();
        assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
        let body = to_bytes(unsent.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"{}");
        endpoint
            .handle(PEER, "one", authorized_ask())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_unread_response_keeps_its_query_permit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (url, _, _) = fake_redis(Duration::ZERO, Answer::Large(8 << 20)).await;
        let mut config = config(url);
        config.max_concurrent_queries = 1;
        // Longer than the test, so the write deadline cannot free the permit.
        config.query_timeout_ms = 10_000;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(Endpoint::new(config).unwrap().serve(listener, async {
            let _ = stopped.await;
        }));
        let ask = format!(
            "GET /datasets/one/sparql?query=ASK%7B%7D HTTP/1.1\r\nHost: x\r\n\
             Authorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
        );
        let status = |ask: String| async move {
            let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
            client.write_all(ask.as_bytes()).await.unwrap();
            let mut response = Vec::new();
            client.read_to_end(&mut response).await.unwrap();
            String::from_utf8_lossy(&response[..12]).into_owned()
        };
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        let mut stalled = socket.connect(address).await.unwrap();
        stalled.write_all(ask.as_bytes()).await.unwrap();
        // The first query has finished once its response starts; then stop
        // reading it.
        let mut head = [0; 12];
        stalled.read_exact(&mut head).await.unwrap();
        assert_eq!(&head, b"HTTP/1.1 200");
        assert_eq!(status(ask.clone()).await, "HTTP/1.1 503");
        drop(stalled);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(status(ask).await, "HTTP/1.1 200");
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn unreadable_bodies_are_bad_requests_not_too_large() {
        let failing = || {
            Body::from_stream(futures_util::stream::iter([
                Ok(Bytes::from_static(b"ASK")),
                Err(io::Error::other("connection reset")),
            ]))
        };
        let post = Request::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/sparql-query")
            .body(failing())
            .unwrap();
        let get_request = get("/?query=ASK%7B%7D").body(failing()).unwrap();
        for request in [post, get_request] {
            assert_eq!(prepared_status(request).await, StatusCode::BAD_REQUEST);
        }
        let oversized = Request::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/sparql-query")
            .body(Body::from(vec![b' '; 2048]))
            .unwrap();
        assert_eq!(
            prepared_status(oversized).await,
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[tokio::test]
    async fn invalid_utf8_in_parameters_is_rejected_in_every_form() {
        let query = "query=ASK%7B%3Fs%3Fp%22%FF%22%7D";
        let get_request = get(&format!("/?{query}")).body(Body::empty()).unwrap();
        let form = Request::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(query))
            .unwrap();
        for request in [get_request, form] {
            assert_eq!(prepared_status(request).await, StatusCode::BAD_REQUEST);
        }
        let valid = get("/?query=ASK%7B%3Fs+%3Fp+%22%C3%A9%2B%22%7D")
            .body(Body::empty())
            .unwrap();
        assert!(prepared(valid)
            .await
            .unwrap()
            .query
            .ends_with("ASK{?s ?p \"é+\"}"));
    }

    #[tokio::test]
    async fn unsupported_methods_are_refused_before_parameters_are_read() {
        let request = Request::builder()
            .method("DELETE")
            .uri("/?default-graph-uri=urn:x&query=%FF")
            .body(Body::empty())
            .unwrap();
        let error = prepare(request, 1024).await.unwrap_err();
        assert_eq!(error.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(error.into_response().headers()[header::ALLOW], "GET, POST");
    }

    #[tokio::test]
    async fn a_failed_update_tells_what_can_have_changed() {
        const STAY: &str = "Step 2 of 3 failed, and changes before the failure stay";
        const EXISTS: &str = "Step 2 of 3 failed, and changes before the failure stay: \
                              Graph <urn:g> already exists";
        const NOT_FOUND: &str = "LOAD error: <http://e.org/RDF_REMOTE_DOCUMENTS>: HTTP status 404";
        const REFUSED: &str = "LOAD error: <http://e.org/>: <http://e.org/> is not allowed. \
                               RDF_REMOTE_DOCUMENTS must have this exact IRI";
        let partial = |reason: &str| -> &'static str {
            Box::leak(format!("{STAY}: {reason}").into_boxed_str())
        };
        let coded = |reason: &str| -> &'static str {
            Box::leak(format!("PARTIAL {}", partial(reason)).into_boxed_str())
        };
        for (answer, status, message) in [
            (
                Answer::Stall,
                504,
                "The write timed out. It can still complete",
            ),
            (
                Answer::Error("TIMEOUT LOAD <urn:x> did not get the document in time"),
                504,
                "The write timed out. It can still complete",
            ),
            (
                Answer::Error(partial(
                    "Query error: Query error: Query timeout during execution",
                )),
                504,
                STAY,
            ),
            (Answer::Error(partial("Query timed out")), 504, STAY),
            // Newer servers send codes, and the texts of old ones mean nothing there.
            (Answer::Error(coded("TIMEOUT x")), 504, STAY),
            (Answer::Error(coded("TIMEOUTS x")), 502, STAY),
            (
                Answer::Error("PARTIAL Step 1 of 1 changed: only this: Query error: x"),
                502,
                "Step 1 of 1 changed",
            ),
            (
                Answer::Error(coded("Graph <urn:g> already exists")),
                409,
                EXISTS,
            ),
            (Answer::Error(partial("Query error: internal")), 502, STAY),
            (
                Answer::Error("SPARQL parse error: x"),
                400,
                "Unsupported SPARQL update: SPARQL parse error: x",
            ),
            // The name of the setting can be a part of an IRI.
            (Answer::Error(NOT_FOUND), 502, NOT_FOUND),
            (Answer::Error(REFUSED), 400, REFUSED),
            (Answer::Error("ERR internal"), 502, "Query execution failed"),
        ] {
            let (url, _, timeouts) = fake_redis(Duration::ZERO, answer).await;
            let mut config = config(url);
            config.query_timeout_ms = 200;
            config.allow_writes = true;
            config.datasets.get_mut("one").unwrap().write = vec!["reader".into()];
            let endpoint = Arc::new(Endpoint::new(config).unwrap());
            let request = Request::builder()
                .method("POST")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/sparql-update")
                .body(Body::from("CLEAR ALL"))
                .unwrap();
            let error = endpoint
                .handle_update(PEER, "one", request)
                .await
                .unwrap_err();
            assert_eq!(
                (error.status.as_u16(), error.message.as_str()),
                (status, message)
            );
            assert!(timeouts.lock().unwrap()[0] <= 200);
        }
    }

    #[test]
    fn the_fake_server_waits_for_complete_commands() {
        let command = b"*3\r\n$9\r\nRDF.QUERY\r\n$7\r\nTIMEOUT\r\n$3\r\n100\r\n";
        for split in 0..command.len() {
            assert!(resp_command(&command[..split]).is_none(), "{split}");
        }
        let mut two = command.to_vec();
        two.extend_from_slice(b"*1\r\n$4\r\nPING\r\n");
        let (args, used) = resp_command(&two).unwrap();
        assert_eq!(used, command.len());
        assert_eq!(args[2], b"100");
    }

    #[test]
    fn invalid_limits_are_rejected() {
        for change in [
            |c: &mut Config| c.max_request_bytes = 0,
            |c: &mut Config| c.query_timeout_ms = 0,
            |c: &mut Config| c.max_concurrent_queries = 0,
            |c: &mut Config| c.max_concurrent_uploads = 0,
            |c: &mut Config| c.max_connections = 0,
            |c: &mut Config| c.public_url = Some("ftp://example.org/".into()),
            |c: &mut Config| c.public_url = Some("https://example.org/?x".into()),
        ] {
            let mut config = config("redis://127.0.0.1/".into());
            change(&mut config);
            assert!(Endpoint::new(config).is_err());
        }
    }
}
