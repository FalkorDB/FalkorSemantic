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
};
use spargebra::Query;

use super::error::{SparqlError, SparqlResult};
use crate::base::longest_base;

/// Maximum nesting of brackets in the text of a query.
const MAX_NESTING: usize = 64;

/// Maximum nesting of `!`. The parser reads the operand of each one twice, so
/// the time to parse a query doubles with every level.
const MAX_NESTED_NOT: usize = 6;

/// Maximum depth of a parsed query, which bounds the length of a chain.
const MAX_DEPTH: usize = 256;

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

/// Size of IRIs that a query can repeat without a limit.
const LONG_IRI: usize = 4096;

/// Maximum size of all copies of a longer IRI.
const MAX_IRI_BYTES: usize = 128 * 1024 * 1024;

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
    check_iris(query.as_bytes(), base)?;
    if query.contains("\\u") || query.contains("\\U") {
        // The parser may decode escapes first, and they can hide brackets.
        let decoded = decode_escapes(query);
        check_iris(decoded.as_bytes(), base)?;
        return Ok(links.max(scan_text(decoded.as_bytes())?));
    }
    Ok(links)
}

/// Check that a long IRI is not repeated too often. Each name with a prefix, relative IRI and
/// statement with the same subject has its own copy of the full IRI.
fn check_iris(bytes: &[u8], base: Option<&str>) -> SparqlResult<()> {
    let longest = (1..bytes.len())
        .filter(|start| bytes[start - 1] == b'<')
        .filter_map(|start| Some(end_of_iri(bytes, start)? - start))
        .max()
        .unwrap_or(0);
    let uses = || {
        let separators = bytes
            .iter()
            .filter(|b| matches!(b, b':' | b'<' | b',' | b';'));
        separators.count()
    };
    // A relative IRI is added to the base.
    let longest = longest + longest_base(bytes) + base.map_or(0, str::len);
    if longest > LONG_IRI && longest.saturating_mul(uses()) > MAX_IRI_BYTES {
        return Err(SparqlError::parse(format!(
            "Query is too large: it can have IRIs of {longest} bytes and has many names. Use a shorter \
             base IRI or prefix"
        )));
    }
    Ok(())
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
            // An escaped character of a prefixed name.
            b'\\' => i += 1,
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
                // IRI. Terms can nest, although they are not supported.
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

/// Check that `query` is not deeper than [`MAX_DEPTH`] and does not match more
/// than [`MAX_STATEMENTS`].
pub(super) fn check_depth(query: &Query) -> SparqlResult<()> {
    let (Query::Select { pattern, .. }
    | Query::Ask { pattern, .. }
    | Query::Construct { pattern, .. }
    | Query::Describe { pattern, .. }) = query;
    pattern_depth(pattern, 0, &mut 0)
}

/// The next level, or an error if there are too many.
fn deeper(depth: usize) -> SparqlResult<usize> {
    if depth == MAX_DEPTH {
        return Err(too_deep("depth", MAX_DEPTH));
    }
    Ok(depth + 1)
}

fn count_statements(count: usize, statements: &mut usize) -> SparqlResult<()> {
    *statements += count;
    if *statements > MAX_STATEMENTS {
        return Err(too_deep("number of triple patterns", MAX_STATEMENTS));
    }
    Ok(())
}

fn pattern_depth(pattern: &GraphPattern, depth: usize, statements: &mut usize) -> SparqlResult<()> {
    let depth = deeper(depth)?;
    match pattern {
        GraphPattern::Values { .. } => Ok(()),
        GraphPattern::Bgp { patterns } => count_statements(patterns.len(), statements),
        GraphPattern::Path { path, .. } => {
            count_statements(1, statements)?;
            path_depth(path, depth)
        }
        GraphPattern::Join { left, right }
        | GraphPattern::Union { left, right }
        | GraphPattern::Minus { left, right } => {
            pattern_depth(left, depth, statements)?;
            pattern_depth(right, depth, statements)
        }
        GraphPattern::LeftJoin {
            left,
            right,
            expression,
        } => {
            pattern_depth(left, depth, statements)?;
            pattern_depth(right, depth, statements)?;
            expression
                .iter()
                .try_for_each(|expression| expression_depth(expression, depth, statements))
        }
        GraphPattern::Filter { expr, inner } => {
            expression_depth(expr, depth, statements)?;
            pattern_depth(inner, depth, statements)
        }
        GraphPattern::Extend {
            inner, expression, ..
        } => {
            expression_depth(expression, depth, statements)?;
            pattern_depth(inner, depth, statements)
        }
        GraphPattern::OrderBy { inner, expression } => {
            for order in expression {
                let (OrderExpression::Asc(key) | OrderExpression::Desc(key)) = order;
                expression_depth(key, depth, statements)?;
            }
            pattern_depth(inner, depth, statements)
        }
        GraphPattern::Group {
            inner, aggregates, ..
        } => {
            for (_, aggregate) in aggregates {
                if let AggregateExpression::FunctionCall { expr, .. } = aggregate {
                    expression_depth(expr, depth, statements)?;
                }
            }
            pattern_depth(inner, depth, statements)
        }
        GraphPattern::Graph { inner, .. }
        | GraphPattern::Project { inner, .. }
        | GraphPattern::Distinct { inner }
        | GraphPattern::Reduced { inner }
        | GraphPattern::Slice { inner, .. }
        | GraphPattern::Service { inner, .. } => pattern_depth(inner, depth, statements),
    }
}

fn expression_depth(
    expression: &Expression,
    depth: usize,
    statements: &mut usize,
) -> SparqlResult<()> {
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
            expression_depth(a, depth, statements)?;
            expression_depth(b, depth, statements)
        }
        Expression::UnaryPlus(a) | Expression::UnaryMinus(a) | Expression::Not(a) => {
            expression_depth(a, depth, statements)
        }
        Expression::In(a, list) => {
            expression_depth(a, depth, statements)?;
            list.iter()
                .try_for_each(|item| expression_depth(item, depth, statements))
        }
        Expression::If(a, b, c) => {
            expression_depth(a, depth, statements)?;
            expression_depth(b, depth, statements)?;
            expression_depth(c, depth, statements)
        }
        Expression::Coalesce(list) | Expression::FunctionCall(_, list) => list
            .iter()
            .try_for_each(|item| expression_depth(item, depth, statements)),
        Expression::Exists(pattern) => pattern_depth(pattern, depth, statements),
    }
}

