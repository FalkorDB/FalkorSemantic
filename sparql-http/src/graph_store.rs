//! SPARQL 1.1 Graph Store HTTP Protocol for the graphs of a dataset, with indirect graph
//! identification (`?default` and `?graph=<iri>`).
//!
//! Reads run through `RDF.QUERY` and writes through `RDF.UPDATE`.

use std::{net::IpAddr, sync::Arc};

use axum::{
    body::to_bytes,
    extract::Request,
    http::{header, request::Parts, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use falkorsemantic_parser::{
    export::write_ntriples,
    formats::{ntriples::NTriplesReader, parse_rdfxml},
    rdf::{Iri, Object, Subject, Triple},
    TurtleParser,
};
use http_body::Body as _;
use redis::{aio::MultiplexedConnection, RedisError};
use tokio::{sync::OwnedSemaphorePermit, time::Instant};

use crate::{
    body_error, form_component, negotiate, reply_text, request_size, within, Endpoint, Grant,
    HttpError, Offers, RDF_XML, RESPONSE_GRACE,
};

pub(crate) const METHODS: &str = "GET, HEAD, PUT, POST, DELETE";

const NTRIPLES: &str = "application/n-triples";
const TURTLE: &str = "text/turtle";

/// The statements that `RDF.QUERY` returns are N-Triples, which are Turtle as well.
const OFFERS: Offers = &[(TURTLE, "turtle"), (NTRIPLES, "turtle")];

type Reply = Result<redis::Value, RedisError>;

/// The part of a dataset that a request is about.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Selected {
    Default,
    /// The absolute IRI of a named graph
    Named(String),
}

impl Selected {
    fn from_query(query: &str) -> Result<Self, HttpError> {
        let mut selected = None;
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = form_component(value.as_bytes())?;
            let graph = match form_component(name.as_bytes())?.as_str() {
                "default" if value.is_empty() => Self::Default,
                "default" => return Err(HttpError::bad_request("default takes no value")),
                "graph" => Self::Named(checked(&value)?.to_owned()),
                _ => continue,
            };
            if selected.replace(graph).is_some() {
                return Err(HttpError::bad_request("Select exactly one graph"));
            }
        }
        selected.ok_or_else(|| {
            HttpError::bad_request(
                "Select a graph with ?default or ?graph=<absolute IRI>. \
                 Other ways to identify or create a graph are not supported",
            )
        })
    }

    /// `pattern` in this graph.
    fn scope(&self, pattern: &str) -> String {
        match self {
            Self::Default => format!("{{ {pattern} }}"),
            Self::Named(iri) => format!("{{ GRAPH <{iri}> {{ {pattern} }} }}"),
        }
    }

    fn drop(&self) -> String {
        match self {
            Self::Default => "DROP DEFAULT".into(),
            Self::Named(iri) => format!("DROP SILENT GRAPH <{iri}>"),
        }
    }

    fn not_found() -> HttpError {
        HttpError::new(StatusCode::NOT_FOUND, "The graph does not exist")
    }
}

/// An absolute IRI that can stand between `<` and `>` in a request.
pub(crate) fn checked(iri: &str) -> Result<&str, HttpError> {
    match oxiri::Iri::parse(iri) {
        Ok(_) => Ok(iri),
        Err(error) => Err(HttpError::bad_request(format!(
            "Invalid absolute IRI {iri:?}: {error}"
        ))),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Turtle,
    NTriples,
    RdfXml,
}

impl Format {
    fn of(headers: &HeaderMap) -> Result<Self, HttpError> {
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map_or("", str::trim);
        if content_type.eq_ignore_ascii_case(TURTLE) {
            Ok(Self::Turtle)
        } else if content_type.eq_ignore_ascii_case(NTRIPLES) {
            Ok(Self::NTriples)
        } else if content_type.eq_ignore_ascii_case(RDF_XML) {
            Ok(Self::RdfXml)
        } else {
            Err(HttpError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                format!("Content-Type must be {TURTLE}, {NTRIPLES} or {RDF_XML}"),
            ))
        }
    }
}

