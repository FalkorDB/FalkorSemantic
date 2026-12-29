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

    /// The parameters for these texts. `bytes` counts the size of all lookups of a query.
    pub(super) fn solve(
        &self,
        texts: &SelectResults,
        bytes: &mut usize,
    ) -> Result<String, QueryError> {
        let too_large = |limit: String| QueryError {
            message: format!("{} has more than {limit}", self.function),
            code: Some("RESULT_LIMIT".into()),
            query: None,
        };
        let mut texts: Vec<_> = texts
            .bindings
            .iter()
            .flat_map(|row| texts.variables.iter().filter_map(|name| row.get(name)))
            .filter_map(|term| match term {
                Term::Literal(literal) => Some(literal.value()),
                _ => None,
            })
            .collect();
        if texts.len() > MAX_CALL_TEXTS {
            return Err(too_large(format!("{MAX_CALL_TEXTS} different texts")));
        }
        // Cypher also compares the bytes.
        texts.sort_unstable();
        texts.dedup();

        let texts_too_large = || too_large(format!("{} MiB of texts", MAX_BYTES >> 20));
        // Before the work for texts of any size. Their escaped form is never shorter.
        let size: usize = texts.iter().map(|text| text.len()).sum();
        if *bytes + size > MAX_BYTES {
            return Err(texts_too_large());
        }
        let mut list = String::new();
        let mut values = String::new();
        let before = *bytes;
        for text in &texts {
            write!(list, "'{}',", escape_cypher_literal(text)).unwrap();
            write!(values, "'{}',", compute(&self.function, text)).unwrap();
            *bytes = before + list.len() + values.len();
            if *bytes > MAX_BYTES {
                return Err(texts_too_large());
            }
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
        let texts = |size: usize| SelectResults {
            variables: vec!["t".into()],
            bindings: vec![[("t".to_string(), Term::literal("a".repeat(size)))]
                .into_iter()
                .collect()],
        };
        let mut bytes = 0;
        lookup.solve(&texts(100), &mut bytes).unwrap();
        assert_eq!(bytes, 100 + 32 + 6);
        for (size, mut before) in [(MAX_BYTES + 1, 0), (100, MAX_BYTES - 99)] {
            let unchanged = before;
            let error = lookup.solve(&texts(size), &mut before).unwrap_err();
            assert!(error.message.contains("64 MiB"), "{}", error.message);
            // It stops before it computes a value.
            assert_eq!(before, unchanged);
        }
    }
}
