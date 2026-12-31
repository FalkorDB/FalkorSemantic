//! `RDF.EXPORT` returns all statements of a dataset as N-Quads, one page at a time.

use falkorsemantic_mapper::query::{CypherExecutor, CypherValue};
use falkorsemantic_parser::export::{NQuadsWriter, QuadWriter};
use falkorsemantic_parser::rdf::{GraphName, Iri, Literal, Object, Quad, Subject, Triple};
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
    let found = collected(executor, &query)?;
    let mut characters = 0;
    let mut last = None;
    let mut taken = 0;
    for statement in &found {
        let &[CypherValue::Integer(node), CypherValue::Integer(relationship), CypherValue::Integer(size)] =
            columns(statement)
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
        // The sizes have no `value` of a subject, which RDF does not allow.
        let query = format!(
            "{statements} LIMIT {taken} RETURN collect([{{uri: s.uri}}, r.predicate, r.graph, \
             CASE WHEN o.uri IS NOT NULL THEN {{uri: o.uri}} ELSE \
             {{value: o.value, datatype: o.datatype, language: o.language}} END])"
        );
        let rows = collected(executor, &query)?;
        if rows.len() != taken {
            return Err(unexpected());
        }
        let writer = NQuadsWriter::new();
        for row in &rows {
            let quad =
                quad(columns(row)).ok_or(ValkeyError::Str("The graph has an invalid statement"))?;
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
        .map_err(|error| super::rdf_query::query_error(&error))
}

/// The list that `query` returns in its only row
fn collected(executor: &impl CypherExecutor, query: &str) -> Result<Vec<CypherValue>, ValkeyError> {
    match run(executor, query)?.pop().and_then(|mut row| row.pop()) {
        Some(CypherValue::List(values)) => Ok(values),
        _ => Err(unexpected()),
    }
}

fn columns(row: &CypherValue) -> &[CypherValue] {
    match row {
        CypherValue::List(columns) => columns,
        _ => &[],
    }
}

const fn unexpected() -> ValkeyError {
    ValkeyError::Str("Unexpected result of a query")
}

fn quad(row: &[CypherValue]) -> Option<Quad> {
    let [subject, CypherValue::String(predicate), graph, object] = row else {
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

/// The term of a stored node, unless it is a triple term that is nested too deep, or a text with an
/// invalid language, which `to_term` would replace
fn stored_term(node: &CypherValue) -> Option<Term> {
    let CypherValue::Map(properties) = node else {
        return None;
    };
    let is_too_deep = matches!(properties.get("uri"), Some(CypherValue::String(uri))
        if Triple::is_too_deep_key(uri));
    let has_wrong_language = matches!(properties.get("language"), Some(CypherValue::String(tag))
        if Literal::with_language("", tag).is_err());
    (!is_too_deep && !has_wrong_language)
        .then(|| node.to_term())
        .flatten()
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
    use falkorsemantic_mapper::query::{CypherResult, QueryError};
    use falkorsemantic_parser::formats::parse_nquads;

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

    /// Answers with the same values each time, whatever the query is
    struct Answers(Vec<CypherValue>, std::cell::Cell<usize>);

    impl CypherExecutor for Answers {
        fn execute(&self, _: &str) -> Result<CypherResult, QueryError> {
            let answer = self.0.get(self.1.replace(self.1.get() + 1)).cloned();
            Ok(CypherResult {
                columns: vec![],
                rows: answer.map(|answer| vec![answer]).into_iter().collect(),
                stats: None,
            })
        }

        fn execute_with_timeout(
            &self,
            query: &str,
            _: std::time::Duration,
        ) -> Result<CypherResult, QueryError> {
            self.execute(query)
        }
    }

    fn page(answers: &[CypherValue]) -> Result<(String, Option<Cursor>), ValkeyError> {
        let executor = Answers(answers.to_vec(), std::cell::Cell::new(0));
        read_page(&executor, Cursor::parse("0").unwrap(), 10)
    }

    #[test]
    fn test_invalid_answers_and_statements_are_errors() {
        use CypherValue::{Integer, List, Map, Null, String as Text};
        let node = |name: &str, value: &str| Map([(name.to_owned(), Text(value.into()))].into());
        let found = List(vec![List(vec![Integer(1), Integer(2), Integer(30)])]);
        let read = |subject, graph, object| {
            let row = List(vec![subject, Text("urn:p".into()), graph, object]);
            page(&[found.clone(), List(vec![row])])
        };
        let subject = || node("uri", "urn:s");

        let (text, next) = read(subject(), Null, node("value", "x")).unwrap();
        assert_eq!(text, "<urn:s> <urn:p> \"x\" .\n");
        assert_eq!(next, None);
        let blank = read(node("uri", "_:a"), Text("_:g".into()), node("uri", "_:b"));
        assert_eq!(blank.unwrap().0, "_:a <urn:p> _:b _:g .\n");

        let forged = "a <urn:p> <urn:o> .\n<urn:s>";
        let texts = |[value, language]: [&str; 2]| {
            let terms = [("value", value), ("language", language)];
            Map(terms
                .map(|(name, text)| (name.to_owned(), Text(text.into())))
                .into())
        };
        let written = read(subject(), Null, texts(["x", "ar--rtl"])).unwrap().0;
        assert_eq!(written, "<urn:s> <urn:p> \"x\"@ar--rtl .\n");
        let label = || format!("_:{forged}");
        let escaped = read(node("uri", &label()), Text(label()), node("uri", &label()));
        let escaped = escaped.unwrap().0;
        assert_eq!(escaped.lines().count(), 1);
        assert_eq!(parse_nquads(&escaped).unwrap().len(), 1);
        // RDF/XML allows this one.
        let dotted = read(node("uri", "_:b."), Null, subject()).unwrap().0;
        assert_eq!(dotted, "_:escaped-622e <urn:p> <urn:s> .\n");
        for (subject, graph, object) in [
            (subject(), Null, texts(["x", &format!("en {forged}")])),
            (subject(), Null, node("name", "no term")),
            (subject(), Null, node("uri", "relative")),
            (subject(), Text("relative".into()), subject()),
            (subject(), Null, texts(["x", "en-"])),
            (subject(), Null, texts(["x", "en1"])),
            (subject(), Integer(1), subject()),
            (node("value", "literal"), Null, subject()),
            (Null, Null, subject()),
        ] {
            assert!(read(subject, graph, object).is_err());
        }
        for answers in [
            &[][..],
            &[Integer(1)],
            &[List(vec![Integer(1)])],
            &[found.clone(), List(vec![])],
            &[found.clone(), List(vec![Null])],
        ] {
            assert!(page(answers).is_err());
        }
    }

    #[test]
    fn test_a_timeout_has_its_code() {
        struct Slow;
        impl CypherExecutor for Slow {
            fn execute(&self, _: &str) -> Result<CypherResult, QueryError> {
                Err(QueryError {
                    message: "Query timed out".into(),
                    code: Some("TIMEOUT".into()),
                    query: None,
                })
            }

            fn execute_with_timeout(
                &self,
                query: &str,
                _: std::time::Duration,
            ) -> Result<CypherResult, QueryError> {
                self.execute(query)
            }
        }
        let error = read_page(&Slow, Cursor::parse("0").unwrap(), 10).unwrap_err();
        assert_eq!(error.to_string(), "TIMEOUT Query timed out");
    }
}
