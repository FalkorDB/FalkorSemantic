//! Expected results from Oxigraph, for cases without a result written by hand.
//!
//! Oxigraph is a reference, not the definition of correct: where SPARQL allows more
//! than one answer, or Oxigraph departs from it, a case needs its own expected result.

use oxrdf::Dataset;
use oxttl::TriGParser;
use spareval::{QueryEvaluator, QueryResults};
use spargebra::SparqlParser;

use crate::results::{describe, diff, RowOrder, SparqlResults};
use crate::suite::{Failure, Live};

/// Load a `TriG` document into both engines, run each query on both and compare.
///
/// The order of rows counts only for a query that ends with `ORDER BY`. An error from
/// Oxigraph is never an answer, so it cannot be a known failure or an agreement.
pub fn expect_agreement(live: &mut Live, trig: &str, queries: &[&str]) -> Result<(), Failure> {
    if queries.is_empty() {
        return Err(Failure::Broken("no query to compare".into()));
    }
    let data = load(trig).map_err(Failure::Broken)?;
    live.create()?;
    live.insert(trig, &["FORMAT", "trig"])
        .map_err(Failure::in_setup)?;
    for query in queries {
        let expected = answer(&data, query)
            .map_err(|e| Failure::Broken(format!("Oxigraph failed: {e}\nquery: {query}")))?;
        let actual = match live.query(query) {
            Ok(actual) => Ok(actual),
            Err(Failure::Wrong(message)) => Err(message),
            Err(broken) => return Err(broken),
        };
        if let Some(message) = disagreement(trig, query, &expected, actual.as_ref()) {
            return Err(Failure::Wrong(message));
        }
    }
    Ok(())
}

fn load(trig: &str) -> Result<Dataset, String> {
    TriGParser::new()
        .for_slice(trig.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|e| format!("Oxigraph cannot load the data: {e}\n{trig}"))
}

fn answer(data: &Dataset, query: &str) -> Result<SparqlResults, String> {
    let query = SparqlParser::new()
        .parse_query(query)
        .map_err(|e| e.to_string())?;
    let results = QueryEvaluator::new()
        .prepare(&query)
        .execute(data)
        .map_err(|e| e.to_string())?;
    match results {
        QueryResults::Boolean(answer) => Ok(SparqlResults::Ask(answer)),
        QueryResults::Solutions(solutions) => Ok(SparqlResults::Select {
            vars: solutions
                .variables()
                .iter()
                .map(|variable| variable.as_str().to_owned())
                .collect(),
            rows: solutions
                .map(|solution| solution.map(|solution| solution.values().to_vec()))
                .collect::<Result<_, _>>()
                .map_err(|e| e.to_string())?,
        }),
        QueryResults::Graph(_) => Err("only SELECT and ASK can be compared".into()),
    }
}

/// Whether the outermost query orders its rows.
fn row_order(query: &str) -> RowOrder {
    let outermost = query
        .rsplit_once('}')
        .map_or(query, |(_, modifiers)| modifiers);
    if outermost.to_ascii_uppercase().contains("ORDER BY") {
        RowOrder::Exact
    } else {
        RowOrder::Any
    }
}

/// `None` if both engines give the same answer; otherwise everything needed to judge.
fn disagreement(
    trig: &str,
    query: &str,
    expected: &SparqlResults,
    actual: Result<&SparqlResults, &String>,
) -> Option<String> {
    let results = match actual {
        Ok(actual) => diff(expected, actual, row_order(query))?,
        Err(error) => format!("expected: {}\nactual:   {error}", describe(expected)),
    };
    Some(format!(
        "FalkorSemantic (actual) and Oxigraph (expected) disagree\n\
         data:\n{trig}\nquery: {query}\n{results}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::select;

    const DATA: &str = r#"
        <urn:a> <urn:p> 1 , "x"@en . <urn:b> <urn:p> 1 . _:n <urn:q> _:m .
        <urn:g> { <urn:a> <urn:p> 2 }
    "#;
    const VALUES: &str = "SELECT ?v WHERE { ?s <urn:p> ?v }";
    const ONE: &str = "\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>";

    fn compare(query: &str, actual: &SparqlResults) -> Option<String> {
        let expected = answer(&load(DATA).unwrap(), query).unwrap();
        disagreement(DATA, query, &expected, Ok(actual))
    }

    #[test]
    fn detects_every_difference_that_counts() {
        let same = select(&["v"], &[["\"x\"@en"], [ONE], [ONE]]);
        assert_eq!(compare(VALUES, &same), None);
        for (difference, rows) in [
            ("language", vec![["\"x\"@fr"], [ONE], [ONE]]),
            (
                "datatype",
                vec![
                    ["\"x\"@en"],
                    [ONE],
                    ["\"1\"^^<http://www.w3.org/2001/XMLSchema#decimal>"],
                ],
            ),
            ("missing duplicate", vec![["\"x\"@en"], [ONE]]),
            ("extra row", vec![["\"x\"@en"], [ONE], [ONE], [ONE]]),
        ] {
            let message = compare(VALUES, &select(&["v"], &rows)).expect(difference);
            for part in [DATA, VALUES, "expected: 3 row(s)", "actual: "] {
                assert!(message.contains(part), "{difference}: {message}");
            }
        }
        assert!(compare("ASK { <urn:a> ?p 1 }", &SparqlResults::Ask(false)).is_some());
    }

    #[test]
    fn ignores_blank_node_labels_and_row_order() {
        let query = "SELECT ?s ?o WHERE { ?s <urn:q> ?o }";
        assert_eq!(
            compare(query, &select(&["s", "o"], &[["_:x", "_:y"]])),
            None
        );
        assert!(compare(query, &select(&["s", "o"], &[["_:x", "_:x"]])).is_some());
        let reordered = select(&["v"], &[[ONE], ["\"x\"@en"], [ONE]]);
        assert_eq!(compare(VALUES, &reordered), None);
    }

    #[test]
    fn row_order_counts_only_for_an_ordered_query() {
        let query = "SELECT ?s WHERE { ?s <urn:p> 1 } ORDER BY ?s";
        assert_eq!(
            compare(query, &select(&["s"], &[["<urn:a>"], ["<urn:b>"]])),
            None
        );
        assert!(compare(query, &select(&["s"], &[["<urn:b>"], ["<urn:a>"]])).is_some());
        let inner = "SELECT ?s WHERE { { SELECT ?s WHERE { ?s ?p 1 } ORDER BY ?s LIMIT 2 } }";
        assert_eq!(row_order(inner), RowOrder::Any);
    }

    #[test]
    fn an_error_is_never_an_agreement() {
        let data = load(DATA).unwrap();
        assert!(answer(&data, "SELECT nonsense").is_err());
        assert!(answer(&data, "CONSTRUCT WHERE { ?s ?p ?o }").is_err());
        assert!(load("<urn:a> <urn:p>").is_err());
        let error = "the server replied with an error".to_owned();
        let empty = select::<[&str; 1], &str>(&["v"], &[]);
        assert!(disagreement(DATA, VALUES, &empty, Err(&error)).is_some());
    }
}