/// The statements of an uploaded document, in the syntax that SPARQL shares with N-Triples.
fn statements(document: &[u8], format: Format, base: &str) -> Result<String, HttpError> {
    let text = std::str::from_utf8(document)
        .map_err(|_| HttpError::bad_request("The document must be UTF-8"))?;
    let invalid = |error: &dyn std::fmt::Display| {
        HttpError::bad_request(format!("Invalid RDF document: {error}"))
    };
    let triples: Vec<Triple> = match format {
        Format::Turtle => TurtleParser::with_base(Iri::new_unchecked(base))
            .parse(text)
            .map_err(|error| invalid(&error))?,
        Format::NTriples => NTriplesReader::new()
            .parse_all_str(text)
            .map_err(|error| invalid(&error))?,
        Format::RdfXml => parse_rdfxml(text, Some(base)).map_err(|error| invalid(&error))?,
    };
    for triple in &triples {
        let mut term = Some(triple);
        while let Some(triple) = term {
            if let Subject::Iri(iri) = &triple.subject {
                checked(iri.as_str())?;
            }
            checked(triple.predicate.as_str())?;
            match &triple.object {
                Object::Iri(iri) => {
                    checked(iri.as_str())?;
                }
                Object::Literal(literal) => {
                    checked(literal.datatype().as_str())?;
                }
                Object::BlankNode(_) | Object::Triple(_) => {}
            }
            term = triple.object.as_triple();
        }
    }
    write_ntriples(&triples).map_err(|error| invalid(&error))
}

pub(crate) fn write_error(error: HttpError) -> HttpError {
    if error.status == StatusCode::GATEWAY_TIMEOUT {
        return HttpError::new(error.status, "The write timed out. It can still complete");
    }
    error
}

/// The numbers of statements that `RDF.UPDATE` deleted and inserted, or `None` if the graph key
/// does not exist
fn changes(
    key: &str,
    reply: Result<[i64; 3], RedisError>,
) -> Result<Option<(i64, i64)>, HttpError> {
    match reply {
        Ok([_, deleted, inserted]) => Ok(Some((deleted, inserted))),
        Err(error) if is_missing_key(&error) => Ok(None),
        Err(error) => Err(HttpError::execution(key, "RDF.UPDATE", &error)),
    }
}

/// Whether the reply says that the graph key of the dataset does not exist.
fn is_missing_key(error: &RedisError) -> bool {
    reply_text(error).is_some_and(|reply| {
        reply.contains("Invalid graph operation on empty key")
            || (reply.starts_with("Graph '") && reply.ends_with("' does not exist"))
    })
}

fn is_too_large(error: &RedisError) -> bool {
    reply_text(error).is_some_and(|reply| {
        reply.contains("Query error: CONSTRUCT exceeds")
            || reply.contains("CONSTRUCT response exceeds")
    })
}

impl Endpoint {
    /// The graph key of `dataset`, if `user` can change it.
    pub(crate) fn writable(&self, user: &str, dataset: &str) -> Result<&str, HttpError> {
        let key = self.granted(user, dataset, Grant::Write)?;
        if !self.allow_writes {
            return Err(HttpError::new(
                StatusCode::FORBIDDEN,
                "Writes are disabled on this server",
            ));
        }
        Ok(key)
    }

