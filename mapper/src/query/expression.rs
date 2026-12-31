//! Lowering of SPARQL expressions to Cypher.
//!
//! An [`Operand`] is the Cypher form of a SPARQL expression together with what is
//! known about its RDF type. Every generated expression is `null` where SPARQL
//! raises an error or a variable is unbound. Cypher's three-valued logic then gives
//! the SPARQL result for `FILTER`, `&&`, `||` and `!`.

use std::fmt::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use falkorsemantic_parser::rdf::language_tag_of;
use falkorsemantic_parser::sparql::{TEXT_OF_CALL, VALUE_OF_CALL};
use oxrdf::vocab::{rdf, xsd};
use oxrdf::{Literal, NamedNodeRef};
use spargebra::algebra::{AggregateExpression, AggregateFunction, Expression, Function};

use super::lookup::TextLookup;
use super::translator::TranslationContext;
use crate::graph::{escape_cypher_literal, escape_cypher_string};
use crate::MapperError;

const INTEGER_DATATYPES: [NamedNodeRef<'static>; 13] = [
    xsd::INTEGER,
    xsd::INT,
    xsd::LONG,
    xsd::SHORT,
    xsd::BYTE,
    xsd::NON_NEGATIVE_INTEGER,
    xsd::NON_POSITIVE_INTEGER,
    xsd::POSITIVE_INTEGER,
    xsd::NEGATIVE_INTEGER,
    xsd::UNSIGNED_INT,
    xsd::UNSIGNED_LONG,
    xsd::UNSIGNED_SHORT,
    xsd::UNSIGNED_BYTE,
];
const FRACTION_DATATYPES: [NamedNodeRef<'static>; 3] = [xsd::DECIMAL, xsd::FLOAT, xsd::DOUBLE];
const TEXT_DATATYPES: [NamedNodeRef<'static>; 3] =
    [xsd::STRING, rdf::LANG_STRING, rdf::DIR_LANG_STRING];
const TIME_DATATYPES: [NamedNodeRef<'static>; 2] = [xsd::DATE_TIME, xsd::DATE];

/// Numeric types in promotion order. The result of an operator has the higher type.
const INTEGER: u8 = 1;
const DECIMAL: u8 = 2;
const FLOAT: u8 = 3;
const DOUBLE: u8 = 4;

// `\d` also matches the digits of other scripts in FalkorDB, which no number or time can have.

/// A valid `xsd:dateTime` or `xsd:date`, the latter extended with midnight. The
/// alternatives are months of 31 and 30 days, February, and 29 February in leap years.
macro_rules! day {
    () => {
        concat!(
            r"([0-9]{4}-((0[13578]|1[02])-(0[1-9]|[12][0-9]|3[01])|(0[469]|11)-(0[1-9]|[12][0-9]|30)",
            r"|02-(0[1-9]|1[0-9]|2[0-8]))",
            r"|([0-9][0-9](0[48]|[2468][048]|[13579][26])|([02468][048]|[13579][26])00)-02-29)",
        )
    };
}
macro_rules! clock {
    () => {
        r"T(([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](\\.[0-9]+)?|24:00:00(\\.0+)?)"
    };
}
macro_rules! zone {
    () => {
        r"(Z|[+-]((0[0-9]|1[0-3]):[0-5][0-9]|14:00))?$"
    };
}
/// An `xsd:dateTime` with a year of four digits, which are the ones to calculate with.
const TIME_PATTERN: &str = concat!("^", day!(), clock!(), zone!());
/// `xsd:dateTime` and `xsd:date` with any year.
const ANY_TIME: &str = concat!(r"^-?([1-9][0-9]*)?", day!(), clock!(), zone!());
const ANY_DATE: &str = concat!(r"^-?([1-9][0-9]*)?", day!(), zone!());

/// An `xsd:date` in UTC with a year of four digits. The order of these is the one of their text.
const UTC_DATE: &str = concat!("^", day!(), "Z?$");

const INTEGER_PATTERN: &str = r"^[+-]?[0-9]+$";
const DECIMAL_PATTERN: &str = r"^[+-]?([0-9]+(\\.[0-9]*)?|\\.[0-9]+)$";
const DOUBLE_PATTERN: &str =
    r"^([+-]?([0-9]+(\\.[0-9]*)?|\\.[0-9]+)([eE][+-]?[0-9]+)?|[+-]?INF|NaN)$";
macro_rules! hex {
    () => {
        "[0-9a-fA-F]{1,4}"
    };
}
macro_rules! ipv4 {
    () => {
        concat!(
            r"((25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])[.]){3}",
            r"(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])",
        )
    };
}
/// The last 32 bits of an IPv6 address.
macro_rules! ipv6_end {
    () => {
        concat!("(", hex!(), ":", hex!(), "|", ipv4!(), ")")
    };
}
/// An IPv6 address, with the alternatives of RFC 3986 in the same order.
#[rustfmt::skip]
macro_rules! ipv6 {
    () => {
        concat!(
            "((", hex!(), ":){6}", ipv6_end!(),
            "|::(", hex!(), ":){5}", ipv6_end!(),
            "|(", hex!(), ")?::(", hex!(), ":){4}", ipv6_end!(),
            "|((", hex!(), ":){0,1}", hex!(), ")?::(", hex!(), ":){3}", ipv6_end!(),
            "|((", hex!(), ":){0,2}", hex!(), ")?::(", hex!(), ":){2}", ipv6_end!(),
            "|((", hex!(), ":){0,3}", hex!(), ")?::", hex!(), ":", ipv6_end!(),
            "|((", hex!(), ":){0,4}", hex!(), ")?::", ipv6_end!(),
            "|((", hex!(), ":){0,5}", hex!(), ")?::", hex!(),
            "|((", hex!(), ":){0,6}", hex!(), ")?::)",
        )
    };
}
/// An IRI or a relative reference. Only an authority can have brackets, and the first
/// segment of a relative path has no colon.
const IRI_PARTS: &str = concat!(
    r"^(([a-zA-Z][a-zA-Z0-9+.-]*:)?",
    r"(//([^\\[\\]/?#@]*@)?(\\[(",
    ipv6!(),
    r"|[vV][0-9a-fA-F]+[.][a-zA-Z0-9._~!$&()*+,;=:\\x27-]+",
    r")\\]|[^\\[\\]/?#@:]*)(:[0-9]*)?(/[^\\[\\]?#]*)?|/|/[^\\[\\]?#/][^\\[\\]?#]*|)",
    r"|[a-zA-Z][a-zA-Z0-9+.-]*:[^\\[\\]?#/][^\\[\\]?#]*",
    r"|[^\\[\\]?#/:]+(/[^\\[\\]?#]*)?)",
    r"([?][^\\[\\]#]*)?(#[^\\[\\]#]*)?$",
);
/// The private characters.
macro_rules! private {
    () => {
        r"[\\x{e000}-\\x{f8ff}\\x{f0000}-\\x{ffffd}\\x{100000}-\\x{10fffd}]"
    };
}

/// The scheme of an absolute IRI, and what no IRI can have: some characters, and `%`
/// without two hexadecimal digits.
const IRI_START: &str = r"^[a-zA-Z][a-zA-Z0-9+.-]*:";
const NOT_IRI: &str = concat!(
    r#"[\\x00-\\x20<>"{}|^`\\\\]|%([^0-9a-fA-F]|.[^0-9a-fA-F]|.?$)"#,
    // Characters that RFC 3987 leaves out: controls, noncharacters and specials.
    r"|[\\x7f-\\x{9f}\\x{fdd0}-\\x{fdef}\\x{fff0}-\\x{ffff}\\x{e0000}-\\x{e0fff}\\x{efffe}-\\x{effff}",
    r"\\x{1fffe}-\\x{1ffff}\\x{2fffe}-\\x{2ffff}\\x{3fffe}-\\x{3ffff}\\x{4fffe}-\\x{4ffff}",
    r"\\x{5fffe}-\\x{5ffff}\\x{6fffe}-\\x{6ffff}\\x{7fffe}-\\x{7ffff}\\x{8fffe}-\\x{8ffff}",
    r"\\x{9fffe}-\\x{9ffff}\\x{afffe}-\\x{affff}\\x{bfffe}-\\x{bffff}\\x{cfffe}-\\x{cffff}",
    r"\\x{dfffe}-\\x{dffff}\\x{ffffe}-\\x{fffff}\\x{10fffe}-\\x{10ffff}]",
    // Only a query can have private characters.
    "|(^[^?#]*|#.*)",
    private!(),
);
const LEAP_YEAR: &str =
    r"^([0-9][0-9](0[48]|[2468][048]|[13579][26])|([02468][048]|[13579][26])00)";
const LANGUAGE_PATTERN: &str = r"^[a-zA-Z]{1,8}(-[a-zA-Z0-9]{1,8})*$";

/// The result of `TranslationContext::seconds` for a constant, or none if that is null
fn constant_seconds(literal: &Literal) -> Option<f64> {
    let text = literal.value();
    let is_date = literal.datatype() == xsd::DATE;
    let (day, rest) = text.split_at_checked(10)?;
    let number = |text: &str| {
        let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        digits.then(|| text.parse::<i64>().ok()).flatten()
    };
    let parts: Vec<_> = day.split('-').collect();
    let &[year, month, day] = parts.as_slice() else {
        return None;
    };
    if (year.len(), month.len(), day.len()) != (4, 2, 2) {
        return None;
    }
    let (year, month, day) = (number(year)?, number(month)?, number(day)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let last = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=last).contains(&day) {
        return None;
    }
    let (clock, zone) = if is_date {
        ("00:00:00", rest)
    } else {
        let rest = rest.strip_prefix('T')?;
        rest.split_at(rest.find(['Z', '+', '-']).unwrap_or(rest.len()))
    };
    let parts: Vec<_> = clock.split(':').collect();
    let &[hour, minute, second] = parts.as_slice() else {
        return None;
    };
    let (whole, fraction) = second.split_once('.').unwrap_or((second, "0"));
    if (hour.len(), minute.len(), whole.len()) != (2, 2, 2) {
        return None;
    }
    number(fraction.get(..1)?)?;
    if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let (hour, minute) = (number(hour)?, number(minute)?);
    // Check the digits, as a fraction can round to the next second or to zero.
    let whole = number(whole)?;
    let is_full_hour = minute == 0 && whole == 0 && fraction.bytes().all(|byte| byte == b'0');
    if minute > 59 || whole > 59 || hour > 24 || (hour == 24 && !is_full_hour) {
        return None;
    }
    let second: f64 = second.parse().ok()?;
    let offset = if zone.is_empty() || zone == "Z" {
        0
    } else {
        let (hours, minutes) = zone.get(1..)?.split_once(':')?;
        if (hours.len(), minutes.len()) != (2, 2) {
            return None;
        }
        let minutes = number(hours)? * 60 + number(minutes)?;
        if minutes > 14 * 60 || number(&zone[4..])? > 59 {
            return None;
        }
        match zone.as_bytes()[0] {
            b'+' => minutes * 60,
            b'-' => -minutes * 60,
            _ => return None,
        }
    };
    // The day count of `seconds`
    let shift = (14 - month) / 12;
    let years = year + 4800 - shift;
    let days = day + (153 * (month + 12 * shift - 3) + 2) / 5 + 365 * years + years / 4
        - years / 100
        + years / 400;
    #[allow(clippy::cast_precision_loss)]
    let whole = (days * 86400 + hour * 3600 + minute * 60) as f64;
    #[allow(clippy::cast_precision_loss)]
    let offset = offset as f64;
    Some(whole + second - offset)
}

/// The Cypher form of a SPARQL expression.
#[derive(Debug, Clone)]
pub(super) enum Operand {
    /// Always an error or unbound.
    Error,
    /// A Cypher boolean.
    Bool(String),
    /// A Cypher number whose RDF type is known.
    Number { value: String, kind: u8 },
    /// A map `{n, k}` of a number and its type, known only when the query runs.
    Computed(String),
    /// A Cypher string holding an `xsd:string`.
    Text(String),
    /// A Cypher string holding an IRI, or `_:label` where a graph name can be blank.
    Iri { value: String, may_be_blank: bool },
    /// A constant literal.
    Constant(Literal),
    /// A node or map with the fields of an RDF term. Cheap to repeat.
    Term { path: String, is_node: bool },
    /// An expression that yields the map of an RDF term.
    Map(String),
}

/// What is known about the values an operand can have.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Bool,
    Number,
    Text,
    Iri,
    Time,
    Any,
}

impl Operand {
    fn class(&self) -> Class {
        match self {
            Self::Bool(_) => Class::Bool,
            Self::Number { .. } | Self::Computed(_) => Class::Number,
            Self::Text(_) => Class::Text,
            Self::Iri { .. } => Class::Iri,
            Self::Constant(literal) => {
                let datatype = literal.datatype();
                if is_numeric(datatype) {
                    Class::Number
                } else if datatype == xsd::BOOLEAN {
                    Class::Bool
                } else if datatype == xsd::STRING {
                    Class::Text
                } else if TIME_DATATYPES.contains(&datatype) {
                    Class::Time
                } else {
                    Class::Any
                }
            }
            Self::Error | Self::Term { .. } | Self::Map(_) => Class::Any,
        }
    }
}

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

fn is_numeric(datatype: NamedNodeRef<'_>) -> bool {
    INTEGER_DATATYPES.contains(&datatype) || FRACTION_DATATYPES.contains(&datatype)
}

fn datatype_list<'a>(datatypes: impl IntoIterator<Item = &'a NamedNodeRef<'a>>) -> String {
    let quoted: Vec<_> = datatypes
        .into_iter()
        .map(|datatype| format!("'{}'", datatype.as_str()))
        .collect();
    format!("[{}]", quoted.join(", "))
}

fn is_integer(path: &str) -> String {
    has_datatype_in(path, &INTEGER_DATATYPES)
}

fn is_fraction(path: &str) -> String {
    has_datatype_in(path, &FRACTION_DATATYPES)
}

/// The type of a number that is known to be no integer
fn fraction_kind(operand: &Operand) -> Option<u8> {
    match operand {
        Operand::Number { kind, .. } if *kind != INTEGER => Some(*kind),
        _ => None,
    }
}

/// A field that only literals have. The node of a resource can have a property with this name.
fn literal_field(path: &str, field: &str) -> String {
    format!("CASE WHEN {path}.uri IS NULL THEN {path}.{field} END")
}

fn datatype(path: &str) -> String {
    literal_field(path, "datatype")
}

/// Whether a literal has one of these datatypes. FalkorDB is several times faster with a pattern
/// than with `IN`, as it makes the list again for each row.
fn has_datatype_in<'a>(
    path: &str,
    datatypes: impl IntoIterator<Item = &'a NamedNodeRef<'a>>,
) -> String {
    let names: Vec<_> = datatypes.into_iter().map(|name| name.as_str()).collect();
    // The common start only has to match once.
    let short: Option<Vec<_>> = names.iter().map(|name| name.strip_prefix(XSD)).collect();
    let (prefix, names) = short.map_or(("", names), |short| (XSD, short));
    let pattern = format!("^{prefix}({})$", names.join("|")).replace('.', "[.]");
    format!("({}) =~ '{pattern}'", datatype(path))
}

