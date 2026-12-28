use std::borrow::Cow;

use super::limits::{decode_escapes, end_of_comment, end_of_iri, end_of_string};

/// The query with its boolean keywords in lower case, or `None` if they are already.
///
/// A `<` starts an IRI if one can be read there, because SPARQL chooses the longest token.
pub(super) fn lower_booleans(query: &str) -> Option<String> {
    let has_escape = |text: &str| text.contains("\\u") || text.contains("\\U");
    let query = if has_escape(query) {
        // The parser decodes escapes before it reads tokens. An escaped character of ASCII
        // could then be a quote or a backslash, so leave such a query as it is.
        let decoded = decode_escapes(query, |character| !character.is_ascii());
        if has_escape(&decoded) {
            return None;
        }
        Cow::Owned(decoded)
    } else {
        Cow::Borrowed(query)
    };
    let keywords = upper_booleans(query.as_bytes());
    if keywords.is_empty() {
        return None;
    }
    let mut lowered = query.into_owned();
    for (start, end) in keywords {
        lowered[start..end].make_ascii_lowercase();
    }
    Some(lowered)
}

/// The places of the boolean keywords that are not in lower case.
fn upper_booleans(bytes: &[u8]) -> Vec<(usize, usize)> {
    let skip = |mut i: usize, accept: fn(u8) -> bool| {
        while i < bytes.len() && accept(bytes[i]) {
            i += 1;
        }
        i
    };
    let mut keywords = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        i += 1;
        match bytes[start] {
            b'#' => i = end_of_comment(bytes, i),
            b'"' | b'\'' => i = end_of_string(bytes, start),
            b'<' => i = end_of_iri(bytes, i).map_or(i, |end| end + 1),
            b'?' | b'$' => i = skip(i, is_letter),
            b'@' => i = skip(i, |byte| is_letter(byte) || byte == b'-'),
            byte if is_name(byte) => {
                while i < bytes.len() && (is_name(bytes[i]) || bytes[i] == b'.') {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i = i.min(bytes.len());
                // Without a colon, `-` and `.` are not part of a name.
                if !bytes[start..i].contains(&b':') {
                    let mut end = start;
                    while end < i {
                        let word = end;
                        end = skip(word, is_letter).min(i);
                        let text = &bytes[word..end];
                        if [&b"true"[..], b"false"]
                            .iter()
                            .any(|keyword| text.eq_ignore_ascii_case(keyword) && text != *keyword)
                        {
                            keywords.push((word, end));
                        }
                        end = end.max(word + 1);
                    }
                }
            }
            _ => {}
        }
    }
    keywords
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
            // Other characters than those of ASCII cannot end a string or an IRI.
            (
                r#"SELECT (TRUE AS ?x) ("\u00e9 TRUE" AS ?y) { ?s <urn:\u00E9/TRUE> ?o }"#,
                "SELECT (true AS ?x) (\"\u{e9} TRUE\" AS ?y) { ?s <urn:\u{e9}/TRUE> ?o }",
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
            r#"SELECT (TRUE AS ?b) (\u0022a TRUE b\u0022 AS ?s) {}"#,
            r"ASK { ?s <urn:\u0061/TRUE> TRUE }",
            r"ASK { ?s ?p TRUE, '\\u00e9' }",
            // The longest token is an IRI.
            "ASK { FILTER(?x<TRUE&&FALSE>?y) }",
            "ASK { ?s ?p 'a'@en-TRUE }",
        ] {
            assert_eq!(lower_booleans(same), None, "{same}");
        }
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
