//! Bounds on the depth of a query.
//!
//! The SPARQL parser, the conversion to our AST and the translation to Cypher
//! are recursive, so a deep query would overflow the stack and end the server
//! process. Two properties make a query deep:
//!
//! - Nested brackets and `!` recurse while parsing, so [`scan`] rejects them
//!   from the text, before the parser sees it.
//! - Chains such as `1+1+1` or repeated `OPTIONAL` are parsed in a loop, but
//!   give a tree as deep as the chain is long. [`with_stack_for`] provides the
//!   stack to walk and drop that tree, and [`check_depth`] rejects it.

use spargebra::algebra::{
    AggregateExpression, Expression, GraphPattern, OrderExpression, PropertyPathExpression,
    QueryDataset,
};
use spargebra::Query;

use super::error::{SparqlError, SparqlResult};
use super::text_calls::is_text_function;
use crate::base::{count_word, for_each_after, longest_base, longest_prefix};

/// Maximum nesting of brackets in the text of a query.
const MAX_NESTING: usize = 64;

/// Maximum nesting of `!`. The parser reads the operand of each one twice, so
/// the time to parse a query doubles with every level.
const MAX_NESTED_NOT: usize = 6;

/// Maximum depth of a parsed query, which bounds the length of a chain.
pub const MAX_DEPTH: usize = 256;

/// Maximum number of triple patterns in a query, outside a `CONSTRUCT` template.
/// The memory to run a query grows with the square of this number.
const MAX_STATEMENTS: usize = 1024;

/// Number of chain links that are safe on the stack of any caller.
const INLINE_LINKS: usize = 256;

/// Stack for each chain link. Unrolling a property path needs the most, about
/// 2.5 KiB for each step in a debug build.
const STACK_PER_LINK: usize = 4096;

/// Stack for parsing a query of [`MAX_NESTING`].
const BASE_STACK: usize = 16 * 1024 * 1024;

/// Maximum size of all copies of names with their full IRI, plus [`MAX_EXPANSION`] times the text.
const MAX_NAME_BYTES: usize = 256 * 1024 * 1024;

/// How many times its size the names in a long text can have. Usual names stay far below this.
const MAX_EXPANSION: usize = 200;

/// How many copies of a prefix or base there can be for each token. A member of a list has two
/// statements, so there is one copy for the member and two for the graph, and we can keep the
/// parsed request twice. Two tokens such as `,:a` can have three copies, and `DELETE WHERE` keeps
/// them three times.
const COPIES: usize = 6;

/// Maximum size of all copies of the graphs that a request selects. Each triple pattern becomes a
/// condition with all of them.
const MAX_GRAPH_BYTES: usize = 64 * 1024 * 1024;

/// The size of a copy of an IRI besides its text
const IRI_BYTES: usize = 64;

fn too_deep(what: &str, limit: usize) -> SparqlError {
    SparqlError::parse(format!("Query {what} exceeds the maximum of {limit}"))
}

/// Check the nesting of `query` and return an upper bound on the number of
/// links in its chains.
///
/// `base` is the base IRI that the caller sets.
///
/// Both counts may be too high for unusual queries but are never too low.
pub(super) fn scan(query: &str, base: Option<&str>) -> SparqlResult<usize> {
    let links = scan_text(query.as_bytes())?;
    check_names(query.as_bytes(), base)?;
    if query.contains("\\u") || query.contains("\\U") {
        // The parser may decode escapes first, and they can hide brackets.
        let decoded = decode_escapes(query);
        check_names(decoded.as_bytes(), base)?;
        return Ok(links.max(scan_text(decoded.as_bytes())?));
    }
    Ok(links)
}

/// Check the size of all names of a query with their full IRI. Each name with a prefix and each
/// relative IRI has its own copy of it, and each statement one of its subject and graph, so a short
/// text could otherwise use any amount of memory.
fn check_names(text: &[u8], base: Option<&str>) -> SparqlResult<()> {
    let limit = MAX_NAME_BYTES + MAX_EXPANSION * text.len();
    let base = longest_base(text) + base.map_or(0, str::len);
    let size = size_of_names(text, base);
    if size > limit {
        return Err(SparqlError::parse(format!(
            "Query is too large: its names can have {size} bytes with their full IRI, and at most \
             {limit} are supported for its size. Use shorter IRIs, prefixes and names"
        )));
    }
    Ok(())
}

/// An upper bound on the size of all names of a query with their full IRI.
fn size_of_names(text: &[u8], base: usize) -> usize {
    let prefix = longest_prefix(text);
    // The longest names after `GRAPH` or `WITH`, and in the current statement.
    let (mut graph, mut statement) = (0, 0);
    // The number of tokens. A statement needs at least two tokens for three names, as in the list
    // `, e:a` where the subject and the predicate are repeated, or one for two, as in `1 1`.
    let (mut tokens, mut statement_tokens) = (0_usize, 0_usize);
    // The size of the names of the statements before, without their prefixes.
    let mut size = 0_usize;
    // Whether it is unclear where IRIs, comments and strings end.
    let mut unclear = false;
    let mut before: [&[u8]; 2] = [b"", b""];
    let mut i = 0;
    while i < text.len() {
        let start = i;
        let mut hidden = 0;
        let is_name = is_name_byte(text[i]) || matches!(text[i], b'?' | b'$');
        match text[i] {
            byte if byte.is_ascii_whitespace() => {
                i += 1;
                continue;
            }
            b'#' => {
                i = end_of_comment(text, i);
                continue;
            }
            b'"' | b'\'' => i = end_of_string(text, i),
            b'<' => {
                i += 1;
                if let Some(end) = end_of_iri(text, i) {
                    let iri = &text[i..end];
                    if !has_authority(iri) {
                        // This can also be an expression, as in `?a<COALESCE(e:b,e:c)&&?d>1`.
                        unclear |= iri.iter().any(|b| matches!(b, b'#' | b'\''));
                        hidden = count_tokens(iri);
                    }
                    i = end + 1;
                }
            }
            _ if is_name => i = end_of_name(text, i),
            _ => i += 1,
        }
        let token = &text[start..i.min(text.len())];
        // Numbers, keywords and variables need no separator between them, as in `1-1true.5`,
        // `GRAPH:a` and `?a-1:b`, but the part of a name after `:` has no other token.
        let mut parts = token.splitn(2, |b| *b == b':');
        let first = parts.next().unwrap_or(token);
        let is_tag = is_name && before[1] == b"@";
        if is_name {
            hidden = count_tokens(first);
            if is_tag && !token.split(|b| *b == b'-').next().is_some_and(has_digit) {
                // The `-` are a part of the tag.
                hidden -= first.iter().filter(|b| **b == b'-').count();
            }
            // Only a verb, number, variable, keyword or tag can be before a name such as `:b`.
            let is_prefix = !(is_tag
                || has_digit(first)
                || matches!(first, [b'?' | b'$', ..] | b"a")
                || [&b"graph"[..], b"with", b"true", b"false"]
                    .iter()
                    .any(|keyword| count_word(first, keyword) > 0));
            hidden += usize::from(first.len() < token.len() && !is_prefix);
        }
        tokens += 1 + hidden;
        statement_tokens += 1 + hidden;
        // Each statement can have a copy of any token, but of a string only if it is the subject.
        let is_string = matches!(token[0], b'"' | b'\'');
        if is_name && !is_tag && first.len() == token.len() {
            // Numbers can follow each other without a space, but one can have a sign inside.
            let parts = token.split(|b| matches!(b, b'-' | b'+'));
            statement = statement.max(2 * parts.map(<[u8]>::len).max().unwrap_or(0));
        } else if !is_string || is_before_subject(before[1]) {
            statement = statement.max(token.len());
        }
        // The keyword can be anywhere before the `:`, as in `1GRAPHe:a`.
        let has_keyword = |text| count_word(text, b"graph") + count_word(text, b"with") > 0;
        let is_word = before[1].first().is_some_and(|b| is_name_byte(*b));
        let is_word = is_word && !before[1].contains(&b':');
        if is_word && has_keyword(before[1]) || is_name && has_keyword(first) {
            graph = graph.max(token.len());
        }
        before = [before[1], token];
        // Another `.` is a part of a name or number.
        if token == b"." && !unclear && !text.get(i).is_some_and(u8::is_ascii_digit) {
            size = size.saturating_add(statement * statement_tokens);
            (statement, statement_tokens) = (0, 0);
        }
    }
    if unclear {
        // The tokens can be wrong, so any long part of the text could be in each statement.
        let words = text.split(u8::is_ascii_whitespace);
        let mut longest = words.map(<[u8]>::len).max().unwrap_or(0);
        for_each_after(text, is_before_subject, b"\"'", |start| {
            longest = longest.max(end_of_string(text, start) - start);
        });
        return (COPIES * (3 * longest + base)).saturating_mul(count_tokens(text) + 1);
    }
    size.saturating_add(statement * statement_tokens)
        .saturating_add((base + prefix + graph).saturating_mul(tokens))
        .saturating_mul(COPIES)
}