    pub(crate) async fn handle_graph(
        self: &Arc<Self>,
        peer: IpAddr,
        dataset: &str,
        request: Request,
    ) -> Result<Response, HttpError> {
        let user = self.authenticated(peer, request.headers())?;
        let grant = match *request.method() {
            Method::GET | Method::HEAD => Grant::Read,
            Method::PUT | Method::POST | Method::DELETE => Grant::Write,
            _ => return Err(HttpError::method_not_allowed(METHODS)),
        };
        let key = match grant {
            Grant::Read => self.granted(user, dataset, grant)?,
            Grant::Write => self.writable(user, dataset)?,
        };
        let deadline = Instant::now() + self.query_timeout;
        let (parts, body) = request.into_parts();
        let size = request_size(&parts);
        if size > self.max_request_bytes {
            return Err(HttpError::too_large());
        }
        let graph = Selected::from_query(parts.uri.query().unwrap_or(""))?;
        let is_upload = matches!(parts.method, Method::PUT | Method::POST);
        let format = is_upload.then(|| Format::of(&parts.headers)).transpose()?;

        let Some(format) = format else {
            // This does not wait for the body, so it needs no permit for an upload.
            if !body.is_end_stream() {
                return Err(HttpError::bad_request(format!(
                    "{} requests must not have a body",
                    parts.method
                )));
            }
            let permit = self.query_permit()?;
            return if parts.method == Method::DELETE {
                self.delete(key, &graph, permit, deadline).await
            } else {
                self.fetch(key, &graph, &parts, permit, deadline).await
            };
        };

        let upload = self.upload_permit()?;
        let limit = self.max_request_bytes - size;
        let document = tokio::time::timeout_at(deadline, to_bytes(body, limit))
            .await
            .map_err(|_| HttpError::body_timed_out())?
            .map_err(body_error)?;
        drop(upload);
        let permit = self.query_permit()?;
        let base = match &graph {
            Selected::Named(iri) => iri.clone(),
            Selected::Default => format!("{}?default", self.dataset_url(dataset, "data")),
        };
        let (statements, permit) = within(permit, deadline, move || {
            statements(&document, format, &base)
        })
        .await?;
        if parts.method == Method::PUT {
            self.replace(key, &graph, &statements, permit, deadline)
                .await
        } else {
            self.merge(key, &graph, &statements, permit, deadline).await
        }
    }

