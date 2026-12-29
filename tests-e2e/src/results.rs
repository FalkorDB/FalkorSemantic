//! SPARQL results as values, and the one definition of "the same result".
//!
//! Actual results are read with `sparesults`, not with this project's own
//! result types, so a serializer bug cannot hide itself.

use std::collections::HashMap;
use std::fmt::Write as _;

use oxrdf::{BlankNode, NamedOrBlankNode, Term, Triple};
use serde::Deserialize;
use sparesults::{QueryResultsFormat, QueryResultsParser, SliceQueryResultsParserOutput};

/// Longest result table printed in full; larger ones are cut, differences first.
const MAX_PRINTED_ROWS: usize = 40;

/// One solution, with a cell per variable; `None` is unbound.
pub type Row = Vec<Option<Term>>;

/// A parsed SPARQL result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SparqlResults {
    /// The solutions of a `SELECT`, each aligned with `vars`.
    Select { vars: Vec<String>, rows: Vec<Row> },
    /// The answer of an `ASK`.
    Ask(bool),
}

/// Whether the order of rows is part of the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowOrder {
    /// Rows may come in any order.
    Any,
    /// The query orders its rows, so their order must match.
    Exact,
}

impl SparqlResults {
    /// Read a SPARQL 1.1 JSON results document.
    pub fn from_json(json: &str) -> Result<Self, String> {
        let parsed = QueryResultsParser::from_format(QueryResultsFormat::Json)
            .for_slice(json.as_bytes())
            .map_err(|e| e.to_string())?;
        match parsed {
            SliceQueryResultsParserOutput::Boolean(_) => {
                #[derive(Deserialize)]
                struct AskDocument {
                    boolean: bool,
                }

                // Unlike the streaming parser, this reads the whole document and rejects duplicates.
                let document =
                    serde_json::from_str::<AskDocument>(json).map_err(|e| e.to_string())?;
                Ok(Self::Ask(document.boolean))
            }
            SliceQueryResultsParserOutput::Solutions(solutions) => {
                serde_json::from_str::<serde::de::IgnoredAny>(json).map_err(|e| e.to_string())?;
                Self::from_solutions(solutions)
            }
        }
    }

    /// Read a SPARQL Query Results XML document.
    pub fn from_xml(xml: &str) -> Result<Self, String> {
        let parsed = QueryResultsParser::from_format(QueryResultsFormat::Xml)
            .for_slice(xml.as_bytes())
            .map_err(|e| e.to_string())?;
        match parsed {
            SliceQueryResultsParserOutput::Boolean(value) => {
                // The parser stops at the boolean, so check the rest too.
                check_xml_document(xml)?;
                Ok(Self::Ask(value))
            }
            SliceQueryResultsParserOutput::Solutions(solutions) => {
                // The parser accepts a document that ends early.
                check_xml_document(xml)?;
                Self::from_solutions(solutions)
            }
        }
    }

    fn from_solutions(solutions: sparesults::SliceSolutionsParser<'_>) -> Result<Self, String> {
        let vars = solutions
            .variables()
            .iter()
            .map(|v| v.as_str().to_owned())
            .collect();
        let rows = solutions
            .map(|solution| solution.map(|s| s.values().to_vec()))
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        Ok(Self::Select { vars, rows })
    }
}

/// Fail unless `xml` is one well-formed element with nothing but whitespace,
/// comments and processing instructions around it.
fn check_xml_document(xml: &str) -> Result<(), String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut depth = 0_usize;
    let mut roots = 0_usize;
    loop {
        let event = reader.read_event().map_err(|e| e.to_string())?;
        let outside = depth == 0;
        match event {
            Event::Eof => break,
            Event::Start(_) => {
                if outside {
                    roots += 1;
                }
                depth += 1;
            }
            Event::End(_) => depth -= 1,
            Event::Empty(_) if outside => roots += 1,
            // XML whitespace is ASCII only.
            Event::Text(text) if outside && !text.as_ref().trim_ascii().is_empty() => {
                return Err("text outside the root element".into());
            }
            Event::CData(_) | Event::GeneralRef(_) if outside => {
                return Err("content outside the root element".into());
            }
            _ => {}
        }
    }
    match (roots, depth) {
        (1, 0) => Ok(()),
        (_, 0) => Err(format!("expected one root element, found {roots}")),
        _ => Err("unclosed element".into()),
    }
}