fn has_digit(text: &[u8]) -> bool {
    text.iter().any(u8::is_ascii_digit)
}

/// Whether a statement can start after `text`. A `FILTER` and a `BIND` end with `)`, and all other
/// parts of a pattern with `}`.
fn is_before_subject(text: &[u8]) -> bool {
    matches!(text.last(), Some(b'.' | b'{' | b'}' | b')'))
}

/// An upper bound on the number of tokens in `text` after the first, wherever they are
fn count_tokens(text: &[u8]) -> usize {
    // Other letters than those of ASCII are always inside of a name or string.
    let is_separator = |b: &&u8| b.is_ascii() && !b.is_ascii_alphanumeric();
    let separators = text.iter().filter(is_separator).count();
    let is_number = |pair: &&[u8]| !pair[0].is_ascii_digit() && pair[1].is_ascii_digit();
    let numbers = text.windows(2).filter(is_number).count();
    // One of these can be before a boolean and one after it.
    let booleans = count_word(text, b"true") + count_word(text, b"false");
    separators + numbers + 2 * booleans
}

/// Whether a prefixed name, blank node label, number or keyword can have this byte
const fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || !byte.is_ascii()
        || matches!(byte, b'_' | b'-' | b':' | b'%' | b'\\')
}

/// The position after the name that starts at `start`. A name can contain dots, but not at the end.
fn end_of_name(text: &[u8], start: usize) -> usize {
    let mut end = start + 1;
    if text[start] == b'\\' {
        end += 1;
    }
    let mut has_colon = text[start] == b':';
    if has_colon && text.get(end) == Some(&b'-') {
        return end;
    }
    while let Some(byte) = text.get(end) {
        end += match byte {
            b'\\' => 2,
            b'.' => {
                let dots = text[end..].iter().take_while(|b| **b == b'.').count();
                if !text.get(end + dots).is_some_and(|b| is_name_byte(*b)) {
                    break;
                }
                dots
            }
            // The part after the first `:` cannot start with `-`, so `a:-1` is a name and a number.
            b':' if !std::mem::replace(&mut has_colon, true)
                && text.get(end + 1) == Some(&b'-') =>
            {
                return end + 1;
            }
            byte if is_name_byte(*byte) => 1,
            _ => break,
        };
    }
    end
}

/// Decode `\uXXXX` and `\UXXXXXXXX` everywhere, as the parser does.
fn decode_escapes(query: &str) -> String {
    let mut decoded = String::with_capacity(query.len());
    let mut rest = query;
    while let Some(start) = rest.find('\\') {
        decoded.push_str(&rest[..start]);
        rest = &rest[start..];
        let digits = match rest.as_bytes().get(1) {
            Some(b'u') => 4,
            Some(b'U') => 8,
            _ => 0,
        };
        let character = rest
            .get(2..2 + digits)
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .and_then(char::from_u32);
        let length = if let Some(character) = character {
            decoded.push(character);
            2 + digits
        } else {
            // Another escape, whose character is not the start of a new one.
            let length = 1 + rest[1..].chars().next().map_or(0, char::len_utf8);
            decoded.push_str(&rest[..length]);
            length
        };
        rest = &rest[length..];
    }
    decoded + rest
}

/// The nesting at one point of a query.
#[derive(Default)]
struct Nesting {
    /// For each open bracket, how many `!` it is the operand of.
    open: Vec<usize>,
    /// Openings that are not matched with a closing.
    unmatched: usize,
    /// The number of `!` before the current operand.
    nots: usize,
}

impl Nesting {
    fn check(&self) -> SparqlResult<()> {
        if self.open.len() + self.unmatched > MAX_NESTING {
            return Err(too_deep("nesting", MAX_NESTING));
        }
        if self.open.iter().sum::<usize>() + self.nots > MAX_NESTED_NOT {
            return Err(too_deep("nesting of '!'", MAX_NESTED_NOT));
        }
        Ok(())
    }
}

