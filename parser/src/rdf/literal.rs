//! RDF Literal implementation
//!
//! Literals represent values in RDF (strings, numbers, dates, etc.)
//! with optional datatype IRI and language tag.

use std::fmt;

use super::Iri;
use crate::ParserError;

/// Well-known XSD datatype IRIs
pub mod xsd {
    use super::Iri;

    /// XSD namespace
    pub const NAMESPACE: &str = "http://www.w3.org/2001/XMLSchema#";

    /// Create an XSD datatype IRI
    #[must_use]
    pub fn datatype(local_name: &str) -> Iri {
        Iri::new_unchecked(format!("{NAMESPACE}{local_name}"))
    }

    /// xsd:string
    #[must_use]
    pub fn string() -> Iri {
        datatype("string")
    }

    /// xsd:boolean
    #[must_use]
    pub fn boolean() -> Iri {
        datatype("boolean")
    }

    /// xsd:integer
    #[must_use]
    pub fn integer() -> Iri {
        datatype("integer")
    }

    /// xsd:decimal
    #[must_use]
    pub fn decimal() -> Iri {
        datatype("decimal")
    }

    /// xsd:double
    #[must_use]
    pub fn double() -> Iri {
        datatype("double")
    }

    /// xsd:float
    #[must_use]
    pub fn float() -> Iri {
        datatype("float")
    }

    /// xsd:date
    #[must_use]
    pub fn date() -> Iri {
        datatype("date")
    }

    /// xsd:dateTime
    #[must_use]
    pub fn date_time() -> Iri {
        datatype("dateTime")
    }

    /// xsd:time
    #[must_use]
    pub fn time() -> Iri {
        datatype("time")
    }

    /// xsd:anyURI
    #[must_use]
    pub fn any_uri() -> Iri {
        datatype("anyURI")
    }
}

/// RDF langString datatype
pub const RDF_LANG_STRING: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString";

/// The datatype of texts with a language and a base direction
pub const RDF_DIR_LANG_STRING: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#dirLangString";

/// The datatype of a text with this language tag, which can have a base direction
#[must_use]
pub fn language_datatype(tag: &str) -> &'static str {
    match split_language_tag(tag) {
        (_, Some(_)) => RDF_DIR_LANG_STRING,
        (_, None) => RDF_LANG_STRING,
    }
}

/// An RDF Literal value
///
/// A literal has a lexical value, an optional datatype, and an optional language tag.
/// If a language tag is present, the datatype is implicitly rdf:langString, or rdf:dirLangString
/// if the text also has a base direction.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Literal {
    /// The lexical value
    value: String,
    /// The datatype IRI (defaults to xsd:string if not specified)
    datatype: Option<Iri>,
    /// The language tag with the base direction, as Turtle writes them (e.g., "en-US", "ar--rtl")
    language: Option<String>,
}

/// Split a tag such as `ar--rtl` in the language and the base direction. No language has `--`.
#[must_use]
pub fn split_language_tag(tag: &str) -> (&str, Option<&str>) {
    tag.split_once("--")
        .map_or((tag, None), |(language, direction)| {
            (language, Some(direction))
        })
}

/// The language of a parsed literal with its base direction, for [`Literal::with_language`].
#[must_use]
pub fn language_tag_of(literal: oxrdf::LiteralRef<'_>) -> Option<String> {
    let language = literal.language()?;
    Some(match literal.direction() {
        Some(direction) => format!("{language}--{direction}"),
        None => language.into(),
    })
}

