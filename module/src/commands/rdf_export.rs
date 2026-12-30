//! `RDF.EXPORT` returns all statements of a dataset as N-Quads, one page at a time.

use falkorsemantic_mapper::query::{CypherExecutor, CypherValue};
use falkorsemantic_parser::export::{NQuadsWriter, QuadWriter};
use falkorsemantic_parser::rdf::{GraphName, Iri, Object, Quad, Subject, Triple};
use falkorsemantic_parser::results::Term;
use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use super::rdf_query::RedisCypherExecutor;
use super::rdf_update::IS_STATEMENT;
use super::utils::validate_graph_key;

const DEFAULT_COUNT: i64 = 1_000;

/// The most statements of a page. Other clients wait while a page is read.
const MAX_COUNT: i64 = 10_000;

/// The most characters that the terms of a page can have, unless it has only one statement
const MAX_CHARACTERS: i64 = 16 * 1024 * 1024;

/// The first and the last cursor, as for `SCAN`
const END: &str = "0";

/// The place in the dataset after which the next page starts. The order is that of the internal ids
/// of the subject and the relationship, which do not change while a statement is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cursor {
    node: i64,
    /// The last relationship of this node that was returned, or -1
    relationship: i64,
}

impl Cursor {
    fn parse(text: &str) -> Option<Self> {
        if text == END {
            return Some(Self {
                node: 0,
                relationship: -1,
            });
        }
        let (node, relationship) = text.split_once(':')?;
        let cursor = Self {
            node: node.parse().ok()?,
            relationship: relationship.parse().ok()?,
        };
        // The end of the page must be a number too.
        let is_valid =
            (0..i64::MAX - MAX_COUNT).contains(&cursor.node) && cursor.relationship >= -1;
        is_valid.then_some(cursor)
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.node, self.relationship)
    }
}

/// `RDF.EXPORT <graph_key> [CURSOR <cursor>] [COUNT <n>]`
///
/// Returns: Array with the next cursor and N-Quads. The cursor is `0` after the last page.
pub fn rdf_export(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    let key = args.get(1).ok_or(ValkeyError::WrongArity)?.try_as_str()?;
    validate_graph_key(key)?;
    let (mut cursor, mut count) = (Cursor::parse(END), Some(DEFAULT_COUNT));
    let mut options = args[2..].iter();
    while let Some(option) = options.next() {
        let option = option.try_as_str()?;
        let value = options.next().ok_or_else(|| {
            ValkeyError::String(format!(
                "Unknown argument, or its value is missing: {option}"
            ))
        })?;
        let value = value.try_as_str()?;
        match option.to_ascii_uppercase().as_str() {
            "CURSOR" => cursor = Cursor::parse(value),
            "COUNT" => {
                count = value
                    .parse()
                    .ok()
                    .filter(|count| (1..=MAX_COUNT).contains(count));
            }
            _ => return Err(ValkeyError::String(format!("Unknown argument: {option}"))),
        }
    }
    let cursor = cursor.ok_or(ValkeyError::Str(
        "CURSOR must be 0 or the cursor of the previous page",
    ))?;
    let count = count.ok_or_else(|| {
        ValkeyError::String(format!("COUNT must be a number from 1 to {MAX_COUNT}"))
    })?;

    let executor = RedisCypherExecutor::new(ctx, key);
    let (text, next) = read_page(&executor, cursor, count)?;
    let next = next.map_or_else(|| END.to_owned(), |cursor| cursor.to_string());
    Ok(ValkeyValue::Array(vec![
        ValkeyValue::BulkString(next),
        ValkeyValue::BulkString(text),
    ]))
}