fn is_number(path: &str) -> String {
    has_datatype_in(path, INTEGER_DATATYPES.iter().chain(&FRACTION_DATATYPES))
}

fn is_text(path: &str) -> String {
    has_datatype_in(path, &TEXT_DATATYPES)
}

fn is_time(path: &str) -> String {
    has_datatype_in(path, &TIME_DATATYPES)
}

fn has_datatype(path: &str, datatype: NamedNodeRef<'_>) -> String {
    format!(
        "({}) = '{}'",
        literal_field(path, "datatype"),
        datatype.as_str()
    )
}

/// Whether a term has a known value, so that it is unequal to other known values rather
/// than an error. Invalid text and other datatypes have none.
fn has_value(path: &str) -> String {
    format!(
        "({} OR ({}) IS NOT NULL OR ({}) IS NOT NULL OR {})",
        is_text(path),
        number_of(path),
        boolean_of(path),
        is_valid_time(path),
    )
}

/// Whether a term is a valid `xsd:dateTime` or `xsd:date`.
fn is_valid_time(path: &str) -> String {
    format!(
        "coalesce(({} AND {path}.value =~ '{ANY_TIME}') OR ({} AND {path}.value =~ '{ANY_DATE}'), false)",
        has_datatype(path, xsd::DATE_TIME),
        has_datatype(path, xsd::DATE),
    )
}

/// Whether a term is no literal or has a language, so that only the same term is equal.
fn equals_only_itself(path: &str) -> String {
    format!("{path}.uri IS NOT NULL OR {path}.language IS NOT NULL")
}

/// The number a numeric literal denotes, or null. Invalid text has no value.
fn number_of(path: &str) -> String {
    format!(
        "CASE WHEN {} AND {path}.value =~ '{INTEGER_PATTERN}' \
         THEN coalesce(toInteger({path}.value), toFloat({path}.value)) \
         WHEN {} AND {path}.value =~ '{DECIMAL_PATTERN}' THEN toFloat({path}.value) \
         WHEN {} AND {path}.value =~ '{DOUBLE_PATTERN}' \
         THEN toFloat({path}.value) END",
        is_integer(path),
        has_datatype(path, xsd::DECIMAL),
        has_datatype_in(path, &[xsd::FLOAT, xsd::DOUBLE]),
    )
}

fn boolean_of(path: &str) -> String {
    format!(
        "CASE WHEN {} THEN CASE WHEN {path}.value IN ['true', '1'] THEN true \
         WHEN {path}.value IN ['false', '0'] THEN false END END",
        has_datatype(path, xsd::BOOLEAN)
    )
}

fn literal_map(value: &str, datatype: NamedNodeRef<'_>) -> String {
    format!(
        "{{value: {value}, datatype: '{}', language: null}}",
        datatype.as_str()
    )
}

/// A string result that keeps the language of the argument it derives from.
fn text_like(value: &str, path: &str) -> String {
    format!("{{value: {value}, datatype: {path}.datatype, language: {path}.language}}")
}

/// The datatype of a literal with a language, from the text that has its tag
fn datatype_of_tag(text: &str) -> String {
    format!(
        "CASE WHEN {text} CONTAINS '--' THEN '{}' ELSE '{}' END",
        rdf::DIR_LANG_STRING.as_str(),
        rdf::LANG_STRING.as_str()
    )
}

/// Whether a term is a triple term. Its `uri` is the text of [`Triple::term_key`], and no IRI starts
/// like that.
///
/// [`Triple::term_key`]: falkorsemantic_parser::rdf::Triple::term_key
fn is_triple(path: &str) -> String {
    format!("coalesce({path}.uri STARTS WITH '<<(', false)")
}

/// Whether a term is an IRI
fn is_iri(path: &str) -> String {
    format!(
        "({path}.uri IS NOT NULL AND NOT coalesce({path}.isBlank, false) AND NOT {})",
        is_triple(path)
    )
}

/// The IRI of a term, or null
fn iri_of(path: &str) -> String {
    format!("CASE WHEN {} THEN {path}.uri END", is_iri(path))
}

/// The text of an IRI or a blank node in a triple term
fn resource_text(uri: &str) -> String {
    format!("CASE WHEN {uri} STARTS WITH '_:' THEN {uri} ELSE '<' + {uri} + '>' END")
}

/// The map of an IRI or a blank node from its text in a triple term
fn resource_of(text: &str) -> String {
    format!(
        "CASE WHEN {text} STARTS WITH '_:' THEN {{uri: {text}, isBlank: true}} \
         ELSE {{uri: substring({text}, 1, size({text}) - 2), isBlank: false}} END"
    )
}

fn blank_node(id: &str) -> String {
    format!("{{uri: '_:' + {id}, isBlank: true}}")
}

/// The characters with a meaning in a regular expression. The backslash is first, as it is also
/// added before the others.
const SPECIAL_IN_REGEX: &str = r"\.+*?()|[]{}^$";

/// The options of a regular expression.
struct RegexFlags {
    /// Whether the pattern is plain text.
    literal: bool,
    options: String,
}

impl RegexFlags {
    /// The pattern with the options. It must be a single literal if it is known: `FalkorDB`
    /// compiles the result of an expression again for each row.
    fn apply_to_constant(&self, pattern: &str) -> String {
        let mut text = if self.options.is_empty() {
            String::new()
        } else {
            format!("(?{})", self.options)
        };
        for c in pattern.chars() {
            if self.literal && SPECIAL_IN_REGEX.contains(c) {
                text.push('\\');
            }
            text.push(c);
        }
        format!("'{}'", escape_cypher_literal(&text))
    }

    /// The same for a pattern in Cypher.
    fn apply(&self, pattern: &str) -> String {
        let mut pattern = pattern.to_string();
        if self.literal {
            for special in SPECIAL_IN_REGEX.chars() {
                let special = escape_cypher_literal(&special.to_string());
                pattern = format!("replace({pattern}, '{special}', '\\\\{special}')");
            }
        }
        if self.options.is_empty() {
            pattern
        } else {
            format!("('(?{})' + {pattern})", self.options)
        }
    }
}

/// The calls of `BNODE` with a label in a query. Each compares its label with those before
/// it for every solution, and FalkorDB does not check its timeout in the meantime.
const MAX_BLANK_LABELS: usize = 64;

/// A part of the replacement in `REPLACE`.
#[derive(Debug, PartialEq, Eq)]
enum ReplacementPart {
    Text(String),
    /// The digits after a `$`.
    Group(String),
}

/// Split a replacement, or `None` if a `$` or `\\` in it is invalid.
fn replacement_parts(replacement: &str) -> Option<Vec<ReplacementPart>> {
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => text.push(chars.next().filter(|c| matches!(c, '\\' | '$'))?),
            '$' => {
                let mut digits = String::new();
                while let Some(digit) = chars.next_if(char::is_ascii_digit) {
                    digits.push(digit);
                }
                if digits.is_empty() {
                    return None;
                }
                if !text.is_empty() {
                    parts.push(ReplacementPart::Text(std::mem::take(&mut text)));
                }
                parts.push(ReplacementPart::Group(digits));
            }
            c => text.push(c),
        }
    }
    if !text.is_empty() {
        parts.push(ReplacementPart::Text(text));
    }
    Some(parts)
}

/// The text of a captured group. Digits that would exceed the number of groups are text
/// after a shorter number, and a single digit without a group stands for nothing.
fn captured_group(captured: &str, digits: &str) -> String {
    // No pattern has a group with more digits than these, besides leading zeros.
    const MAX_DIGITS: usize = 6;
    let zeros = digits.len() - digits.trim_start_matches('0').len();
    let shortest = zeros.max(1);
    let mut choices = String::new();
    for length in (shortest + 1..=digits.len().min(zeros + MAX_DIGITS)).rev() {
        let (group, rest) = digits.split_at(length);
        let group = group.trim_start_matches('0');
        write!(
            choices,
            "WHEN size({captured}) > {group} THEN coalesce({captured}[{group}], '') + '{rest}' "
        )
        .unwrap();
    }
    let (group, rest) = digits.split_at(shortest);
    let group = if zeros > 0 { "0" } else { group };
    let otherwise = format!("coalesce({captured}[{group}], '') + '{rest}'");
    if choices.is_empty() {
        otherwise
    } else {
        format!("CASE {choices}ELSE {otherwise} END")
    }
}

/// The `xsd:dateTime` of a time in UTC, with milliseconds.
pub(super) fn date_time(time: SystemTime) -> String {
    let elapsed = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (days, seconds) = (elapsed.as_secs() / 86400, elapsed.as_secs() % 86400);
    // The date for a number of days, counted in years that start in March.
    let days = days + 719_468;
    let era_day = days % 146_097;
    let era_year = (era_day - era_day / 1460 + era_day / 36524 - era_day / 146_096) / 365;
    let year_day = era_day - (365 * era_year + era_year / 4 - era_year / 100);
    let shifted = (5 * year_day + 2) / 153;
    let day = year_day - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = days / 146_097 * 400 + era_year + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        elapsed.subsec_millis()
    )
}

/// Whether two bound terms are the same RDF term.
pub(super) fn same_term(left: &str, right: &str) -> String {
    format!(
        "CASE WHEN {left}.uri IS NOT NULL OR {right}.uri IS NOT NULL \
         THEN coalesce({left}.uri = {right}.uri, false) \
         ELSE ({left}.value = {right}.value AND {left}.datatype = {right}.datatype \
         AND coalesce({left}.language, '') = coalesce({right}.language, '')) END"
    )
}

/// Match the stored literal representation so DISTINCT treats both as one term.
pub(super) fn literal_term_map(literal: &Literal) -> String {
    let language = language_tag_of(literal.as_ref()).map_or_else(
        || "null".to_string(),
        |language| format!("'{}'", escape_cypher_string(&language.to_ascii_lowercase())),
    );
    format!(
        "{{value: '{}', datatype: '{}', language: {language}}}",
        escape_cypher_literal(literal.value()),
        escape_cypher_string(literal.datatype().as_str())
    )
}

/// Project only the RDF fields so the compact reply contains named properties.
pub(super) fn node_term_map(name: &str) -> String {
    format!(
        "CASE WHEN {name} IS NULL THEN null \
         WHEN {name}.uri IS NOT NULL THEN \
         {{uri: {name}.uri, isBlank: coalesce({name}.isBlank, false)}} \
         ELSE {{value: {name}.value, datatype: {name}.datatype, language: {name}.language}} END"
    )
}

fn iri_term_map(value: &str, may_be_blank: bool) -> String {
    let is_blank = if may_be_blank {
        format!("{value} STARTS WITH '_:'")
    } else {
        "false".into()
    };
    format!("CASE WHEN {value} IS NULL THEN null ELSE {{uri: {value}, isBlank: {is_blank}}} END")
}

fn unsupported(what: &str) -> MapperError {
    MapperError::MappingError(format!("{what} is not supported"))
}

/// Integers are added in two parts, their quotient and remainder by this number.
const HALF: u64 = 1 << 31;

/// The Cypher parts of an aggregate.
pub(super) struct Aggregate {
    /// What to aggregate, for one solution.
    pub(super) value: String,
    /// The aggregation of the values of a group.
    pub(super) column: String,
    /// The RDF term of the result.
    pub(super) term: String,
}

