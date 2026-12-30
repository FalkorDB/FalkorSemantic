//! Functions of texts that `FalkorDB` cannot compute: the hash functions and `ENCODE_FOR_URI`
//!
//! [`Query::take_text_calls`] replaces each call by one that looks its value up, and returns a query
//! for the texts that the call can get. This module does not compute anything.

use std::fmt::Write;

use spargebra::algebra::{
    AggregateExpression, Expression, Function, GraphPattern, OrderExpression,
};
use spargebra::term::{NamedNode, NamedNodePattern, Variable};

use super::parser::convert_query;
use super::{Query, QueryDataset, SparqlError, SparqlResult};

/// Maximum number of these calls in a query. Each evaluates its pattern once more.
const MAX_TEXT_CALLS: usize = 16;

/// Maximum size of the patterns that all calls of a query repeat, with full IRIs. The memory and the
/// time to translate them are many times that.
const MAX_REPEATED_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of different texts for one call
pub const MAX_CALL_TEXTS: usize = 100_000;

/// Starts the name of the function that gives the text for a call. The function of the call follows. No
/// IRI has a space.
pub const TEXT_OF_CALL: &str = "text of ";
/// Starts the name of the function that looks up the value of a call. The index of the call, a space
/// and its function follow.
pub const VALUE_OF_CALL: &str = "value of ";

/// A call whose value must be known before the query runs
#[derive(Debug, Clone)]
pub struct TextCall {
    pub function: Function,
    /// Selects the different texts, at most one more than [`MAX_CALL_TEXTS`]. It can look up the
    /// values of the calls before this one.
    pub texts: Query,
}

/// Whether `FalkorDB` cannot compute the function
pub(super) const fn is_text_function(function: &Function) -> bool {
    use Function as F;
    matches!(
        function,
        F::Md5 | F::Sha1 | F::Sha256 | F::Sha384 | F::Sha512 | F::EncodeForUri
    )
}

impl Query {
    /// Replace each hash function and `ENCODE_FOR_URI` by [`VALUE_OF_CALL`] with the index of its call
    /// in the result.
    pub fn take_text_calls(&mut self) -> SparqlResult<Vec<TextCall>> {
        let original = self.inner();
        let dataset = match self {
            Self::Select(query) => &query.dataset,
            Self::Construct(query) => &query.dataset,
            Self::Ask(query) => &query.dataset,
            Self::Describe(query) => &query.dataset,
        };
        let mut finder = Finder {
            original: &original,
            dataset: dataset.clone(),
            graphs: Vec::new(),
            repeated: ByteCount(0),
            calls: Vec::new(),
        };
        let (pattern, order_by) = match self {
            Self::Select(query) => (&mut query.pattern, query.order_by.as_mut()),
            Self::Construct(query) => (&mut query.pattern, Some(&mut query.order_by)),
            Self::Ask(query) => (&mut query.pattern, None),
            Self::Describe(query) => (&mut query.pattern, None),
        };
        finder.pattern(&mut pattern.inner)?;
        for condition in order_by.into_iter().flatten() {
            finder.expression(&mut condition.expression.inner, &pattern.inner)?;
        }
        Ok(finder.calls)
    }
}

/// Counts the bytes of a text without storing it, up to [`MAX_REPEATED_BYTES`].
struct ByteCount(usize);

impl Write for ByteCount {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.0 += text.len();
        if self.0 > MAX_REPEATED_BYTES {
            return Err(std::fmt::Error);
        }
        Ok(())
    }
}

struct Finder<'a> {
    original: &'a spargebra::Query,
    /// What the original queries. `WITH` in an update has no form in the original itself.
    dataset: Option<QueryDataset>,
    /// The `GRAPH` clauses around the current pattern
    graphs: Vec<NamedNodePattern>,
    repeated: ByteCount,
    calls: Vec<TextCall>,
}

