//! Common Parser Infrastructure
//!
//! Shared types, traits, and utilities for all RDF parsers.
//! This module reduces code duplication across parser implementations.

use std::borrow::Cow;
use std::cell::Cell;

use oxrdf::{NamedOrBlankNode, Term};

use crate::base::{count_declarations, longest_base, longest_prefix};
use crate::rdf::{
    language_tag_of, BlankNode, GraphName, Iri, Literal, Object, Quad, Subject, Triple,
    MAX_TERM_DEPTH,
};
use crate::ParserError;

/// Error information with location details
///
/// Used by all parsers to provide consistent error reporting
/// with optional line and column information.
#[derive(Debug, Clone)]
pub struct ParseErrorInfo {
    /// The error message
    pub message: String,
    /// Line number where the error occurred (1-indexed)
    pub line: Option<u64>,
    /// Column number where the error occurred (1-indexed)
    pub column: Option<u64>,
}

impl ParseErrorInfo {
    /// Create a new parse error with just a message
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            line: None,
            column: None,
        }
    }

    /// Create a parse error with line information
    pub fn with_line(message: impl Into<String>, line: u64) -> Self {
        Self {
            message: message.into(),
            line: Some(line),
            column: None,
        }
    }

    /// Create a parse error with full location information
    pub fn with_location(message: impl Into<String>, line: u64, column: u64) -> Self {
        Self {
            message: message.into(),
            line: Some(line),
            column: Some(column),
        }
    }
}

impl std::fmt::Display for ParseErrorInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.line, self.column) {
            (Some(line), Some(col)) => {
                write!(f, "{}:{}: {}", line, col, self.message)
            }
            (Some(line), None) => {
                write!(f, "line {}: {}", line, self.message)
            }
            _ => write!(f, "{}", self.message),
        }
    }
}

impl std::error::Error for ParseErrorInfo {}

impl From<ParserError> for ParseErrorInfo {
    fn from(e: ParserError) -> Self {
        Self::new(e.to_string())
    }
}

/// Result type for parsing a single triple
pub type ParseTripleResult = std::result::Result<Triple, ParseErrorInfo>;

/// Result type for parsing a single quad
pub type ParseQuadResult = std::result::Result<Quad, ParseErrorInfo>;

/// Configuration for RDF parsers
#[derive(Debug, Clone, Default)]
pub struct ParserConfig {
    /// Prefix for blank node identifiers (for scoping across documents)
    pub blank_node_prefix: Option<String>,
    /// Base IRI for resolving relative references
    pub base_iri: Option<String>,
}

impl ParserConfig {
    /// Create a new parser configuration
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set blank node prefix
    pub fn with_blank_node_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.blank_node_prefix = Some(prefix.into());
        self
    }

    /// Set base IRI
    pub fn with_base_iri(mut self, base: impl Into<String>) -> Self {
        self.base_iri = Some(base.into());
        self
    }
}

/// The end of the error for a document whose terms are too large
pub const EXPANSION_ADVICE: &str = "Use shorter prefixes and base IRIs";

/// How many times the size of its document the terms can have, plus 16 MiB. Names such as `a:b`
/// usually expand to 10 to 40 times their size.
const MAX_EXPANSION: usize = 200;

/// Limits for the statements of a document that apply while it is parsed
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentLimits {
    /// The size of all terms
    pub term_bytes: usize,
    /// The number of statements
    pub statements: usize,
}

thread_local! {
    static LIMITS: Cell<Option<DocumentLimits>> = const { Cell::new(None) };
    static IS_LIMIT_REACHED: Cell<bool> = const { Cell::new(false) };
}

/// Also returns whether a document in `parse` reached a limit, even if `parse` ignored the error to
/// try another format.
pub fn check_limits<R>(parse: impl FnOnce() -> R) -> (R, bool) {
    let before = IS_LIMIT_REACHED.replace(false);
    let result = parse();
    (result, IS_LIMIT_REACHED.replace(before))
}

/// Remember for [`check_limits`] that a document reached a limit.
pub(super) fn reach_limit() {
    IS_LIMIT_REACHED.set(true);
}