impl TranslationContext {
    /// Translate an aggregate. `value` and `result` name its value and its aggregation,
    /// and `solution` has the variables that `COUNT(DISTINCT *)` compares.
    ///
    /// An error or an unbound value in a group is an error of the aggregate, except
    /// for `COUNT` and `SAMPLE`, which leave it out.
    pub(super) fn aggregate(
        &mut self,
        aggregate: &AggregateExpression,
        value: &str,
        result: &str,
        solution: &[String],
    ) -> Result<Aggregate, MapperError> {
        use AggregateFunction as AF;
        let (name, expr, distinct) = match aggregate {
            AggregateExpression::CountSolutions { distinct } => {
                let (value_of, column) = if *distinct {
                    (
                        self.solution_map(solution),
                        format!("count(DISTINCT {value})"),
                    )
                } else {
                    ("0".into(), "count(*)".into())
                };
                return Ok(Aggregate {
                    value: value_of,
                    column,
                    term: literal_map(&format!("toString({result})"), xsd::INTEGER),
                });
            }
            AggregateExpression::FunctionCall {
                name,
                expr,
                distinct,
            } => (name, expr, *distinct),
        };
        let operand = self.operand(expr)?;
        let term = self.term(&operand);
        let count = format!("complete: count({value}) = count(*)");
        let unique = if distinct { "DISTINCT " } else { "" };
        Ok(match name {
            AF::Count => Aggregate {
                value: term,
                column: format!("count({unique}{value})"),
                term: literal_map(&format!("toString({result})"), xsd::INTEGER),
            },
            AF::Sample => Aggregate {
                value: term,
                column: format!("collect({value})[0]"),
                term: result.into(),
            },
            AF::Min | AF::Max => {
                // The key is that of the returned term, also for `MIN(RAND())`.
                let value_of = if matches!(operand, Operand::Error) {
                    "null".into()
                } else {
                    self.bind(&term, |context, term| {
                        let key = context.order_key_of(&Operand::Term {
                            path: term.into(),
                            is_node: false,
                        });
                        format!("CASE WHEN {term} IS NOT NULL THEN [{key}, {term}] END")
                    })
                };
                let function = if matches!(name, AF::Min) {
                    "min"
                } else {
                    "max"
                };
                Aggregate {
                    value: value_of,
                    column: format!("{{best: {function}({value}), {count}}}"),
                    term: format!("CASE WHEN {result}.complete THEN {result}.best[1] END"),
                }
            }
            AF::Sum | AF::Avg if distinct => {
                // Equal numbers of different types are different terms.
                let path = Operand::Term {
                    path: "t".into(),
                    is_node: false,
                };
                let number = self.computed(&path);
                let all = format!("[t IN {result}.terms | {number}]");
                let part = |name: &str, operator: &str| {
                    format!(
                        "{name}: reduce(s = 0, x IN xs | s + CASE WHEN typeOf(x.n) = 'Integer' \
                         THEN x.n {operator} {HALF} ELSE 0 END)"
                    )
                };
                let term = self.bind(&all, |context, all| {
                    let sums = format!(
                        "{{complete: {result}.complete AND all(x IN {all} WHERE x.n IS NOT NULL), \
                         integers: all(x IN {all} WHERE typeOf(x.n) = 'Integer'), \
                         sum: reduce(s = 0.0, x IN {all} | s + toFloat(x.n)), \
                         {}, {}, \
                         size: size({all}), k: reduce(k = 1, x IN {all} | \
                         CASE WHEN x.k > k THEN x.k ELSE k END)}}",
                        part("high", "/").replace("IN xs", &format!("IN {all}")),
                        part("low", "%").replace("IN xs", &format!("IN {all}")),
                    );
                    context.bind(&sums, |context, sums| {
                        context.sum_term(sums, matches!(name, AF::Avg))
                    })
                });
                Aggregate {
                    value: self.term(&operand),
                    column: format!("{{terms: collect(DISTINCT {value}), {count}}}"),
                    term,
                }
            }
            AF::Sum | AF::Avg if fraction_kind(&operand).is_some() => {
                // No value is an integer, so there is no exact sum to keep.
                let kind = fraction_kind(&operand).unwrap_or(DOUBLE);
                Aggregate {
                    value: format!("toFloat({})", self.number(&operand)),
                    column: format!(
                        "{{complete: count({value}) = count(*), size: count(*), \
                         integers: count(*) = 0, sum: sum({value}), high: 0, low: 0, \
                         k: CASE WHEN count(*) > 0 THEN {kind} END}}"
                    ),
                    term: self.sum_term(result, matches!(name, AF::Avg)),
                }
            }
            AF::Sum | AF::Avg => {
                // The server adds in doubles. With 16 bits of a half at a time, those stay
                // exact for more rows than fit in memory.
                let part = |name: &str, operator: &str| {
                    let sum = |operator_16: &str| {
                        format!(
                            "toInteger(sum(CASE WHEN typeOf({value}.n) = 'Integer' \
                             THEN {value}.n {operator} {HALF} {operator_16} 65536 ELSE 0 END))"
                        )
                    };
                    format!("{name}: {} * 65536 + {}", sum("/"), sum("%"))
                };
                let column = format!(
                    "{{complete: count({value}.n) = count(*), size: count(*), \
                     integers: count(CASE WHEN typeOf({value}.n) = 'Integer' THEN 1 END) = count(*), \
                     sum: sum({value}.n), {}, {}, \
                     k: max({value}.k)}}",
                    part("high", "/"),
                    part("low", "%"),
                );
                Aggregate {
                    value: self.computed(&operand),
                    column,
                    term: self.sum_term(result, matches!(name, AF::Avg)),
                }
            }
            AF::GroupConcat { separator } => {
                let separator = escape_cypher_literal(separator.as_deref().unwrap_or(" "));
                // Different terms can have the same text, so `DISTINCT` compares terms.
                let (text, field) = if distinct && !matches!(operand, Operand::Error) {
                    let text = self.bind(&term, |context, term| {
                        let text = context.lexical(&Operand::Term {
                            path: term.into(),
                            is_node: false,
                        });
                        format!(
                            "CASE WHEN {text} IS NOT NULL THEN {{text: {text}, term: {term}}} END"
                        )
                    });
                    (text, ".text")
                } else {
                    (self.lexical(&operand), "")
                };
                Aggregate {
                    value: text,
                    column: format!("{{texts: collect({unique}{value}), {count}}}"),
                    term: format!(
                        "CASE WHEN {result}.complete THEN {} END",
                        literal_map(
                            &format!(
                                "reduce(joined = '', i IN range(0, size({result}.texts) - 1) | \
                                 joined + CASE WHEN i = 0 THEN '' ELSE '{separator}' END \
                                 + {result}.texts[i]{field})"
                            ),
                            xsd::STRING
                        )
                    ),
                }
            }
            AF::Custom(name) => return Err(unsupported(&format!("The aggregate {name}"))),
        })
    }

    /// The result of `SUM` or `AVG` from a map with the sums of a group.
    fn sum_term(&mut self, sums: &str, average: bool) -> String {
        // Carry into the high half, so that the result cannot overflow if it fits.
        let low = format!("(({sums}.low % {HALF}) + {HALF}) % {HALF}");
        let sum = self.bind(&low, |context, low| {
            let high = format!("{sums}.high + ({sums}.low - {low}) / {HALF}");
            context.bind(&high, |_, high| {
                format!(
                    "CASE WHEN {sums}.integers AND {high} >= -{limit} AND {high} < {limit} \
                     THEN {high} * {HALF} + {low} ELSE {sums}.sum END",
                    limit = 2 * HALF
                )
            })
        });
        let number = if average {
            format!(
                "CASE WHEN {sums}.complete AND {sums}.size = 0 THEN {{n: 0, k: {INTEGER}}} \
                 WHEN {sums}.complete THEN {{n: toFloat({sum}) / {sums}.size, \
                 k: CASE WHEN {sums}.k > {DECIMAL} THEN {sums}.k ELSE {DECIMAL} END}} \
                 ELSE {{n: null, k: null}} END"
            )
        } else {
            format!(
                "CASE WHEN {sums}.complete THEN {{n: {sum}, k: coalesce({sums}.k, {INTEGER})}} \
                 ELSE {{n: null, k: null}} END"
            )
        };
        self.term(&Operand::Computed(number))
    }

    /// Translate a `FILTER` condition to a Cypher boolean.
    pub(super) fn condition(&mut self, expr: &Expression) -> Result<String, MapperError> {
        let operand = self.operand(expr)?;
        Ok(self.effective_boolean(&operand))
    }

    /// Translate an expression to the map of the RDF term it yields.
    pub(super) fn term_of(&mut self, expr: &Expression) -> Result<String, MapperError> {
        let operand = self.operand(expr)?;
        Ok(self.term(&operand))
    }

    /// A list that sorts as `ORDER BY` requires: blank nodes, IRIs, then literals,
    /// with numbers, booleans and times by value. Unbound is null.
    pub(super) fn order_key(&mut self, expr: &Expression) -> Result<String, MapperError> {
        let operand = self.operand(expr)?;
        Ok(self.order_key_of(&operand))
    }

    fn order_key_of(&mut self, operand: &Operand) -> String {
        match operand {
            Operand::Error => "null".into(),
            Operand::Iri {
                value,
                may_be_blank: false,
            } => self.bind(value, |_, value| {
                format!("CASE WHEN {value} IS NULL THEN null ELSE [2, {value}] END")
            }),
            _ => self.with_term(operand, |context, path| {
                let innermost = context.with_innermost(path, |context, outer, term| {
                    format!("{outer} + {}", context.simple_order_key(term))
                });
                format!(
                    "CASE WHEN {path} IS NULL THEN null WHEN {} THEN {innermost} ELSE {} END",
                    is_triple(path),
                    context.simple_order_key(path),
                )
            }),
        }
    }

    /// The key of a bound term that is no triple term
    fn simple_order_key(&mut self, path: &str) -> String {
        let integer = self.integer_order_key(path);
        let seconds = self.seconds(path);
        format!(
            "CASE WHEN {path}.uri IS NOT NULL THEN \
             [CASE WHEN coalesce({path}.isBlank, false) THEN 1 ELSE 2 END, {path}.uri] \
             WHEN {} THEN {integer} \
             WHEN {} THEN [3, toFloat({path}.value), []] \
             WHEN {} THEN [4, {path}.value, coalesce({path}.language, '')] \
             WHEN {} THEN [5, {path}.value IN ['true', '1']] \
             WHEN {} THEN [6, {seconds}, {path}.value] \
             ELSE [7, {path}.datatype, {path}.value] END",
            is_integer(path),
            is_fraction(path),
            is_text(path),
            has_datatype(path, xsd::BOOLEAN),
            is_time(path),
        )
    }

    /// Integers sort by value, and those that no longer fit an exact Cypher number
    /// then by their digits, so the order is exact at any magnitude.
    fn integer_order_key(&mut self, path: &str) -> String {
        let number = format!("coalesce(toInteger({path}.value), toFloat({path}.value))");
        let digits = format!("string.replaceRegEx({path}.value, '^[+-]?0*', '')");
        let digits_key = self.bind(&digits, |context, digits| {
            let sign = format!("CASE WHEN {path}.value STARTS WITH '-' THEN -1 ELSE 1 END");
            context.bind(&sign, |_, sign| {
                format!(
                    "CASE WHEN size({digits}) < 16 THEN [] ELSE [{sign} * size({digits})] + \
                     [i IN range(0, (size({digits}) - 1) / 18) | \
                     {sign} * toInteger(substring({digits}, i * 18, 18))] END"
                )
            })
        });
        format!("[3, {number}, {digits_key}]")
    }

