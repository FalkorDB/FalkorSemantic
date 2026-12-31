//! Values of literals

use std::cmp::Ordering;
use std::str::FromStr;

use oxsdatatypes::{
    Boolean, Date, DateTime, DayTimeDuration, Double, Duration, Float, GDay, GMonth, GMonthDay,
    GYear, GYearMonth, Time, YearMonthDuration,
};

use crate::rdf::Literal;

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

/// The least and the greatest value of each integer type
const INTEGERS: &[(&str, i128, i128)] = &[
    ("integer", i128::MIN, i128::MAX),
    ("long", i64::MIN as i128, i64::MAX as i128),
    ("int", i32::MIN as i128, i32::MAX as i128),
    ("short", i16::MIN as i128, i16::MAX as i128),
    ("byte", i8::MIN as i128, i8::MAX as i128),
    ("nonNegativeInteger", 0, i128::MAX),
    ("positiveInteger", 1, i128::MAX),
    ("nonPositiveInteger", i128::MIN, 0),
    ("negativeInteger", i128::MIN, -1),
    ("unsignedLong", 0, u64::MAX as i128),
    ("unsignedInt", 0, u32::MAX as i128),
    ("unsignedShort", 0, u16::MAX as i128),
    ("unsignedByte", 0, u8::MAX as i128),
];

fn is<T: FromStr>(text: &str) -> bool {
    T::from_str(text).is_ok()
}

/// Whether a text is a number, or a name of a special one, as XSD writes them. The parsers also
/// take texts such as `infinity`.
fn is_float(text: &str) -> bool {
    matches!(text, "INF" | "+INF" | "-INF" | "NaN")
        || text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || b"+-.eE".contains(&byte))
}

/// Whether a text is one of `xsd:base64Binary`, which can have single spaces between characters
fn is_base64(text: &str) -> bool {
    let digits: Vec<u8> = text.bytes().filter(|byte| *byte != b' ').collect();
    let content = digits.strip_suffix(b"=").unwrap_or(&digits);
    let content = content.strip_suffix(b"=").unwrap_or(content);
    // The bits of the last character that belong to no byte must be zero.
    let allowed: &[u8] = match digits.len() - content.len() {
        0 => b"",
        1 => b"AEIMQUYcgkosw048",
        _ => b"AQgw",
    };
    is_token(text)
        && digits.len().is_multiple_of(4)
        && content
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+/".contains(byte))
        && (allowed.is_empty() || content.last().is_some_and(|last| allowed.contains(last)))
}

/// Whether a text has only single spaces between other characters
fn is_token(text: &str) -> bool {
    !text.contains(['\t', '\n', '\r'])
        && !text.contains("  ")
        && !text.starts_with(' ')
        && !text.ends_with(' ')
}

fn is_language(text: &str) -> bool {
    text.split('-').enumerate().all(|(i, part)| {
        let is_known = |byte: u8| byte.is_ascii_alphabetic() || i > 0 && byte.is_ascii_digit();
        (1..=8).contains(&part.len()) && part.bytes().all(is_known)
    })
}

/// Whether the text of a literal is one that its datatype allows. This is true for datatypes that
/// are not known, and for `xsd:anyURI`, `xsd:Name`, `xsd:NCName` and `xsd:NMTOKEN`.
pub(super) fn is_well_formed(literal: &Literal) -> bool {
    let text = literal.value();
    let datatype = literal.datatype();
    let Some(name) = datatype.as_str().strip_prefix(XSD) else {
        return true;
    };
    if let Some((_, least, greatest)) = INTEGERS.iter().find(|(known, ..)| *known == name) {
        let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        // Only a type without a limit allows a number that is too large here.
        return text.parse::<i128>().map_or_else(
            |_| {
                if text.starts_with('-') {
                    *least == i128::MIN
                } else {
                    *greatest == i128::MAX
                }
            },
            |number| (*least..=*greatest).contains(&number),
        );
    }
    match name {
        "boolean" => is::<Boolean>(text),
        "decimal" => {
            let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
            let (whole, part) = digits.split_once('.').unwrap_or((digits, ""));
            !(whole.is_empty() && part.is_empty())
                && whole
                    .bytes()
                    .chain(part.bytes())
                    .all(|byte| byte.is_ascii_digit())
        }
        "float" => is_float(text) && is::<Float>(text),
        "double" => is_float(text) && is::<Double>(text),
        "date" => is::<Date>(text),
        "dateTime" => is::<DateTime>(text),
        "dateTimeStamp" => {
            DateTime::from_str(text).is_ok_and(|date| date.timezone_offset().is_some())
        }
        "time" => is::<Time>(text),
        "gYear" => is::<GYear>(text),
        "gYearMonth" => is::<GYearMonth>(text),
        "gMonth" => is::<GMonth>(text),
        "gMonthDay" => is::<GMonthDay>(text),
        "gDay" => is::<GDay>(text),
        "duration" => is::<Duration>(text),
        "dayTimeDuration" => is::<DayTimeDuration>(text),
        "yearMonthDuration" => is::<YearMonthDuration>(text),
        "hexBinary" => {
            text.len().is_multiple_of(2) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
        }
        "base64Binary" => is_base64(text),
        "normalizedString" => !text.contains(['\t', '\n', '\r']),
        "token" => is_token(text),
        "language" => is_language(text),
        _ => true,
    }
}