/// Parse documents with these limits, besides those that depend on the size of a document. RDFa
/// only uses the one for bytes, and counts the work for them too.
pub fn with_limits<R>(limits: DocumentLimits, parse: impl FnOnce() -> R) -> R {
    with_current_limits(Some(limits), parse)
}

pub(super) fn current_limits() -> Option<DocumentLimits> {
    LIMITS.get()
}

pub(super) fn with_current_limits<R>(
    limits: Option<DocumentLimits>,
    parse: impl FnOnce() -> R,
) -> R {
    struct Restore(Option<DocumentLimits>);
    impl Drop for Restore {
        fn drop(&mut self) {
            LIMITS.set(self.0);
        }
    }
    let _restore = Restore(LIMITS.replace(limits));
    parse()
}

/// The most bytes that the terms of the document `input` can have. A caller that finds more must
/// call [`reach_limit`]. An estimate that
/// saturates is always more.
pub(super) fn expansion_limit(input: &str) -> usize {
    let limit = input
        .len()
        .saturating_mul(MAX_EXPANSION)
        .saturating_add(16 * 1024 * 1024)
        .min(usize::MAX - 1);
    current_limits().map_or(limit, |limits| limit.min(limits.term_bytes))
}

/// Converts the terms of `oxttl` to our types, with labels for blank nodes from a function.
pub(super) struct Converter<F> {
    blank_node: F,
    /// The bytes that further terms can have. Each use of a prefix, a base IRI or a subject
    /// repeats its text, so a short document could otherwise use any amount of memory.
    budget: Cell<usize>,
    /// The limit that `budget` started with
    limit: usize,
    /// The number of further statements
    statements: Cell<usize>,
}

impl<F: Fn(&str) -> BlankNode> Converter<F> {
    /// A converter for the terms of `input`.
    pub fn new(input: &str, blank_node: F) -> Self {
        let limit = expansion_limit(input);
        Self {
            blank_node,
            budget: Cell::new(limit),
            limit,
            statements: Cell::new(current_limits().map_or(usize::MAX, |limits| limits.statements)),
        }
    }

    /// A converter for a document with prefixes, each of which can have a copy of the base IRI.
    pub fn with_prefixes(
        input: &str,
        base_iri: Option<&str>,
        blank_node: F,
    ) -> Result<Self, ParserError> {
        let converter = Self::new(input, blank_node);
        let input = input.as_bytes();
        let base = longest_base(input) + base_iri.map_or(0, str::len);
        converter.spend(base.saturating_mul(count_declarations(input)))?;
        // The predicate of each open `[` or `<<` is kept until its object is complete.
        let brackets =
            count_brackets(input, b"[") + input.windows(2).filter(|pair| pair == b"<<").count();
        converter.spend((base + longest_prefix(input)).saturating_mul(brackets))?;
        Ok(converter)
    }

    /// Count the terms that a parser can keep until each of these characters has its end.
    pub fn spend_brackets(
        &self,
        input: &str,
        base_iri: Option<&str>,
        brackets: &[u8],
    ) -> Result<(), ParserError> {
        let input = input.as_bytes();
        let base = longest_base(input) + base_iri.map_or(0, str::len);
        self.spend((base + longest_prefix(input)).saturating_mul(count_brackets(input, brackets)))
    }

    pub fn spend(&self, bytes: usize) -> Result<(), ParserError> {
        let left = self.budget.get().checked_sub(bytes).ok_or_else(|| {
            reach_limit();
            if current_limits().is_some_and(|limits| limits.term_bytes == self.limit) {
                return ParserError::ParseError(format!(
                    "The terms of the document have more than {} bytes",
                    self.limit
                ));
            }
            ParserError::ParseError(format!(
                "The terms of the document are more than {MAX_EXPANSION} times larger than the \
                 document. {EXPANSION_ADVICE}"
            ))
        })?;
        self.budget.set(left);
        Ok(())
    }

    /// Count a statement for the limit. [`Self::triple`] and [`Self::quad`] do this too.
    pub fn count_statement(&self) -> Result<(), ParserError> {
        let left = self.statements.get().checked_sub(1).ok_or_else(|| {
            reach_limit();
            ParserError::ParseError("The document has too many statements".into())
        })?;
        self.statements.set(left);
        Ok(())
    }