impl Finder<'_> {
    fn pattern(&mut self, pattern: &mut GraphPattern) -> SparqlResult<()> {
        use GraphPattern as GP;
        match pattern {
            GP::Bgp { .. } | GP::Path { .. } | GP::Values { .. } | GP::Service { .. } => Ok(()),
            GP::Join { left, right } | GP::Union { left, right } | GP::Minus { left, right } => {
                self.pattern(left)?;
                self.pattern(right)
            }
            GP::LeftJoin {
                left,
                right,
                expression,
            } => {
                self.pattern(left)?;
                self.pattern(right)?;
                let Some(expression) = expression.as_mut().filter(|e| has_text_call(e)) else {
                    return Ok(());
                };
                let both = GP::Join {
                    left: left.clone(),
                    right: right.clone(),
                };
                self.expression(expression, &both)
            }
            GP::Graph { name, inner } => {
                self.graphs.push(name.clone());
                let result = self.pattern(inner);
                self.graphs.pop();
                result
            }
            GP::Filter { expr, inner } => {
                self.pattern(inner)?;
                self.expression(expr, inner)
            }
            GP::Extend {
                inner, expression, ..
            } => {
                self.pattern(inner)?;
                self.expression(expression, inner)
            }
            GP::OrderBy { inner, expression } => {
                self.pattern(inner)?;
                expression.iter_mut().try_for_each(|order| {
                    let (OrderExpression::Asc(expression) | OrderExpression::Desc(expression)) =
                        order;
                    self.expression(expression, inner)
                })
            }
            GP::Group {
                inner, aggregates, ..
            } => {
                self.pattern(inner)?;
                aggregates
                    .iter_mut()
                    .try_for_each(|(_, aggregate)| match aggregate {
                        AggregateExpression::FunctionCall { expr, .. } => {
                            self.expression(expr, inner)
                        }
                        AggregateExpression::CountSolutions { .. } => Ok(()),
                    })
            }
            GP::Project { inner, .. }
            | GP::Distinct { inner }
            | GP::Reduced { inner }
            | GP::Slice { inner, .. } => self.pattern(inner),
        }
    }

    /// Replace the calls in an expression over the solutions of `scope`, the inner ones first.
    fn expression(
        &mut self,
        expression: &mut Expression,
        scope: &GraphPattern,
    ) -> SparqlResult<()> {
        if let Expression::Exists(pattern) = expression {
            // The pattern depends on the solution, so its texts are not known before.
            return if pattern_has(pattern, &mut has_text_call) {
                Err(SparqlError::unsupported(
                    "A hash function or ENCODE_FOR_URI in EXISTS is not supported",
                ))
            } else {
                Ok(())
            };
        }
        for part in parts_mut(expression) {
            self.expression(part, scope)?;
        }
        if let Expression::FunctionCall(function, arguments) = expression {
            if is_text_function(function) {
                let index = self.calls.len();
                self.add_call(function.clone(), arguments.clone(), scope)?;
                *function = named(format!("{VALUE_OF_CALL}{index} {function}"));
            }
        }
        Ok(())
    }

    fn add_call(
        &mut self,
        function: Function,
        arguments: Vec<Expression>,
        scope: &GraphPattern,
    ) -> SparqlResult<()> {
        if self.calls.len() == MAX_TEXT_CALLS {
            return Err(SparqlError::unsupported(format!(
                "A query can have at most {MAX_TEXT_CALLS} calls of hash functions and ENCODE_FOR_URI"
            )));
        }
        if arguments.iter().any(is_random) || pattern_has(scope, &mut is_random) {
            return Err(SparqlError::unsupported(format!(
                "{function} together with RAND, UUID, STRUUID or BNODE is not supported"
            )));
        }
        if write!(self.repeated, "{scope}").is_err() {
            return Err(SparqlError::unsupported(format!(
                "The patterns before all calls of hash functions and ENCODE_FOR_URI can have at \
                 most {} MiB together",
                MAX_REPEATED_BYTES >> 20
            )));
        }
        // No variable of a query has a colon.
        let text = Variable::new_unchecked("call:text");
        let mut pattern = GraphPattern::Extend {
            inner: Box::new(scope.clone()),
            variable: text.clone(),
            expression: Expression::FunctionCall(
                named(format!("{TEXT_OF_CALL}{function}")),
                arguments,
            ),
        };
        for name in self.graphs.iter().rev() {
            pattern = GraphPattern::Graph {
                name: name.clone(),
                inner: Box::new(pattern),
            };
        }
        // An argument without a text has no value, and must not count.
        let pattern = GraphPattern::Filter {
            expr: Expression::Bound(text.clone()),
            inner: Box::new(pattern),
        };
        let pattern = GraphPattern::Slice {
            inner: Box::new(GraphPattern::Distinct {
                inner: Box::new(GraphPattern::Project {
                    inner: Box::new(pattern),
                    variables: vec![text],
                }),
            }),
            start: 0,
            length: Some(MAX_CALL_TEXTS + 1),
        };
        let (spargebra::Query::Select {
            dataset, base_iri, ..
        }
        | spargebra::Query::Construct {
            dataset, base_iri, ..
        }
        | spargebra::Query::Describe {
            dataset, base_iri, ..
        }
        | spargebra::Query::Ask {
            dataset, base_iri, ..
        }) = self.original;
        let texts = spargebra::Query::Select {
            dataset: dataset.clone(),
            pattern,
            base_iri: base_iri.clone(),
        };
        // Only `DESCRIBE` needs the text of the query.
        let mut texts = convert_query("", texts)?;
        if let Query::Select(query) = &mut texts {
            query.dataset = self.dataset.clone();
        }
        self.calls.push(TextCall { function, texts });
        Ok(())
    }
}