/// The triples of a Turtle document, read with `oxttl`. The labels of blank
/// nodes are not stable, so compare graphs that have them with [`diff`].
pub fn turtle_triples(turtle: &str) -> Result<Vec<Triple>, String> {
    let mut triples = oxttl::TurtleParser::new()
        .for_slice(turtle.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    triples.sort_unstable_by_key(ToString::to_string);
    Ok(triples)
}

/// The expected answer of an `ASK`.
#[must_use]
pub const fn ask(value: bool) -> SparqlResults {
    SparqlResults::Ask(value)
}

/// The expected solutions of a `SELECT`.
///
/// Cells are N-Triples terms: `<urn:a>`, `"x"@en`, `_:b`. An empty cell is
/// unbound. Blank node labels only link cells to each other.
///
/// # Panics
/// If a cell is not a valid term or a row does not have one cell per variable.
#[must_use]
pub fn select<R: AsRef<[C]>, C: AsRef<str>>(vars: &[&str], rows: &[R]) -> SparqlResults {
    let parse_cell = |cell: &C| match cell.as_ref() {
        "" => None,
        text => Some(
            text.parse()
                .unwrap_or_else(|e| panic!("invalid expected term {text}: {e}")),
        ),
    };
    let rows = rows
        .iter()
        .map(|row| {
            let row = row.as_ref();
            assert_eq!(row.len(), vars.len(), "expected row has the wrong width");
            row.iter().map(parse_cell).collect()
        })
        .collect();
    SparqlResults::Select {
        vars: vars.iter().map(|&v| v.to_owned()).collect(),
        rows,
    }
}

/// Compare two results. `None` means they are the same; otherwise the text
/// shows both.
///
/// Variables are a set and duplicate rows count. Terms must agree in kind,
/// lexical form, language and datatype. Blank nodes must correspond one to one
/// across the whole result.
#[must_use]
pub fn diff(expected: &SparqlResults, actual: &SparqlResults, order: RowOrder) -> Option<String> {
    match (expected, actual) {
        (
            SparqlResults::Select { vars, rows },
            SparqlResults::Select {
                vars: actual_vars,
                rows: actual_rows,
            },
        ) => {
            let aligned = align_columns(vars, actual_vars, actual_rows);
            if aligned.as_ref().is_some_and(|a| same_rows(rows, a, order)) {
                return None;
            }
            // Without the same variables there are no rows to line up.
            let (actual_vars, actual_rows) = match &aligned {
                Some(aligned) => (vars, aligned),
                None => (actual_vars, actual_rows),
            };
            Some(format!(
                "expected: {}\nactual:   {}",
                table(vars, rows, actual_rows, order),
                table(actual_vars, actual_rows, rows, order),
            ))
        }
        _ if expected == actual => None,
        _ => Some(format!("expected: {expected:?}\nactual:   {actual:?}")),
    }
}

/// Print a result in full, up to the row limit.
#[must_use]
pub fn describe(result: &SparqlResults) -> String {
    match result {
        SparqlResults::Select { vars, rows } => table(vars, rows, rows, RowOrder::Exact),
        SparqlResults::Ask(answer) => format!("{answer}"),
    }
}

/// Reorder the cells of `rows` from the order of `from` to that of `to`.
/// `None` if the two are not the same set of variables.
fn align_columns(to: &[String], from: &[String], rows: &[Row]) -> Option<Vec<Row>> {
    let columns = to
        .iter()
        .map(|var| from.iter().position(|v| v == var))
        .collect::<Option<Vec<_>>>()
        .filter(|columns| columns.len() == from.len())?;
    Some(
        rows.iter()
            .map(|row| columns.iter().map(|&i| row[i].clone()).collect())
            .collect(),
    )
}

fn same_rows(expected: &[Row], actual: &[Row], order: RowOrder) -> bool {
    if expected.len() != actual.len() {
        return false;
    }
    if order == RowOrder::Exact {
        let mut nodes = Bijection::default();
        return expected.iter().zip(actual).all(|(e, a)| nodes.unify(e, a));
    }

    // Rows without blank nodes can only match an equal row, so count them.
    let (expected_ground, expected_open) = partition(expected);
    let (actual_ground, actual_open) = partition(actual);
    count(&expected_ground) == count(&actual_ground)
        && row_shapes(&expected_open) == row_shapes(&actual_open)
        && blank_node_profiles(&expected_open) == blank_node_profiles(&actual_open)
        && match_open(&expected_open, &actual_open, &Bijection::default())
}

/// The blank nodes in a term, which can be a triple term
pub fn blank_nodes(term: &mut Term) -> Vec<&mut BlankNode> {
    let mut nodes = Vec::new();
    let mut term = term;
    loop {
        match term {
            Term::BlankNode(node) => nodes.push(node),
            Term::Triple(triple) => {
                if let NamedOrBlankNode::BlankNode(node) = &mut triple.subject {
                    nodes.push(node);
                }
                term = &mut triple.object;
                continue;
            }
            Term::NamedNode(_) | Term::Literal(_) => {}
        }
        return nodes;
    }
}

/// The labels of the blank nodes in a cell, and the cell without them
fn split_labels(cell: &Option<Term>) -> (Vec<String>, Option<Term>) {
    let mut cell = cell.clone();
    let mut labels = Vec::new();
    for node in cell.iter_mut().flat_map(blank_nodes) {
        let label = std::mem::replace(node, BlankNode::new_unchecked("x"));
        labels.push(label.into_string());
    }
    (labels, cell)
}

fn row_shapes(rows: &[&Row]) -> HashMap<Row, usize> {
    let mut counts = HashMap::new();
    for row in rows {
        let shape = row.iter().map(|cell| split_labels(cell).1).collect();
        *counts.entry(shape).or_insert(0) += 1;
    }
    counts
}

// Renaming nodes preserves both their distinct count and each node's uses per column.
fn blank_node_profiles(rows: &[&Row]) -> Vec<Vec<usize>> {
    let mut profiles = HashMap::new();
    for row in rows {
        for (column, term) in row.iter().enumerate() {
            for label in split_labels(term).0 {
                profiles.entry(label).or_insert_with(|| vec![0; row.len()])[column] += 1;
            }
        }
    }
    let mut profiles: Vec<_> = profiles.into_values().collect();
    profiles.sort_unstable();
    profiles
}

fn partition(rows: &[Row]) -> (Vec<&Row>, Vec<&Row>) {
    rows.iter()
        .partition(|row| row.iter().all(|cell| split_labels(cell).0.is_empty()))
}

fn count<T: std::hash::Hash + Eq>(items: &[T]) -> HashMap<&T, usize> {
    let mut counts = HashMap::new();
    for item in items {
        *counts.entry(item).or_insert(0) += 1;
    }
    counts
}

/// Pair every expected row with its own actual row under one blank node
/// mapping, trying the most constrained expected row first.
fn match_open(expected: &[&Row], actual: &[&Row], nodes: &Bijection) -> bool {
    let candidates = |row: &Row| -> Vec<(usize, Bijection)> {
        actual
            .iter()
            .enumerate()
            .filter_map(|(i, candidate)| {
                let mut extended = nodes.clone();
                extended.unify(row, candidate).then_some((i, extended))
            })
            .collect()
    };
    let Some((next, options)) = expected
        .iter()
        .map(|row| candidates(row))
        .enumerate()
        .min_by_key(|(_, options)| options.len())
    else {
        return true;
    };
    fn without<'a>(rows: &[&'a Row], index: usize) -> Vec<&'a Row> {
        rows.iter()
            .copied()
            .enumerate()
            .filter(|(i, _)| *i != index)
            .map(|(_, row)| row)
            .collect()
    }
    let rest = without(expected, next);
    options
        .iter()
        .any(|(i, extended)| match_open(&rest, &without(actual, *i), extended))
}