    fn blank_node(&self, label: &str) -> Result<BlankNode, ParserError> {
        let node = (self.blank_node)(label);
        self.spend(node.label().len())?;
        Ok(node)
    }

    pub fn triple(&self, triple: oxrdf::Triple) -> Result<Triple, ParserError> {
        self.count_statement()?;
        self.nested_triple(triple, 0)
    }

    fn nested_triple(&self, triple: oxrdf::Triple, depth: usize) -> Result<Triple, ParserError> {
        if depth > MAX_TERM_DEPTH {
            return Err(too_deep());
        }
        let subject = match &triple.subject {
            NamedOrBlankNode::NamedNode(node) => node.as_str(),
            NamedOrBlankNode::BlankNode(_) => "",
        };
        let object = match &triple.object {
            Term::NamedNode(node) => node.as_str().len(),
            Term::BlankNode(_) | Term::Triple(_) => 0,
            Term::Literal(literal) => {
                literal.value().len()
                    + literal.datatype().as_str().len()
                    + language_tag_of(literal.as_ref()).map_or(0, |tag| tag.len())
            }
        };
        self.spend(subject.len() + triple.predicate.as_str().len() + object)?;
        let subject = match triple.subject {
            NamedOrBlankNode::NamedNode(node) => Subject::Iri(Iri::new(node.into_string())?),
            NamedOrBlankNode::BlankNode(node) => {
                Subject::BlankNode(self.blank_node(node.as_str())?)
            }
        };
        let predicate = Iri::new(triple.predicate.into_string())?;
        let object = match triple.object {
            Term::NamedNode(node) => Object::Iri(Iri::new(node.into_string())?),
            Term::BlankNode(node) => Object::BlankNode(self.blank_node(node.as_str())?),
            Term::Literal(literal) => {
                Object::Literal(if let Some(tag) = language_tag_of(literal.as_ref()) {
                    Literal::with_language(literal.value(), tag)?
                } else if literal.datatype() == oxrdf::vocab::xsd::STRING {
                    Literal::new(literal.value())
                } else {
                    Literal::with_datatype(literal.value(), Iri::new(literal.datatype().as_str())?)
                })
            }
            Term::Triple(inner) => Object::Triple(Box::new(self.nested_triple(*inner, depth + 1)?)),
        };
        Ok(Triple::new(subject, predicate, object))
    }

    pub fn quad(&self, quad: oxrdf::Quad) -> Result<Quad, ParserError> {
        let graph = match quad.graph_name {
            oxrdf::GraphName::DefaultGraph => None,
            oxrdf::GraphName::NamedNode(node) => {
                self.spend(node.as_str().len())?;
                Some(GraphName::Iri(Iri::new(node.into_string())?))
            }
            oxrdf::GraphName::BlankNode(node) => {
                Some(GraphName::BlankNode(self.blank_node(node.as_str())?))
            }
        };
        let triple = oxrdf::Triple::new(quad.subject, quad.predicate, quad.object);
        Ok(Quad::new(self.triple(triple)?, graph))
    }
}

fn too_deep() -> ParserError {
    ParserError::ParseError(format!(
        "Triple terms are nested more than {MAX_TERM_DEPTH} levels deep"
    ))
}

/// How often these characters are in the document, apart from strings, comments, IRIs and `^^`.
/// The result can be too high, but not too low.
fn count_brackets(input: &[u8], brackets: &[u8]) -> usize {
    let count_all = |text: &[u8]| text.iter().filter(|b| brackets.contains(b)).count();
    let mut count = 0;
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        i += match rest[0] {
            // `<=(1)=>` can be an IRI, or an operator of N3 and a list.
            b'<' if rest.starts_with(b"<=") || rest.starts_with(b"<-") => {
                let length = skipped(rest);
                let iri = &rest[..length];
                if iri.iter().any(|b| b"#'\"\\".contains(b)) {
                    // What follows depends on that, so do not skip anything.
                    return count + count_all(rest);
                }
                count += count_all(iri);
                length
            }
            b'^' if rest.starts_with(b"^^") => 2,
            b'<' | b'#' | b'\\' | b'"' | b'\'' => skipped(rest),
            byte => {
                count += usize::from(brackets.contains(&byte));
                1
            }
        };
    }
    count
}