/// Read the statements after `cursor` whose subjects are among the next `count` nodes. Also returns
/// where the next page starts, if there is one.
fn read_page(
    executor: &impl CypherExecutor,
    cursor: Cursor,
    count: i64,
) -> Result<(String, Option<Cursor>), ValkeyError> {
    let Cursor { node, relationship } = cursor;
    let end = node + count;
    // `FalkorDB` finds nodes by their id if the first condition has nothing else.
    let statements = format!(
        "MATCH (s) WHERE id(s) >= {node} AND id(s) < {end} WITH s MATCH (s)-[r]->(o) \
         WHERE {IS_STATEMENT} AND (id(s) > {node} OR id(r) > {relationship}) \
         WITH s, r, o ORDER BY id(s), id(r)"
    );
    let sizes = [
        "s.uri",
        "r.predicate",
        "r.graph",
        "o.uri",
        "o.value",
        "o.datatype",
        "o.language",
    ];
    let sizes = sizes.map(|text| format!("size(coalesce(toString({text}), ''))"));
    // Terms can have any size, so look at that before they are copied. One row has all of them, as
    // the server can limit the number of rows.
    let query = format!(
        "{statements} LIMIT {count} RETURN collect([id(s), id(r), {}])",
        sizes.join(" + ")
    );
    let found = run(executor, &query)?;
    let found = found.first().and_then(|row| row.first());
    let Some(CypherValue::List(found)) = found else {
        return Err(unexpected());
    };
    let mut characters = 0;
    let mut last = None;
    let mut taken = 0;
    for statement in found {
        let CypherValue::List(numbers) = statement else {
            return Err(unexpected());
        };
        let [CypherValue::Integer(node), CypherValue::Integer(relationship), CypherValue::Integer(size)] =
            numbers[..]
        else {
            return Err(unexpected());
        };
        characters += size;
        if taken > 0 && characters > MAX_CHARACTERS {
            break;
        }
        taken += 1;
        last = Some(Cursor { node, relationship });
    }
    let is_complete = taken == found.len() && (taken as i64) < count;

    let mut text = Vec::new();
    if taken > 0 {
        let term = |node: &str| {
            format!(
                "CASE WHEN {node}.uri IS NOT NULL THEN {{uri: {node}.uri}} ELSE \
                 {{value: {node}.value, datatype: {node}.datatype, language: {node}.language}} END"
            )
        };
        let query = format!(
            "{statements} LIMIT {taken} RETURN collect([{}, r.predicate, r.graph, {}])",
            term("s"),
            term("o")
        );
        let rows = run(executor, &query)?;
        let rows = rows.first().and_then(|row| row.first());
        let Some(CypherValue::List(rows)) = rows else {
            return Err(unexpected());
        };
        if rows.len() != taken {
            return Err(unexpected());
        }
        let writer = NQuadsWriter::new();
        for row in rows {
            let quad = quad(row).ok_or(ValkeyError::Str("The graph has an invalid statement"))?;
            writer
                .write_quad(&quad, &mut text)
                .map_err(|error| ValkeyError::String(format!("N-Quads error: {error}")))?;
        }
    }
    let text = String::from_utf8(text).map_err(|_| unexpected())?;
    if !is_complete {
        return Ok((text, last));
    }
    let more = run(
        executor,
        &format!("MATCH (s) WHERE id(s) >= {end} RETURN 1 LIMIT 1"),
    )?;
    let next = (!more.is_empty()).then_some(Cursor {
        node: end,
        relationship: -1,
    });
    Ok((text, next))
}

fn run(executor: &impl CypherExecutor, query: &str) -> Result<Vec<Vec<CypherValue>>, ValkeyError> {
    executor
        .execute(query)
        .map(|result| result.rows)
        .map_err(|error| ValkeyError::String(format!("Query error: {error}")))
}

const fn unexpected() -> ValkeyError {
    ValkeyError::Str("Unexpected result of a query")
}

fn quad(row: &CypherValue) -> Option<Quad> {
    let CypherValue::List(row) = row else {
        return None;
    };
    let [subject, CypherValue::String(predicate), graph, object] = row.as_slice() else {
        return None;
    };
    let graph = match graph {
        CypherValue::Null => None,
        CypherValue::String(graph) => Some(match resource(graph)? {
            Subject::Iri(iri) => GraphName::Iri(iri),
            Subject::BlankNode(node) => GraphName::BlankNode(node),
        }),
        _ => return None,
    };
    let predicate = Iri::new_unchecked(predicate.as_str());
    let triple = triple_of(stored_term(subject)?, predicate, stored_term(object)?)?;
    Some(Quad::new(triple, graph))
}

/// The term of a stored node, unless it is a triple term that is nested too deep
fn stored_term(node: &CypherValue) -> Option<Term> {
    let CypherValue::Map(properties) = node else {
        return None;
    };
    let is_too_deep = matches!(properties.get("uri"), Some(CypherValue::String(uri))
        if Triple::is_too_deep_key(uri));
    (!is_too_deep).then(|| node.to_term()).flatten()
}

fn resource(uri: &str) -> Option<Subject> {
    let node = CypherValue::Map([("uri".to_owned(), CypherValue::String(uri.to_owned()))].into());
    subject_of(node.to_term()?)
}

fn subject_of(term: Term) -> Option<Subject> {
    match term {
        Term::Iri(iri) => Some(Subject::Iri(iri)),
        Term::BlankNode(node) => Some(Subject::BlankNode(node)),
        Term::Literal(_) | Term::Triple(_) => None,
    }
}

/// A statement of these terms, if RDF allows them in their places
pub(super) fn triple_of(subject: Term, predicate: Iri, object: Term) -> Option<Triple> {
    Some(Triple {
        subject: subject_of(subject)?,
        predicate,
        object: match object {
            Term::Iri(iri) => Object::Iri(iri),
            Term::BlankNode(node) => Object::BlankNode(node),
            Term::Literal(literal) => Object::Literal(literal),
            Term::Triple(triple) => Object::Triple(triple),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_cursors_are_accepted() {
        for text in ["12:-1", "0:0", "7:123"] {
            assert_eq!(Cursor::parse(text).unwrap().to_string(), text);
        }
        assert_eq!(Cursor::parse("0"), Cursor::parse("0:-1"));
        for text in [
            "",
            "1",
            "-1:0",
            "1:-2",
            "1:2:3",
            "a:b",
            "9223372036854775807:0",
        ] {
            assert_eq!(Cursor::parse(text), None, "{text}");
        }
    }
}