/// A one-to-one mapping between expected and actual blank node labels.
#[derive(Debug, Clone, Default)]
struct Bijection {
    to_actual: HashMap<String, String>,
    to_expected: HashMap<String, String>,
}

impl Bijection {
    /// Extend the mapping so that the rows are equal, if that is possible.
    fn unify(&mut self, expected: &Row, actual: &Row) -> bool {
        expected.iter().zip(actual).all(|(expected, actual)| {
            let (expected_labels, expected) = split_labels(expected);
            let (actual_labels, actual) = split_labels(actual);
            let mut labels = expected_labels.into_iter().zip(actual_labels);
            expected == actual
                && labels.all(|(e, a)| {
                    *self.to_actual.entry(e.clone()).or_insert_with(|| a.clone()) == a
                        && *self.to_expected.entry(a).or_insert_with(|| e.clone()) == e
                })
        })
    }
}

/// Render rows, marking with `!` those the other side has no counterpart for.
fn table(vars: &[String], rows: &[Row], other: &[Row], order: RowOrder) -> String {
    let render = |row: &Row, label_blanks: bool| {
        row.iter()
            .map(|cell| match cell {
                None => "(unbound)".to_owned(),
                Some(term) if label_blanks => term.to_string(),
                term => split_labels(term)
                    .1
                    .map_or_else(String::new, |t| t.to_string()),
            })
            .collect::<Vec<_>>()
            .join(" | ")
    };
    let mut unmatched: HashMap<String, usize> = HashMap::new();
    for row in other {
        *unmatched.entry(render(row, false)).or_insert(0) += 1;
    }
    let mut lines: Vec<(bool, String)> = rows
        .iter()
        .map(|row| {
            let matched = unmatched
                .get_mut(&render(row, false))
                .filter(|n| **n > 0)
                .map(|n| *n -= 1)
                .is_some();
            (matched, render(row, true))
        })
        .collect();
    if order == RowOrder::Any {
        lines.sort();
    }

    let mut text = format!("{} row(s) of ?{}", rows.len(), vars.join(" ?"));
    for (matched, line) in lines.iter().take(MAX_PRINTED_ROWS) {
        let mark = if *matched { ' ' } else { '!' };
        let _ = write!(text, "\n  {mark} {line}");
    }
    if lines.len() > MAX_PRINTED_ROWS {
        let _ = write!(text, "\n    ... {} more", lines.len() - MAX_PRINTED_ROWS);
    }
    text
}