/// Check how deep `<<( … )>>` is nested in Turtle and the formats like it. `oxttl` has no limit, and
/// freeing a very deep term overflows the stack.
pub(super) fn check_term_depth(input: &str) -> Result<(), ParserError> {
    if input.matches("<<(").nth(MAX_TERM_DEPTH).is_none() {
        return Ok(());
    }
    let bytes = input.as_bytes();
    let mut depth = 0_usize;
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        i += match rest[0] {
            b'<' if rest.starts_with(b"<<(") => {
                depth += 1;
                if depth > MAX_TERM_DEPTH + 1 {
                    return Err(too_deep());
                }
                3
            }
            b')' if rest.starts_with(b")>>") => {
                depth = depth.saturating_sub(1);
                3
            }
            _ => skipped(rest),
        };
    }
    Ok(())
}

/// The length of the IRI, comment, escape or string at the start of `rest`, or 1 for other text
fn skipped(rest: &[u8]) -> usize {
    match rest[0] {
        // An IRI, which can contain `#` and quotes
        b'<' => {
            let rest = &rest[1..];
            // An IRI has no `<`, so that a text of them is not searched again and again.
            let end = rest.iter().position(|b| b" \t\r\n<>".contains(b));
            end.filter(|end| rest[*end] == b'>')
                .map_or(1, |end| end + 2)
        }
        b'#' => {
            let end = rest.iter().position(|b| b"\r\n".contains(b));
            end.unwrap_or(rest.len())
        }
        b'\\' => 2,
        quote @ (b'"' | b'\'') => {
            let is_long = rest.starts_with(&[quote; 3]);
            let mark = &[quote; 3][..if is_long { 3 } else { 1 }];
            let mut end = mark.len();
            while end < rest.len() && !rest[end..].starts_with(mark) {
                end += if rest[end] == b'\\' { 2 } else { 1 };
            }
            end + mark.len()
        }
        _ => 1,
    }
}

/// The input in a form that `oxttl` 0.2.6 reads in full. It can lose a part of a name with an
/// escape, such as `ex:a\.`, if the input ends without whitespace after it. These inputs get a
/// space at the end. Others are not copied.
pub(super) fn ending_kept(input: &str) -> Cow<'_, str> {
    // Names can contain other characters that Unicode calls whitespace, such as U+1680.
    let last_word = input.rsplit([' ', '\t', '\r', '\n']).next();
    if last_word.is_some_and(|word| word.contains('\\')) {
        Cow::Owned(format!("{input} "))
    } else {
        Cow::Borrowed(input)
    }
}