/// Compare two well-formed decimals of any length.
fn compare_decimals(a: &str, b: &str) -> Ordering {
    // The digits before and after the point, without zeros that have no meaning
    let parts = |text: &str| -> (bool, String, String) {
        let digits = text.trim_start_matches(['+', '-']);
        let (whole, part) = digits.split_once('.').unwrap_or((digits, ""));
        let (whole, part) = (whole.trim_start_matches('0'), part.trim_end_matches('0'));
        let is_negative = text.starts_with('-') && !(whole.is_empty() && part.is_empty());
        (is_negative, whole.to_owned(), part.to_owned())
    };
    let ((a_negative, a, a_part), (b_negative, b, b_part)) = (parts(a), parts(b));
    let order = (a.len(), a, a_part).cmp(&(b.len(), b, b_part));
    match (a_negative, b_negative) {
        (false, false) => order,
        (true, true) => order.reverse(),
        _ => b_negative.cmp(&a_negative),
    }
}

/// Compare two literals like the operators of SPARQL, or `None` if these give an error.
pub(super) fn compare(a: &Literal, b: &Literal) -> Option<Ordering> {
    fn parsed<T: FromStr + PartialOrd>(a: &str, b: &str) -> Option<Ordering> {
        T::from_str(a).ok()?.partial_cmp(&T::from_str(b).ok()?)
    }
    if a.language().is_some() || b.language().is_some() || !is_well_formed(a) || !is_well_formed(b)
    {
        return None;
    }
    let (type_a, type_b) = (a.datatype(), b.datatype());
    let type_a = type_a.as_str().strip_prefix(XSD)?;
    let type_b = type_b.as_str().strip_prefix(XSD)?;
    let (a, b) = (a.value(), b.value());
    let is_exact =
        |name: &str| name == "decimal" || INTEGERS.iter().any(|(known, ..)| *known == name);
    let is_number = |name: &str| is_exact(name) || matches!(name, "float" | "double");
    if is_number(type_a) && is_number(type_b) {
        if is_exact(type_a) && is_exact(type_b) {
            return Some(compare_decimals(a, b));
        }
        // A float has less precision, and SPARQL compares it with an exact number as floats.
        if type_a != "double" && type_b != "double" {
            return parsed::<Float>(a, b);
        }
        let double = |name: &str, text: &str| {
            if name == "float" {
                Float::from_str(text).ok().map(Double::from)
            } else {
                Double::from_str(text).ok()
            }
        };
        return double(type_a, a)?.partial_cmp(&double(type_b, b)?);
    }
    let kind = |name: &str| {
        if name == "dateTimeStamp" {
            "dateTime"
        } else {
            name
        }
        .to_owned()
    };
    if kind(type_a) != kind(type_b) {
        return None;
    }
    match &*kind(type_a) {
        "string" => Some(a.cmp(b)),
        "boolean" => {
            let value = |text| matches!(text, "true" | "1");
            Some(value(a).cmp(&value(b)))
        }
        "date" => parsed::<Date>(a, b),
        "dateTime" => parsed::<DateTime>(a, b),
        "time" => parsed::<Time>(a, b),
        "dayTimeDuration" => parsed::<DayTimeDuration>(a, b),
        "yearMonthDuration" => parsed::<YearMonthDuration>(a, b),
        _ => None,
    }
}