fn named(name: String) -> Function {
    Function::Custom(NamedNode::new_unchecked(name))
}

/// The direct parts of an expression, without the pattern of an `EXISTS`
pub(super) fn parts_mut(expression: &mut Expression) -> Vec<&mut Expression> {
    use Expression as E;
    match expression {
        E::NamedNode(_) | E::Literal(_) | E::Variable(_) | E::Bound(_) | E::Exists(_) => Vec::new(),
        E::UnaryPlus(part) | E::UnaryMinus(part) | E::Not(part) => vec![part],
        E::Or(left, right)
        | E::And(left, right)
        | E::Equal(left, right)
        | E::SameTerm(left, right)
        | E::Greater(left, right)
        | E::GreaterOrEqual(left, right)
        | E::Less(left, right)
        | E::LessOrEqual(left, right)
        | E::Add(left, right)
        | E::Subtract(left, right)
        | E::Multiply(left, right)
        | E::Divide(left, right) => vec![left, right],
        E::If(condition, first, second) => vec![condition, first, second],
        E::In(value, list) => std::iter::once(&mut **value).chain(list).collect(),
        E::Coalesce(list) | E::FunctionCall(_, list) => list.iter_mut().collect(),
    }
}

/// The direct parts of an expression, without the pattern of an `EXISTS`
pub(super) fn parts(expression: &Expression) -> Vec<&Expression> {
    use Expression as E;
    match expression {
        E::NamedNode(_) | E::Literal(_) | E::Variable(_) | E::Bound(_) | E::Exists(_) => Vec::new(),
        E::UnaryPlus(part) | E::UnaryMinus(part) | E::Not(part) => vec![part],
        E::Or(left, right)
        | E::And(left, right)
        | E::Equal(left, right)
        | E::SameTerm(left, right)
        | E::Greater(left, right)
        | E::GreaterOrEqual(left, right)
        | E::Less(left, right)
        | E::LessOrEqual(left, right)
        | E::Add(left, right)
        | E::Subtract(left, right)
        | E::Multiply(left, right)
        | E::Divide(left, right) => vec![left, right],
        E::If(condition, first, second) => vec![condition, first, second],
        E::In(value, list) => std::iter::once(&**value).chain(list).collect(),
        E::Coalesce(list) | E::FunctionCall(_, list) => list.iter().collect(),
    }
}

/// Whether an expression has a call of a function, also in an `EXISTS`
fn has_call(expression: &Expression, is_wanted: fn(&Function) -> bool) -> bool {
    match expression {
        Expression::Exists(pattern) => pattern_has(pattern, &mut |part| has_call(part, is_wanted)),
        Expression::FunctionCall(function, _) if is_wanted(function) => true,
        _ => parts(expression)
            .into_iter()
            .any(|part| has_call(part, is_wanted)),
    }
}

fn has_text_call(expression: &Expression) -> bool {
    has_call(expression, is_text_function)
}

/// Whether an expression can have another value when the query for the texts evaluates it
fn is_random(expression: &Expression) -> bool {
    has_call(expression, |function| {
        matches!(
            function,
            Function::Rand | Function::Uuid | Function::StrUuid | Function::BNode
        )
    })
}

/// Whether a pattern has a function with another value for each solution
#[must_use]
pub fn has_random_value(pattern: &GraphPattern) -> bool {
    pattern_has(pattern, &mut is_random)
}

