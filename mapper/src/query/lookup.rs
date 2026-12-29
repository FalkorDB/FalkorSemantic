//! Values of the functions of texts that `FalkorDB` cannot compute.
//!
//! The executor reads the texts that a call can get, computes their values here, and gives both to
//! later queries as parameters.

use std::fmt::Write;

use falkorsemantic_parser::results::{SelectResults, Term};
use falkorsemantic_parser::sparql::MAX_CALL_TEXTS;
use sha2::Digest;
use spargebra::algebra::Function;

use super::executor::QueryError;
use super::CypherQuery;
use crate::graph::escape_cypher_literal;

/// Most bytes of the texts and values of a query, which are held in memory and sent as text
const MAX_BYTES: usize = 64 * 1024 * 1024;

/// Most bytes of a text to convert before the size and the time are checked
const MAX_PIECE: usize = 64 * 1024;

/// A call whose values to compute before the main query.
#[derive(Debug, Clone)]
pub struct TextLookup {
    /// Starts the names of the query parameters with the sorted texts, their values, and the steps
    /// of a binary search.
    pub parameter: String,
    pub function: Function,
    /// Selects the different texts. It can use the parameters of the lookups before this one.
    pub texts: CypherQuery,
}

impl TextLookup {
    /// The start of the parameter names for the call with this index.
    pub(super) fn name(index: impl std::fmt::Display) -> String {
        format!("call_{index}")
    }

    /// The Cypher expression for the value of a text. It is null for null.
    ///
    /// `position` and `step` are names for its own variables.
    pub(super) fn value_of(parameter: &str, text: &str, position: &str, step: &str) -> String {
        // The largest index whose text is not after this one. After the end, a text is null.
        format!(
            "[{position} IN [reduce({position} = 0, {step} IN ${parameter}_steps | \
             CASE WHEN ${parameter}_texts[{position} + {step}] <= {text} \
             THEN {position} + {step} ELSE {position} END)] \
             WHERE ${parameter}_texts[{position}] = {text} | ${parameter}_values[{position}]][0]"
        )
    }

    /// The query for the texts, if `bytes` are already used. For larger texts it gives one row
    /// without a text, so that `FalkorDB` does not send them.
    pub(super) fn texts_after(&self, bytes: usize) -> CypherQuery {
        let left = MAX_BYTES.saturating_sub(bytes);
        let query = &self.texts.query;
        let name = &self.texts.variables[0];
        // `size` counts characters, which are at most as many as the bytes.
        let query = format!(
            "CALL {{ {query} }} WITH collect(`{name}`) AS texts, sum(size(`{name}`.value)) AS size \
             UNWIND CASE WHEN size > {left} THEN [null] ELSE texts END AS text \
             RETURN text AS `{name}`"
        );
        CypherQuery {
            query,
            ..self.texts.clone()
        }
    }

    /// The parameters for these texts. `bytes` counts the size of all lookups of a query, and
    /// `check_time` gives an error after its deadline.
    pub(super) fn solve(
        &self,
        texts: &SelectResults,
        bytes: &mut usize,
        check_time: &dyn Fn() -> Result<(), QueryError>,
    ) -> Result<String, QueryError> {
        let too_large = |limit: String| QueryError {
            message: format!("{} has more than {limit}", self.function),
            code: Some("RESULT_LIMIT".into()),
            query: None,
        };
        let rows = texts.bindings.len();
        let mut texts: Vec<_> = texts
            .bindings
            .iter()
            .flat_map(|row| texts.variables.iter().filter_map(|name| row.get(name)))
            .filter_map(|term| match term {
                Term::Literal(literal) => Some(literal.value()),
                _ => None,
            })
            .collect();
        if texts.len() < rows {
            return Err(too_large(format!("{} MiB of texts", MAX_BYTES >> 20)));
        }
        if texts.len() > MAX_CALL_TEXTS {
            return Err(too_large(format!("{MAX_CALL_TEXTS} different texts")));
        }
        // Cypher also compares the bytes.
        texts.sort_unstable();
        texts.dedup();

        let before = *bytes;
        let mut check = |added: usize| {
            *bytes = before + added;
            if *bytes > MAX_BYTES {
                return Err(too_large(format!("{} MiB of texts", MAX_BYTES >> 20)));
            }
            check_time()
        };
        // Before the work for texts of any size. Their escaped form is never shorter.
        check(texts.iter().map(|text| text.len()).sum())?;
        let mut list = String::new();
        let mut values = String::new();
        for text in &texts {
            list.push('\'');
            values.push('\'');
            // Both forms can be several times as long as the text.
            for piece in pieces(text) {
                list.push_str(&escape_cypher_literal(piece));
                if self.function == Function::EncodeForUri {
                    values.push_str(&compute(&self.function, piece));
                }
                check(list.len() + values.len())?;
            }
            if self.function != Function::EncodeForUri {
                values.push_str(&compute(&self.function, text));
            }
            list.push_str("',");
            values.push_str("',");
            check(list.len() + values.len())?;
        }
        let steps: Vec<_> = (0..usize::BITS)
            .rev()
            .map(|bit| 1_usize << bit)
            .filter(|step| *step < texts.len())
            .map(|step| step.to_string())
            .collect();
        Ok(format!(
            "{name}_texts=[{}] {name}_values=[{}] {name}_steps=[{}] ",
            list.trim_end_matches(','),
            values.trim_end_matches(','),
            steps.join(","),
            name = self.parameter
        ))
    }
}