fn scan_text(bytes: &[u8]) -> SparqlResult<usize> {
    let mut links = 0;
    let mut nesting = Nesting::default();
    // The end of an IRI that could also be an expression.
    let mut possible_iri = 0;
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        i += 1;
        // `?` starts a variable, or is a path modifier.
        let variable = byte == b'?'
            && bytes
                .get(i)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || !b.is_ascii());
        links += usize::from(is_link(byte) && !variable);
        // In a possible IRI, only count what would make the query deeper.
        let in_possible_iri = i <= possible_iri;
        match byte {
            b'#' => i = end_of_comment(bytes, i),
            b'!' => {
                nesting.nots += 1;
                nesting.check()?;
            }
            b'(' | b'[' | b'{' => {
                nesting.open.push(std::mem::take(&mut nesting.nots));
                nesting.check()?;
            }
            b')' | b']' | b'}' => {
                if !in_possible_iri {
                    nesting.open.pop();
                    nesting.nots = 0;
                }
            }
            // The operand of `!` has ended.
            b'=' | b'&' | b'|' | b',' | b';' | b'?' | b'$' if !in_possible_iri => {
                nesting.nots = 0;
            }
            // Names can contain dots, but not at the end.
            b'.' if !in_possible_iri && bytes.get(i).is_some_and(u8::is_ascii_whitespace) => {
                nesting.nots = 0;
            }
            b'"' | b'\'' => i = end_of_string(bytes, i - 1),
            b'@' => i = end_of_language(bytes, i),
            // An escaped character of a prefixed name.
            b'\\' => i += 1,
            // The end of a triple term, unless the first `>` ends an IRI
            b'>' if bytes.get(i) == Some(&b'>') && i > possible_iri + 1 => {
                nesting.unmatched = nesting.unmatched.saturating_sub(1);
                i += 1;
            }
            // The rest of a name has no operator, although it can have `-`.
            b':' => i = end_of_name(bytes, i - 1),
            b'<' => match end_of_iri(bytes, i) {
                Some(end) if has_authority(&bytes[i..end]) => i = end + 1,
                // `<` can also be an operator, as in `?a<?b&&?c>?d`, unless
                // `scheme://` follows, which no expression starts with.
                Some(end) => {
                    if bytes[i..end].iter().any(|b| matches!(b, b'#' | b'\'')) {
                        // Possibly a comment or a string, which would change
                        // how all of the following text is read.
                        return scan_unstructured(&bytes[i..], &nesting, links);
                    }
                    possible_iri = end;
                }
                // `<<` starts a triple term, unless the second `<` starts an
                // IRI. Terms can nest.
                None if bytes.get(i) == Some(&b'<') && end_of_iri(bytes, i + 1).is_none() => {
                    nesting.unmatched += 1;
                    nesting.check()?;
                }
                None => {}
            },
            _ => {}
        }
    }
    Ok(links)
}

/// Count every character that could nest or link, wherever it is.
fn scan_unstructured(bytes: &[u8], nesting: &Nesting, links: usize) -> SparqlResult<usize> {
    let count = |test: fn(u8) -> bool| bytes.iter().filter(|b| test(**b)).count();
    let brackets = count(|b| matches!(b, b'(' | b'[' | b'{'))
        + bytes.windows(2).filter(|pair| pair == b"<<").count();
    let nots = count(|b| b == b'!');
    if nesting.open.len() + nesting.unmatched + brackets > MAX_NESTING
        || nesting.open.iter().sum::<usize>() + nesting.nots + nots > MAX_NESTED_NOT
    {
        return Err(SparqlError::parse(format!(
            "Query exceeds the maximum of {MAX_NESTING} brackets and {MAX_NESTED_NOT} '!' after \
             an IRI that contains '#' or an apostrophe but not '://'. Use a prefixed name for the IRI"
        )));
    }
    Ok(links + count(is_link))
}

/// Whether `byte` can add a link to a chain of operators, paths or clauses.
const fn is_link(byte: u8) -> bool {
    matches!(
        byte,
        b'(' | b'[' | b'{' | b'!' | b'|' | b'&' | b'+' | b'-' | b'*' | b'/' | b'^' | b'?'
    )
}

/// The end of the language that starts here, with its base direction. Another `-` is an operator, as in
/// `"x"@en--ltr-1`, but a part of a language can be a number, as in `"x"@en-1`.
pub(super) fn end_of_language(bytes: &[u8], start: usize) -> usize {
    let skip = |from: usize, test: fn(&u8) -> bool| {
        let rest = bytes.get(from..).unwrap_or_default();
        from + rest.iter().take_while(|b| test(b)).count()
    };
    let mut end = skip(start, u8::is_ascii_alphabetic);
    while bytes.get(end) == Some(&b'-') {
        let next = skip(end + 1, u8::is_ascii_alphanumeric);
        if next == end + 1 {
            break;
        }
        end = next;
    }
    if bytes[end..].starts_with(b"--") {
        let next = skip(end + 2, u8::is_ascii_alphabetic);
        if next > end + 2 {
            return next;
        }
    }
    end
}

pub(super) fn end_of_comment(bytes: &[u8], start: usize) -> usize {
    bytes[start..]
        .iter()
        .position(|b| matches!(b, b'\n' | b'\r'))
        .map_or(bytes.len(), |length| start + length)
}

/// The position after the string that starts at `start`, or after its quote if
/// it is not terminated.
pub(super) fn end_of_string(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let long = [quote; 3];
    if bytes[start..].starts_with(&long) {
        let mut i = start + 3;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
            } else if bytes[i..].starts_with(&long) {
                return i + 3;
            } else {
                i += 1;
            }
        }
    }
    let mut i = start + 1;
    while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
        match bytes[i] {
            b'\\' => i += 2,
            b if b == quote => return i + 1,
            _ => i += 1,
        }
    }
    start + 1
}

/// The position of the `>` that ends an IRI starting at `start`, if it is one.
fn end_of_iri(bytes: &[u8], start: usize) -> Option<usize> {
    let end = bytes[start..].iter().position(|b| {
        matches!(
            b,
            0..=b' ' | b'<' | b'>' | b'"' | b'{' | b'}' | b'|' | b'^' | b'`' | b'\\'
        )
    })?;
    (bytes[start + end] == b'>').then_some(start + end)
}

/// Whether an IRI starts with a scheme and `://`.
fn has_authority(iri: &[u8]) -> bool {
    let scheme = iri
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        .count();
    scheme > 0 && iri[0].is_ascii_alphabetic() && iri[scheme..].starts_with(b"://")
}

/// Largest stack for parsing a query, which is enough for 250,000 links.
const MAX_STACK: usize = 1024 * 1024 * 1024;

/// Run `parse` with enough stack for a query with `links` chain links.
pub(super) fn with_stack_for<T: Send>(
    links: usize,
    parse: impl FnOnce() -> SparqlResult<T> + Send,
) -> SparqlResult<T> {
    if links <= INLINE_LINKS {
        return parse();
    }
    // Only the pages that a query touches are allocated.
    let stack = BASE_STACK.saturating_add(links.saturating_mul(STACK_PER_LINK));
    if stack > MAX_STACK {
        return Err(SparqlError::parse(
            "Query is too large: it has too many brackets and operators",
        ));
    }
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("sparql-parse".into())
            .stack_size(stack)
            .spawn_scoped(scope, parse)
            .map_err(|error| SparqlError::parse(format!("Query is too large: {error}")))?
            .join()
            .unwrap_or_else(|_| Err(SparqlError::parse("The query parser failed")))
    })
}