/// Labels that start with `prefix`, if there is one.
pub(super) fn prefixed(prefix: Option<&str>) -> impl Fn(&str) -> BlankNode + '_ {
    move |label| {
        BlankNode::new(
            prefix.map_or_else(|| label.to_string(), |prefix| format!("{prefix}_{label}")),
        )
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn test_a_reached_limit_is_known() {
        use crate::formats::{jsonld::parse_jsonld, n3::parse_n3, parse_rdfxml, rdfa::parse_rdfa};
        let turtle = "<urn:s> <urn:p> 1, 2, 3 .";
        let json = r#"{"@id": "urn:s", "urn:p": [1, 2, 3]}"#;
        let html = "<p about='urn:s' property='urn:p'>1</p>";
        // With a small limit, the names of the document are too large before a statement is read.
        let xml = "<r:RDF xmlns:r='http://www.w3.org/1999/02/22-rdf-syntax-ns#' xmlns:e='urn:e:'>\
                   <r:Description r:about='urn:s'><e:p>1</e:p></r:Description></r:RDF>";
        let is_reached = |term_bytes, statements, parse: &dyn Fn() -> bool| {
            let limits = DocumentLimits {
                term_bytes,
                statements,
            };
            let (is_valid, is_reached) = check_limits(|| with_limits(limits, parse));
            assert_eq!(is_valid, !is_reached);
            is_reached
        };
        let n3 = || parse_n3(turtle, None, None).is_ok();
        let jsonld = || {
            let none = |_: &str| -> Result<String, String> { Err("none".into()) };
            parse_jsonld(json, None, None, none).is_ok()
        };
        let rdfa = || parse_rdfa(html, None).is_ok();
        let rdfxml = || parse_rdfxml(xml, None).is_ok();
        for parse in [&n3 as &dyn Fn() -> bool, &jsonld, &rdfa, &rdfxml] {
            assert!(!is_reached(10_000, 3, parse));
            assert!(is_reached(20, 3, parse));
        }
        for parse in [&n3 as &dyn Fn() -> bool, &jsonld] {
            assert!(is_reached(10_000, 2, parse));
        }
        // An error of the data is not a limit.
        assert!(!check_limits(|| parse_n3("<urn:s> .", None, None).is_ok()).1);
        // An inner check does not hide the state of the outer one.
        let (_, is_reached) = check_limits(|| {
            reach_limit();
            check_limits(|| ()).1
        });
        assert!(is_reached);
    }

    #[test]
    fn test_parse_error_info_display() {
        let err = ParseErrorInfo::new("test error");
        assert_eq!(format!("{}", err), "test error");

        let err_line = ParseErrorInfo::with_line("error at line", 42);
        assert_eq!(format!("{}", err_line), "line 42: error at line");

        let err_loc = ParseErrorInfo::with_location("full location", 10, 5);
        assert_eq!(format!("{}", err_loc), "10:5: full location");
    }

    #[test]
    fn test_count_brackets() {
        for (text, count) in [
            ("[ [ (", 2),
            ("'[' \"[\\\"[\" '''[' [''' <a#[> [ # [\n [", 2),
            ("<a'> [ \\' [", 2),
            ("'a'^^<[> ^^ [", 1),
            // These can be IRIs, also in Turtle, or operators.
            ("<=#> [ [", 2),
            ("<-'> [ [", 2),
            ("<='>' [ [", 2),
            ("<=[> '[' [", 2),
            ("<= '[' [", 1),
        ] {
            assert_eq!(count_brackets(text.as_bytes(), b"["), count, "{text}");
        }
    }

    #[test]
    fn test_limits_apply_while_parsing() {
        use crate::formats::{parse_jsonld, parse_nquads, parse_rdfa, parse_rdfxml};
        let limits = |term_bytes, statements| DocumentLimits {
            term_bytes,
            statements,
        };
        let nquads = "<urn:a> <urn:b> <urn:c> .\n<urn:a> <urn:b> <urn:d> <urn:g> .\n";
        let jsonld = r#"{"@id": "urn:a", "urn:b": [1, 2]}"#;
        let rdfxml = r#"<r:RDF xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:u="urn:">
            <r:Description r:about="urn:a"><u:b>1</u:b><u:b>2</u:b></r:Description></r:RDF>"#;
        let parse = |format: usize| match format {
            0 => parse_nquads(nquads).map(|quads| quads.len()),
            // This one parses in another thread.
            1 => parse_jsonld(jsonld, None, None, |_| Err::<String, _>(String::new()))
                .map(|quads| quads.len()),
            _ => parse_rdfxml(rdfxml, None).map(|triples| triples.len()),
        };
        for format in 0..3 {
            assert_eq!(with_limits(limits(10_000, 2), || parse(format)).unwrap(), 2);
            let error = with_limits(limits(10_000, 1), || parse(format)).unwrap_err();
            assert!(error.message.contains("too many statements"), "{error}");
            assert!(with_limits(limits(20, 2), || parse(format)).is_err());
            assert_eq!(parse(format).unwrap(), 2);
        }
        let html = r#"<p about="urn:a" property="urn:b">text</p>"#;
        let rdfa = || parse_rdfa(html, Some("urn:x"));
        assert_eq!(with_limits(limits(10_000, 2), rdfa).unwrap().len(), 1);
        assert!(with_limits(limits(20, 2), rdfa).is_err());
        let error = with_limits(limits(20, 2), || parse(0)).unwrap_err();
        assert!(error.message.contains("more than 20 bytes"), "{error}");
    }

    #[test]
    fn test_parser_config() {
        let config = ParserConfig::new()
            .with_blank_node_prefix("doc1")
            .with_base_iri("http://example.org/");

        assert_eq!(config.blank_node_prefix, Some("doc1".to_string()));
        assert_eq!(config.base_iri, Some("http://example.org/".to_string()));
    }
}
