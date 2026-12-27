//! `TRUE` and `False`, which SPARQL allows but `spargebra` 0.4.9 only reads in lower case.

use super::limits::{end_of_comment, end_of_iri, end_of_string};

/// The query with its boolean keywords in lower case, or `None` if they are already.
/// Positions in the text stay the same.
pub(super) fn lower_booleans(query: &str) -> Option<String> {
    let bytes = query.as_bytes();
    let mut lowered = bytes.to_vec();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        i += 1;
        match bytes[start] {
            b'#' => i = end_of_comment(bytes, i),
            b'"' | b'\'' => i = end_of_string(bytes, start),
            b'<' => i = end_of_iri(bytes, i).map_or(i, |end| end + 1),
            // Read a variable, a language tag or a name with its first character.
            byte if is_name(byte) || matches!(byte, b'?' | b'$' | b'@') => {
                while i < bytes.len() && (is_name(bytes[i]) || bytes[i] == b'.') {
                    // The character after a backslash belongs to the name.
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                let end = i.min(bytes.len());
                let word = &bytes[start..end];
                let dots = word.iter().rev().take_while(|byte| **byte == b'.');
                let word = &word[..word.len() - dots.count()];
                if word.eq_ignore_ascii_case(b"true") || word.eq_ignore_ascii_case(b"false") {
                    lowered[start..start + word.len()].make_ascii_lowercase();
                }
            }
            _ => {}
        }
    }
    (lowered != bytes).then(|| String::from_utf8(lowered).ok())?
}

/// Whether a byte can be part of a prefixed name or a keyword.
const fn is_name(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(byte, b'_' | b':' | b'-' | b'%' | b'\\')
        || !byte.is_ascii()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_keywords_change() {
        for (query, expected) in [
            ("ASK { BIND(TRUE AS ?x) }", "ASK { BIND(true AS ?x) }"),
            ("ASK { ?s ?p False. }", "ASK { ?s ?p false. }"),
            ("ASK{?s ?p tRUE,FALSE;?q 1}", "ASK{?s ?p true,false;?q 1}"),
            (
                "ASK { FILTER(!TRUE||FALSE=TRUE) }",
                "ASK { FILTER(!true||false=true) }",
            ),
        ] {
            assert_eq!(lower_booleans(query).as_deref(), Some(expected));
        }
        for same in [
            "ASK { ?s ?p true }",
            "ASK { ?TRUE $FALSE _:TRUE . :TRUE TRUE:a x:TRUE }",
            "ASK { TRUE.x:a ?p \"TRUE\", 'FALSE', '''TRUE ' TRUE''' , 'a'@TRUE }",
            "ASK { <TRUE> <http://TRUE/> x:a\\-TRUE TRUE-x: é:éTRUE } # TRUE",
            "ASK { UNTRUE TRUES TRUE_ }",
            "TRUE\\",
        ] {
            assert_eq!(lower_booleans(same), None, "{same}");
        }
    }
}