/// Check that `query` is not deeper than [`MAX_DEPTH`], does not match more than
/// [`MAX_STATEMENTS`], and does not need too many copies of its graphs. `graph_bytes` is the size
/// of these copies for all operations of the request.
pub(super) fn check_size(query: &Query, graph_bytes: &mut usize) -> SparqlResult<()> {
    let (Query::Select {
        pattern, dataset, ..
    }
    | Query::Ask {
        pattern, dataset, ..
    }
    | Query::Construct {
        pattern, dataset, ..
    }
    | Query::Describe {
        pattern, dataset, ..
    }) = query;
    let mut size = Size::default();
    pattern_depth(pattern, 0, &mut size)?;
    dataset.as_ref().map_or(Ok(()), |dataset| {
        count_graphs(dataset, size.graph_copies(), graph_bytes)
    })
}

/// Add the size of a copy of `dataset` for each of `copies` to `graph_bytes`.
pub(super) fn count_graphs(
    dataset: &QueryDataset,
    copies: usize,
    graph_bytes: &mut usize,
) -> SparqlResult<()> {
    let graphs = dataset.default.iter().chain(dataset.named.iter().flatten());
    let size: usize = graphs.map(|graph| graph.as_str().len() + IRI_BYTES).sum();
    *graph_bytes = graph_bytes.saturating_add(size.saturating_mul(copies));
    if *graph_bytes > MAX_GRAPH_BYTES {
        return Err(SparqlError::parse(format!(
            "The request selects too many graphs for its triple patterns: the maximum is \
             {MAX_GRAPH_BYTES} bytes for a copy of the graphs for each pattern"
        )));
    }
    Ok(())
}

/// Whether a changed pattern is within the limits of a parsed one.
#[must_use]
pub fn is_within_limits(pattern: &GraphPattern) -> bool {
    pattern_depth(pattern, 0, &mut Size::default()).is_ok()
}

/// The next level, or an error if there are too many.
fn deeper(depth: usize) -> SparqlResult<usize> {
    if depth == MAX_DEPTH {
        return Err(too_deep("depth", MAX_DEPTH));
    }
    Ok(depth + 1)
}

/// What a pattern matches
#[derive(Default)]
struct Size {
    /// Triple patterns, where a property path is one
    statements: usize,
    /// Triple patterns, with each predicate of a property path
    steps: usize,
    /// `GRAPH` clauses, which can list the graphs
    graph_clauses: usize,
    /// The operators `*`, `+` and `?` of property paths
    repetitions: usize,
    /// Calls of functions whose values other queries must look up
    text_calls: usize,
}

impl Size {
    /// The copies of the graphs that a request has: its own, and those in the conditions of the
    /// translated query. Each lookup has these too. The query for the
    /// start of a repeated path can have all other patterns.
    const fn graph_copies(&self) -> usize {
        (self.steps + self.graph_clauses + 1)
            .saturating_mul(self.repetitions + 1)
            .saturating_mul(self.text_calls + 1)
    }
}

fn count_statements(count: usize, size: &mut Size) -> SparqlResult<()> {
    size.statements += count;
    if size.statements > MAX_STATEMENTS {
        return Err(too_deep("number of triple patterns", MAX_STATEMENTS));
    }
    Ok(())
}

fn pattern_depth(pattern: &GraphPattern, depth: usize, size: &mut Size) -> SparqlResult<()> {
    let depth = deeper(depth)?;
    match pattern {
        GraphPattern::Values { .. } => Ok(()),
        GraphPattern::Bgp { patterns } => {
            size.steps += patterns.len();
            count_statements(patterns.len(), size)
        }
        GraphPattern::Path { path, .. } => {
            count_statements(1, size)?;
            path_depth(path, depth, size)
        }
        GraphPattern::Join { left, right }
        | GraphPattern::Union { left, right }
        | GraphPattern::Minus { left, right } => {
            pattern_depth(left, depth, size)?;
            pattern_depth(right, depth, size)
        }
        GraphPattern::LeftJoin {
            left,
            right,
            expression,
        } => {
            pattern_depth(left, depth, size)?;
            pattern_depth(right, depth, size)?;
            expression
                .iter()
                .try_for_each(|expression| expression_depth(expression, depth, size))
        }
        GraphPattern::Filter { expr, inner } => {
            expression_depth(expr, depth, size)?;
            pattern_depth(inner, depth, size)
        }
        GraphPattern::Extend {
            inner, expression, ..
        } => {
            expression_depth(expression, depth, size)?;
            pattern_depth(inner, depth, size)
        }
        GraphPattern::OrderBy { inner, expression } => {
            for order in expression {
                let (OrderExpression::Asc(key) | OrderExpression::Desc(key)) = order;
                expression_depth(key, depth, size)?;
            }
            pattern_depth(inner, depth, size)
        }
        GraphPattern::Group {
            inner, aggregates, ..
        } => {
            for (_, aggregate) in aggregates {
                if let AggregateExpression::FunctionCall { expr, .. } = aggregate {
                    expression_depth(expr, depth, size)?;
                }
            }
            pattern_depth(inner, depth, size)
        }
        GraphPattern::Graph { inner, .. } => {
            size.graph_clauses += 1;
            pattern_depth(inner, depth, size)
        }
        GraphPattern::Project { inner, .. }
        | GraphPattern::Distinct { inner }
        | GraphPattern::Reduced { inner }
        | GraphPattern::Slice { inner, .. }
        | GraphPattern::Service { inner, .. } => pattern_depth(inner, depth, size),
    }
}

fn expression_depth(expression: &Expression, depth: usize, size: &mut Size) -> SparqlResult<()> {
    let depth = deeper(depth)?;
    match expression {
        Expression::NamedNode(_)
        | Expression::Literal(_)
        | Expression::Variable(_)
        | Expression::Bound(_) => Ok(()),
        Expression::Or(a, b)
        | Expression::And(a, b)
        | Expression::Equal(a, b)
        | Expression::SameTerm(a, b)
        | Expression::Greater(a, b)
        | Expression::GreaterOrEqual(a, b)
        | Expression::Less(a, b)
        | Expression::LessOrEqual(a, b)
        | Expression::Add(a, b)
        | Expression::Subtract(a, b)
        | Expression::Multiply(a, b)
        | Expression::Divide(a, b) => {
            expression_depth(a, depth, size)?;
            expression_depth(b, depth, size)
        }
        Expression::UnaryPlus(a) | Expression::UnaryMinus(a) | Expression::Not(a) => {
            expression_depth(a, depth, size)
        }
        Expression::In(a, list) => {
            expression_depth(a, depth, size)?;
            list.iter()
                .try_for_each(|item| expression_depth(item, depth, size))
        }
        Expression::If(a, b, c) => {
            expression_depth(a, depth, size)?;
            expression_depth(b, depth, size)?;
            expression_depth(c, depth, size)
        }
        Expression::Coalesce(list) => list
            .iter()
            .try_for_each(|item| expression_depth(item, depth, size)),
        Expression::FunctionCall(function, list) => {
            size.text_calls += usize::from(is_text_function(function));
            list.iter()
                .try_for_each(|item| expression_depth(item, depth, size))
        }
        Expression::Exists(pattern) => pattern_depth(pattern, depth, size),
    }
}