    async fn fetch(
        self: &Arc<Self>,
        key: &str,
        graph: &Selected,
        parts: &Parts,
        permit: OwnedSemaphorePermit,
        deadline: Instant,
    ) -> Result<Response, HttpError> {
        let (media_type, format) = negotiate(&parts.headers, OFFERS)
            .ok_or_else(|| HttpError::not_acceptable("graph", OFFERS))?;
        let query = format!("CONSTRUCT {{ ?s ?p ?o }} WHERE {}", graph.scope("?s ?p ?o"));
        let (result, permit) = self
            .command(
                "RDF.QUERY",
                key,
                &query,
                &["FORMAT", format],
                permit,
                deadline,
            )
            .await?;
        let body: String = result.map_err(|error| {
            if is_missing_key(&error) {
                Selected::not_found()
            } else if is_too_large(&error) {
                HttpError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "The graph is too large to return at once. Use the query endpoint for parts",
                )
            } else {
                HttpError::execution(key, "RDF.QUERY", &error)
            }
        })?;
        // A named graph exists only as long as it has statements.
        if body.is_empty() && *graph != Selected::Default {
            return Err(Selected::not_found());
        }
        Ok(crate::result_response(media_type, body, permit))
    }

    /// Run an update. Returns the numbers of statements deleted and inserted, or `None` if the
    /// graph key does not exist.
    async fn update(
        self: &Arc<Self>,
        key: &str,
        update: &str,
        options: &'static [&'static str],
        permit: OwnedSemaphorePermit,
        deadline: Instant,
    ) -> Result<Option<(i64, i64)>, HttpError> {
        let (result, _permit) = self
            .command("RDF.UPDATE", key, update, options, permit, deadline)
            .await
            .map_err(write_error)?;
        changes(key, result)
    }

    /// Run an update like [`Self::update`], and also return whether the graph existed before. No
    /// other client can change that between the two.
    async fn update_and_check(
        self: &Arc<Self>,
        key: &str,
        graph: &Selected,
        update: &str,
        options: &'static [&'static str],
        permit: OwnedSemaphorePermit,
        deadline: Instant,
    ) -> Result<(bool, Option<(i64, i64)>), HttpError> {
        let mut command = redis::cmd("RDF.UPDATE");
        command.arg(key).arg(update).arg(options);
        let is_default = *graph == Selected::Default;
        let mut check = redis::cmd(if is_default { "EXISTS" } else { "RDF.QUERY" });
        check.arg(key);
        if !is_default {
            let ask = format!("ASK {}", graph.scope("?s ?p ?o"));
            check.arg(ask).arg(&["FORMAT", "csv"]);
        }
        let send = move |mut connection: MultiplexedConnection, _| async move {
            // Without a transaction, the update would run alone. So this waits for the reply.
            let late = || RedisError::from(std::io::Error::from(std::io::ErrorKind::TimedOut));
            let multi = redis::cmd("MULTI");
            tokio::time::timeout_at(deadline, multi.exec_async(&mut connection))
                .await
                .map_err(|_| late())??;
            // The client has its answer at the deadline, so nothing may start after it.
            let remaining = deadline.saturating_duration_since(Instant::now());
            let timeout_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
            if timeout_ms == 0 {
                return Err(late());
            }
            connection.set_response_timeout(remaining + RESPONSE_GRACE);
            command.arg("TIMEOUT").arg(timeout_ms);
            if !is_default {
                check.arg("TIMEOUT").arg(timeout_ms);
            }
            let [.., results] = redis::pipe()
                .ignore_errors()
                .add_command(check)
                .add_command(command)
                .cmd("EXEC")
                .query_async::<[Reply; 3]>(&mut connection)
                .await?;
            Ok(redis::from_redis_value::<[Reply; 2]>(results?)?)
        };
        // If `EXEC` fails, the connection stays in the transaction. No other request must use it.
        let is_reusable = false;
        let (results, _permit) = self
            .send("RDF.UPDATE", key, is_reusable, send, permit, deadline)
            .await
            .map_err(write_error)?;
        let [check, update] =
            results.map_err(|error| HttpError::execution(key, "RDF.UPDATE", &error))?;
        let update = update.and_then(|reply| Ok(redis::from_redis_value(reply)?));
        let changed = changes(key, update)?;
        let answer = check.and_then(|reply| Ok(redis::from_redis_value::<String>(reply)?));
        let existed = match answer {
            Ok(answer) if is_default => answer == "1",
            Ok(answer) => answer.contains("true"),
            Err(error) if is_missing_key(&error) => false,
            Err(error) => {
                eprintln!("RDF.QUERY on graph {key} failed: {error}");
                return Err(HttpError::new(
                    StatusCode::BAD_GATEWAY,
                    "The write completed, but it is not known whether the graph is new",
                ));
            }
        };
        Ok((existed, changed))
    }

    async fn replace(
        self: &Arc<Self>,
        key: &str,
        graph: &Selected,
        statements: &str,
        permit: OwnedSemaphorePermit,
        deadline: Instant,
    ) -> Result<Response, HttpError> {
        let update = format!("{} ; INSERT DATA {}", graph.drop(), graph.scope(statements));
        let is_new = if *graph == Selected::Default {
            let options = &["ATOMIC", "CREATE"];
            let (existed, _) = self
                .update_and_check(key, graph, &update, options, permit, deadline)
                .await?;
            !existed
        } else {
            // The update tells whether the graph had statements.
            let changed = self
                .update(key, &update, &["ATOMIC"], permit, deadline)
                .await?;
            matches!(changed, Some((0, inserted)) if inserted > 0)
        };
        Ok(written(is_new))
    }

    async fn merge(
        self: &Arc<Self>,
        key: &str,
        graph: &Selected,
        statements: &str,
        permit: OwnedSemaphorePermit,
        deadline: Instant,
    ) -> Result<Response, HttpError> {
        let update = format!("INSERT DATA {}", graph.scope(statements));
        let is_default = *graph == Selected::Default;
        let options: &[_] = if is_default { &["CREATE"] } else { &[] };
        let (existed, changed) = self
            .update_and_check(key, graph, &update, options, permit, deadline)
            .await?;
        let is_new = is_default || changed.is_some_and(|(_, inserted)| inserted > 0);
        Ok(written(is_new && !existed))
    }

    async fn delete(
        self: &Arc<Self>,
        key: &str,
        graph: &Selected,
        permit: OwnedSemaphorePermit,
        deadline: Instant,
    ) -> Result<Response, HttpError> {
        match self
            .update(key, &graph.drop(), &[], permit, deadline)
            .await?
        {
            None => Err(Selected::not_found()),
            Some((0, _)) if *graph != Selected::Default => Err(Selected::not_found()),
            _ => Ok(written(false)),
        }
    }
}

