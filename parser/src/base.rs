//! A bound on the length of base IRIs.

/// An upper bound on the length of the base IRI at any point of a Turtle, TriG or SPARQL text.
///
/// A relative base is resolved against the base before it, so many short declarations can give a
/// long IRI. A `BASE` inside of a string or a comment also counts, which can only make the
/// result too high.
pub(crate) fn longest_base(text: &[u8]) -> usize {
    let (mut absolute, mut relative) = (0, 0);
    // Whether the text before this byte can be `BASE` and white space, or a comment after them.
    let (mut after_base, mut in_comment) = (false, false);
    // The next `>`, so that no part of the text is searched twice.
    let mut close = 0;
    for (i, byte) in text.iter().enumerate() {
        match byte {
            b'<' if after_base => {
                if close <= i {
                    let length = text[i..].iter().position(|b| *b == b'>');
                    close = length.map_or(text.len(), |length| i + length);
                }
                // Without a `>` this is not an IRI.
                let iri = if close < text.len() {
                    &text[i + 1..close]
                } else {
                    &[]
                };
                if has_scheme(iri) {
                    absolute = absolute.max(iri.len());
                } else {
                    relative += iri.len();
                }
                after_base = false;
            }
            b'\n' | b'\r' => after_base |= std::mem::take(&mut in_comment),
            b' ' | b'\t' => {}
            b'#' => in_comment |= std::mem::take(&mut after_base),
            b'e' | b'E' => after_base = text[..=i].len() >= 4 && is_word(&text[i - 3..=i], b"base"),
            _ => after_base = false,
        }
    }
    absolute + relative
}

/// The number of times that `word` is in `text`, in any case.
pub(crate) fn count_word(text: &[u8], word: &[u8]) -> usize {
    text.windows(word.len())
        .filter(|w| is_word(w, word))
        .count()
}

fn is_word(text: &[u8], word: &[u8]) -> bool {
    text.eq_ignore_ascii_case(word)
}

fn has_scheme(iri: &[u8]) -> bool {
    let scheme = iri
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        .count();
    iri.first().is_some_and(u8::is_ascii_alphabetic) && iri.get(scheme) == Some(&b':')
}

#[cfg(test)]
mod tests {
    use super::longest_base;

    #[test]
    fn test_all_bases_that_can_be_joined_count() {
        for (text, length) in [
            ("", 0),
            ("base", 0),
            ("<abc>", 0),
            ("base <", 0),
            ("# base<base<abc", 0),
            ("base<base<abc>", 11),
            ("@base <u:1> . @base <u:123> .", 5),
            ("BASE <u:1/> bAsE<a/> base\t\r\n<bc/>", 9),
            ("BASE #<a>\n # b\r <abc>", 3),
            ("BASE # base <ab>\n <abc>", 5),
            ("BASE x <abc>", 0),
            ("BASE <u\\u003A1>", 8),
        ] {
            assert_eq!(longest_base(text.as_bytes()), length, "{text}");
        }
    }
}
