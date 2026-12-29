//! The SPARQL endpoints and documents that the server under test can get from other servers.
//!
//! The server gets this as its HTTP proxy, so a case answers for any `http` IRI and no request
//! leaves the machine.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

/// The IRIs that the server must allow. The first ones are those of the W3C tests.
pub const ALLOWED: &str = "http://example.org/sparql http://example1.org/sparql \
                           http://example2.org/sparql http://invalid.endpoint.org/sparql \
                           https://example.org/sparql";

/// The IRIs of documents that the server must allow. It keeps contexts, so each case has its own.
pub const DOCUMENTS: &str = "http://example.org/data http://example.org/data.nt \
                             http://example.org/moved http://example.org/loop \
                             http://example.org/astray http://example.org/context/insert http://example.org/context/many http://example.org/context/busy \
                             http://example.org/context/bulk http://example.org/context/load \
                             http://example.org/context/page http://example.org/context/linked \
                             http://example.org/context/gone http://example.org/context/user \
                             http://example.org/context/slow http://example.org/context/old \
                             http://example.org/v2/context http://example.org/v2/child";

/// A request to an endpoint.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub endpoint: String,
    /// The value of `query` in the form
    pub query: String,
    /// The lines of the header, in lower case
    pub headers: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Response {
    /// Such as `200 OK`
    pub status: String,
    /// Header lines besides the length
    pub headers: Vec<String>,
    pub body: String,
}

impl Response {
    #[must_use]
    pub fn ok(body: impl Into<String>) -> Self {
        Self {
            status: "200 OK".into(),
            headers: vec!["Content-Type: application/sparql-results+json".into()],
            body: body.into(),
        }
    }

    /// A document of a media type.
    #[must_use]
    pub fn document(media_type: &str, body: impl Into<String>) -> Self {
        Self {
            status: "200 OK".into(),
            headers: vec![format!("Content-Type: {media_type}")],
            body: body.into(),
        }
    }

    #[must_use]
    pub fn redirect(status: &str, target: &str) -> Self {
        Self {
            headers: vec![format!("Location: {target}")],
            ..Self::status(status)
        }
    }

    #[must_use]
    pub fn status(status: &str) -> Self {
        Self {
            status: status.into(),
            headers: Vec::new(),
            body: String::new(),
        }
    }
}

type Handler = Arc<dyn Fn(&Request) -> Response + Send + Sync>;

/// The proxy that answers for all endpoints.
pub struct Endpoints {
    address: String,
    handler: Arc<Mutex<Handler>>,
}

impl Endpoints {
    /// Listen on an address that the server can reach.
    pub fn start(address: &str) -> Result<Self, String> {
        let error = |e: io::Error| format!("cannot listen for SERVICE on {address}: {e}");
        let listener = TcpListener::bind(address).map_err(error)?;
        let endpoints = Self {
            address: listener.local_addr().map_err(error)?.to_string(),
            handler: Arc::new(Mutex::new(Arc::new(no_endpoint))),
        };
        let handler = Arc::clone(&endpoints.handler);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let handler = Arc::clone(&handler.lock().unwrap_or_else(PoisonError::into_inner));
                thread::spawn(move || {
                    if let Err(error) = answer(&stream, &*handler) {
                        // The server closes the connection when a query ends early.
                        eprintln!("SERVICE request: {error}");
                    }
                });
            }
        });
        Ok(endpoints)
    }

    #[must_use]
    pub fn address(&self) -> &str {
        &self.address
    }

    pub fn set(&self, handler: impl Fn(&Request) -> Response + Send + Sync + 'static) {
        *self.handler.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(handler);
    }

    /// Fail each request, as for a host that does not exist.
    pub fn reset(&self) {
        self.set(no_endpoint);
    }
}

fn no_endpoint(_: &Request) -> Response {
    Response::status("502 Bad Gateway")
}

fn answer(stream: &TcpStream, handler: &dyn Fn(&Request) -> Response) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut start = line.split_whitespace().map(str::to_owned);
    let method = start.next().unwrap_or_default();
    let endpoint = start.next().unwrap_or_default();
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim_end().is_empty() {
            break;
        }
        headers.push(line.trim_end().to_lowercase());
    }
    let length = headers
        .iter()
        .find_map(|header| header.strip_prefix("content-length:")?.trim().parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let query = url::form_urlencoded::parse(&body)
        .find(|(name, _)| name == "query")
        .map(|(_, query)| query.into_owned())
        .unwrap_or_default();
    let response = handler(&Request {
        method,
        endpoint,
        query,
        headers,
    });
    let mut stream = stream;
    write!(stream, "HTTP/1.1 {}\r\n", response.status)?;
    for header in response.headers {
        write!(stream, "{header}\r\n")?;
    }
    let length = response.body.len();
    write!(
        stream,
        "Content-Length: {length}\r\nConnection: close\r\n\r\n{}",
        response.body
    )
}