fn written(created: bool) -> Response {
    if created {
        StatusCode::CREATED.into_response()
    } else {
        StatusCode::NO_CONTENT.into_response()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_request_selects_exactly_one_graph() {
        let named = Selected::Named("http://e.org/g?a=1&b".into());
        for (query, expected) in [
            ("default", Selected::Default),
            ("default=&other=1", Selected::Default),
            ("graph=http%3A%2F%2Fe.org%2Fg%3Fa%3D1%26b", named),
        ] {
            assert_eq!(Selected::from_query(query).unwrap(), expected, "{query}");
        }
        for query in [
            "",
            "other=1",
            "default=1",
            "default&default",
            "default&graph=urn:g",
            "graph=urn:g&graph=urn:g",
            "graph=",
            "graph=relative",
            "graph=urn:g%3E%20%7B%7D",
            "graph=urn:g%0A",
            "graph=urn:g%5Cu003E",
            "graph=%FF",
        ] {
            let error = Selected::from_query(query).unwrap_err();
            assert_eq!(error.status, StatusCode::BAD_REQUEST, "{query}");
        }
    }

    #[test]
    fn documents_become_statements_of_an_update() {
        let turtle = br#"<a> <#p> "x\"\n\\"@en, 1 , <> ."#;
        assert_eq!(
            statements(turtle, Format::Turtle, "http://e.org/g").unwrap(),
            "<http://e.org/a> <http://e.org/g#p> \"x\\\"\\n\\\\\"@en .\n\
             <http://e.org/a> <http://e.org/g#p> \
             \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n\
             <http://e.org/a> <http://e.org/g#p> <http://e.org/g> .\n"
        );
        assert_eq!(statements(b"", Format::Turtle, "urn:g").unwrap(), "");
        for (document, format) in [
            (&b"<urn:a> <urn:b>"[..], Format::Turtle),
            (b"<urn:a> <urn:b> \"\xFF\" .", Format::Turtle),
            (b"@prefix e: <urn:e:> .", Format::NTriples),
            // An IRI cannot end early and add its own text to the update.
            (b"<urn:a\\u003E> <urn:b> <urn:c> .", Format::NTriples),
            (b"<urn:a> <urn:b\\u003E> <urn:c> .", Format::NTriples),
            (b"<urn:a> <urn:b> <urn:c\\u003E> .", Format::NTriples),
            (b"<urn:a> <urn:b> \"1\"^^<urn:c\\u003E> .", Format::NTriples),
        ] {
            let error = statements(document, format, "urn:g").unwrap_err();
            let document = String::from_utf8_lossy(document);
            assert_eq!(error.status, StatusCode::BAD_REQUEST, "{document}");
        }
    }

    #[test]
    fn labels_of_rdf_xml_are_valid_in_an_update() {
        let document = br#"<r:RDF xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:u="urn:">
            <r:Description r:nodeID="b."><u:p r:nodeID="b"/><u:q r:nodeID="b."/></r:Description></r:RDF>"#;
        let statements = statements(document, Format::RdfXml, "urn:g").unwrap();
        let update = format!("INSERT DATA {{ {statements} }}");
        falkorsemantic_parser::SparqlParser::new()
            .parse_update(&update)
            .unwrap();
        let terms: Vec<_> = statements.split_whitespace().collect();
        let [first, _, plain, _, second, _, third, _] = terms[..] else {
            panic!("{statements}");
        };
        assert_eq!((first, first), (second, third));
        assert_ne!(first, plain);
    }

    #[test]
    fn a_write_without_an_answer_can_still_complete() {
        let error = write_error(HttpError::timed_out());
        assert_eq!(error.status, StatusCode::GATEWAY_TIMEOUT);
        assert!(error.message.contains("can still complete"));
        let error = write_error(HttpError::too_large());
        assert_eq!(error.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(!error.message.contains("can still complete"));
    }

    /// Run a write on a server that answers `MULTI` after `delay` and then no more. Returns what the
    /// server got after `MULTI`, and how long the write kept its permit.
    async fn write_with_slow_multi(delay: Duration, timeout: Duration) -> (String, Duration) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = Vec::new();
            loop {
                let read = stream.read_buf(&mut buffer).await.unwrap();
                assert!(read > 0, "the client left before MULTI");
                let mut is_multi = false;
                while let Some((command, used)) = crate::tests::resp_command(&buffer) {
                    buffer.drain(..used);
                    is_multi = command[0] == b"MULTI";
                    if !is_multi {
                        stream.write_all(b"+OK\r\n").await.unwrap();
                    }
                }
                if is_multi {
                    break;
                }
            }
            tokio::time::sleep(delay).await;
            // The client can have closed the connection.
            let _ = stream.write_all(b"+OK\r\n").await;
            let _ = stream.read_to_end(&mut buffer).await;
            String::from_utf8_lossy(&buffer).into_owned()
        });
        let endpoint = crate::tests::fake_endpoint(url, 1000);
        let permit = endpoint.query_permit().unwrap();
        let start = Instant::now();
        let deadline = start + timeout;
        let options = &["CREATE"];
        let error = endpoint
            .update_and_check(
                "graph-one",
                &Selected::Default,
                "INSERT DATA {}",
                options,
                permit,
                deadline,
            )
            .await
            .unwrap_err();
        assert_eq!(error.status, StatusCode::GATEWAY_TIMEOUT);
        while endpoint.query_permit().is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let held = start.elapsed();
        (server.await.unwrap(), held)
    }

    #[tokio::test]
    async fn a_write_does_not_start_after_the_deadline() {
        let (delay, timeout) = (Duration::from_millis(600), Duration::from_millis(300));
        let (commands, held) = write_with_slow_multi(delay, timeout).await;
        assert_eq!(commands, "");
        assert!(held < delay, "{held:?}");
    }

    #[tokio::test]
    async fn the_time_for_multi_counts_for_the_write() {
        let (delay, timeout) = (Duration::from_millis(500), Duration::from_millis(1000));
        let (commands, held) = write_with_slow_multi(delay, timeout).await;
        let mut arguments = commands.lines().skip_while(|line| *line != "TIMEOUT");
        let milliseconds: u64 = arguments.nth(2).unwrap().parse().unwrap();
        assert!(milliseconds <= 500, "{milliseconds}");
        let most = timeout + RESPONSE_GRACE + Duration::from_millis(300);
        assert!(held < most, "{held:?}");
    }

    #[test]
    fn a_long_prefix_cannot_be_repeated_often() {
        let document = format!(
            "@prefix e: <urn:{}> . {}",
            "x".repeat(64 * 1024),
            "e:a e:b e:c . ".repeat(4_000)
        );
        let error = statements(document.as_bytes(), Format::Turtle, "urn:g").unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
    }
}
