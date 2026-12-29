//! Documents that the server gets from other servers, for `LOAD` and JSON-LD contexts
//!
//! The server only contacts the IRIs that the operator allows, also after a redirect. A download
//! must run in a thread without the server's lock, see [`super::service::run_in_background`].

use std::time::{Duration, Instant};

use oxiri::{Iri, IriRef};

use super::service::{agent, is_allowed, read_body, Failure};

/// The environment variable with the IRIs of the allowed documents, separated by white space
pub(super) const DOCUMENTS_ENV: &str = "RDF_REMOTE_DOCUMENTS";

/// Maximum size of all documents for one command
const MAX_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;

/// Maximum number of requests for one document
const MAX_REQUESTS: usize = 6;

const JSON_LD: &str = "application/ld+json";

/// What a document is for, which decides the format to ask for
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Data,
    Context,
}

impl Purpose {
    const fn accept(self) -> &'static str {
        match self {
            Self::Data => {
                "text/turtle, application/n-triples, application/n-quads, application/trig, \
                 application/ld+json, application/rdf+xml, text/n3;q=0.8, \
                 application/xhtml+xml;q=0.5, text/html;q=0.5, */*;q=0.1"
            }
            Self::Context => "application/ld+json, application/json;q=0.9",
        }
    }
}

#[derive(Debug)]
pub(super) struct Document {
    /// Where the document is after all redirects
    pub iri: String,
    /// In lower case and without parameters, or empty
    pub media_type: String,
    pub text: String,
}

/// The IRIs that the server may contact
pub(super) struct Allowed(String);

impl Allowed {
    pub fn from_env() -> Self {
        Self(std::env::var(DOCUMENTS_ENV).unwrap_or_default())
    }

    pub fn has(&self, iri: &str) -> bool {
        is_allowed(&self.0, iri)
    }

    pub fn check(&self, iri: &str) -> Result<(), String> {
        if self.has(iri) {
            Ok(())
        } else {
            Err(format!(
                "<{iri}> is not allowed. {DOCUMENTS_ENV} must have this exact IRI"
            ))
        }
    }
}

/// The downloads of one command, which share the limits for time and size
pub(super) struct Downloads {
    allowed: Allowed,
    agent: ureq::Agent,
    deadline: Option<Instant>,
    free_bytes: usize,
    timed_out: bool,
}

impl Downloads {
    pub fn new(timeout: Option<Duration>) -> Self {
        Self {
            allowed: Allowed::from_env(),
            agent: agent(),
            deadline: timeout.and_then(|timeout| Instant::now().checked_add(timeout)),
            free_bytes: MAX_DOCUMENT_BYTES,
            timed_out: false,
        }
    }

    /// Whether a download took too long
    pub const fn timed_out(&self) -> bool {
        self.timed_out
    }

    pub fn get(&mut self, iri: &str, purpose: Purpose) -> Result<Document, Failure> {
        let result = self.follow(iri, purpose);
        self.timed_out |= matches!(result, Err(Failure::Timeout));
        result
    }

    fn follow(&mut self, iri: &str, purpose: Purpose) -> Result<Document, Failure> {
        let mut iri = iri.to_owned();
        for _ in 0..MAX_REQUESTS {
            self.allowed.check(&iri).map_err(Failure::Other)?;
            let timeout = self
                .deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if timeout == Some(Duration::ZERO) {
                return Err(Failure::Timeout);
            }
            let response = self
                .agent
                .get(&iri)
                .config()
                .timeout_global(timeout)
                .build()
                .header("Accept", purpose.accept())
                .call()?;
            let header = |name: &str| {
                let value = response.headers().get(name);
                value.and_then(|value| value.to_str().ok())
            };
            let media_type = header("Content-Type").map(media_type).unwrap_or_default();
            let status = response.status().as_u16();
            let next = match status {
                200 if purpose == Purpose::Context && !is_json(&media_type) => {
                    let links = response.headers().get_all("Link").iter();
                    links
                        .filter_map(|link| link.to_str().ok())
                        .find_map(json_ld_alternate)
                }
                200 => None,
                301 | 302 | 303 | 307 | 308 => Some(header("Location").ok_or_else(|| {
                    Failure::Other(format!("the status is {status}, without a Location"))
                })?),
                _ => return Err(Failure::Other(format!("the status is {status}"))),
            };
            if let Some(next) = next {
                iri = resolve(&iri, next).map_err(Failure::Other)?;
                continue;
            }
            let body = read_body(response, &mut self.free_bytes, MAX_DOCUMENT_BYTES)?;
            let text = String::from_utf8(body)
                .map_err(|_| Failure::Other("the document is not in UTF-8".into()))?;
            return Ok(Document {
                iri,
                media_type,
                text,
            });
        }
        Err(Failure::Other(format!(
            "more than {MAX_REQUESTS} requests are needed"
        )))
    }
}