impl Literal {
    /// Create a new plain literal (xsd:string)
    pub fn new(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            datatype: None,
            language: None,
        }
    }

    /// Create a typed literal
    pub fn with_datatype(value: impl Into<String>, datatype: Iri) -> Self {
        Self {
            value: value.into(),
            datatype: Some(datatype),
            language: None,
        }
    }

    /// Create a language-tagged literal. The tag can end with a base direction, as in `ar--rtl`.
    pub fn with_language(
        value: impl Into<String>,
        language: impl Into<String>,
    ) -> Result<Self, ParserError> {
        let language = language.into();
        let (tag, direction) = split_language_tag(&language);
        Self::validate_language_tag(tag)?;
        if !matches!(direction, None | Some("ltr" | "rtl")) {
            return Err(ParserError::InvalidInput(
                "The base direction of a text must be ltr or rtl".into(),
            ));
        }
        Ok(Self {
            value: value.into(),
            datatype: None,
            language: Some(language),
        })
    }

    /// Validate a language tag (basic BCP 47 validation)
    fn validate_language_tag(tag: &str) -> Result<(), ParserError> {
        if tag.is_empty() {
            return Err(ParserError::InvalidInput(
                "Language tag cannot be empty".into(),
            ));
        }

        // Basic validation: alphanumeric and hyphens, starts with letter
        let first = tag.chars().next().unwrap();
        if !first.is_ascii_alphabetic() {
            return Err(ParserError::InvalidInput(
                "Language tag must start with a letter".into(),
            ));
        }

        for ch in tag.chars() {
            if !ch.is_ascii_alphanumeric() && ch != '-' {
                return Err(ParserError::InvalidInput(format!(
                    "Invalid character in language tag: {ch}"
                )));
            }
        }

        Ok(())
    }

    /// Get the lexical value
    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }

    /// Get the datatype IRI
    ///
    /// Returns xsd:string for plain literals, and rdf:langString or rdf:dirLangString for
    /// language-tagged literals
    pub fn datatype(&self) -> Iri {
        match &self.language {
            Some(tag) => Iri::new_unchecked(language_datatype(tag)),
            None => self.datatype.clone().unwrap_or_else(xsd::string),
        }
    }

    /// Get the explicit datatype if one was set
    #[must_use]
    pub const fn explicit_datatype(&self) -> Option<&Iri> {
        self.datatype.as_ref()
    }

    /// Get the language tag without the base direction, if present
    #[must_use]
    pub fn language(&self) -> Option<&str> {
        self.language
            .as_deref()
            .map(|tag| split_language_tag(tag).0)
    }

    /// Get the base direction, `ltr` or `rtl`, if present
    #[must_use]
    pub fn direction(&self) -> Option<&str> {
        self.language
            .as_deref()
            .and_then(|tag| split_language_tag(tag).1)
    }

    /// Get the language tag with the base direction, as Turtle and graphs have it: `ar--rtl`
    #[must_use]
    pub fn language_tag(&self) -> Option<&str> {
        self.language.as_deref()
    }

    /// Check if this is a plain literal (no explicit datatype or language)
    #[must_use]
    pub const fn is_plain(&self) -> bool {
        self.datatype.is_none() && self.language.is_none()
    }

    /// Check if this is a language-tagged literal
    #[must_use]
    pub const fn is_language_tagged(&self) -> bool {
        self.language.is_some()
    }

    /// Try to parse the value as a boolean
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self.value.as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        }
    }

    /// Try to parse the value as an integer
    #[must_use]
    pub fn as_integer(&self) -> Option<i64> {
        self.value.parse().ok()
    }

    /// Try to parse the value as a float
    #[must_use]
    pub fn as_float(&self) -> Option<f64> {
        self.value.parse().ok()
    }

    /// Try to parse the value as a date in ISO 8601 format (YYYY-MM-DD)
    ///
    /// Returns `Some(self.value.as_str())` if it's a valid ISO 8601 date format,
    /// or `None` if the value is not a valid date.
    ///
    /// This validates the basic ISO 8601 format with 4-digit years (0000-9999).
    /// Extended year representations are not supported.
    #[must_use]
    pub fn as_date(&self) -> Option<&str> {
        let s = self.value.as_str();

        // Basic format check: YYYY-MM-DD (10 characters)
        if s.len() != 10 {
            return None;
        }

        let bytes = s.as_bytes();
        // Check format: YYYY-MM-DD (year must be 4 digits)
        if bytes[4] != b'-' || bytes[7] != b'-' {
            return None;
        }

        // Verify year portion is exactly 4 digits
        if !bytes[0..4].iter().all(u8::is_ascii_digit) {
            return None;
        }

        // Parse year, month, day
        let year = s[0..4].parse::<i32>().ok()?;
        let month = s[5..7].parse::<u32>().ok()?;
        let day = s[8..10].parse::<u32>().ok()?;

        // Basic validation
        // Year 0 does not exist in the Gregorian calendar (starts at year 1 CE)
        if year < 1 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return None;
        }

        // More precise day validation based on month
        let max_day = match month {
            2 => {
                // Leap year check
                if (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0) {
                    29
                } else {
                    28
                }
            }
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };

        if day > max_day {
            return None;
        }

        Some(s)
    }
}

impl fmt::Display for Literal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Escape the value for N-Triples format
        let escaped = self
            .value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t");

        write!(f, "\"{escaped}\"")?;

        if let Some(ref lang) = self.language {
            write!(f, "@{lang}")
        } else if let Some(ref dt) = self.datatype {
            write!(f, "^^{dt}")
        } else {
            Ok(())
        }
    }
}

/// Convenience constructors for common literal types
impl Literal {
    /// Create a boolean literal
    #[must_use]
    pub fn boolean(value: bool) -> Self {
        Self::with_datatype(if value { "true" } else { "false" }, xsd::boolean())
    }

    /// Create an integer literal
    #[must_use]
    pub fn integer(value: i64) -> Self {
        Self::with_datatype(value.to_string(), xsd::integer())
    }

    /// Create a decimal literal
    #[must_use]
    pub fn decimal(value: f64) -> Self {
        Self::with_datatype(value.to_string(), xsd::decimal())
    }