    /// Name the value of an expression, so a body can use it more than once.
    fn bind(&mut self, value: &str, body: impl FnOnce(&mut Self, &str) -> String) -> String {
        // A constant or a path is already cheap to repeat.
        let is_path = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '`');
        let quoted = value
            .strip_prefix('\'')
            .and_then(|rest| rest.strip_suffix('\''));
        if quoted.is_some_and(|text| !text.contains(['\'', '\\'])) || value.chars().all(is_path) {
            return body(self, value);
        }
        let name = format!("`rdf:{}`", self.next_var("let"));
        let body = body(self, &name);
        format!("[{name} IN [{value}] | {body}][0]")
    }

    /// Use an operand as an RDF term with `uri`, `value`, `datatype` and `language`.
    fn with_term(
        &mut self,
        operand: &Operand,
        body: impl FnOnce(&mut Self, &str) -> String,
    ) -> String {
        if let Operand::Term { path, .. } = operand {
            body(self, path)
        } else {
            let term = self.term(operand);
            self.bind(&term, body)
        }
    }

    /// The map of an RDF term.
    pub(super) fn term(&mut self, operand: &Operand) -> String {
        match operand {
            Operand::Error => "null".into(),
            Operand::Bool(value) => self.bind(value, |_, value| {
                format!(
                    "CASE WHEN {value} IS NULL THEN null ELSE {} END",
                    literal_map(&format!("toString({value})"), xsd::BOOLEAN)
                )
            }),
            Operand::Number { value, kind } => {
                let kind = *kind;
                self.bind(value, |context, value| {
                    let (lexical, datatype) = match kind {
                        INTEGER => (format!("toString({value})"), xsd::INTEGER),
                        DECIMAL => (context.decimal_lexical(value), xsd::DECIMAL),
                        FLOAT => (Self::double_lexical(value), xsd::FLOAT),
                        _ => (Self::double_lexical(value), xsd::DOUBLE),
                    };
                    let undefined = if kind == INTEGER {
                        format!("{value} IS NULL OR typeOf({value}) <> 'Integer'")
                    } else {
                        format!("{value} IS NULL")
                    };
                    format!(
                        "CASE WHEN {undefined} THEN null ELSE {} END",
                        literal_map(&lexical, datatype)
                    )
                })
            }
            Operand::Computed(number) => self.bind(number, |context, number| {
                let value = format!("{number}.n");
                format!(
                    "CASE WHEN {value} IS NULL THEN null \
                     WHEN {number}.k = {INTEGER} THEN \
                     CASE WHEN typeOf({value}) = 'Integer' THEN {} END \
                     WHEN {number}.k = {DECIMAL} THEN {} \
                     WHEN {number}.k = {FLOAT} THEN {} ELSE {} END",
                    literal_map(&format!("toString({value})"), xsd::INTEGER),
                    literal_map(&context.decimal_lexical(&value), xsd::DECIMAL),
                    literal_map(&Self::double_lexical(&value), xsd::FLOAT),
                    literal_map(&Self::double_lexical(&value), xsd::DOUBLE),
                )
            }),
            Operand::Text(value) => self.bind(value, |_, value| {
                format!(
                    "CASE WHEN {value} IS NULL THEN null ELSE {} END",
                    literal_map(value, xsd::STRING)
                )
            }),
            Operand::Iri {
                value,
                may_be_blank,
            } => self.bind(value, |_, value| iri_term_map(value, *may_be_blank)),
            Operand::Constant(literal) => literal_term_map(literal),
            Operand::Term {
                path,
                is_node: true,
            } => node_term_map(path),
            Operand::Term { path, .. } => path.clone(),
            Operand::Map(map) => map.clone(),
        }
    }

    fn double_lexical(value: &str) -> String {
        format!(
            "CASE toString({value}) WHEN 'inf' THEN 'INF' WHEN '-inf' THEN '-INF' \
             WHEN 'nan' THEN 'NaN' ELSE toString({value}) END"
        )
    }

    /// Decimals are computed as floats. Round to the 15 digits a float holds, and
    /// expand the exponent, which `xsd:decimal` does not allow.
    fn decimal_lexical(&mut self, value: &str) -> String {
        let scale = format!(
            "CASE WHEN {value} = 0 THEN 0 ELSE 14 - toInteger(floor(log10(abs({value})))) END"
        );
        let rounded = self.bind(&scale, |_, scale| {
            format!(
                "CASE WHEN {scale} >= 0 AND {scale} <= 22 \
                 THEN round({value} * pow(10, {scale})) / pow(10, {scale}) \
                 ELSE toFloat({value}) END"
            )
        });
        self.bind(&format!("toString({rounded})"), Self::plain_decimal)
    }

    /// The text of a float without an exponent and without zeros at the end.
    fn plain_decimal(&mut self, text: &str) -> String {
        let zeros = "0".repeat(330);
        let expanded = self.bind(
            &format!(
                "{{d: replace(replace(split({text}, 'E')[0], '.', ''), '-', ''), \
                 e: toInteger(split({text}, 'E')[1]), \
                 s: CASE WHEN {text} STARTS WITH '-' THEN '-' ELSE '' END}}"
            ),
            |_, part| {
                format!(
                    "{part}.s + CASE WHEN {part}.e < 0 \
                     THEN '0.' + left('{zeros}', -{part}.e - 1) + {part}.d \
                     ELSE left({part}.d + '{zeros}', {part}.e + 1) + '.' + \
                     substring({part}.d + '0', {part}.e + 1) END"
                )
            },
        );
        format!(
            "string.replaceRegEx(CASE WHEN {text} CONTAINS 'E' THEN {expanded} \
             ELSE {text} END, '\\\\.?0*$', '')"
        )
    }

    /// The Cypher number of an operand, or null.
    fn number(&mut self, operand: &Operand) -> String {
        match operand {
            Operand::Number { value, .. } => value.clone(),
            Operand::Computed(number) => self.bind(number, |_, number| format!("{number}.n")),
            Operand::Constant(literal) => {
                Self::constant_number(literal).map_or_else(|| "null".into(), |(value, _)| value)
            }
            Operand::Term { .. } | Operand::Map(_) => {
                self.with_term(operand, |_, path| number_of(path))
            }
            _ => "null".into(),
        }
    }

    /// A numeric constant in Cypher syntax with its type. Not every XSD spelling is
    /// a Cypher number, so render the parsed value.
    fn constant_number(literal: &Literal) -> Option<(String, u8)> {
        let value = literal.value();
        let datatype = literal.datatype();
        if INTEGER_DATATYPES.contains(&datatype) {
            let rendered = value.parse::<i64>().map_or_else(
                |_| {
                    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
                    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
                        .then(|| format!("toFloat('{value}')"))
                },
                |value| Some(value.to_string()),
            )?;
            return Some((rendered, INTEGER));
        }
        let kind = if datatype == xsd::DECIMAL {
            DECIMAL
        } else if datatype == xsd::FLOAT {
            FLOAT
        } else if datatype == xsd::DOUBLE {
            DOUBLE
        } else {
            return None;
        };
        let letters = value.contains(|c: char| c.is_ascii_alphabetic());
        let rendered = match value {
            _ if kind == DECIMAL && letters => return None,
            "INF" | "+INF" => "toFloat('inf')".into(),
            "-INF" => "toFloat('-inf')".into(),
            "NaN" => "toFloat('nan')".into(),
            _ if value.contains(|c: char| c.is_ascii_alphabetic() && !matches!(c, 'e' | 'E')) => {
                return None
            }
            _ => match value.parse::<f64>().ok()? {
                number if number.is_finite() => format!("{number:?}"),
                number => format!("toFloat('{number}')"),
            },
        };
        Some((rendered, kind))
    }

    /// A map `{n, k}` of the number and its type.
    fn computed(&mut self, operand: &Operand) -> String {
        match operand {
            Operand::Computed(number) => number.clone(),
            Operand::Number { value, kind } => format!("{{n: {value}, k: {kind}}}"),
            Operand::Constant(literal) => Self::constant_number(literal).map_or_else(
                || "{n: null, k: null}".into(),
                |(value, kind)| format!("{{n: {value}, k: {kind}}}"),
            ),
            Operand::Term { .. } | Operand::Map(_) => self.with_term(operand, |_, path| {
                format!(
                    "{{n: {}, k: CASE WHEN {} THEN {INTEGER} WHEN {} THEN {DECIMAL} \
                     WHEN {} THEN {FLOAT} WHEN {} THEN {DOUBLE} END}}",
                    number_of(path),
                    is_integer(path),
                    has_datatype(path, xsd::DECIMAL),
                    has_datatype(path, xsd::FLOAT),
                    has_datatype(path, xsd::DOUBLE),
                )
            }),
            _ => "{n: null, k: null}".into(),
        }
    }

    /// The number and type of an operand if the type is known now.
    fn static_number(operand: &Operand) -> Option<(String, u8)> {
        match operand {
            Operand::Number { value, kind } => Some((value.clone(), *kind)),
            Operand::Constant(literal) => Self::constant_number(literal),
            _ => None,
        }
    }

    fn arithmetic(&mut self, operator: char, left: &Operand, right: &Operand) -> Operand {
        // Integer division gives a decimal, and only floats can be divided by zero.
        let lowest = if operator == '/' { DECIMAL } else { INTEGER };
        if let (Some((l, left_kind)), Some((r, right_kind))) =
            (Self::static_number(left), Self::static_number(right))
        {
            let kind = left_kind.max(right_kind).max(lowest);
            let value = if operator != '/' {
                format!("({l} {operator} {r})")
            } else if kind == DECIMAL {
                self.bind(&r, |_, r| {
                    format!("CASE WHEN {r} = 0 THEN null ELSE toFloat({l}) / {r} END")
                })
            } else {
                format!("(toFloat({l}) / {r})")
            };
            return Operand::Number { value, kind };
        }
        let (left, right) = (self.computed(left), self.computed(right));
        Operand::Computed(self.bind(&left, |context, l| {
            context.bind(&right, |_, r| {
                let kind = format!(
                    "CASE WHEN {l}.k >= {r}.k AND {l}.k >= {lowest} THEN {l}.k \
                     WHEN {r}.k >= {lowest} THEN {r}.k ELSE {lowest} END"
                );
                let value = if operator == '/' {
                    format!(
                        "CASE WHEN {r}.n = 0 AND {l}.k <= {DECIMAL} AND {r}.k <= {DECIMAL} \
                         THEN null ELSE toFloat({l}.n) / {r}.n END"
                    )
                } else {
                    format!("{l}.n {operator} {r}.n")
                };
                format!("{{n: {value}, k: {kind}}}")
            })
        }))
    }

    /// Apply a function that keeps the type of its numeric argument.
    fn map_number(&mut self, operand: &Operand, function: impl Fn(&str) -> String) -> Operand {
        if let Some((value, kind)) = Self::static_number(operand) {
            return Operand::Number {
                value: self.bind(&value, |_, value| function(value)),
                kind,
            };
        }
        let number = self.computed(operand);
        Operand::Computed(self.bind(&number, |_, number| {
            format!("{{n: {}, k: {number}.k}}", function(&format!("{number}.n")))
        }))
    }

    /// The string value of a simple or language-tagged string, or null.
    fn text(&mut self, operand: &Operand) -> String {
        match operand {
            Operand::Text(value) => value.clone(),
            Operand::Constant(literal) if TEXT_DATATYPES.contains(&literal.datatype()) => {
                format!("'{}'", escape_cypher_literal(literal.value()))
            }
            Operand::Term { .. } | Operand::Map(_) => self.with_term(operand, |_, path| {
                format!("CASE WHEN {} THEN {path}.value END", is_text(path))
            }),
            _ => "null".into(),
        }
    }

    fn boolean(&mut self, operand: &Operand) -> String {
        match operand {
            Operand::Bool(value) => value.clone(),
            Operand::Constant(literal) if literal.datatype() == xsd::BOOLEAN => {
                match literal.value() {
                    "true" | "1" => "true".into(),
                    "false" | "0" => "false".into(),
                    _ => "null".into(),
                }
            }
            Operand::Term { .. } | Operand::Map(_) => {
                self.with_term(operand, |_, path| boolean_of(path))
            }
            _ => "null".into(),
        }
    }

    /// The effective boolean value, null for terms that have none.
    fn effective_boolean(&mut self, operand: &Operand) -> String {
        match operand.class() {
            // Invalid text is false rather than an error.
            Class::Bool if matches!(operand, Operand::Constant(_)) => {
                format!(
                    "({} = true)",
                    self.boolean(operand).replace("null", "false")
                )
            }
            Class::Number
                if matches!(operand, Operand::Constant(_))
                    && Self::static_number(operand).is_none() =>
            {
                "false".into()
            }
            Class::Bool => self.boolean(operand),
            Class::Number => {
                let number = self.number(operand);
                self.bind(&number, |_, n| format!("({n} <> 0 AND {n} = {n})"))
            }
            Class::Text => {
                let text = self.text(operand);
                format!("(size({text}) > 0)")
            }
            Class::Any if !matches!(operand, Operand::Error) => {
                self.with_term(operand, |context, path| {
                    let number = context.bind(&number_of(path), |_, n| {
                        format!("coalesce({n} <> 0 AND {n} = {n}, false)")
                    });
                    format!(
                        "CASE WHEN {} THEN coalesce({}, false) \
                         WHEN {} THEN size({path}.value) > 0 \
                         WHEN {} THEN {number} END",
                        has_datatype(path, xsd::BOOLEAN),
                        boolean_of(path),
                        is_text(path),
                        is_number(path),
                    )
                })
            }
            _ => "null".into(),
        }
    }

    /// The point in time of an `xsd:dateTime` or `xsd:date` in seconds, or null.
    /// Cypher's own parser rejects time zones and fails the query on invalid input.
    /// A value without a time zone counts as UTC.
    fn seconds(&mut self, path: &str) -> String {
        let text = format!(
            "CASE WHEN {} THEN {path}.value WHEN {} \
             THEN left({path}.value, 10) + 'T00:00:00' + substring({path}.value, 10) END",
            has_datatype(path, xsd::DATE_TIME),
            has_datatype(path, xsd::DATE),
        );
        self.bind(&text, |context, text| {
            let part =
                |start: u8, length: u8| format!("toInteger(substring({text}, {start}, {length}))");
            let shifted = format!("(14 - {}) / 12", part(5, 2));
            let days = context.bind(&shifted, |context, shift| {
                context.bind(&format!("{} + 4800 - {shift}", part(0, 4)), |_, year| {
                    format!(
                        "{} + (153 * ({} + 12 * {shift} - 3) + 2) / 5 + 365 * {year} \
                         + {year} / 4 - {year} / 100 + {year} / 400",
                        part(8, 2),
                        part(5, 2),
                    )
                })
            });
            let offset = format!(
                "CASE WHEN {text} =~ '[+-][0-9][0-9]:[0-9][0-9]$' THEN \
                 CASE substring({text}, size({text}) - 6, 1) WHEN '-' THEN -60 ELSE 60 END \
                 * (toInteger(substring({text}, size({text}) - 5, 2)) * 60 \
                 + toInteger(right({text}, 2))) ELSE 0 END"
            );
            format!(
                "CASE WHEN {text} =~ '{TIME_PATTERN}' THEN {days} * 86400 + {} * 3600 + {} * 60 \
                 + toFloat(string.replaceRegEx(substring({text}, 17), '(Z|[+-].*)$', '')) \
                 - {offset} END",
                part(11, 2),
                part(14, 2),
            )
        })
    }

    /// Compare two values with `<`, `<=`, `>` or `>=`.
    fn comparison(&mut self, operator: &str, left: &Operand, right: &Operand) -> String {
        if matches!(left, Operand::Error) || matches!(right, Operand::Error) {
            return "null".into();
        }
        let class = match (left.class(), right.class()) {
            (Class::Any, class) | (class, Class::Any) => class,
            (left, right) if left == right => left,
            _ => return "null".into(),
        };
        match class {
            Class::Number => {
                let (l, r) = (self.number(left), self.number(right));
                format!("({l} {operator} {r})")
            }
            Class::Bool => {
                let (l, r) = (self.boolean(left), self.boolean(right));
                format!("({l} {operator} {r})")
            }
            Class::Iri => "null".into(),
            Class::Text => {
                // The other one can be a term of any type.
                let mut side = |operand: &Operand| {
                    if operand.class() == Class::Text {
                        return self.text(operand);
                    }
                    self.with_term(operand, |_, path| {
                        format!(
                            "CASE WHEN {} THEN {path}.value END",
                            has_datatype(path, xsd::STRING)
                        )
                    })
                };
                format!("({} {operator} {})", side(left), side(right))
            }
            Class::Time => match (left, right) {
                (Operand::Constant(time), other) if other.class() == Class::Any => self
                    .compare_time(other, time, |term, time| {
                        format!("{time} {operator} {term}")
                    }),
                (other, Operand::Constant(time)) => self.compare_time(other, time, |term, time| {
                    format!("{term} {operator} {time}")
                }),
                _ => "null".into(),
            },
            Class::Any => {
                let simple = has_datatype("{}", xsd::STRING);
                self.with_term(left, |context, l| {
                    context.with_term(right, |context, r| {
                        let (left_time, right_time) = (context.seconds(l), context.seconds(r));
                        format!(
                            "CASE WHEN {} AND {} THEN {l}.value {operator} {r}.value \
                             WHEN {} AND {} THEN ({}) {operator} ({}) \
                             WHEN {} AND {} THEN ({}) {operator} ({}) \
                             WHEN {} AND {l}.datatype = ({}) \
                             THEN {left_time} {operator} {right_time} END",
                            simple.replace("{}", l),
                            simple.replace("{}", r),
                            is_number(l),
                            is_number(r),
                            number_of(l),
                            number_of(r),
                            has_datatype(l, xsd::BOOLEAN),
                            has_datatype(r, xsd::BOOLEAN),
                            boolean_of(l),
                            boolean_of(r),
                            is_time(l),
                            datatype(r),
                        )
                    })
                })
            }
        }
    }

    /// Compare a term with a constant `xsd:dateTime` or `xsd:date`. `compare` gets both values.
    fn compare_time(
        &mut self,
        operand: &Operand,
        time: &Literal,
        compare: impl Fn(&str, &str) -> String,
    ) -> String {
        let Some(seconds) = constant_seconds(time) else {
            return "null".into();
        };
        let datatype = time.datatype();
        let (day, zone) = time.value().split_at(10);
        let is_utc_date = datatype == xsd::DATE && matches!(zone, "" | "Z");
        self.with_term(operand, |context, path| {
            let general = compare(&context.seconds(path), &format!("{seconds:?}"));
            let same_type = has_datatype(path, datatype);
            if is_utc_date {
                let text = compare(&format!("left({path}.value, 10)"), &format!("'{day}'"));
                format!(
                    "CASE WHEN {same_type} THEN CASE WHEN {path}.value =~ '{UTC_DATE}' \
                     THEN {text} ELSE {general} END END"
                )
            } else {
                format!("CASE WHEN {same_type} THEN {general} END")
            }
        })
    }

    /// `=`: equal values, a different value of a known type, or an error.
    fn equality(&mut self, left: &Operand, right: &Operand) -> String {
        if matches!(left, Operand::Error) || matches!(right, Operand::Error) {
            return "null".into();
        }
        // A constant with invalid text has no value, so compare it as a term.
        let class_of = |operand: &Operand| match operand {
            Operand::Constant(literal)
                if (is_numeric(literal.datatype()) && Self::constant_number(literal).is_none())
                    || (literal.datatype() == xsd::BOOLEAN
                        && !["true", "false", "1", "0"].contains(&literal.value())) =>
            {
                Class::Any
            }
            _ => operand.class(),
        };
        let (class, known, any) = match (class_of(left), class_of(right)) {
            (Class::Any, class) => (class, right, left),
            (class, Class::Any) => (class, left, right),
            (l, r) if l == r && l != Class::Time => {
                let (l, r) = match l {
                    Class::Number => (self.number(left), self.number(right)),
                    Class::Bool => (self.boolean(left), self.boolean(right)),
                    Class::Text => (self.text(left), self.text(right)),
                    _ => (Self::iri_value(left), Self::iri_value(right)),
                };
                return format!("({l} = {r})");
            }
            _ => (Class::Any, left, right),
        };
        match class {
            Class::Number => {
                let value = self.number(known);
                self.equality_with(any, class, "=", &value)
            }
            Class::Bool => {
                let value = self.boolean(known);
                self.equality_with(any, class, "=", &value)
            }
            Class::Text => {
                let value = self.text(known);
                self.equality_with(any, class, "=", &value)
            }
            Class::Iri => self.equality_with(any, class, "=", &Self::iri_value(known)),
            Class::Time | Class::Any => self.with_term(left, |context, l| {
                context.with_term(right, |context, r| {
                    let innermost = context.with_innermost(l, |context, l_outer, l| {
                        context.with_innermost(r, |context, r_outer, r| {
                            format!(
                                "CASE WHEN {l_outer} <> {r_outer} THEN false ELSE {} END",
                                context.simple_equality(l, r)
                            )
                        })
                    });
                    format!(
                        "CASE WHEN {l} IS NULL OR {r} IS NULL THEN null \
                         WHEN {l}.uri IS NOT NULL AND {} AND {} THEN {innermost} ELSE {} END",
                        is_triple(l),
                        is_triple(r),
                        context.simple_equality(l, r)
                    )
                })
            }),
        }
    }

    /// `=` for bound terms that are not both triple terms
    fn simple_equality(&mut self, l: &str, r: &str) -> String {
        let (left_time, right_time) = (self.seconds(l), self.seconds(r));
        format!(
            "CASE WHEN {} AND {} THEN coalesce(({}) = ({}), CASE WHEN {} THEN true END) \
             WHEN {} THEN true \
             WHEN {} OR {} THEN false \
             WHEN {} AND {} THEN ({}) = ({}) \
             WHEN {} AND {l}.datatype = ({}) \
             THEN {left_time} = {right_time} \
             WHEN {} AND {} THEN false END",
            is_number(l),
            is_number(r),
            number_of(l),
            number_of(r),
            same_term(l, r),
            same_term(l, r),
            equals_only_itself(l),
            equals_only_itself(r),
            has_datatype(l, xsd::BOOLEAN),
            has_datatype(r, xsd::BOOLEAN),
            boolean_of(l),
            boolean_of(r),
            is_time(l),
            datatype(r),
            has_value(l),
            has_value(r),
        )
    }

    /// Compare a term of any type with a value of a known class, or with a list of
    /// them if the operator is `IN`.
    fn equality_with(
        &mut self,
        any: &Operand,
        class: Class,
        operator: &str,
        value: &str,
    ) -> String {
        type OfPath = fn(&str) -> String;
        let (value_of, same_type): (OfPath, OfPath) = match class {
            Class::Number => (number_of, is_number),
            Class::Bool => (boolean_of, |path| has_datatype(path, xsd::BOOLEAN)),
            Class::Text => (
                |path| format!("{path}.value"),
                |path| has_datatype(path, xsd::STRING),
            ),
            _ => {
                return self.with_term(any, |context, path| {
                    context.bind(value, |_, value| {
                        format!(
                            "CASE WHEN {path} IS NULL OR {value} IS NULL THEN null \
                             ELSE coalesce({path}.uri {operator} {value}, false) END"
                        )
                    })
                });
            }
        };
        self.with_term(any, |context, path| {
            context.bind(value, |_, value| {
                format!(
                    "CASE WHEN {path} IS NULL OR {value} IS NULL THEN null \
                     WHEN {} THEN ({}) {operator} {value} \
                     WHEN {} OR {} THEN false END",
                    same_type(path),
                    value_of(path),
                    equals_only_itself(path),
                    has_value(path),
                )
            })
        })
    }

    /// `IN`: true if an item is equal, else an error if a comparison is one. Constants
    /// of one type share one comparison, and all other items another.
    fn membership(&mut self, needle: &Operand, items: &[Operand]) -> String {
        if matches!(needle, Operand::Error) {
            return "null".into();
        }
        let (mut numbers, mut texts, mut iris, mut others) = (vec![], vec![], vec![], vec![]);
        let mut fails = false;
        for item in items {
            match item {
                Operand::Error => fails = true,
                Operand::Iri { value, .. } if value.starts_with('\'') => iris.push(value.clone()),
                Operand::Constant(literal) => match item.class() {
                    Class::Number => match Self::constant_number(literal) {
                        Some((value, _)) if value.contains("nan") => others.push(self.term(item)),
                        Some((value, _)) => numbers.push(value),
                        // Invalid text is still unequal to an IRI.
                        None => others.push(self.term(item)),
                    },
                    Class::Text => texts.push(self.text(item)),
                    _ => others.push(self.term(item)),
                },
                _ => others.push(self.term(item)),
            }
        }
        let groups = [&numbers, &texts, &iris, &others];
        if !matches!(needle, Operand::Term { .. })
            && groups.iter().filter(|group| !group.is_empty()).count() > 1
        {
            // Name the needle, as each group has a comparison of its own.
            let term = self.term(needle);
            return self.bind(&term, |context, path| {
                let needle = Operand::Term {
                    path: path.to_string(),
                    is_node: false,
                };
                context.membership(&needle, items)
            });
        }
        let mut tests = Vec::new();
        for (class, mut values) in [
            (Class::Number, numbers),
            (Class::Text, texts),
            (Class::Iri, iris),
        ] {
            values.sort();
            values.dedup();
            if values.is_empty() {
                continue;
            }
            let list = format!("[{}]", values.join(", "));
            tests.push(if needle.class() == class {
                let value = match class {
                    Class::Number => self.number(needle),
                    Class::Text => self.text(needle),
                    _ => Self::iri_value(needle),
                };
                format!("({value} IN {list})")
            } else {
                self.equality_with(needle, class, "IN", &list)
            });
        }
        if !others.is_empty() {
            let item = format!("`rdf:{}`", self.next_var("item"));
            let term = Operand::Term {
                path: item.clone(),
                is_node: false,
            };
            let results = self.with_term(needle, |context, path| {
                let needle = Operand::Term {
                    path: path.to_string(),
                    is_node: false,
                };
                let equal = context.equality(&needle, &term);
                format!("[{item} IN [{}] | {equal}]", others.join(", "))
            });
            tests.push(self.bind(&results, |_, results| {
                format!(
                    "CASE WHEN any(r IN {results} WHERE coalesce(r, false)) THEN true \
                     WHEN all(r IN {results} WHERE r IS NOT NULL) THEN false END"
                )
            }));
        }
        if fails {
            tests.push("null".into());
        }
        format!("({})", tests.join(" OR "))
    }

    fn iri_value(operand: &Operand) -> String {
        match operand {
            Operand::Iri { value, .. } => value.clone(),
            _ => "null".into(),
        }
    }

    /// `STR`: the characters of a literal or an IRI, or null for a blank node.
    fn lexical(&mut self, operand: &Operand) -> String {
        match operand {
            Operand::Text(value) => value.clone(),
            Operand::Iri {
                value,
                may_be_blank: false,
            } => value.clone(),
            Operand::Iri { value, .. } => self.bind(value, |_, value| {
                format!("CASE WHEN {value} STARTS WITH '_:' THEN null ELSE {value} END")
            }),
            Operand::Constant(literal) => {
                format!("'{}'", escape_cypher_literal(literal.value()))
            }
            Operand::Error => "null".into(),
            _ => self.with_term(operand, |_, path| {
                format!(
                    "CASE WHEN coalesce({path}.isBlank, false) OR {} THEN null \
                     ELSE coalesce({path}.uri, {path}.value) END",
                    is_triple(path)
                )
            }),
        }
    }

    pub(super) fn variable_operand(&self, name: &str) -> Operand {
        if !self.scope.contains(name) {
            return Operand::Error;
        }
        self.binding_operand(name)
    }

    /// The operand of a bound variable, whether or not an expression can use it.
    pub(super) fn binding_operand(&self, name: &str) -> Operand {
        if let Some(iri) = self.bindings.predicate_iris.get(name) {
            return Operand::Iri {
                value: iri.clone(),
                may_be_blank: self.bindings.graph_names.contains(name),
            };
        }
        self.bindings.value_vars.get(name).map_or_else(
            || Operand::Term {
                path: self
                    .bindings
                    .node(name)
                    .map_or_else(|| name.to_string(), Clone::clone),
                is_node: true,
            },
            |alias| Operand::Term {
                path: alias.clone(),
                is_node: false,
            },
        )
    }

    /// Translate a SPARQL expression.
    pub(super) fn operand(&mut self, expr: &Expression) -> Result<Operand, MapperError> {
        use Expression as E;
        Ok(match expr {
            E::Variable(variable) => self.variable_operand(variable.as_str()),
            E::Literal(literal) => Operand::Constant(literal.clone()),
            E::NamedNode(node) => Operand::Iri {
                value: format!("'{}'", escape_cypher_string(node.as_str())),
                may_be_blank: false,
            },
            E::Bound(variable) => Operand::Bool(match self.variable_operand(variable.as_str()) {
                Operand::Iri { value, .. } => format!("{value} IS NOT NULL"),
                Operand::Term { path, .. } => format!("{path} IS NOT NULL"),
                _ => "false".into(),
            }),
            E::Or(left, right) | E::And(left, right) => {
                let operator = if matches!(expr, E::Or(..)) {
                    "OR"
                } else {
                    "AND"
                };
                let (l, r) = (self.condition(left)?, self.condition(right)?);
                Operand::Bool(format!("({l} {operator} {r})"))
            }
            E::Not(inner) => {
                let inner = self.condition(inner)?;
                // `NOT` binds less than a comparison, and cannot follow its operator.
                Operand::Bool(format!("(NOT ({inner}))"))
            }
            E::Equal(left, right) => {
                let (l, r) = (self.operand(left)?, self.operand(right)?);
                Operand::Bool(self.equality(&l, &r))
            }
            E::SameTerm(left, right) => {
                let (l, r) = (self.operand(left)?, self.operand(right)?);
                Operand::Bool(self.with_term(&l, |context, l| {
                    context.with_term(&r, |_, r| {
                        format!(
                            "CASE WHEN {l} IS NULL OR {r} IS NULL THEN null ELSE {} END",
                            same_term(l, r)
                        )
                    })
                }))
            }
            E::Greater(left, right)
            | E::GreaterOrEqual(left, right)
            | E::Less(left, right)
            | E::LessOrEqual(left, right) => {
                let operator = match expr {
                    E::Greater(..) => ">",
                    E::GreaterOrEqual(..) => ">=",
                    E::Less(..) => "<",
                    _ => "<=",
                };
                let (l, r) = (self.operand(left)?, self.operand(right)?);
                Operand::Bool(self.comparison(operator, &l, &r))
            }
            E::In(needle, list) => {
                if list.is_empty() {
                    return Ok(Operand::Bool("false".into()));
                }
                let needle = self.operand(needle)?;
                let items = list
                    .iter()
                    .map(|item| self.operand(item))
                    .collect::<Result<Vec<_>, _>>()?;
                Operand::Bool(self.membership(&needle, &items))
            }
            E::Add(left, right)
            | E::Subtract(left, right)
            | E::Multiply(left, right)
            | E::Divide(left, right) => {
                let operator = match expr {
                    E::Add(..) => '+',
                    E::Subtract(..) => '-',
                    E::Multiply(..) => '*',
                    _ => '/',
                };
                let (l, r) = (self.operand(left)?, self.operand(right)?);
                self.arithmetic(operator, &l, &r)
            }
            E::UnaryPlus(inner) => {
                let inner = self.operand(inner)?;
                self.map_number(&inner, str::to_string)
            }
            E::UnaryMinus(inner) => {
                let inner = self.operand(inner)?;
                self.map_number(&inner, |n| format!("-({n})"))
            }
            E::Exists(pattern) => Operand::Bool(self.exists(pattern)?),
            E::If(condition, yes, no) => {
                let condition = self.condition(condition)?;
                let (yes, no) = (self.term_of(yes)?, self.term_of(no)?);
                Operand::Map(format!(
                    "CASE {condition} WHEN true THEN {yes} WHEN false THEN {no} END"
                ))
            }
            E::Coalesce(choices) if choices.is_empty() => Operand::Error,
            E::Coalesce(choices) => {
                let terms = choices
                    .iter()
                    .map(|choice| self.term_of(choice))
                    .collect::<Result<Vec<_>, _>>()?;
                Operand::Map(format!("coalesce({})", terms.join(", ")))
            }
            E::FunctionCall(function, args) => {
                let args = args
                    .iter()
                    .map(|arg| self.operand(arg))
                    .collect::<Result<Vec<_>, _>>()?;
                self.call(function, &args)?
            }
        })
    }

    fn call(&mut self, function: &Function, args: &[Operand]) -> Result<Operand, MapperError> {
        use Function as F;

        Ok(match (function, args) {
            (F::Str, [arg]) => Operand::Text(self.lexical(arg)),
            (F::Lang, [arg]) => Operand::Text(self.with_term(arg, |_, path| {
                format!(
                    "CASE WHEN {path}.uri IS NOT NULL OR {path}.value IS NULL THEN null \
                     ELSE coalesce(split({path}.language, '--')[0], '') END"
                )
            })),
            (F::LangDir, [arg]) => Operand::Text(self.with_term(arg, |_, path| {
                format!(
                    "CASE WHEN {path}.uri IS NOT NULL OR {path}.value IS NULL THEN null \
                     ELSE coalesce(split({path}.language, '--')[1], '') END"
                )
            })),
            (F::LangMatches, [tag, range]) => {
                let (tag, range) = (self.text(tag), self.text(range));
                Operand::Bool(self.bind(&format!("toLower({tag})"), |context, tag| {
                    context.bind(&format!("toLower({range})"), |_, range| {
                        format!(
                            "CASE WHEN {range} = '*' THEN {tag} <> '' \
                             ELSE ({tag} = {range} OR {tag} STARTS WITH {range} + '-') END"
                        )
                    })
                }))
            }
            (F::Datatype, [arg]) => Operand::Iri {
                value: self.with_term(arg, |_, path| datatype(path)),
                may_be_blank: false,
            },
            (F::Iri, [arg @ Operand::Iri { .. }]) => arg.clone(),
            (F::Iri, [arg]) => Operand::Iri {
                value: self.with_term(arg, |context, path| {
                    let resolved = context.resolve(&format!("{path}.value"));
                    format!(
                        "CASE WHEN {} THEN CASE WHEN {path}.value =~ '{NOT_IRI}' \
                         OR NOT {path}.value =~ '{IRI_PARTS}' THEN null \
                         WHEN {path}.value =~ '{IRI_START}' THEN {path}.value \
                         ELSE {resolved} END \
                         ELSE {} END",
                        has_datatype(path, xsd::STRING),
                        iri_of(path)
                    )
                }),
                may_be_blank: false,
            },
            (F::IsTriple | F::IsIri | F::IsBlank | F::IsLiteral | F::IsNumeric, [arg]) => {
                Operand::Bool(self.with_term(arg, |_, path| {
                    let test = match function {
                        F::IsIri => is_iri(path),
                        F::IsTriple => is_triple(path),
                        F::IsBlank => format!("coalesce({path}.isBlank, false)"),
                        F::IsLiteral => {
                            format!("({path}.uri IS NULL AND {path}.value IS NOT NULL)")
                        }
                        _ => format!("({}) IS NOT NULL", number_of(path)),
                    };
                    format!("CASE WHEN {path} IS NULL THEN null ELSE {test} END")
                }))
            }
            (F::StrLen, [arg]) => Operand::Number {
                value: format!("size({})", self.text(arg)),
                kind: INTEGER,
            },
            (F::UCase | F::LCase, [arg]) => {
                let name = if matches!(function, F::UCase) {
                    "toUpper"
                } else {
                    "toLower"
                };
                self.map_text(arg, |value| format!("{name}({value})"))
            }
            (F::Contains, [text, part]) => self.text_test("CONTAINS", text, part),
            (F::StrStarts, [text, part]) => self.text_test("STARTS WITH", text, part),
            (F::StrEnds, [text, part]) => self.text_test("ENDS WITH", text, part),
            (F::StrBefore | F::StrAfter, [text, part]) => {
                let before = matches!(function, F::StrBefore);
                Operand::Map(self.with_term(text, |context, t| {
                    context.with_term(part, |_, p| {
                        let (whole, found) = if before {
                            ("''".to_string(), format!("split({t}.value, {p}.value)[0]"))
                        } else {
                            (
                                format!("{t}.value"),
                                format!(
                                    "substring({t}.value, size(split({t}.value, {p}.value)[0]) \
                                     + size({p}.value))"
                                ),
                            )
                        };
                        format!(
                            "CASE WHEN NOT ({}) THEN null \
                             WHEN {p}.value = '' THEN {} \
                             WHEN {t}.value CONTAINS {p}.value THEN {} ELSE {} END",
                            Self::compatible_text(t, p),
                            text_like(&whole, t),
                            text_like(&found, t),
                            literal_map("''", xsd::STRING),
                        )
                    })
                }))
            }
            (F::Regex | F::Replace, [.., Operand::Constant(flags)])
                if args.len() == if matches!(function, F::Regex) { 3 } else { 4 }
                    && flags.datatype() != xsd::STRING =>
            {
                Operand::Error
            }
            (F::Regex, [text, pattern, flags @ ..]) => {
                let flags = Self::regex_flags(flags.first())?;
                let text = self.text(text);
                let (pattern, _) = self.regex_pattern(pattern, &flags);
                Operand::Bool(format!("({text} =~ {pattern})"))
            }
            (F::Replace, [text, pattern, replacement, flags @ ..]) => {
                let flags = Self::regex_flags(flags.first())?;
                let (pattern, is_constant) = self.regex_pattern(pattern, &flags);
                // A pattern that matches the empty text is an error, for which this is null.
                let (pattern, is_valid) = if is_constant {
                    let is_valid = format!("NOT ('' =~ {pattern})");
                    (pattern, Some(is_valid))
                } else {
                    (self.replaced_pattern(&pattern), None)
                };
                let if_valid = |replaced: String| match &is_valid {
                    Some(is_valid) => format!("CASE WHEN {is_valid} THEN {replaced} END"),
                    None => replaced,
                };
                if matches!(replacement, Operand::Constant(text) if text.datatype() != xsd::STRING)
                {
                    return Ok(Operand::Error);
                }
                if flags.literal {
                    let replacement = self.simple_text(replacement);
                    return Ok(self.map_text(text, |value| {
                        if_valid(format!(
                            "string.replaceRegEx({value}, {pattern}, {replacement})"
                        ))
                    }));
                }
                if let Operand::Constant(literal) = replacement {
                    let Some(parts) = replacement_parts(literal.value()) else {
                        return Ok(Operand::Error);
                    };
                    let has_group = parts
                        .iter()
                        .any(|part| matches!(part, ReplacementPart::Group(_)));
                    if has_group {
                        let value = self.term(text);
                        return Ok(Operand::Map(self.bind(&value, |context, path| {
                            let replaced = |context: &mut Self, pattern: &str, is_valid: &str| {
                                let value = format!("{path}.value");
                                let replaced = context.replace_groups(&value, pattern, &parts);
                                format!(
                                    "CASE WHEN {} AND {is_valid} THEN {} END",
                                    is_text(path),
                                    text_like(&replaced, path)
                                )
                            };
                            match &is_valid {
                                Some(is_valid) => replaced(context, &pattern, is_valid),
                                None => context.bind(&pattern, |context, pattern| {
                                    replaced(context, pattern, &format!("{pattern} IS NOT NULL"))
                                }),
                            }
                        })));
                    }
                    let plain: String = parts
                        .iter()
                        .map(|part| match part {
                            ReplacementPart::Text(text) => text.as_str(),
                            ReplacementPart::Group(_) => "",
                        })
                        .collect();
                    let plain = escape_cypher_literal(&plain);
                    return Ok(self.map_text(text, |value| {
                        if_valid(format!(
                            "string.replaceRegEx({value}, {pattern}, '{plain}')"
                        ))
                    }));
                }
                let replacement = self.simple_text(replacement);
                let replacement = self.bind(&replacement, |_, text| {
                    format!("CASE WHEN NOT ({text} =~ '[$\\\\\\\\]') THEN {text} END")
                });
                self.map_text(text, |value| {
                    if_valid(format!(
                        "string.replaceRegEx({value}, {pattern}, {replacement})"
                    ))
                })
            }
            (F::SubStr, [text, start, length @ ..]) => {
                let start = self.number(start);
                let length = length.first().map(|length| self.number(length));
                Operand::Map(self.with_term(text, |context, t| {
                    let start = format!("toInteger(floor({start} + 0.5))");
                    context.bind(&start, |context, start| {
                        let from = format!("CASE WHEN {start} < 1 THEN 0 ELSE {start} - 1 END");
                        context.bind(&from, |context, from| {
                            let value = match length {
                                None => format!(
                                    "CASE WHEN {from} IS NOT NULL THEN substring({t}.value, {from}) END"
                                ),
                                Some(length) => context.bind(
                                    &format!(
                                        "{start} - 1 + toInteger(floor({length} + 0.5)) - {from}"
                                    ),
                                    |_, length| {
                                        format!(
                                            "CASE WHEN {length} IS NULL THEN null \
                                             WHEN {length} <= 0 THEN '' \
                                             ELSE substring({t}.value, {from}, {length}) END"
                                        )
                                    },
                                ),
                            };
                            context.bind(&value, |_, value| {
                                format!(
                                    "CASE WHEN {} AND {value} IS NOT NULL THEN {} END",
                                    is_text(t),
                                    text_like(value, t)
                                )
                            })
                        })
                    })
                }))
            }
            (F::Concat, args) => self.concat(args),
            (F::Abs, [arg]) => self.map_number(arg, |n| format!("abs({n})")),
            (F::Ceil, [arg]) => self.map_number(arg, |n| format!("ceil({n})")),
            (F::Floor, [arg]) => self.map_number(arg, |n| format!("floor({n})")),
            // Halves round towards positive infinity.
            (F::Round, [arg]) => self.map_number(arg, |n| {
                format!("CASE WHEN typeOf({n}) = 'Integer' THEN {n} ELSE floor({n} + 0.5) END")
            }),
            (F::BNode, []) => Operand::Map(blank_node("randomUUID()")),
            (F::BNode, [label]) => {
                let label = self.simple_text(label);
                self.blank_label_calls += 1;
                if self.blank_label_calls > MAX_BLANK_LABELS {
                    return Err(unsupported(&format!(
                        "More than {MAX_BLANK_LABELS} calls of BNODE with a label"
                    )));
                }
                self.labelled_blank_node(&label)
            }
            (F::Now, []) => {
                let now = self.now.get_or_insert_with(|| date_time(SystemTime::now()));
                Operand::Constant(Literal::new_typed_literal(now.clone(), xsd::DATE_TIME))
            }
            (F::Rand, []) => Operand::Number {
                value: "rand()".into(),
                kind: DOUBLE,
            },
            (F::Uuid, []) => Operand::Iri {
                value: "('urn:uuid:' + randomUUID())".into(),
                may_be_blank: false,
            },
            (F::StrUuid, []) => Operand::Text("randomUUID()".into()),
            (F::Year | F::Month | F::Day | F::Hours | F::Minutes, [arg]) => {
                let part = |value: &str, start: u8, length: u8| {
                    format!("toInteger(substring({value}, {start}, {length}))")
                };
                Operand::Number {
                    value: self.date_time_part(arg, |value| {
                        // 24:00:00 is the first moment of the next day.
                        let day_ends = format!("substring({value}, 11, 2) = '24'");
                        let month_ends = format!(
                            "(substring({value}, 5, 5) IN ['01-31', '02-29', '03-31', '04-30', \
                             '05-31', '06-30', '07-31', '08-31', '09-30', '10-31', '11-30', \
                             '12-31'] OR substring({value}, 5, 5) = '02-28' \
                             AND NOT {value} =~ '{LEAP_YEAR}')"
                        );
                        match function {
                            F::Year => format!(
                                "{} + CASE WHEN {day_ends} AND substring({value}, 5, 5) = '12-31' \
                                 THEN 1 ELSE 0 END",
                                part(value, 0, 4)
                            ),
                            F::Month => format!(
                                "CASE WHEN {day_ends} AND {month_ends} THEN {month} % 12 + 1 \
                                 ELSE {month} END",
                                month = part(value, 5, 2)
                            ),
                            F::Day => format!(
                                "CASE WHEN NOT {day_ends} THEN {day} WHEN {month_ends} THEN 1 \
                                 ELSE {day} + 1 END",
                                day = part(value, 8, 2)
                            ),
                            F::Hours => format!("{} % 24", part(value, 11, 2)),
                            _ => part(value, 14, 2),
                        }
                    }),
                    kind: INTEGER,
                }
            }
            (F::Seconds, [arg]) => Operand::Number {
                value: self.date_time_part(arg, |value| {
                    format!(
                        "toFloat(string.replaceRegEx(substring({value}, 17), '(Z|[+-].*)$', ''))"
                    )
                }),
                kind: DECIMAL,
            },
            (F::Tz, [arg]) => Operand::Text(self.part_of_time(arg, ANY_TIME, |value| {
                format!(
                    "CASE WHEN {value} ENDS WITH 'Z' THEN 'Z' \
                     WHEN {value} =~ '[+-][0-9][0-9]:[0-9][0-9]$' THEN right({value}, 6) ELSE '' END"
                )
            })),
            (F::Timezone, [arg]) => {
                let value = self.part_of_time(arg, ANY_TIME, |value| {
                    let part = |start: u8| {
                        format!("toInteger(substring({value}, size({value}) - {start}, 2))")
                    };
                    let (hours, minutes) = (part(5), part(2));
                    format!(
                        "CASE WHEN {value} =~ '(Z|[+-]00:00)$' THEN 'PT0S' \
                         WHEN {value} =~ '[+-][0-9][0-9]:[0-9][0-9]$' THEN \
                         CASE WHEN substring({value}, size({value}) - 6, 1) = '-' \
                         THEN '-PT' ELSE 'PT' END + \
                         CASE WHEN {hours} > 0 THEN toString({hours}) + 'H' ELSE '' END + \
                         CASE WHEN {minutes} > 0 THEN toString({minutes}) + 'M' ELSE '' END END"
                    )
                });
                Operand::Map(self.bind(&value, |_, value| {
                    format!(
                        "CASE WHEN {value} IS NOT NULL THEN {} END",
                        literal_map(value, xsd::DAY_TIME_DURATION)
                    )
                }))
            }
            (F::Triple, [subject, predicate, object]) => {
                Operand::Map(self.triple_term(subject, predicate, object))
            }
            (F::Subject, [arg]) => {
                Operand::Map(self.part_of_triple(arg, |context, uri| {
                    context.bind(&format!("split({uri}, ' ')[1]"), |_, text| resource_of(text))
                }))
            }
            (F::Predicate, [arg]) => Operand::Iri {
                value: self.part_of_triple(arg, |context, uri| {
                    context.bind(&format!("split({uri}, ' ')[2]"), |_, text| {
                        format!("substring({text}, 1, size({text}) - 2)")
                    })
                }),
                may_be_blank: false,
            },
            (F::Object, [arg]) => Operand::Map(self.part_of_triple(arg, Self::object_of_triple)),
            (F::HasLang, [arg]) => Operand::Bool(self.with_term(arg, |_, path| {
                format!(
                    "CASE WHEN {path} IS NULL THEN null \
                     ELSE {path}.uri IS NULL AND {path}.language IS NOT NULL END"
                )
            })),
            (F::HasLangDir, [arg]) => Operand::Bool(self.with_term(arg, |_, path| {
                format!(
                    "CASE WHEN {path} IS NULL THEN null \
                     ELSE {path}.uri IS NULL \
                     AND coalesce({path}.language CONTAINS '--', false) END"
                )
            })),
            (F::StrDt, [value, datatype]) => {
                let value = self.simple_text(value);
                let datatype = match datatype {
                    Operand::Iri {
                        value,
                        may_be_blank: false,
                    } => value.clone(),
                    _ => self.with_term(datatype, |_, path| iri_of(path)),
                };
                Operand::Map(self.bind(&value, |context, value| {
                    context.bind(&datatype, |_, datatype| {
                        format!(
                            "CASE WHEN {value} IS NOT NULL AND {datatype} IS NOT NULL \
                             THEN {{value: {value}, datatype: {datatype}, language: null}} END"
                        )
                    })
                }))
            }
            (F::StrLang, [value, language]) => {
                let (value, language) = (self.simple_text(value), self.simple_text(language));
                Operand::Map(self.bind(&value, |context, value| {
                    context.bind(&language, |_, language| {
                        format!(
                            "CASE WHEN {value} IS NOT NULL AND {language} =~ '{LANGUAGE_PATTERN}' \
                             THEN {{value: {value}, datatype: '{}', \
                             language: toLower({language})}} END",
                            rdf::LANG_STRING.as_str()
                        )
                    })
                }))
            }
            (F::StrLangDir, [value, language, direction]) => {
                let [value, language, direction] =
                    [value, language, direction].map(|text| self.simple_text(text));
                Operand::Map(self.bind(&value, |context, value| {
                    context.bind(&language, |context, language| {
                        context.bind(&direction, |_, direction| {
                            format!(
                                "CASE WHEN {value} IS NOT NULL \
                                 AND {language} =~ '{LANGUAGE_PATTERN}' \
                                 AND {direction} IN ['ltr', 'rtl'] \
                                 THEN {{value: {value}, datatype: '{}', \
                                 language: toLower({language}) + '--' + {direction}}} END",
                                rdf::DIR_LANG_STRING.as_str()
                            )
                        })
                    })
                }))
            }
            (F::Custom(name), [arg]) => {
                if let Some(function) = name.as_str().strip_prefix(TEXT_OF_CALL) {
                    Operand::Text(self.text_of_call(function, arg))
                } else if let Some((index, function)) = name
                    .as_str()
                    .strip_prefix(VALUE_OF_CALL)
                    .and_then(|call| call.split_once(' '))
                {
                    let text = self.text_of_call(function, arg);
                    let [position, step] = ["position", "step"]
                        .map(|name| format!("`rdf:{}`", self.next_var(name)));
                    Operand::Text(self.bind(&text, |_, text| {
                        TextLookup::value_of(&TextLookup::name(index), text, &position, &step)
                    }))
                } else {
                    self.cast(name.as_ref(), arg)?
                }
            }
            _ => return Err(unsupported(&format!("The SPARQL function {function}"))),
        })
    }

    /// Whether the second string argument can be used with the first.
    fn compatible_text(text: &str, part: &str) -> String {
        format!(
            "coalesce({} AND {} AND ({part}.language IS NULL \
             OR {part}.language = {text}.language), false)",
            is_text(text),
            is_text(part)
        )
    }

    fn text_test(&mut self, operator: &str, text: &Operand, part: &Operand) -> Operand {
        if part.class() == Class::Text {
            let (text, part) = (self.text(text), self.text(part));
            return Operand::Bool(format!("({text} {operator} {part})"));
        }
        Operand::Bool(self.with_term(text, |context, t| {
            context.with_term(part, |_, p| {
                format!(
                    "CASE WHEN {} THEN {t}.value {operator} {p}.value END",
                    Self::compatible_text(t, p)
                )
            })
        }))
    }

    /// Apply a function that keeps the language of its string argument.
    fn map_text(&mut self, operand: &Operand, function: impl Fn(&str) -> String) -> Operand {
        if operand.class() == Class::Text {
            return Operand::Text(function(&self.text(operand)));
        }
        Operand::Map(self.with_term(operand, |context, path| {
            let result = format!(
                "CASE WHEN {} THEN {} END",
                is_text(path),
                function(&format!("{path}.value"))
            );
            context.bind(&result, |_, result| {
                format!(
                    "CASE WHEN {result} IS NOT NULL THEN {} END",
                    text_like(result, path)
                )
            })
        }))
    }

    fn concat(&mut self, args: &[Operand]) -> Operand {
        if args.is_empty() {
            return Operand::Text("''".into());
        }
        if args.iter().all(|arg| arg.class() == Class::Text) {
            let parts: Vec<_> = args.iter().map(|arg| self.text(arg)).collect();
            return Operand::Text(format!("({})", parts.join(" + ")));
        }
        let terms: Vec<_> = args.iter().map(|arg| self.term(arg)).collect();
        Operand::Map(self.bind(&format!("[{}]", terms.join(", ")), |context, terms| {
            let language = format!(
                "CASE WHEN all(t IN {terms} WHERE coalesce(t.language = {terms}[0].language, false)) \
                 THEN {terms}[0].language END"
            );
            context.bind(&language, |_, language| {
                format!(
                    "CASE WHEN all(t IN {terms} WHERE coalesce({}, false)) THEN \
                     {{value: reduce(joined = '', t IN {terms} | joined + t.value), \
                     datatype: CASE WHEN {language} IS NULL THEN '{}' ELSE {terms}[0].datatype END, \
                     language: {language}}} END",
                    is_text("t"),
                    xsd::STRING.as_str(),
                )
            })
        }))
    }

    /// The IRI that a relative reference stands for, as RFC 3986 section 5.2 defines, or
    /// null without `BASE`.
    fn resolve(&mut self, reference: &str) -> String {
        let Some(base) = self.base.as_ref() else {
            return "null".into();
        };
        let quote = |text: &str| format!("'{}'", escape_cypher_literal(text));
        let end = |text: &str, stop: &[char]| text.find(stop).unwrap_or(text.len());
        let scheme = end(base, &[':']) + 1;
        let authority = if base[scheme..].starts_with("//") {
            scheme + 2 + end(&base[scheme + 2..], &['/', '?', '#'])
        } else {
            scheme
        };
        let path = authority + end(&base[authority..], &['?', '#']);
        let query = path + end(&base[path..], &['#']);
        let directory = match base[authority..path].rfind('/') {
            Some(slash) => base[authority..=authority + slash].to_string(),
            None if authority > scheme => "/".into(),
            None => String::new(),
        };
        let [scheme, before_path, before_query, before_fragment] =
            [scheme, authority, path, query].map(|end| quote(&base[..end]));
        let directory = quote(&directory);
        // A reference can have an authority of its own, which is not part of the path.
        let own_authority = format!(
            "CASE WHEN {reference} STARTS WITH '//' \
             THEN '//' + split(split(split({reference}, '/')[2], '?')[0], '#')[0] ELSE '' END"
        );
        let path = format!(
            "string.replaceRegEx(string.replaceRegEx({reference}, '^//[^/?#]*', ''), '[?#].*$', '')"
        );
        let rest = format!("string.replaceRegEx({reference}, '^[^?#]*', '')");
        let joined = format!(
            "CASE WHEN {reference} STARTS WITH '/' THEN {path} ELSE {directory} + {path} END"
        );
        let path = self.bind(&joined, |context, path| {
            // Take out `.` and `..`, which keep the slash before them at the end. The slash
            // after a first segment that `..` takes out also stays.
            let parts = format!(
                "reduce(kept = [], part IN split({path}, '/') | CASE part WHEN '.' THEN kept \
                 WHEN '..' THEN CASE size(kept) WHEN 0 THEN kept WHEN 1 THEN [''] ELSE kept[0..-1] END \
                 ELSE kept + [part] END)"
            );
            let clean = context.bind(&parts, |_, parts| {
                format!(
                    "string.join({parts}, '/') + \
                     CASE WHEN size({parts}) > 0 AND {path} =~ '(^|/)[.][.]?$' THEN '/' ELSE '' END"
                )
            });
            format!("CASE WHEN {path} =~ '(^|/)[.][.]?(/|$)' THEN {clean} ELSE {path} END")
        });
        format!(
            "CASE WHEN {reference} = '' THEN {before_fragment} \
             WHEN {reference} STARTS WITH '//' THEN {scheme} + {own_authority} + {path} + {rest} \
             WHEN {reference} STARTS WITH '#' THEN {before_fragment} + {reference} \
             WHEN {reference} STARTS WITH '?' THEN {before_query} + {reference} \
             ELSE {before_path} + {path} + {rest} END"
        )
    }

    /// The value of an `xsd:string`, or null.
    fn simple_text(&mut self, operand: &Operand) -> String {
        if operand.class() == Class::Text {
            return self.text(operand);
        }
        self.with_term(operand, |_, path| {
            format!(
                "CASE WHEN {} THEN {path}.value END",
                has_datatype(path, xsd::STRING)
            )
        })
    }

    /// The text that a hash function or `ENCODE_FOR_URI` gets. Only the latter has a value for a text
    /// with a language.
    fn text_of_call(&mut self, function: &str, operand: &Operand) -> String {
        if function == Function::EncodeForUri.to_string() {
            self.text(operand)
        } else {
            self.simple_text(operand)
        }
    }

    /// Read a part of a valid `xsd:dateTime` with a year of four digits.
    fn date_time_part(&mut self, operand: &Operand, part: impl Fn(&str) -> String) -> String {
        self.part_of_time(operand, TIME_PATTERN, part)
    }

    /// Read a part of an `xsd:dateTime` that matches a pattern.
    fn part_of_time(
        &mut self,
        operand: &Operand,
        pattern: &str,
        part: impl Fn(&str) -> String,
    ) -> String {
        self.with_term(operand, |_, path| {
            format!(
                "CASE WHEN {} AND {path}.value =~ '{pattern}' THEN {} END",
                has_datatype(path, xsd::DATE_TIME),
                part(&format!("{path}.value"))
            )
        })
    }

    fn regex_flags(flags: Option<&Operand>) -> Result<RegexFlags, MapperError> {
        let flags = match flags {
            None => "",
            Some(Operand::Constant(literal))
                if literal.value().chars().all(|flag| "imsxq".contains(flag)) =>
            {
                literal.value()
            }
            Some(_) => {
                return Err(unsupported(
                    "A regular expression flag other than a constant i, m, s, x or q",
                ))
            }
        };
        // With `q`, only `i` has an effect.
        let literal = flags.contains('q');
        let options: String = flags
            .chars()
            .filter(|flag| if literal { *flag == 'i' } else { true })
            .collect();
        Ok(RegexFlags { literal, options })
    }

    /// The pattern of `REGEX` or `REPLACE` with its flags, and whether it is a literal.
    fn regex_pattern(&mut self, pattern: &Operand, flags: &RegexFlags) -> (String, bool) {
        match pattern {
            Operand::Constant(literal) if literal.datatype() == xsd::STRING => {
                (flags.apply_to_constant(literal.value()), true)
            }
            _ => (flags.apply(&self.simple_text(pattern)), false),
        }
    }

    /// The pattern of `REPLACE`, or null if it matches the empty text, which is an error.
    fn replaced_pattern(&mut self, pattern: &str) -> String {
        self.bind(pattern, |_, pattern| {
            format!("CASE WHEN NOT ('' =~ {pattern}) THEN {pattern} END")
        })
    }

    /// Replace each match of a pattern with text that has captured groups.
    fn replace_groups(&mut self, value: &str, pattern: &str, parts: &[ReplacementPart]) -> String {
        let matches = format!("string.matchRegEx({value}, {pattern})");
        self.bind(&matches, |context, matches| {
            // The text between the matches is what remains around a mark in their place.
            // The mark is a number between two characters, the first such number that the text
            // does not have. So the mark is short, and it cannot be found in the text. A random
            // mark would keep the query from being repeated for paths.
            let used = format!(
                "list.sort(list.dedup([part IN split({value}, '\u{f8fe}') \
                 WHERE part =~ '^[0-9]{{1,9}}\u{f8ff}' | \
                 toInteger(split(part, '\u{f8ff}')[0])]))"
            );
            let mark = context.bind(&used, |_, used| {
                format!(
                    "'\u{f8fe}' + toString([i IN range(0, size({used})) \
                     WHERE coalesce({used}[i], -1) <> i][0]) + '\u{f8ff}'"
                )
            });
            let replaced = context.bind(&mark, |context, mark| {
                let between =
                    format!("split(string.replaceRegEx({value}, {pattern}, {mark}), {mark})");
                context.bind(&between, |_, between| {
                    let parts: Vec<_> = parts
                        .iter()
                        .map(|part| match part {
                            ReplacementPart::Text(text) => {
                                format!("'{}'", escape_cypher_literal(text))
                            }
                            ReplacementPart::Group(digits) => {
                                captured_group(&format!("{matches}[i]"), digits)
                            }
                        })
                        .collect();
                    format!(
                        "string.join([i IN range(0, size({matches})) | {between}[i] + \
                         CASE WHEN i < size({matches}) THEN {} ELSE '' END], '')",
                        parts.join(" + ")
                    )
                })
            });
            format!("CASE WHEN size({matches}) = 0 THEN {value} ELSE {replaced} END")
        })
    }

    /// `BNODE` with a label: the same node for the same label in one solution.
    fn labelled_blank_node(&mut self, label: &str) -> Operand {
        let [text, id, labels] =
            ["label", "blank", "labels"].map(|name| format!("`rdf:{}`", self.next_var(name)));
        self.hoisted.push(format!("WITH *, {label} AS {text}"));
        let pair = format!("[[{text}, {id}]]");
        let (new_id, all) = match self.bindings.blank_labels.take() {
            None => ("randomUUID()".to_string(), pair),
            Some(earlier) => (
                format!(
                    "coalesce([known IN {earlier} WHERE known[0] = {text} | known[1]][0], \
                     randomUUID())"
                ),
                format!("{earlier} + {pair}"),
            ),
        };
        self.hoisted.push(format!("WITH *, {new_id} AS {id}"));
        self.hoisted.push(format!("WITH *, {all} AS {labels}"));
        self.bindings.blank_labels = Some(labels);
        Operand::Map(format!(
            "CASE WHEN {text} IS NOT NULL THEN {} END",
            blank_node(&id)
        ))
    }

    /// The text of `xsd:string(?x)`: that of an IRI, or the canonical form of a value.
    fn string_of(&mut self, path: &str) -> String {
        let value = format!("{path}.value");
        // The digits of a decimal can exceed what a number holds, so change only the text.
        let digits = format!(
            "string.replaceRegEx(CASE WHEN {value} CONTAINS '.' \
             THEN string.replaceRegEx({value}, '[.]?0*$', '') ELSE {value} END, '^[+-]?0*', '')"
        );
        let exact = self.bind(&digits, |_, digits| {
            format!(
                "CASE WHEN {digits} = '' THEN '0' ELSE \
                 CASE WHEN {value} STARTS WITH '-' THEN '-' ELSE '' END + \
                 CASE WHEN {digits} STARTS WITH '.' THEN '0' ELSE '' END + {digits} END"
            )
        });
        let float = self.bind(&format!("toFloat({value})"), |context, number| {
            let plain = context.bind(&format!("toString({number})"), |context, text| {
                context.plain_decimal(text)
            });
            let digits = format!(
                "string.replaceRegEx(string.replaceRegEx(toString(abs({number})), '[.]', ''), \
                 '0*$', '')"
            );
            // `toString` uses an exponent only from 1.0E15.
            let scientific = context.bind(&digits, |_, digits| {
                format!(
                    "CASE WHEN {number} < 0 THEN '-' ELSE '' END + left({digits}, 1) + '.' + \
                     CASE WHEN size({digits}) = 1 THEN '0' ELSE substring({digits}, 1) END + \
                     'E' + toString(size(split(toString(abs({number})), '.')[0]) - 1)"
                )
            });
            format!(
                "CASE WHEN {value} = 'NaN' THEN 'NaN' \
                 WHEN abs({number}) > 1.7976931348623157e308 THEN \
                 CASE WHEN {number} < 0 THEN '-INF' ELSE 'INF' END \
                 WHEN {number} = 0 THEN \
                 CASE WHEN {value} STARTS WITH '-' THEN '-0' ELSE '0' END \
                 WHEN abs({number}) >= 0.000001 AND abs({number}) < 1000000 THEN {plain} \
                 WHEN toString({number}) CONTAINS 'E' THEN toString({number}) \
                 ELSE {scientific} END"
            )
        });
        format!(
            "CASE WHEN {path}.uri IS NOT NULL THEN \
             {} \
             WHEN {} THEN CASE WHEN ({}) IS NOT NULL THEN \
             CASE WHEN {path}.datatype IN {} THEN {float} ELSE {exact} END END \
             WHEN {} THEN toString({}) ELSE {value} END",
            iri_of(path),
            is_number(path),
            number_of(path),
            datatype_list(&[xsd::FLOAT, xsd::DOUBLE]),
            has_datatype(path, xsd::BOOLEAN),
            boolean_of(path),
        )
    }

    /// The text of a triple term, or null if the terms cannot be one.
    fn triple_term(&mut self, subject: &Operand, predicate: &Operand, object: &Operand) -> String {
        let subject = self.with_term(subject, |_, path| {
            format!(
                "CASE WHEN {path}.uri IS NOT NULL AND NOT {} THEN {} END",
                is_triple(path),
                resource_text(&format!("{path}.uri"))
            )
        });
        let predicate =
            self.with_term(predicate, |_, path| format!("'<' + {} + '>'", iri_of(path)));
        let object = self.with_term(object, |_, path| {
            format!(
                "CASE WHEN {} THEN {path}.uri WHEN {path}.uri IS NOT NULL THEN {} \
                 ELSE '\"' + {path}.value + '\"' + CASE WHEN {path}.language IS NOT NULL \
                 THEN '@' + toLower({path}.language) ELSE '^^<' + {path}.datatype + '>' END END",
                is_triple(path),
                resource_text(&format!("{path}.uri")),
            )
        });
        let text = format!("'<<( ' + {subject} + ' ' + {predicate} + ' ' + {object} + ' )>>'");
        self.bind(&text, |_, text| {
            format!("CASE WHEN {text} IS NOT NULL THEN {{uri: {text}, isBlank: false}} END")
        })
    }

    /// Something from the text of a triple term, or null for other terms
    fn part_of_triple(
        &mut self,
        term: &Operand,
        part: impl FnOnce(&mut Self, &str) -> String,
    ) -> String {
        self.with_term(term, |context, path| {
            let part = part(context, &format!("{path}.uri"));
            format!("CASE WHEN {} THEN {part} END", is_triple(path))
        })
    }

    /// The object in the text of a triple term. It is the only part that can have spaces.
    fn object_of_triple(&mut self, uri: &str) -> String {
        let start = format!("(6 + size(split({uri}, ' ')[1]) + size(split({uri}, ' ')[2]))");
        let object = format!("substring({uri}, {start}, size({uri}) - 4 - {start})");
        self.bind(&object, |context, text| {
            // Nothing after the value of a literal has quotes.
            let kind = format!("split({text}, '\"')[size(split({text}, '\"')) - 1]");
            let literal = context.bind(&kind, |_, kind| {
                format!(
                    "{{value: substring({text}, 1, size({text}) - size({kind}) - 2), \
                     datatype: CASE WHEN {kind} STARTS WITH '@' THEN {} \
                     ELSE substring({kind}, 3, size({kind}) - 4) END, \
                     language: CASE WHEN {kind} STARTS WITH '@' THEN substring({kind}, 1) END}}",
                    datatype_of_tag(kind)
                )
            });
            format!(
                "CASE WHEN {text} STARTS WITH '<<(' THEN {{uri: {text}, isBlank: false}} \
                 WHEN {text} STARTS WITH '\"' THEN {literal} ELSE {} END",
                resource_of(text)
            )
        })
    }

    /// Use the innermost object of a triple term, and before it a list with all other parts from the
    /// outside to the inside. Must only be evaluated for triple terms.
    ///
    /// Only objects can be triple terms, so two of them are equal if the lists and the innermost
    /// objects are. The list also sorts as `ORDER BY` requires: it has the number 8 for each triple
    /// term, which comes after the numbers for other terms in [`Self::simple_order_key`], then the
    /// subject with blank nodes before IRIs, and the predicate.
    fn with_innermost(
        &mut self,
        path: &str,
        body: impl FnOnce(&mut Self, &str, &str) -> String,
    ) -> String {
        let uri = format!("{path}.uri");
        // The value of a literal is the only part that can have quotes or other spaces.
        let parts =
            format!("[part IN split(split({uri}, '\"')[0], ' ') WHERE NOT part IN ['', ')>>']]");
        let split = self.bind(&parts, |context, parts| {
            let key = |parts: &str| {
                format!(
                    "[part IN {parts} | CASE WHEN part = '<<(' THEN 8 \
                     WHEN part STARTS WITH '_:' THEN '1' + part \
                     ELSE '2' + substring(part, 1, size(part) - 2) END]"
                )
            };
            format!(
                "CASE WHEN {uri} CONTAINS '\"' THEN {{outer: {}, term: {}}} \
                 ELSE {{outer: {}, term: {}}} END",
                key(parts),
                context.literal_of_triple(&uri),
                key(&format!("{parts}[0..size({parts}) - 1]")),
                resource_of(&format!("{parts}[size({parts}) - 1]")),
            )
        });
        self.bind(&split, |context, split| {
            body(context, &format!("{split}.outer"), &format!("{split}.term"))
        })
    }

    /// The literal in the text of a triple term, also if it is in an inner one
    fn literal_of_triple(&mut self, uri: &str) -> String {
        let start = format!("size(split({uri}, '\"')[0])");
        // Nothing after the value of a literal has quotes.
        let end = format!("split({uri}, '\"')[size(split({uri}, '\"')) - 1]");
        self.bind(&start, |context, start| {
            context.bind(&end, |_, end| {
                format!(
                    "{{value: substring({uri}, {start} + 1, size({uri}) - {start} - size({end}) - 2), \
                     datatype: CASE WHEN {end} STARTS WITH '@' THEN {} \
                     ELSE split(substring({end}, 3), '>')[0] END, \
                     language: CASE WHEN {end} STARTS WITH '@' \
                     THEN split(substring({end}, 1), ' ')[0] END}}",
                    datatype_of_tag(end)
                )
            })
        })
    }

    /// The constructor functions of the XSD datatypes, such as `xsd:integer(?x)`.
    fn cast(&mut self, name: NamedNodeRef<'_>, arg: &Operand) -> Result<Operand, MapperError> {
        if name == xsd::STRING {
            return Ok(Operand::Text(match arg {
                Operand::Text(_) | Operand::Iri { .. } | Operand::Error => self.lexical(arg),
                _ => self.with_term(arg, Self::string_of),
            }));
        }
        let number = |context: &mut Self, pattern: &str, convert: &str| {
            if let (Operand::Text(text), "toFloat") = (arg, convert) {
                return context.bind(text, |_, text| {
                    format!("CASE WHEN {text} =~ '{pattern}' THEN toFloat({text}) END")
                });
            }
            context.with_term(arg, |context, path| {
                let source = format!(
                    "CASE WHEN {} THEN {} WHEN {} THEN CASE {} WHEN true THEN 1 WHEN false THEN 0 END \
                     WHEN {} AND {path}.value =~ '{pattern}' THEN toFloat({path}.value) END",
                    is_number(path),
                    number_of(path),
                    has_datatype(path, xsd::BOOLEAN),
                    boolean_of(path),
                    has_datatype(path, xsd::STRING),
                );
                if convert == "toInteger" {
                    // Keep 64-bit integers exact by reading them from the text.
                    format!(
                        "CASE WHEN {} AND {path}.value =~ '{pattern}' \
                         THEN toInteger({path}.value) ELSE {} END",
                        has_datatype(path, xsd::STRING),
                        // Other numbers that are not a 64-bit integer have no exact result.
                        context.bind(&source, |_, n| format!(
                            "CASE WHEN typeOf({n}) = 'Integer' THEN {n} \
                             WHEN {n} >= -9223372036854775808.0 AND {n} < 9223372036854775808.0 \
                             THEN toInteger(CASE WHEN {n} < 0 THEN ceil({n}) ELSE {n} END) END"
                        ))
                    )
                } else {
                    format!("toFloat({source})")
                }
            })
        };
        let (value, kind) = if name == xsd::INTEGER {
            (number(self, INTEGER_PATTERN, "toInteger"), INTEGER)
        } else if name == xsd::DECIMAL {
            (number(self, DECIMAL_PATTERN, "toFloat"), DECIMAL)
        } else if name == xsd::DOUBLE || name == xsd::FLOAT {
            let kind = if name == xsd::DOUBLE { DOUBLE } else { FLOAT };
            (number(self, DOUBLE_PATTERN, "toFloat"), kind)
        } else if name == xsd::BOOLEAN {
            return Ok(Operand::Bool(self.with_term(arg, |context, path| {
                let number =
                    context.bind(&number_of(path), |_, n| format!("({n} <> 0 AND {n} = {n})"));
                format!(
                    "CASE WHEN {} THEN {number} \
                     WHEN {} THEN CASE \
                     WHEN {path}.value IN ['true', '1'] THEN true \
                     WHEN {path}.value IN ['false', '0'] THEN false END END",
                    is_number(path),
                    has_datatype_in(path, &[xsd::BOOLEAN, xsd::STRING]),
                )
            })));
        } else if name == xsd::DATE_TIME {
            return Ok(Operand::Map(self.with_term(arg, |_, path| {
                format!(
                    "CASE WHEN {} AND {path}.value =~ '{ANY_TIME}' THEN {} END",
                    has_datatype_in(path, &[xsd::DATE_TIME, xsd::STRING]),
                    literal_map(&format!("{path}.value"), xsd::DATE_TIME)
                )
            })));
        } else {
            return Err(unsupported(&format!("The function {name}")));
        };
        Ok(Operand::Number { value, kind })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn datatypes_are_patterns() {
        let test = |datatypes: &[NamedNodeRef<'static>]| has_datatype_in("x", datatypes);
        let numbers = "=~ '^http://www[.]w3[.]org/2001/XMLSchema#(float|double)$'";
        assert!(test(&[xsd::FLOAT, xsd::DOUBLE]).ends_with(numbers));
        // Not all have the same start.
        let text = "=~ '^(http://www[.]w3[.]org/2001/XMLSchema#string|\
                    http://www[.]w3[.]org/1999/02/22-rdf-syntax-ns#langString)$'";
        assert!(test(&[xsd::STRING, rdf::LANG_STRING]).ends_with(text));
    }

    #[test]
    fn constant_times_have_seconds() {
        let seconds =
            |text: &str, datatype| constant_seconds(&Literal::new_typed_literal(text, datatype));
        let start = seconds("1970-01-01", xsd::DATE).unwrap();
        for (text, expected) in [
            ("1970-01-01T00:00:01.5", Some(1.5)),
            ("1970-01-01T02:00:00+01:30", Some(1800.0)),
            ("1969-12-31T24:00:00-14:00", Some(50400.0)),
            ("2008-02-29T00:00:00Z", Some(1_204_243_200.0)),
            ("1970-01-01T00:00:59.999999999999999999Z", Some(60.0)),
            ("1970-01-01T00:00:60", None),
            (&format!("1970-01-01T24:00:00.{}1", "0".repeat(324)), None),
            ("1970-01-01T24:00:00.000", Some(86400.0)),
            ("2007-02-29T00:00:00Z", None),
            ("1970-01-01T00:00:00+14:01", None),
            ("1970-01-01T00:00:00Z1", None),
            ("1970-01-01T00:00:1", None),
            ("1970-01-01T00:00:00.é", None),
            ("1970-01-01T00:00:00+é0:00", None),
            ("1970-01-0é", None),
            ("", None),
        ] {
            let result = seconds(text, xsd::DATE_TIME).map(|seconds| seconds - start);
            assert_eq!(result, expected, "{text}");
        }
        assert_eq!(seconds("1970-01-01+é", xsd::DATE), None);
    }

    #[test]
    fn times_are_utc_dates() {
        for (seconds, expected) in [
            (0, "1970-01-01T00:00:00.250Z"),
            (951_782_399, "2000-02-28T23:59:59.250Z"),
            (951_782_400, "2000-02-29T00:00:00.250Z"),
            (951_868_800, "2000-03-01T00:00:00.250Z"),
            (1_735_689_599, "2024-12-31T23:59:59.250Z"),
            (4_107_542_400, "2100-03-01T00:00:00.250Z"),
        ] {
            let time = UNIX_EPOCH + Duration::from_millis(seconds * 1000 + 250);
            assert_eq!(date_time(time), expected);
        }
    }

    #[test]
    fn replacements_have_text_and_groups() {
        use ReplacementPart::{Group, Text};
        let text = |text: &str| Text(text.into());
        let group = |digits: &str| Group(digits.into());
        for (replacement, expected) in [
            ("", vec![]),
            ("a", vec![text("a")]),
            (r"\$1\\", vec![text(r"$1\")]),
            ("$1$23b", vec![group("1"), group("23"), text("b")]),
        ] {
            assert_eq!(replacement_parts(replacement), Some(expected));
        }
        for invalid in ["$", "$a", r"\n", r"a\"] {
            assert_eq!(replacement_parts(invalid), None, "{invalid}");
        }
    }
}