fn path_depth(path: &PropertyPathExpression, depth: usize) -> SparqlResult<()> {
    let depth = deeper(depth)?;
    match path {
        PropertyPathExpression::NamedNode(_) | PropertyPathExpression::NegatedPropertySet(_) => {
            Ok(())
        }
        PropertyPathExpression::Sequence(a, b) | PropertyPathExpression::Alternative(a, b) => {
            path_depth(a, depth)?;
            path_depth(b, depth)
        }
        PropertyPathExpression::Reverse(a)
        | PropertyPathExpression::ZeroOrMore(a)
        | PropertyPathExpression::OneOrMore(a)
        | PropertyPathExpression::ZeroOrOne(a) => path_depth(a, depth),
    }
}

#[cfg(test)]
mod tests {
    use super::scan;
    use crate::sparql::{parse_sparql, SparqlParser};

    #[test]
    fn test_a_long_iri_cannot_be_repeated_often() {
        let query = |length: usize, uses: usize| {
            let names = "e:a ".repeat(uses);
            let iri = "x".repeat(length);
            format!("PREFIX e: <urn:{iri}> SELECT * {{ VALUES ?x {{ {names} }} }}")
        };
        for (length, uses) in [(4_000, 50_000), (100_000, 1_000)] {
            assert!(scan(&query(length, uses), None).is_ok());
        }
        let long = query(100_000, 2_000);
        for query in [long.replace("<urn", "\\u003Curn"), long] {
            let error = parse_sparql(&query).unwrap_err().to_string();
            assert!(error.contains("IRIs of 100004 bytes"), "{error}");
        }
        let base = format!("BASE <{}/> ", "x".repeat(4_000)).repeat(25);
        let query = format!(
            "BASE <u://a/> {base} SELECT * {{ VALUES ?x {{ {} }} }}",
            "<a> ".repeat(2_000)
        );
        let error = parse_sparql(&query).unwrap_err().to_string();
        assert!(error.contains("IRIs of 104032 bytes"), "{error}");

        // The base can also come from the caller.
        let parser = SparqlParser::new().with_base_iri(format!("urn://a/{}", "x".repeat(100_000)));
        for uses in [20, 2_000] {
            let query = format!("SELECT * {{ VALUES ?x {{ {} }} }}", "<a> ".repeat(uses));
            assert_eq!(parser.parse(&query).is_ok(), uses == 20);
            let update = format!("INSERT DATA {{ {} }}", "<a> <b> <c> . ".repeat(uses));
            assert_eq!(parser.parse_update(&update).is_ok(), uses == 20);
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
                for (name, query) in deep_queries(20_000) {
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
            // Double negation and triple terms are not SPARQL 1.1, but the
            // parser recurses into them before it reports that.
            let unsupported = ["not", "not with space"].contains(&name)
                || name.contains("term")
                || name.contains("reified");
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
}