fn resolve(base: &str, reference: &str) -> Result<String, String> {
    Iri::parse(base)
        .and_then(|base| base.resolve(&IriRef::parse(reference)?))
        .map(Iri::into_inner)
        .map_err(|error| format!("the redirect to an invalid IRI: {error}"))
}

fn media_type(header: &str) -> String {
    let end = header.find(';').unwrap_or(header.len());
    header[..end].trim().to_ascii_lowercase()
}

fn is_json(media_type: &str) -> bool {
    media_type == "application/json" || media_type.ends_with("+json")
}

/// The target of the link to a JSON-LD version of a page in a `Link` header. For example,
/// `https://schema.org/` is a page in HTML with such a link.
fn json_ld_alternate(header: &str) -> Option<&str> {
    let mut rest = header;
    loop {
        let (_, link) = rest.split_once('<')?;
        let (target, parameters) = link.split_once('>')?;
        let (parameters, next) = split_unquoted(parameters, ',');
        let has = |name: &str, wanted: &str| {
            let mut left = parameters;
            std::iter::from_fn(|| {
                let (parameter, next) = split_unquoted(left, ';');
                left = next;
                (!parameter.is_empty() || !next.is_empty()).then_some(parameter)
            })
            .any(|parameter| {
                parameter.split_once('=').is_some_and(|(key, value)| {
                    key.trim().eq_ignore_ascii_case(name)
                        && value
                            .trim()
                            .trim_matches('"')
                            .split_ascii_whitespace()
                            .any(|value| value.eq_ignore_ascii_case(wanted))
                })
            })
        };
        if has("rel", "alternate") && has("type", JSON_LD) {
            return Some(target);
        }
        rest = next;
    }
}

/// The text before and after the first `separator` that is not in a quoted string
fn split_unquoted(text: &str, separator: char) -> (&str, &str) {
    let (mut quoted, mut escaped) = (false, false);
    for (index, c) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if quoted && c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        } else if c == separator && !quoted {
            return (&text[..index], &text[index + c.len_utf8()..]);
        }
    }
    (text, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_links_to_json_ld() {
        for (header, target) in [
            (
                r#"</docs/c.jsonld>; rel="alternate"; type="application/ld+json""#,
                Some("/docs/c.jsonld"),
            ),
            (
                r#"<a>; rel=next; title="x, <y>", <b,c>; TYPE=application/ld+json; rel="x Alternate""#,
                Some("b,c"),
            ),
            (
                r#"<a>; title="say \"hi"; rel=next, <b>; rel=alternate; type="application/ld+json""#,
                Some("b"),
            ),
            (
                r#"<a>; title="; rel=alternate; type=application/ld+json""#,
                None,
            ),
            (r#"<a>; rel="alternate"; type="text/turtle""#, None),
            (
                r#"<a>; rel="alternate", <b>; type="application/ld+json""#,
                None,
            ),
            ("<a", None),
            ("", None),
        ] {
            assert_eq!(json_ld_alternate(header), target, "{header}");
        }
    }

    #[test]
    fn test_media_types() {
        assert_eq!(media_type(" Text/Turtle ; charset=utf-8"), "text/turtle");
        assert!(is_json("application/ld+json") && is_json("application/json"));
        assert!(!is_json("text/html"));
    }

    #[test]
    fn test_redirects_are_resolved() {
        for (reference, iri) in [
            ("/c", "http://e.org/c"),
            ("../c", "http://e.org/c"),
            ("//f.org/c", "http://f.org/c"),
            ("https://f.org/c", "https://f.org/c"),
        ] {
            assert_eq!(resolve("http://e.org/a/b", reference).unwrap(), iri);
        }
        assert!(resolve("http://e.org/a", "http://[").is_err());
    }
}