fn path_depth(path: &PropertyPathExpression, depth: usize, size: &mut Size) -> SparqlResult<()> {
    let depth = deeper(depth)?;
    match path {
        PropertyPathExpression::NamedNode(_) | PropertyPathExpression::NegatedPropertySet(_) => {
            size.steps += 1;
            Ok(())
        }
        PropertyPathExpression::Sequence(a, b) | PropertyPathExpression::Alternative(a, b) => {
            path_depth(a, depth, size)?;
            path_depth(b, depth, size)
        }
        PropertyPathExpression::Reverse(a) => path_depth(a, depth, size),
        PropertyPathExpression::ZeroOrMore(a)
        | PropertyPathExpression::OneOrMore(a)
        | PropertyPathExpression::ZeroOrOne(a) => {
            size.repetitions += 1;
            path_depth(a, depth, size)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::scan;
    use crate::sparql::{parse_sparql, SparqlParser};

    #[test]
    fn test_names_with_hyphens_have_no_operators() {
        let links = |text: &str| super::scan(text, None).unwrap();
        let names = "e:some-long-name <http://e.org/a-b-c> _:a-b .".repeat(1_000);
        let same = names.replace('-', "_");
        assert_eq!(links(&names), links(&same));
        // These are operators.
        for text in [
            "e:a -1 -1 -1",
            "e:-1-1-1",
            ":-1-1-1",
            "1-1-1-1",
            "?a-?b-?c-1",
        ] {
            assert!(links(&format!("ASK {{ FILTER({text}) }}")) >= 3, "{text}");
        }
        let statement = "<http://e.org/a> e:is-a-kind-of e:some-long-name .";
        let update = format!(
            "PREFIX e: <http://e.org/> INSERT DATA {{ {} }}",
            statement.repeat(100_000)
        );
        assert!(SparqlParser::new().parse_update(&update).is_ok());
    }

    #[test]
    fn test_long_names_can_have_any_letters() {
        for letter in ["a", "é", "語", "😀"] {
            let name = letter.repeat(20_000);
            for query in [
                format!("ASK {{ GRAPH <urn:{name}> {{ ?s ?p <urn:{name}> }} }}"),
                format!("PREFIX e: <http://e.org/{name}> ASK {{ e:a e:b e:c }}"),
            ] {
                let result = SparqlParser::new().parse(&query);
                assert!(result.is_ok(), "{letter}: {:?}", result.err());
            }
        }
    }

    #[test]
    fn test_a_long_name_cannot_be_repeated_often() {
        let long = "x".repeat(100_000);
        let bases = format!("BASE <{}/> ", &long[..4_000]).repeat(25);
        let parser = SparqlParser::new();
        let with_base = SparqlParser::new().with_base_iri(format!("urn://a/{long}"));
        for (parser, start, repeated, end) in [
            (
                &parser,
                format!("PREFIX e: <urn:{long}> INSERT DATA {{ e:a e:b 1"),
                ", e:c",
                " }",
            ),
            (
                &parser,
                format!("PREFIX e: <urn:\\u0078{long}> INSERT DATA {{ e:a e:b 1"),
                ", e:c",
                " }",
            ),
            (
                &parser,
                format!("BASE <u://a/> {bases} INSERT DATA {{ <a> <b> 1"),
                ", <c>",
                " }",
            ),
            (&with_base, "INSERT DATA { <a> <b> 1".into(), ", <c>", " }"),
            // The subject and the graph are copied for each statement.
            (
                &parser,
                format!("PREFIX e: <u:> INSERT DATA {{ e:{long} e:p 1"),
                ",1",
                " }",
            ),
            (
                &parser,
                format!("PREFIX e: <u:> INSERT DATA {{ e:\\,{long} e:p 1"),
                ",1",
                " }",
            ),
            (
                &parser,
                format!("INSERT DATA {{ <u:{long}> a 1"),
                ",'a. b'",
                " }",
            ),
            (
                &parser,
                format!("INSERT DATA {{ <u:{long}> a 1"),
                ", .5",
                " }",
            ),
            (&parser, format!("INSERT DATA {{ <u:{long}> a (1"), "-1", ") }"),
            (&parser, format!("INSERT DATA {{ <u:{long}> a (1"), "true", ") }"),
            (&parser, format!("INSERT DATA {{ <u:,{long}> <a:#> 1"), ",1", " }"),
            (&parser, format!("PREFIX e: <u:{long}> INSERT {{ ?s a 1 }} WHERE {{ ?s ?p ?o FILTER(?s<COALESCE(1"), ",e:a", ")&&2>1) }"),

            (
                &parser,
                format!("INSERT DATA {{ <u:{long}> a 1"),
                ", <u:a>#. \n",
                " }",
            ),
            (
                &parser,
                format!("PREFIX e: <u:> WITH e:{long} DELETE {{ ?s a 1"),
                " . ?s a 1",
                " } WHERE { ?s ?p ?o }",
            ),
            (&parser, format!("INSERT DATA {{ _:{long} a 1"), ",1", " }"),
            (
                &parser,
                format!("INSERT {{ ?{long} a 1"),
                ",1",
                " } WHERE { ?s ?p ?o }",
            ),
            (
                &parser,
                format!("INSERT DATA {{ GRAPH <u:{long}> {{ "),
                "[] a 1 . ",
                "} }",
            ),
            (
                &parser,
                format!("PREFIX e: <u:{long}> INSERT DATA {{ GRAPH e:g {{ [] a 0 . [] a ("),
                "e:a ",
                ") } }",
            ),
            (&parser, format!("INSERT DATA {{ <u:a> a 1GRAPH <u:{long}> {{ "), "[] a 1 . ", "} }"),
            (
                &parser,
                format!("INSERT DATA {{ GRAPH <u:{long}> {{ [] a (1"),
                "+1",
                ") } }",
            ),
        ] {
            let update = |uses: usize| format!("{start}{}{end}", repeated.repeat(uses));
            let result = parser.parse_update(&update(40));
            assert!(result.is_ok(), "{repeated}: {:?}", result.err());
            let error = parser.parse_update(&update(3_000)).unwrap_err().to_string();
            assert!(error.contains("its names can have"), "{error}");
        }
        let query = format!(
            "PREFIX e: <urn:{long}> SELECT * {{ VALUES ?x {{ {} }} }}",
            "e:a ".repeat(3_000)
        );
        assert!(parse_sparql(&query).is_err());

        // These need no space between their tokens.
        let prefix = format!("e:<u:{long}>INSERT{{");
        let end = "}WHERE{?s ?p ?o}";
        for text in [
            format!(
                "PREFIX {prefix}GRAPH e:g{{[]a(e:{})}}{end}",
                "-1".repeat(3_000)
            ),
            format!(
                "ASK{{?s a 1 FILTER(1=1)\"{long}\"a 1{}}}",
                ",1".repeat(3_000)
            ),
            format!(
                "ASK{{?s a 1 BIND(1 AS ?x)\"{long}\"a 1{}}}",
                ",1".repeat(3_000)
            ),
            format!(
                "PREFIX e:<u:>INSERT{{[]a 1.GRAPHe:{long}{{{}}}{end}",
                "[]a 1.".repeat(3_000)
            ),
            format!(
                "PREFIX e:<u:>WITHe:{long} INSERT{{[]a 1.{}{end}",
                "[]a 1.".repeat(3_000)
            ),
            format!(
                "INSERT{{[]a 1.GRAPH ?{long}{{{}}}{end}",
                "[]a 1.".repeat(3_000)
            ),
            format!(
                "INSERT{{[]a 1.GRAPH${long}{{{}}}{end}",
                "[]a 1.".repeat(3_000)
            ),
            format!(
                "PREFIX {prefix}GRAPH e:g{{[]a(\"a\"@en1{})}}{end}",
                "-1".repeat(3_000)
            ),
            format!(
                "PREFIX {prefix}GRAPH e:g{{[]a(?x{})}}{end}",
                "-1".repeat(3_000)
            ),
            format!(
                "PREFIX:<u:{long}>INSERT DATA{{{}}}",
                ":s:p 1.".repeat(3_000)
            ),
            format!(
                "PREFIX {prefix}[]a 1.GRAPH:g{{[]a(1{})}}{end}",
                "-1".repeat(3_000)
            ),
            format!("CONSTRUCT{{\"{long}\"a 1{}{end}", ",1".repeat(3_000)),
            format!(
                "CONSTRUCT{{{}a 1{}{end}",
                "1".repeat(100_000),
                ",1".repeat(3_000)
            ),
            format!(
                "CONSTRUCT{{\"a\"@en{}a 1{}{end}",
                "-abcdefgh".repeat(10_000),
                ",1".repeat(3_000)
            ),
            format!(
                "CONSTRUCT{{<#a>a 1.\"{}\"a 1{}{end}",
                long.replace("xxx", "x x"),
                ",1".repeat(3_000)
            ),
        ] {
            let error = super::scan(&text, None).unwrap_err().to_string();
            assert!(error.contains("its names can have"), "{error}");
        }
        // Each member of a list is there once, and the graph twice.
        let text = format!(
            "PREFIX e: <u:{long}> INSERT DATA {{ GRAPH e:g {{ [] a 0 . [] a ({}) }} }}",
            "e:a ".repeat(1_250)
        );
        assert!(super::size_of_names(text.as_bytes(), 0) > 3 * 1_250 * long.len());

        // These are no keywords.
        let text = format!(
            "INSERT DATA {{ <urn:graph> <urn:with> <u:{long}> . {} }}",
            "<u:a> <u:p> 1 .".repeat(3_000)
        );
        assert!(parser.parse_update(&text).is_ok());

        // A tag is one token.
        let text = format!(
            "INSERT DATA {{ <u:s> <u:p> '{long}'@en{} . }}",
            "-abcdefg".repeat(6 * 1024)
        );
        assert!(parser.parse_update(&text).is_ok());

        // `DELETE WHERE` keeps its statements three times.
        let text = format!(
            "PREFIX:<u:{long}>INSERT DATA{{[]a 1.}};DELETE WHERE{{:s:p:o{}}}",
            ",:o".repeat(800)
        );
        assert!(super::size_of_names(text.as_bytes(), 0) > 3 * 3 * 800 * long.len());

        // This string has no declarations.
        let text = format!(
            "INSERT DATA {{ <u:s> <u:p> \"{}x>\" . }}",
            "base<".repeat(2_000)
        );
        assert!(parser.parse_update(&text).is_ok());

        // A long name is only repeated in its own statement.
        let few =
            format!("<u:a> <u:p{long}> 1, 'a. b' . # c\n") + &"<u:a> <u:p> 1 .".repeat(50_000);
        assert!(parser
            .parse_update(&format!("INSERT DATA {{ {few} }}"))
            .is_ok());
        // This can be read as an operator and a comment, so the text is not split into statements.
        let few = few.replacen("<u:a>", "<u:#>", 1);
        assert!(parser
            .parse_update(&format!("INSERT DATA {{ {few} }}"))
            .is_err());
        // Names of a usual size can be repeated often, and long literals are not names.
        let names = "e:a ".repeat(500_000);
        let query = format!(
            "PREFIX e: <urn:{}> SELECT * {{ VALUES ?x {{ {names} }} }}",
            &long[..100]
        );
        assert!(parse_sparql(&query).is_ok());
        let objects = ",1".repeat(50_000);
        let update = format!(
            "INSERT DATA {{ <u:a> a \"{long}\", 'data:text/plain;base64,{long}' {objects} }}"
        );
        assert!(parser.parse_update(&update).is_ok());
    }

    #[test]
    fn test_triple_terms_in_a_row_are_not_nested() {
        for term in [
            "<<( ?s ?p ?o )>>",
            "<<(?s ?p <urn:o>)>>",
            "<< ?s ?p <urn:o>>>",
            "<<?s ?p <http://e.org/o>>>",
            "<<<urn:s> ?p ?o>>",
        ] {
            let query = format!("ASK {{ {} }}", format!("?x ?y {term} . ").repeat(500));
            assert!(parse_sparql(&query).is_ok(), "{term}");
        }
    }

    #[test]
    fn languages_end_like_in_the_parser() {
        for (text, length) in [
            ("en ", 2),
            ("en-GB-1-2)", 9),
            ("ar--rtl-1", 7),
            ("en-GB--ltr--1", 10),
            ("en--1", 2),
            ("en-", 2),
            ("en--", 2),
            ("", 0),
        ] {
            assert_eq!(super::end_of_language(text.as_bytes(), 0), length, "{text}");
        }
    }

    /// Every way to make a query deep, repeated `n` times.
    fn deep_queries(n: usize) -> Vec<(&'static str, String)> {
        let nest = |before: &str, open: &str, middle: &str, close: &str, after: &str| {
            format!(
                "{before}{}{middle}{}{after}",
                open.repeat(n),
                close.repeat(n)
            )
        };
        vec![
            ("parentheses", nest("ASK { FILTER(", "(", "1=1", ")", ") }")),
            ("groups", nest("ASK { ", "{", "?s ?p ?o", "}", " }")),
            ("blank nodes", nest("ASK { ?s ?p ", "[ ?p ", "1", "]", " }")),
            ("collections", nest("ASK { ?s ?p ", "( ", "1", ")", " }")),
            ("not", nest("ASK { FILTER(", "!", "true", "", ") }")),
            (
                "not with space",
                nest("ASK { FILTER(", "! #(\n", "true", "", ") }"),
            ),
            (
                "not in groups",
                nest("ASK { FILTER(", "!(", "true", ")", ") }"),
            ),
            ("calls", nest("ASK { FILTER(", "STR(", "1", ")", ") }")),
            (
                "not of calls",
                nest("ASK { FILTER(", "!STR(", "true", ")", ") }"),
            ),
            (
                "reified triples",
                nest("ASK { ?s ?p ", "<< ?s ?p ", "?o", " >>", " }"),
            ),
            (
                "triple terms",
                nest("ASK { ?s ?p ", "<<( ?s ?p ", "?o", " )>>", " }"),
            ),
            (
                "term values",
                nest(
                    "ASK { VALUES ?x { ",
                    "<<( <urn:s> <urn:p> ",
                    "1",
                    " )>>",
                    " } }",
                ),
            ),
            (
                "term expressions",
                nest("ASK { FILTER(", "<<( ?s ?p ", "?o", " )>>", ") }"),
            ),
            (
                "exists",
                nest("ASK { ", "FILTER EXISTS { ", "?s ?p ?o", " }", " }"),
            ),
            (
                "subqueries",
                nest("ASK { ", "{ SELECT * { ", "?s ?p ?o", " } }", " }"),
            ),
            (
                "path groups",
                nest("ASK { ?s ", "(", "<urn:p>", ")", " ?o }"),
            ),
            (
                "path modifiers",
                nest("ASK { ?s ", "(", "<urn:p>", ")*", " ?o }"),
            ),
            ("or", nest("ASK { FILTER(1=1", " || 1=1", "", "", ") }")),
            ("and", nest("ASK { FILTER(1=1", " && 1=1", "", "", ") }")),
            ("add", nest("ASK { FILTER(1", "+1", "", "", " = 1) }")),
            ("subtract", nest("ASK { FILTER(1", "-1", "", "", " = 1) }")),
            ("multiply", nest("ASK { FILTER(1", "*1", "", "", " = 1) }")),
            (
                "optional",
                nest("ASK { ?s ?p ?o ", "OPTIONAL { ?s ?p ?o } ", "", "", " }"),
            ),
            (
                "minus",
                nest("ASK { ?s ?p ?o ", "MINUS { ?s ?p ?o } ", "", "", " }"),
            ),
            (
                "filter",
                nest("ASK { ?s ?p ?o ", "FILTER(1=1) ", "", "", " }"),
            ),
            (
                "filter call",
                nest("ASK { ?s ?p ?o ", "FILTER BOUND(?s) ", "", "", " }"),
            ),
            (
                "union",
                nest("ASK { { ?s ?p ?o }", " UNION { ?s ?p ?o }", "", "", " }"),
            ),
            (
                "path sequence",
                nest("ASK { ?s <urn:p>", "/<urn:p>", "", "", " ?o }"),
            ),
            (
                "path alternative",
                nest("ASK { ?s <urn:p>", "|<urn:p>", "", "", " ?o }"),
            ),
            (
                "path triples",
                nest("ASK { ", "?s ^<urn:p>/<urn:q> ?o . ", "", "", " }"),
            ),
            (
                "path statements",
                nest("ASK { ", "?s <urn:p>* ?o . ", "", "", " }"),
            ),
            ("triples", nest("ASK { ", "?s ?p ?o . ", "", "", " }")),
            ("values", nest("ASK { ", "VALUES ?x { 1 } ", "", "", " }")),
        ]
    }

    #[test]
    fn deep_queries_are_errors_on_a_small_stack() {
        // The smallest stack that a caller has, that of a Tokio thread.
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                // The limit for names grows with the text, so the comment allows this many.
                let minus = format!(
                    "ASK {{ FILTER('x'@en--ltr{} = 1) }} #{}",
                    "-1".repeat(20_000),
                    " ".repeat(25_000_000)
                );
                let queries = deep_queries(20_000).into_iter();
                for (name, query) in queries.chain([("subtract from a text", minus)]) {
                    match parse_sparql(&query) {
                        Ok(_) => panic!("{name} was accepted"),
                        Err(error) => assert!(
                            error.to_string().contains("exceeds the maximum"),
                            "{name}: {error}"
                        ),
                    }
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn nested_queries_within_the_limits_parse_quickly() {
        for (name, query) in deep_queries(28).into_iter().chain(deep_queries(5)) {
            // Triple terms can only be the object of others.
            let unsupported = name.contains("term") || name.contains("reified");
            let started = std::time::Instant::now();
            let result = parse_sparql(&query);
            assert!(started.elapsed().as_secs() < 5, "{name} is slow");
            if !name.starts_with("not") && !unsupported {
                assert!(result.is_ok(), "{name}: {query}");
            }
        }
        assert!(parse_sparql("ASK { FILTER(!(!(!(1 = 2))) && !BOUND(?x)) }").is_ok());
        let row = "FILTER(!BOUND(?x) || !(?x = 1)) ".repeat(50);
        assert!(parse_sparql(&format!("ASK {{ {row} }}")).is_ok());
    }

    #[test]
    fn nesting_cannot_be_hidden_from_the_scan() {
        let deep = format!("{}1=1{}", "(".repeat(9_000), ")".repeat(9_000));
        for query in [
            // `<...>` that is an operator and a comment, not an IRI.
            format!("ASK {{ FILTER(?a<1#>\"\"\"\n && {deep}) }} #\"\"\""),
            format!("ASK {{ FILTER(?a<a:b#>'''\n && {deep}) }} #'''"),
            format!("ASK {{ FILTER(?a<{deep}&&2>1) }}"),
            // An unterminated long string is an empty string and another one.
            format!("ASK {{ VALUES ?x {{ \"\"\"x\" }} FILTER({deep}) }}"),
            format!("ASK {{ FILTER(\"\\\"\" = \"\\\\\" && {deep}) }} #\""),
            format!("ASK {{ ?s <urn:p> <http://x/#\"> . FILTER({deep}) }}"),
            deep_queries(9_000)[0].1.replace('(', "\\u0028"),
            deep_queries(9_000)[0].1.replace("1=1", "?a<urn:)))))>1"),
            deep_queries(9_000)[0].1.replace('(', "\\U00000028"),
        ] {
            assert!(parse_sparql(&query).is_err(), "{}", &query[..60]);
        }
    }

    #[test]
    fn characters_of_iris_do_not_hide_nesting() {
        let deep = format!("{}1=1{}", "(".repeat(9_000), ")".repeat(9_000));
        let mut queries = vec![
            format!("ASK {{ ?s <urn:it's> ?o FILTER({deep}) }} #'"),
            format!("ASK {{ FILTER(?a<'>' && {deep}) }} #'"),
        ];
        // Only the scan sees these in time: parsing takes 2^30 steps.
        for name in [
            "<urn:f,>",
            "<urn:f=>",
            "<urn:f&|>",
            "<urn:f)>",
            "<urn:f?a>",
            "<urn:f;>",
        ] {
            let name = name.replace('|', "");
            queries.push(format!(
                "ASK {{ FILTER({}1{}) }}",
                format!("!{name}(").repeat(30),
                ")".repeat(30)
            ));
        }
        for name in ["e:a.b", "e:a\\,b", "e:a\\;", "<http://e/f,>"] {
            queries.push(format!(
                "PREFIX e: <http://e/> ASK {{ FILTER({}1{}) }}",
                format!("! {name} (").repeat(30),
                ")".repeat(30)
            ));
        }
        for query in queries {
            assert!(scan(&query, None).is_err(), "{:.90}", query);
        }
    }

    #[test]
    fn separate_negations_are_not_nested() {
        for statement in [
            "?s !<http://example.org/p> ?o . ",
            "<urn:s> !<urn:p> <urn:o> . ",
            "?s !(<urn:p>|^<urn:q>) 1 ; !<urn:p> 2 . ",
            "FILTER(!?a || !BOUND(?b)) ",
        ] {
            let query = format!("ASK {{ {} }}", statement.repeat(20));
            let result = parse_sparql(&query);
            assert!(result.is_ok(), "{statement}: {}", result.unwrap_err());
        }
    }

    #[test]
    fn the_stack_for_a_query_is_bounded() {
        let query = format!("ASK {{ ?s <urn:{}> ?o }}", "?".repeat(1_000_000));
        let error = parse_sparql(&query).unwrap_err().to_string();
        assert!(error.contains("too large"), "{error}");
        // Variables are not links.
        let query = format!("SELECT * {{ {} }}", "?s ?p ?o . ".repeat(1_000));
        assert!(scan(&query, None).unwrap() < 10);
    }

    #[test]
    fn text_that_is_not_nesting_is_not_counted() {
        let open = "(".repeat(100);
        let row = "(<http://example.org/a#b> \":-(\" 'it''s' -1) # :-(\n".replace("''", "\\'");
        for query in [
            format!("ASK {{ ?s ?p \"{open}\", '{open}', \"\"\"{open}\"{open}\"\"\" }} # {open}"),
            format!("ASK {{ VALUES (?a ?b ?c ?d) {{ {} }} }}", row.repeat(5_000)),
            format!(
                "PREFIX e: <http://e/> ASK {{ {} }}",
                "e:a\\(b e:p e:c\\'d . ".repeat(100)
            ),
            format!("ASK {{ {} }}", "?s <urn:p> [ <urn:q> 1 ] . ".repeat(500)),
            format!(
                "ASK {{ VALUES ?x {{ {} }} }}",
                "\"\\u0028 \\U00000028\" ".repeat(500)
            ),
            "ASK { ?s <http://example.org/(a)> \"\\u0041\" FILTER(?a<?b&&?c>?d) }".to_string(),
        ] {
            let result = parse_sparql(&query);
            assert!(result.is_ok(), "{:.80}: {}", query, result.unwrap_err());
        }
    }

    #[test]
    fn copies_of_the_selected_graphs_are_bounded() {
        let parser = SparqlParser::new();
        let graphs: Vec<_> = (0..8_000).map(|n| format!("urn:{n}")).collect();
        let from: String = graphs.iter().map(|g| format!("FROM <{g}> ")).collect();
        let query = |patterns| format!("SELECT * {from} {{ {} }}", "?s ?p ?o . ".repeat(patterns));
        assert!(parser.parse(&query(100)).is_ok());

        // Each predicate of a path needs the graphs.
        let path = |steps| {
            format!(
                "SELECT * {from} {{ ?s ({})+ ?o }}",
                vec!["<urn:p>"; steps].join("/")
            )
        };
        assert!(parser.parse(&path(50)).is_ok());

        let delete = |operations| vec!["DELETE WHERE { ?s ?p ?o }"; operations].join(";");
        let update = |operations| parser.parse_update_using(&delete(operations), &graphs, &[]);
        assert!(update(50).is_ok());
        assert!(parser.parse_update(&delete(5_000)).is_ok());

        // The search for the start of each path repeats the patterns before it.
        let paths = |count: usize| {
            let paths = "?s <urn:p>+ ?o . ".repeat(count);
            format!(
                "SELECT * {from} {{ {} {paths} }}",
                "?s ?p ?o . ".repeat(count)
            )
        };
        assert!(parser.parse(&paths(5)).is_ok());

        // The lookup of each call repeats the patterns before it.
        let calls = |count: usize| {
            let calls: String = (0..count)
                .map(|n| format!("BIND(ENCODE_FOR_URI(STR(?s)) AS ?c{n}) "))
                .collect();
            format!("SELECT * {from} {{ {} {calls} }}", "?s ?p ?o . ".repeat(50))
        };
        assert!(parser.parse(&calls(1)).is_ok());

        for error in [
            parser.parse(&calls(16)).unwrap_err(),
            // Each lookup has the graphs, also without a pattern.
            parser
                .parse(&format!(
                    "SELECT * {from} {{ {} }}",
                    vec!["{ BIND(ENCODE_FOR_URI('a') AS ?c) }"; 200].join(" UNION ")
                ))
                .unwrap_err(),
            // Each repetition in a path is a path of its own.
            parser
                .parse(&format!(
                    "SELECT * {from} {{ ?s {} ?o }}",
                    vec!["<urn:p>+"; 50].join("/")
                ))
                .unwrap_err(),
            // The query lists the graphs for each clause.
            parser
                .parse(&format!(
                    "SELECT * {from} {{ {} }}",
                    vec!["{ GRAPH ?g {} }"; 200].join(" UNION ")
                ))
                .unwrap_err(),
            parser.parse(&paths(50)).unwrap_err(),
            parser.parse(&query(1_000)).unwrap_err(),
            parser.parse(&path(200)).unwrap_err(),
            update(5_000).unwrap_err(),
        ] {
            assert!(error.to_string().contains("too many graphs"), "{error}");
        }
    }
}