    /// Create a double literal
    #[must_use]
    pub fn double(value: f64) -> Self {
        Self::with_datatype(value.to_string(), xsd::double())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn test_plain_literal() {
        let lit = Literal::new("hello");
        assert_eq!(lit.value(), "hello");
        assert!(lit.is_plain());
        assert!(!lit.is_language_tagged());
    }

    #[test]
    fn test_typed_literal() {
        let lit = Literal::with_datatype("42", xsd::integer());
        assert_eq!(lit.value(), "42");
        assert_eq!(lit.as_integer(), Some(42));
        assert!(!lit.is_plain());
    }

    #[test]
    fn test_language_tagged_literal() {
        let lit = Literal::with_language("hello", "en").unwrap();
        assert_eq!(lit.value(), "hello");
        assert_eq!(lit.language(), Some("en"));
        assert!(lit.is_language_tagged());
        assert_eq!(lit.datatype().as_str(), RDF_LANG_STRING);
    }

    #[test]
    fn test_boolean_literal() {
        let lit = Literal::boolean(true);
        assert_eq!(lit.as_bool(), Some(true));
        assert_eq!(
            format!("{}", lit),
            "\"true\"^^<http://www.w3.org/2001/XMLSchema#boolean>"
        );
    }

    #[test]
    fn test_literal_display() {
        let plain = Literal::new("test");
        assert_eq!(format!("{}", plain), "\"test\"");

        let lang = Literal::with_language("bonjour", "fr").unwrap();
        assert_eq!(format!("{}", lang), "\"bonjour\"@fr");

        let typed = Literal::integer(42);
        assert_eq!(
            format!("{}", typed),
            "\"42\"^^<http://www.w3.org/2001/XMLSchema#integer>"
        );
    }

    #[test]
    fn test_literal_escaping() {
        let lit = Literal::new("line1\nline2\ttab\"quote");
        assert_eq!(format!("{}", lit), "\"line1\\nline2\\ttab\\\"quote\"");
    }

    #[test]
    fn test_base_direction() {
        let text = Literal::with_language("x", "ar-EG--rtl").unwrap();
        assert_eq!(text.language(), Some("ar-EG"));
        assert_eq!(text.direction(), Some("rtl"));
        assert_eq!(text.language_tag(), Some("ar-EG--rtl"));
        assert_eq!(text.datatype().as_str(), RDF_DIR_LANG_STRING);
        assert_eq!(text.to_string(), "\"x\"@ar-EG--rtl");
        for tag in ["en--", "en--LTR", "en--up", "--ltr", "en--ltr--rtl"] {
            assert!(Literal::with_language("x", tag).is_err(), "{tag}");
        }
    }

    #[test]
    fn test_invalid_language_tag() {
        assert!(Literal::with_language("test", "").is_err());
        assert!(Literal::with_language("test", "123").is_err());
        assert!(Literal::with_language("test", "en US").is_err());
    }

    #[test]
    fn test_as_date_valid() {
        let lit = Literal::with_datatype("1995-10-01", xsd::date());
        assert_eq!(lit.as_date(), Some("1995-10-01"));

        let lit2 = Literal::with_datatype("2024-02-29", xsd::date()); // leap year
        assert_eq!(lit2.as_date(), Some("2024-02-29"));

        let lit3 = Literal::with_datatype("2000-12-31", xsd::date());
        assert_eq!(lit3.as_date(), Some("2000-12-31"));
    }

    #[test]
    fn test_as_date_invalid() {
        // Wrong format
        let lit = Literal::with_datatype("10-01-1995", xsd::date());
        assert_eq!(lit.as_date(), None);

        // Invalid month
        let lit2 = Literal::with_datatype("1995-13-01", xsd::date());
        assert_eq!(lit2.as_date(), None);

        // Invalid day
        let lit3 = Literal::with_datatype("1995-02-30", xsd::date());
        assert_eq!(lit3.as_date(), None);

        // Non-leap year February 29
        let lit4 = Literal::with_datatype("1995-02-29", xsd::date());
        assert_eq!(lit4.as_date(), None);

        // Invalid format (too short)
        let lit5 = Literal::with_datatype("1995-1-1", xsd::date());
        assert_eq!(lit5.as_date(), None);

        // Not a date at all
        let lit6 = Literal::new("hello");
        assert_eq!(lit6.as_date(), None);

        // Negative year (extended format not supported)
        let lit7 = Literal::with_datatype("-123-01-01", xsd::date());
        assert_eq!(lit7.as_date(), None);

        // Year 0000 is invalid (Gregorian calendar starts at year 1)
        let lit8 = Literal::with_datatype("0000-01-01", xsd::date());
        assert_eq!(lit8.as_date(), None);
    }
}