/// The parts of a text, each with a limited size
fn pieces(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        let (piece, rest) = text.split_at(text.floor_char_boundary(MAX_PIECE));
        text = rest;
        (!piece.is_empty()).then_some(piece)
    })
}

/// The value of a function, which has only characters that need no escape
fn compute(function: &Function, text: &str) -> String {
    fn hash<D: Digest>(text: &str) -> String {
        let mut value = String::new();
        for byte in D::digest(text) {
            write!(value, "{byte:02x}").unwrap();
        }
        value
    }
    match function {
        Function::Md5 => hash::<md5::Md5>(text),
        Function::Sha1 => hash::<sha1::Sha1>(text),
        Function::Sha256 => hash::<sha2::Sha256>(text),
        Function::Sha384 => hash::<sha2::Sha384>(text),
        Function::Sha512 => hash::<sha2::Sha512>(text),
        _ => {
            let mut value = String::with_capacity(text.len());
            for byte in text.bytes() {
                if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
                    value.push(byte.into());
                } else {
                    write!(value, "%{byte:02X}").unwrap();
                }
            }
            value
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn values_are_those_of_the_specifications() {
        for (function, value) in [
            (Function::Md5, "900150983cd24fb0d6963f7d28e17f72"),
            (Function::Sha1, "a9993e364706816aba3e25717850c26c9cd0d89d"),
            (
                Function::Sha256,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
        ] {
            assert_eq!(compute(&function, "abc"), value);
        }
        assert_eq!(compute(&Function::Sha384, "").len(), 96);
        assert_eq!(compute(&Function::Sha512, "").len(), 128);
        assert_eq!(
            compute(&Function::EncodeForUri, "Los Angeles/é~-_.'"),
            "Los%20Angeles%2F%C3%A9~-_.%27"
        );
    }

    #[test]
    fn texts_count_against_one_limit() {
        let lookup = TextLookup {
            parameter: TextLookup::name(0),
            function: Function::Md5,
            texts: CypherQuery {
                query: String::new(),
                variables: vec!["t".into()],
                query_type: super::super::CypherQueryType::Select,
                construct_template: None,
                lookups: Vec::new(),
                paths: Vec::new(),
            },
        };
        let texts = |text: &str, size: usize| SelectResults {
            variables: vec!["t".into()],
            bindings: vec![[("t".to_string(), Term::literal(text.repeat(size)))]
                .into_iter()
                .collect()],
        };
        let mut bytes = 0;
        lookup
            .solve(&texts("a", 100), &mut bytes, &|| Ok(()))
            .unwrap();
        assert_eq!(bytes, 100 + 32 + 6);
        let encode = TextLookup {
            function: Function::EncodeForUri,
            ..lookup.clone()
        };
        for (lookup, text, size) in [
            (&lookup, "a", MAX_BYTES + 1),
            // The text alone is below the limit, but its value or its escaped form is not.
            (&encode, "/", MAX_BYTES / 2),
            (&lookup, "\\", MAX_BYTES / 2 + 1),
        ] {
            let mut bytes = 0;
            let error = lookup
                .solve(&texts(text, size), &mut bytes, &|| Ok(()))
                .unwrap_err();
            assert!(error.message.contains("64 MiB"), "{}", error.message);
            assert!(bytes <= MAX_BYTES + 6 * MAX_PIECE, "{bytes}");
        }
        // The time is checked in a long text.
        let checks = std::cell::Cell::new(0);
        let late = || {
            checks.set(checks.get() + 1);
            if checks.get() < 5 {
                return Ok(());
            }
            Err(QueryError {
                message: "late".into(),
                code: None,
                query: None,
            })
        };
        let error = lookup.solve(&texts("a", 10 * MAX_PIECE), &mut 0, &late);
        assert_eq!(error.unwrap_err().message, "late");
        // `FalkorDB` found that the texts are too large.
        let mut none = texts("a", 1);
        none.bindings[0].clear();
        let error = lookup.solve(&none, &mut 0, &|| Ok(())).unwrap_err();
        assert!(error.message.contains("64 MiB"), "{}", error.message);
        // The size of earlier calls counts too.
        let mut bytes = MAX_BYTES - 99;
        let error = lookup.solve(&texts("a", 100), &mut bytes, &|| Ok(()));
        assert!(error.is_err());
    }

    #[test]
    fn long_texts_are_converted_in_pieces() {
        let text = "aé/'".repeat(MAX_PIECE);
        let converted: String = pieces(&text)
            .map(|piece| compute(&Function::EncodeForUri, piece))
            .collect();
        assert_eq!(converted, compute(&Function::EncodeForUri, &text));
        assert!(pieces(&text).all(|piece| piece.len() <= MAX_PIECE));
    }
}
