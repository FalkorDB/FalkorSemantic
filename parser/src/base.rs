//! A bound on the length of base IRIs.

/// An upper bound on the length of the base IRI at any point of a Turtle, TriG or SPARQL text.
///
/// A relative base is resolved against the base before it, so many short declarations can give a
/// long IRI. A `BASE` inside of a string or a comment also counts, which can only make the
/// result too high.
pub(crate) fn longest_base(text: &[u8]) -> usize {
    let (mut absolute, mut relative) = (0, 0);
    for_each_iri_after(text, is_after_base, |iri| {
        if has_scheme(iri) {
            absolute = absolute.max(iri.len());
        } else {
            relative += iri.len();
        }
    });
    absolute + relative
}

/// An upper bound on the length of the IRI of a prefix, without the base IRI.
///
/// This is any IRI after a `:`, so it does not depend on how `PREFIX` and the name are written.
pub(crate) fn longest_prefix(text: &[u8]) -> usize {
    let mut longest = 0;
    for_each_iri_after(
        text,
        |text| text.ends_with(b":"),
        |iri| longest = longest.max(iri.len()),
    );
    longest
}

/// An upper bound on the number of `BASE` and `PREFIX` declarations
pub(crate) fn count_declarations(text: &[u8]) -> usize {
    let mut count = 0;
    for_each_iri_after(
        text,
        |text| text.ends_with(b":") || is_after_base(text),
        |_| count += 1,
    );
    count
}

fn is_after_base(text: &[u8]) -> bool {
    text.len() >= 4 && is_word(&text[text.len() - 4..], b"base")
}

/// Call `found` for each IRI after a text for which `is_start` is true.
fn for_each_iri_after(text: &[u8], is_start: impl Fn(&[u8]) -> bool, mut found: impl FnMut(&[u8])) {
    for_each_after(text, is_start, b"<", |i| {
        let iri = &text[i + 1..];
        // An IRI has no `<`, so this reads no byte twice.
        if let Some(end) = iri.iter().position(|b| matches!(b, b'<' | b'>')) {
            if iri[end] == b'>' {
                found(&iri[..end]);
            }
        }
    });
}

/// Call `found` with the position of each byte of `opening` that has only white space and comments
/// between it and a text for which `is_start` is true.
pub(crate) fn for_each_after(
    text: &[u8],
    is_start: impl Fn(&[u8]) -> bool,
    opening: &[u8],
    mut found: impl FnMut(usize),
) {
    let (mut after_start, mut in_comment) = (false, false);
    for (i, byte) in text.iter().enumerate() {
        match byte {
            byte if after_start && opening.contains(byte) => {
                found(i);
                after_start = false;
            }
            b'\n' | b'\r' => after_start |= std::mem::take(&mut in_comment),
            b' ' | b'\t' => {}
            b'#' => in_comment |= std::mem::take(&mut after_start),
            _ => after_start = is_start(&text[..=i]),
        }
    }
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
    use super::{longest_base, longest_prefix};

    #[test]
    fn test_the_iri_of_each_prefix_counts() {
        for (text, length) in [
            ("", 0),
            ("e:a <abc>", 0),
            ("PREFIX e: <abc> PREFIX f:<a>", 3),
            ("PREFIX:<abc>", 3),
            ("PREFIX e:#c\n#:<d>\n\t<abc>", 3),
            ("e:<abc", 0),
        ] {
            assert_eq!(longest_prefix(text.as_bytes()), length, "{text}");
        }
    }

    #[test]
    fn test_all_bases_that_can_be_joined_count() {
        for (text, length) in [
            ("", 0),
            ("base", 0),
            ("<abc>", 0),
            ("base <", 0),
            ("# base<base<abc", 0),
            ("base<base<abc>", 3),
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
