use std::borrow::Cow;

use super::limits::{end_of_comment, end_of_language, end_of_string};

/// The query with its boolean keywords in lower case, or `None` if they are already.
///
/// A `<` starts an IRI if one can be read there, because SPARQL chooses the longest token.
pub(super) fn lower_booleans(query: &str) -> Option<String> {
    let mut text = Cow::Borrowed(query);
    let mut changed = false;
    let mut start = 0;
    while start < text.len() {
        let (end, words) = next_token(text.as_bytes(), start);
        let mut word = start;
        while words && word < end {
            let word_end = skip(text.as_bytes(), word, is_letter).min(end);
            // Both ends are next to a byte of ASCII or a limit of the text.
            if is_upper_boolean(&text.as_bytes()[word..word_end]) {
                text.to_mut()[word..word_end].make_ascii_lowercase();
                changed = true;
            }
            word = word_end.max(word + 1);
        }
        start = end;
    }
    changed.then(|| text.into_owned())
}

fn is_upper_boolean(word: &[u8]) -> bool {
    [&b"true"[..], b"false"]
        .iter()
        .any(|keyword| word.eq_ignore_ascii_case(keyword) && word != *keyword)
}

/// The first position from `start` whose byte is not accepted.
fn skip(bytes: &[u8], start: usize, accept: fn(u8) -> bool) -> usize {
    let rest = &bytes[start..];
    let length = rest.iter().position(|byte| !accept(*byte));
    start + length.unwrap_or(rest.len())
}

/// The end of the text that starts here, and whether it can have keywords. Such text is one
/// or more words with `-` or `.` between them, and other text is a single token.
pub(super) fn next_token(bytes: &[u8], start: usize) -> (usize, bool) {
    let mut i = start + 1;
    let end = match bytes[start] {
        b'#' => end_of_comment(bytes, i),
        b'"' | b'\'' => end_of_string(bytes, start),
        b'<' => {
            // Unlike other tokens, an IRI and a string can have escapes such as `\u0061`.
            let end = skip(bytes, i, |byte| {
                !matches!(
                    byte,
                    b'\0'..=b' ' | b'<' | b'>' | b'"' | b'{' | b'}' | b'|' | b'^' | b'`'
                )
            });
            if bytes.get(end) == Some(&b'>') {
                end + 1
            } else {
                i
            }
        }
        b'?' | b'$' => skip(bytes, i, is_letter),
        b'@' => end_of_language(bytes, i),
        byte if is_name(byte) => {
            let mut is_prefixed = byte == b':';
            i = start;
            while i < bytes.len() && (is_name(bytes[i]) || bytes[i] == b'.') {
                if bytes[i] == b':' && !is_prefixed {
                    // A prefix does not end with a dot, so another name starts here.
                    if bytes[i - 1] == b'.' {
                        break;
                    }
                    is_prefixed = true;
                }
                i += if bytes[i] == b'\\' { 2 } else { 1 };
            }
            return (i.min(bytes.len()), !is_prefixed);
        }
        _ => i,
    };
    (end, false)
}

/// Whether a byte can be part of a variable or a keyword.
const fn is_letter(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii()
}

/// Whether a byte can be part of a prefixed name.
const fn is_name(byte: u8) -> bool {
    is_letter(byte) || matches!(byte, b':' | b'-' | b'%' | b'\\')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_keywords_change() {
        for (query, expected) in [
            ("ASK { BIND(TRUE AS ?x) }", "ASK { BIND(true AS ?x) }"),
            (
                "ASK { FILTER('x'@en--ltr-TRUE) }",
                "ASK { FILTER('x'@en--ltr-true) }",
            ),
            ("ASK { ?s ?p False. }", "ASK { ?s ?p false. }"),
            ("ASK{?s ?p tRUE,FALSE;?q 1}", "ASK{?s ?p true,false;?q 1}"),
            (
                "ASK { FILTER(!TRUE||FALSE=TRUE) }",
                "ASK { FILTER(!true||false=true) }",
            ),
            (
                "SELECT (TRUE-1 AS ?x) (1-FALSE AS ?y) (?x-True AS ?z) {}",
                "SELECT (true-1 AS ?x) (1-false AS ?y) (?x-true AS ?z) {}",
            ),
            (
                "PREFIX : <urn:> ASK { :s :p TRUE.:s :q x:a.TRUE }",
                "PREFIX : <urn:> ASK { :s :p true.:s :q x:a.TRUE }",
            ),
            // Escapes do not end a string or an IRI.
            (
                r#"SELECT (TRUE AS ?b) ("\u0022 TRUE \\" AS ?s) { <\u0061/TRUE> ?p 'é\'TRUE' }"#,
                r#"SELECT (true AS ?b) ("\u0022 TRUE \\" AS ?s) { <\u0061/TRUE> ?p 'é\'TRUE' }"#,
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
            // The longest token is an IRI.
            "ASK { FILTER(?x<TRUE&&FALSE>?y) }",
            "ASK { ?s ?p 'a'@en-TRUE }",
        ] {
            assert_eq!(lower_booleans(same), None, "{same}");
        }
    }

    #[test]
    fn the_parser_has_no_escapes_outside_of_strings_and_iris() {
        // Otherwise, an escape could start a string that is not one for `lower_booleans`.
        let query = r#"SELECT (true AS ?b) (\u0022a TRUE b\u0022 AS ?s) {}"#;
        assert!(spargebra::SparqlParser::new().parse_query(query).is_err());
    }

    #[test]
    fn incomplete_text_is_accepted() {
        for text in [
            "TRUE\\", "\\", "<TRUE", "'TRUE", "?", "@", "a:\\", "\\u12", "é\\é",
        ] {
            let _ = lower_booleans(text);
        }
    }
}