#[cfg(test)]
mod tests {
    #[test]
    fn rejects_incomplete_ask_document() {
        assert!(SparqlResults::from_json(r#"{"head":{},"boolean":true,"broken":"#).is_err());
        assert!(SparqlResults::from_json(r#"{"head":{},"boolean":true} false"#).is_err());
        assert_eq!(
            SparqlResults::from_json(r#"{"head":{},"boolean":true}"#).unwrap(),
            SparqlResults::Ask(true)
        );
    }

    #[test]
    fn rejects_duplicate_ask_boolean() {
        for duplicate in ["false", "true"] {
            let json = format!(r#"{{"head":{{}},"boolean":true,"boolean":{duplicate}}}"#);
            assert!(SparqlResults::from_json(&json).is_err(), "{json}");
        }
    }

    #[test]
    fn rejects_incomplete_select_after_results_and_head() {
        let document = r#"{"results":{"bindings":[{"x":{"type":"literal","value":"ok"}}]},"head":{"vars":["x"]}"#;
        let complete = format!("{document}}}");
        assert_eq!(
            SparqlResults::from_json(&complete).unwrap(),
            column(&["\"ok\""])
        );
        for invalid in [
            format!("{document},\"broken\":"),
            format!("{complete} true"),
        ] {
            assert!(SparqlResults::from_json(&invalid).is_err());
        }
    }

    use super::*;

    #[test]
    fn reads_xml_results_with_any_namespace_prefix() {
        let prefixed = r#"<?xml version="1.0"?>
<sr:sparql xmlns:sr="http://www.w3.org/2005/sparql-results#"><sr:head/><sr:boolean>false</sr:boolean></sr:sparql>"#;
        assert_eq!(SparqlResults::from_xml(prefixed), Ok(ask(false)));
        let solutions = r#"<?xml version="1.0"?>
<sparql xmlns="http://www.w3.org/2005/sparql-results#"><head><variable name="s"/></head>
<results><result><binding name="s"><uri>urn:a</uri></binding></result></results></sparql>"#;
        assert_eq!(
            SparqlResults::from_xml(solutions),
            Ok(select(&["s"], &[["<urn:a>"]]))
        );
        assert!(SparqlResults::from_xml("<sparql/>").is_err());
        let document = r#"<sparql xmlns="http://www.w3.org/2005/sparql-results#"><head/><boolean>false</boolean>"#;
        assert_eq!(
            SparqlResults::from_xml(&format!("{document}</sparql>\n")),
            Ok(ask(false))
        );
        for broken in [
            document.to_owned(),
            format!("{document}</sparql>trailing"),
            format!("{document}</sparql><sparql/>"),
            format!("{document}</wrong>"),
        ] {
            assert!(SparqlResults::from_xml(&broken).is_err(), "{broken}");
        }
        let truncated = solutions.strip_suffix("</results></sparql>").unwrap();
        assert!(SparqlResults::from_xml(truncated).is_err(), "{truncated}");
        let head_only = r#"<sparql xmlns="http://www.w3.org/2005/sparql-results#"><head><variable name="s"/></head><results>"#;
        assert!(SparqlResults::from_xml(head_only).is_err());
        assert!(SparqlResults::from_xml(&format!("{solutions}\u{a0}")).is_err());
    }

    #[test]
    fn reads_turtle_triples_in_a_stable_order() {
        let triples = turtle_triples("@prefix ex: <urn:> . ex:b ex:p ex:o . ex:a ex:p \"x\"@en .")
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert_eq!(
            triples,
            ["<urn:a> <urn:p> \"x\"@en", "<urn:b> <urn:p> <urn:o>"]
        );
        assert!(turtle_triples("<urn:a> <urn:p> .").is_err());
    }

    const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

    fn column(cells: &[&str]) -> SparqlResults {
        select(&["x"], &cells.iter().map(|c| [*c]).collect::<Vec<_>>())
    }

    fn same(expected: &SparqlResults, actual: &SparqlResults) -> bool {
        diff(expected, actual, RowOrder::Any).is_none()
    }

    #[test]
    fn reads_select_and_ask_documents() {
        let json = r#"{"head":{"vars":["s","v"]},"results":{"bindings":[
            {"s":{"type":"bnode","value":"g7"},"v":{"type":"literal","value":"x","xml:lang":"en"}},
            {"s":{"type":"uri","value":"urn:a"}}]}}"#;
        let actual = SparqlResults::from_json(json).unwrap();
        let expected = select(&["s", "v"], &[["_:b", "\"x\"@en"], ["<urn:a>", ""]]);
        assert_eq!(diff(&expected, &actual, RowOrder::Any), None);

        let answer = SparqlResults::from_json(r#"{"head":{},"boolean":true}"#).unwrap();
        assert!(same(&ask(true), &answer));
        assert!(!same(&ask(false), &answer));
        assert!(!same(&column(&[]), &answer));
        assert!(SparqlResults::from_json("not json").is_err());
    }

    #[test]
    fn reports_any_change_to_a_term() {
        let integer = format!("\"1\"^^<{XSD}integer>");
        let decimal = format!("\"1\"^^<{XSD}decimal>");
        let padded = format!("\"01\"^^<{XSD}integer>");
        for (expected, actual) in [
            (integer.as_str(), decimal.as_str()),
            (&integer, "\"1\""),
            (&integer, &padded),
            ("\"x\"@en", "\"x\"@fr"),
            ("\"x\"@en", "\"x\""),
            ("\"urn:a\"", "<urn:a>"),
            ("<urn:a>", "_:a"),
            ("\"x\"", ""),
        ] {
            let (expected, actual) = (column(&[expected]), column(&[actual]));
            for order in [RowOrder::Any, RowOrder::Exact] {
                assert!(diff(&expected, &actual, order).is_some(), "{expected:?}");
                assert!(diff(&actual, &expected, order).is_some(), "{expected:?}");
            }
        }
    }

    #[test]
    fn counts_rows_and_variables() {
        assert!(!same(&column(&["\"a\"", "\"a\""]), &column(&["\"a\""])));
        assert!(!same(
            &column(&["\"a\"", "\"a\"", "\"b\""]),
            &column(&["\"a\"", "\"b\"", "\"b\""])
        ));
        assert!(!same(&column(&[]), &column(&[""])));
        let renamed = select(&["y"], &[["\"a\""]]);
        assert!(!same(&column(&["\"a\""]), &renamed));
    }

    #[test]
    fn row_order_counts_only_when_asked() {
        let (ab, ba) = (column(&["\"a\"", "\"b\""]), column(&["\"b\"", "\"a\""]));
        assert_eq!(diff(&ab, &ba, RowOrder::Any), None);
        assert!(diff(&ab, &ba, RowOrder::Exact).is_some());
        assert_eq!(diff(&ab, &ab, RowOrder::Exact), None);
    }

    #[test]
    fn column_order_and_equivalent_spellings_do_not_count() {
        let sv = select(&["s", "v"], &[["<urn:a>", "\"x\"@EN"]]);
        let vs = select(&["v", "s"], &[["\"x\"@en", "<urn:a>"]]);
        assert!(same(&sv, &vs));
        let typed = format!("\"x\"^^<{XSD}string>");
        assert!(same(&column(&["\"x\""]), &column(&[&typed])));
    }

    #[test]
    fn blank_nodes_match_by_structure() {
        let edges = |rows: &[[&str; 2]]| select(&["s", "o"], rows);
        let chain = edges(&[["_:a", "_:b"], ["_:b", "_:c"], ["_:c", "\"end\""]]);
        let renamed = edges(&[["_:z", "\"end\""], ["_:x", "_:y"], ["_:y", "_:z"]]);
        assert!(same(&chain, &renamed));

        // The same rows with a link broken, and with two nodes merged.
        let broken = edges(&[["_:x", "_:y"], ["_:q", "_:z"], ["_:z", "\"end\""]]);
        assert!(!same(&chain, &broken));
        assert!(!same(&broken, &chain));
        let shared = edges(&[["_:a", "\"1\""], ["_:a", "\"2\""]]);
        let split = edges(&[["_:a", "\"1\""], ["_:b", "\"2\""]]);
        for order in [RowOrder::Any, RowOrder::Exact] {
            assert!(diff(&shared, &split, order).is_some());
            assert!(diff(&split, &shared, order).is_some());
        }

        // Needs backtracking: every row has the same shape.
        let cycle = edges(&[["_:a", "_:b"], ["_:b", "_:c"], ["_:c", "_:a"]]);
        let rotated = edges(&[["_:2", "_:0"], ["_:0", "_:1"], ["_:1", "_:2"]]);
        let loops = edges(&[["_:a", "_:b"], ["_:b", "_:a"], ["_:c", "_:c"]]);
        assert!(same(&cycle, &rotated));
        assert!(!same(&cycle, &loops));
    }

    #[test]
    fn blank_nodes_in_triple_terms_match_by_structure() {
        // The first cell has two nodes, one of them in a nested term. The second cell uses one again.
        let row = |a: &str, b: &str, other: &str| {
            let term = format!("<<( _:{a} <urn:p> <<( _:{b} <urn:q> _:{a} )>> )>>");
            select(&["t", "n"], &[[term, format!("_:{other}")]])
        };
        let expected = row("a", "b", "b");
        for order in [RowOrder::Any, RowOrder::Exact] {
            for renamed in [row("x", "y", "y"), row("b", "a", "a")] {
                assert_eq!(diff(&expected, &renamed, order), None);
            }
            for (case, wrong) in [
                ("merged", row("x", "x", "x")),
                ("split", row("x", "y", "z")),
                ("the other node", row("x", "y", "x")),
            ] {
                assert!(diff(&expected, &wrong, order).is_some(), "{case}");
                assert!(diff(&wrong, &expected, order).is_some(), "{case}");
            }

            // The same nodes in different rows
            let rows = |second: &str| {
                let term = |node: &str| [format!("<<( _:{node} <urn:p> <urn:o> )>>")];
                select(&["t"], &[term("a"), term(second)])
            };
            assert_eq!(diff(&rows("a"), &rows("a"), order), None);
            assert!(diff(&rows("a"), &rows("b"), order).is_some());
            assert!(diff(&rows("b"), &rows("a"), order).is_some());
        }
    }

    #[test]
    fn rejects_symmetric_blank_node_count_mismatch() {
        let expected: Vec<_> = (0..16).map(|i| [format!("_:b{i}")]).collect();
        let mut actual = expected.clone();
        actual[15] = actual[0].clone();
        assert!(!same(&select(&["x"], &expected), &select(&["x"], &actual)));
    }

    #[test]
    fn rejects_equal_blank_node_profiles_with_different_ground_cells() {
        let expected: Vec<_> = (0..9)
            .map(|i| [format!("_:b{i}"), r#""A""#.into()])
            .collect();
        let mut actual = expected.clone();
        actual[8][1] = r#""B""#.into();
        assert!(!same(
            &select(&["b", "value"], &expected),
            &select(&["b", "value"], &actual)
        ));
    }

    #[test]
    fn a_mismatch_prints_both_results() {
        let text = diff(
            &column(&["\"a\"@en", "\"b\""]),
            &column(&["\"a\"@fr", "\"b\""]),
            RowOrder::Any,
        )
        .unwrap();
        assert_eq!(
            text,
            "expected: 2 row(s) of ?x\n  ! \"a\"@en\n    \"b\"\n\
             actual:   2 row(s) of ?x\n  ! \"a\"@fr\n    \"b\""
        );
    }
}