fn pattern_has(pattern: &GraphPattern, test: &mut impl FnMut(&Expression) -> bool) -> bool {
    use GraphPattern as GP;
    match pattern {
        GP::Bgp { .. } | GP::Path { .. } | GP::Values { .. } => false,
        GP::Join { left, right } | GP::Union { left, right } | GP::Minus { left, right } => {
            pattern_has(left, test) || pattern_has(right, test)
        }
        GP::LeftJoin {
            left,
            right,
            expression,
        } => {
            expression.as_ref().is_some_and(&mut *test)
                || pattern_has(left, test)
                || pattern_has(right, test)
        }
        GP::Filter { expr, inner } => test(expr) || pattern_has(inner, test),
        GP::Extend {
            inner, expression, ..
        } => test(expression) || pattern_has(inner, test),
        GP::OrderBy { inner, expression } => {
            expression.iter().any(|order| {
                let (OrderExpression::Asc(expression) | OrderExpression::Desc(expression)) = order;
                test(expression)
            }) || pattern_has(inner, test)
        }
        GP::Group {
            inner, aggregates, ..
        } => {
            aggregates.iter().any(|(_, aggregate)| {
                matches!(aggregate, AggregateExpression::FunctionCall { expr, .. } if test(expr))
            }) || pattern_has(inner, test)
        }
        GP::Graph { inner, .. }
        | GP::Project { inner, .. }
        | GP::Distinct { inner }
        | GP::Reduced { inner }
        | GP::Slice { inner, .. }
        | GP::Service { inner, .. } => pattern_has(inner, test),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::SparqlParser;

    fn take(query: &str) -> SparqlResult<(Query, Vec<TextCall>)> {
        let mut query = SparqlParser::new().parse(query).unwrap();
        let calls = query.take_text_calls()?;
        Ok((query, calls))
    }

    #[test]
    fn calls_are_replaced_from_the_inside() {
        let (query, calls) = take(
            "SELECT (SHA1(MD5(?o)) AS ?h) FROM <urn:g> \
             { GRAPH ?g { ?s ?p ?o FILTER(ENCODE_FOR_URI(?o) != \"\") } }",
        )
        .unwrap();
        let functions: Vec<_> = calls.iter().map(|call| &call.function).collect();
        assert_eq!(
            functions,
            [&Function::EncodeForUri, &Function::Md5, &Function::Sha1]
        );
        let Query::Select(select) = &query else {
            panic!("{query}");
        };
        let pattern = select.pattern.inner();
        assert!(!pattern_has(pattern, &mut has_text_call), "{pattern}");

        let texts: Vec<_> = calls.iter().map(|call| call.texts.to_string()).collect();
        // The first call is in the `GRAPH`, and later ones use the values of those before.
        for (text, part) in texts.iter().zip(["GRAPH ?g", "value of 0", "value of 1"]) {
            assert!(text.contains(part), "{text}");
            assert!(text.contains("FROM <urn:g>"), "{text}");
            // Rows without a text must not take the place of others.
            assert!(text.contains("BOUND(?call:text)"), "{text}");
        }
        assert!(!texts[0].contains("value of "), "{}", texts[0]);
    }

    #[test]
    fn calls_that_are_not_known_before_are_errors() {
        for (query, error) in [
            (
                "ASK { ?s ?p ?o FILTER EXISTS { ?s ?q ?x FILTER(MD5(?x) = ?o) } }",
                "EXISTS",
            ),
            ("SELECT (MD5(STRUUID()) AS ?h) {}", "STRUUID"),
            (
                "SELECT (MD5(?x) AS ?h) { ?s ?p ?x FILTER(RAND() < 0.5) }",
                "RAND",
            ),
            (
                "SELECT (MD5(?x) AS ?h) { { SELECT ?x { ?s ?p ?x } ORDER BY BNODE() LIMIT 1 } }",
                "BNODE",
            ),
        ] {
            let message = take(query).unwrap_err().to_string();
            assert!(message.contains(error), "{message}");
        }
        let calls = "MD5(?o),".repeat(17);
        let query = format!("ASK {{ ?s ?p ?o FILTER(?s IN ({} 1)) }}", calls);
        assert!(take(&query).unwrap_err().to_string().contains("at most 16"));
        // The size of the patterns counts for each call.
        let query = |calls: usize| {
            let calls: String = (0..calls).map(|i| format!("(MD5(?o) AS ?h{i})")).collect();
            let statements = format!("?s <urn:{}> ?o .", "x".repeat(4096)).repeat(512);
            format!("SELECT {calls} {{ {statements} }}")
        };
        assert!(take(&query(5)).is_ok());
        let error = take(&query(8)).unwrap_err().to_string();
        assert!(error.contains("at most 16 MiB"), "{error}");
    }

    #[test]
    fn other_queries_stay_the_same() {
        let text = "SELECT ?s { ?s ?p ?o OPTIONAL { ?s ?q ?x FILTER(?x > RAND()) } } ORDER BY ?o";
        let (query, calls) = take(text).unwrap();
        assert!(calls.is_empty());
        let same = SparqlParser::new().parse(text).unwrap();
        assert_eq!(format!("{query:?}"), format!("{same:?}"));
    }
}
