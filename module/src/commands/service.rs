//! The endpoints of `SERVICE` clauses, and the HTTP client for all requests to other servers
//!
//! These requests must run in a thread without the server's lock, see [`super::scheduling::run_remote`].
//! The server only contacts the endpoints that the operator allows.

use std::io::Read;
use std::time::{Duration, Instant};

use falkorsemantic_parser::results::Term;
use falkorsemantic_parser::sparql::{ServiceCall, ServiceResults, MAX_SERVICES, MAX_SERVICE_CELLS};
use valkey_module::ValkeyError;

use super::rdf_insert::blank_node_scope;

/// The environment variable with the IRIs of the allowed endpoints, separated by white space
const ENDPOINTS_ENV: &str = "RDF_SERVICE_ENDPOINTS";

/// Maximum size of all answers for one query
const MAX_ANSWER_BYTES: usize = 16 * 1024 * 1024;

const RESULTS_JSON: &str = "application/sparql-results+json";

/// Why another server gave no usable answer
pub(super) enum Failure {
    /// The time is over.
    Timeout,
    Other(String),
}

impl From<Failure> for String {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Timeout => "the server did not answer in time".into(),
            Failure::Other(error) => error,
        }
    }
}

/// Whether the server may contact the endpoint of a call.
pub(super) fn check_endpoint(call: &ServiceCall) -> Result<(), String> {
    if call.endpoint.is_empty() {
        return Err("the value of the variable is no IRI".into());
    }
    let allowed = std::env::var(ENDPOINTS_ENV).unwrap_or_default();
    if is_allowed(&allowed, &call.endpoint) {
        Ok(())
    } else {
        Err(format!(
            "SERVICE <{}> is not allowed. {ENDPOINTS_ENV} must have this exact IRI",
            call.endpoint
        ))
    }
}

/// Whether the list has this exact IRI, and it is one for HTTP.
pub(super) fn is_allowed(allowed: &str, endpoint: &str) -> bool {
    allowed.split_whitespace().any(|iri| iri == endpoint)
        && ["http://", "https://"].iter().any(|scheme| {
            endpoint
                .get(..scheme.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
        })
}

/// The HTTP client. It does not follow redirects, because they could lead to any server.
pub(super) fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .user_agent(concat!("FalkorSemantic/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

pub(super) fn too_many_endpoints() -> ValkeyError {
    ValkeyError::String(format!(
        "SERVICE error: a query can ask at most {MAX_SERVICES} endpoints"
    ))
}

/// Asks the endpoints of a query, one after the other. The limits are for all of them together.
pub(super) struct Endpoints {
    agent: ureq::Agent,
    scope: String,
    deadline: Option<Instant>,
    answers: usize,
    /// How many endpoints from variables can still get a request
    free_requests: usize,
    free_bytes: usize,
    free_cells: usize,
}

impl Endpoints {
    /// `fixed` is the number of clauses with an IRI. They keep their part of the requests, so that too many
    /// endpoints in a variable are an error before any of them has work.
    pub fn new(deadline: Option<Instant>, fixed: usize) -> Result<Self, ValkeyError> {
        Ok(Self {
            agent: agent(),
            scope: blank_node_scope().map_err(ValkeyError::String)?,
            deadline,
            answers: 0,
            free_requests: MAX_SERVICES.saturating_sub(fixed),
            free_bytes: MAX_ANSWER_BYTES,
            free_cells: MAX_SERVICE_CELLS,
        })
    }

    /// Ask the endpoint of a clause.
    pub fn ask(&mut self, call: &ServiceCall) -> Result<ServiceResults, ValkeyError> {
        self.answers += 1;
        // Blank nodes of two answers are different, also with the same label.
        let scope = format!("{}s{}", self.scope, self.answers);
        let results = check_endpoint(call)
            .map_err(Failure::Other)
            .and_then(|()| ask(&self.agent, call, self.deadline, &mut self.free_bytes))
            .and_then(|answer| {
                call.read_results(&answer, &scope, &mut self.free_cells)
                    .map_err(Failure::Other)
            });
        let endpoint = &call.endpoint;
        match results {
            Ok(results) => Ok(results),
            Err(_) if call.silent => Ok(call.empty_solution()),
            Err(Failure::Timeout) => Err(ValkeyError::String(format!(
                "TIMEOUT SERVICE <{endpoint}> did not answer in time"
            ))),
            Err(Failure::Other(error)) => Err(ValkeyError::String(format!(
                "SERVICE error: <{endpoint}>: {error}"
            ))),
        }
    }

    /// Ask all endpoints that the variable of a clause has.
    pub fn ask_each(
        &mut self,
        call: &ServiceCall,
        values: &[Term],
    ) -> Result<ServiceResults, ValkeyError> {
        let free = self.free_requests.checked_sub(values.len());
        self.free_requests = free.ok_or_else(too_many_endpoints)?;
        let results = values.iter().map(|value| {
            let call = call.at(value).ok_or(ValkeyError::Str(
                "SERVICE error: an endpoint is a triple term",
            ))?;
            self.ask(&call)
        });
        Ok(call.all_solutions(results.collect::<Result<_, _>>()?))
    }
}

fn ask(
    agent: &ureq::Agent,
    call: &ServiceCall,
    deadline: Option<Instant>,
    free_bytes: &mut usize,
) -> Result<Vec<u8>, Failure> {
    let timeout = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
    if timeout == Some(Duration::ZERO) {
        return Err(Failure::Timeout);
    }
    let response = agent
        .post(&call.endpoint)
        .config()
        .timeout_global(timeout)
        .build()
        .header("Accept", RESULTS_JSON)
        .send_form([("query", &call.query)])?;
    if response.status() != 200 {
        return Err(Failure::Other(format!(
            "the status is {}",
            response.status()
        )));
    }
    read_body(response, free_bytes, MAX_ANSWER_BYTES)
}

/// Read an answer of at most `free_bytes`, which are what is left of `max_bytes`.
pub(super) fn read_body(
    response: ureq::http::Response<ureq::Body>,
    free_bytes: &mut usize,
    max_bytes: usize,
) -> Result<Vec<u8>, Failure> {
    let mut answer = Vec::new();
    let limit = u64::try_from(*free_bytes).unwrap_or(u64::MAX);
    let read = response
        .into_body()
        .into_reader()
        .take(limit.saturating_add(1))
        .read_to_end(&mut answer);
    // An answer that is incomplete or too large counts too.
    let is_too_large = answer.len() > *free_bytes;
    *free_bytes = free_bytes.saturating_sub(answer.len());
    read.map_err(ureq::Error::from)?;
    if is_too_large {
        return Err(Failure::Other(format!(
            "the answers are larger than {max_bytes} bytes"
        )));
    }
    Ok(answer)
}

impl From<ureq::Error> for Failure {
    fn from(error: ureq::Error) -> Self {
        match error {
            ureq::Error::Timeout(_) => Self::Timeout,
            _ => Self::Other(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_exact_endpoints_are_allowed() {
        let allowed = " http://e.org/sparql\nHTTPS://e.org/a?b=c  file:///etc/passwd ";
        for iri in ["http://e.org/sparql", "HTTPS://e.org/a?b=c"] {
            assert!(is_allowed(allowed, iri), "{iri}");
        }
        for iri in [
            "http://e.org/sparql/",
            "http://e.org/sparql?query=x",
            "http://e.org/",
            "https://e.org/sparql",
            "http://e.org@evil.org/sparql",
            "file:///etc/passwd",
            "",
        ] {
            assert!(!is_allowed(allowed, iri), "{iri}");
        }
        assert!(!is_allowed("", "http://e.org/sparql"));
    }
}
