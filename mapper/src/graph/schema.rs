//! Graph Schema Definitions
//!
//! Defines the node and edge schemas for mapping RDF to `FalkorDB` graphs.

use serde::{Deserialize, Serialize};

/// Node types in the graph
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NodeType {
    /// A resource node (represents an IRI or blank node subject/object)
    Resource,
    /// A literal value node
    Literal,
}

/// A property value that can be stored on a node
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PropertyValue {
    /// The property value
    pub value: String,
    /// The datatype IRI
    pub datatype: String,
    /// The language tag (if any)
    pub language: Option<String>,
}

impl PropertyValue {
    /// Create a new property value
    #[must_use]
    pub const fn new(value: String, datatype: String, language: Option<String>) -> Self {
        Self {
            value,
            datatype,
            language,
        }
    }
}

/// Schema for a resource node (URI or blank node)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceNode {
    /// The node's unique identifier (IRI string or blank node label)
    pub uri: String,
    /// Whether this is a blank node
    pub is_blank: bool,
    /// Labels assigned to this node (from rdf:type)
    pub labels: Vec<String>,
    /// Properties on this node (literal values keyed by predicate local name)
    pub properties: std::collections::HashMap<String, Vec<PropertyValue>>,
}

impl ResourceNode {
    /// Create a new resource node from an IRI
    #[must_use]
    pub fn from_iri(uri: String) -> Self {
        Self {
            uri,
            is_blank: false,
            labels: Vec::new(),
            properties: std::collections::HashMap::new(),
        }
    }

    /// Create a new blank node
    #[must_use]
    pub fn blank(label: String) -> Self {
        Self {
            uri: label,
            is_blank: true,
            labels: Vec::new(),
            properties: std::collections::HashMap::new(),
        }
    }

    /// Add a label to this node
    pub fn add_label(&mut self, label: String) {
        if !self.labels.contains(&label) {
            self.labels.push(label);
        }
    }

    /// Add a property to this node
    pub fn add_property(&mut self, key: String, value: PropertyValue) {
        self.properties.entry(key).or_default().push(value);
    }

    /// Get the primary label for Cypher (first label or "Resource")
    #[must_use]
    pub fn primary_label(&self) -> &str {
        self.labels
            .first()
            .map_or("Resource", std::string::String::as_str)
    }
}

/// Schema for a literal value node
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiteralNode {
    /// The literal value
    pub value: String,
    /// The datatype IRI
    pub datatype: String,
    /// The language tag (if any)
    pub language: Option<String>,
}

impl LiteralNode {
    /// Create a new literal node
    #[must_use]
    pub const fn new(value: String, datatype: String, language: Option<String>) -> Self {
        Self {
            value,
            datatype,
            language,
        }
    }
}

/// Schema for an edge (predicate)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edge {
    /// The predicate IRI
    pub predicate: String,
    /// The predicate local name (for edge type)
    pub local_name: String,
    /// The graph this edge belongs to (for named graphs)
    pub graph: Option<String>,
}

impl Edge {
    /// Create a new edge
    #[must_use]
    pub const fn new(predicate: String, local_name: String) -> Self {
        Self {
            predicate,
            local_name,
            graph: None,
        }
    }

    /// Create a new edge in a named graph
    #[must_use]
    pub const fn in_graph(predicate: String, local_name: String, graph: String) -> Self {
        Self {
            predicate,
            local_name,
            graph: Some(graph),
        }
    }

    /// Get the edge type for Cypher (local name or sanitized predicate)
    #[must_use]
    pub fn edge_type(&self) -> String {
        sanitize_identifier(&self.local_name)
    }
}

/// A complete graph element (for building the graph)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum GraphElement {
    /// A resource node
    Resource(ResourceNode),
    /// A literal node
    Literal(LiteralNode),
    /// An edge between two nodes
    Edge {
        /// Source node URI
        from: String,
        /// Target node URI (or literal identifier)
        to: String,
        /// Edge data
        edge: Edge,
        /// Whether the target is a literal
        to_is_literal: bool,
    },
}

/// Well-known RDF predicates
pub mod rdf_predicates {
    /// rdf:type predicate
    pub const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
    /// rdf:first predicate (used in RDF collections)
    pub const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
    /// rdf:rest predicate (used in RDF collections)
    pub const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
    /// rdf:nil IRI (used to terminate RDF collections)
    pub const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";
}

/// Escape a string for safe use in Cypher queries.
///
/// This function escapes all characters that could be used for Cypher injection
/// attacks or cause parsing errors.
///
/// # Escaped characters:
/// - Backslash (`\`) → `\\`
/// - Single quote (`'`) → `\'`
/// - Double quote (`"`) → `\"`
/// - Newline → `\n`
/// - Carriage return → `\r`
/// - Tab → `\t`
/// - Null byte → (removed)
/// - Other control characters (0x00-0x1F, 0x7F) → removed
///
/// # Example
/// ```
/// use falkorsemantic_mapper::graph::escape_cypher_string;
/// assert_eq!(escape_cypher_string("it's"), "it\\'s");
/// assert_eq!(escape_cypher_string("line\nbreak"), "line\\nbreak");
/// ```
#[must_use]
pub fn escape_cypher_string(s: &str) -> String {
    escape_cypher_string_impl(s, false)
}

/// Escape RDF lexical data for a quoted Cypher string without dropping control characters.
#[must_use]
pub fn escape_cypher_literal(s: &str) -> String {
    escape_cypher_string_impl(s, true)
}

/// Match a literal node by lexical value, effective datatype, and language.
#[must_use]
pub fn literal_match_condition(
    var: &str,
    value: &str,
    language: Option<&str>,
    datatype: Option<&str>,
) -> String {
    use falkorsemantic_parser::rdf::{language_datatype, xsd};

    let string_datatype = xsd::string();
    let datatype = datatype
        .or_else(|| language.map(language_datatype))
        .unwrap_or(string_datatype.as_str());
    let language = language.map_or_else(
        || format!("{var}.language IS NULL"),
        |lang| {
            format!(
                "toLower({var}.language) = '{}'",
                escape_cypher_string(&lang.to_ascii_lowercase())
            )
        },
    );
    format!(
        "{var}:Literal AND {var}.value = '{}' AND {var}.datatype = '{}' AND {language}",
        escape_cypher_literal(value),
        escape_cypher_string(datatype),
    )
}

fn escape_cypher_string_impl(s: &str, preserve_controls: bool) -> String {
    use std::fmt::Write;

    let mut result = String::with_capacity(s.len() + 16);
    for ch in s.chars() {
        match ch {
            '\\' => result.push_str("\\\\"),
            '\'' => result.push_str("\\'"),
            '"' => result.push_str("\\\""),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            c if preserve_controls && c.is_control() => {
                write!(result, "\\u{:04x}", u32::from(c)).unwrap()
            }
            c if c.is_control() => {}
            c => result.push(c),
        }
    }
    result
}

/// Escape a string and wrap it in backticks for use as a Cypher identifier (label, type).
///
/// This is safer than using raw identifiers for user-provided data.
///
/// # Example
/// ```
/// use falkorsemantic_mapper::graph::escape_cypher_identifier;
/// assert_eq!(escape_cypher_identifier("My Label"), "`My Label`");
/// ```
#[must_use]
pub fn escape_cypher_identifier(s: &str) -> String {
    // Backticks in identifiers are escaped by doubling them
    let escaped = s.replace('`', "``");
    format!("`{escaped}`")
}

/// The property with the key of a literal, or of a node whose `uri` is too long for an index.
pub const NODE_KEY: &str = "__FalkorSemanticKey";

/// The longest label, relationship type or property name that `FalkorDB` accepts, in bytes.
const MAX_NAME_BYTES: usize = 512;

/// `FalkorDB` does not find longer strings with an index.
pub const MAX_INDEXED_BYTES: usize = 4096;

/// The key that identifies a literal. The language is compared without case, and can end with a base
/// direction, as in `ar--rtl`.
///
/// Graphs store it, so it must not change.
#[must_use]
pub fn literal_key(value: &str, datatype: &str, language: Option<&str>) -> String {
    let language = language.unwrap_or_default().to_ascii_lowercase();
    let (language, direction) = falkorsemantic_parser::rdf::split_language_tag(&language);
    hash_parts(&[value, datatype, language, direction.unwrap_or_default()])
}

/// The key of a node with this `uri`, if an index cannot find the `uri` itself.
///
/// Graphs store it, so it must not change.
#[must_use]
pub fn uri_key(uri: &str) -> Option<String> {
    (uri.len() > MAX_INDEXED_BYTES).then(|| hash_parts(&[uri]))
}

/// The first 160 bits of the SHA-256 hash of the texts and their lengths, as hexadecimal digits
fn hash_parts(parts: &[&str]) -> String {
    use std::fmt::Write;

    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    let mut key = String::with_capacity(40);
    for byte in &hasher.finalize()[..20] {
        write!(key, "{byte:02x}").unwrap();
    }
    key
}

/// Node properties the mapper owns, which RDF statements must never overwrite.
pub fn is_reserved_property(property: &str) -> bool {
    matches!(property, "uri" | "isBlank") || property.starts_with("__FalkorSemantic")
}

/// Sanitize a string for use as a Cypher identifier
///
/// Replaces invalid characters with underscores and ensures it starts with a letter. A name that is
/// too long for `FalkorDB` ends with a hash instead. Graphs contain these names, so they must stay
/// the same. Different texts can have the same name.
#[must_use]
pub fn sanitize_identifier(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();

    // Ensure first character is a letter
    if let Some(&first) = chars.peek() {
        if !first.is_ascii_alphabetic() && first != '_' {
            result.push('_');
        }
    }

    for ch in chars {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            result.push(ch);
        } else {
            result.push('_');
        }
    }

    if result.is_empty() {
        result.push_str("_unnamed");
    }

    if result.len() > MAX_NAME_BYTES {
        let hash = format!("_{:016x}", fnv1a(s.as_bytes()));
        result.truncate(MAX_NAME_BYTES - hash.len());
        result.push_str(&hash);
    }

    result
}

/// The 64-bit FNV-1a hash. Unlike the hashes of the standard library, it never changes.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn keys_never_change() {
        const STRING: &str = "http://www.w3.org/2001/XMLSchema#string";
        const LANG_STRING: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString";
        const DIR_LANG_STRING: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#dirLangString";

        // Graphs store these. A change needs a migration of all graphs.
        for (value, datatype, language, key) in [
            ("", STRING, None, "dac838b87e1ff336f0f4df93ccafb88b00ff4e8b"),
            (
                "a",
                STRING,
                None,
                "6735948a2b34110b013839f96d3caf2e03043d71",
            ),
            (
                "a",
                LANG_STRING,
                Some("EN"),
                "8a345fcd0580c00e4567c8d37556d8c206de2235",
            ),
            (
                "a",
                LANG_STRING,
                Some("en"),
                "8a345fcd0580c00e4567c8d37556d8c206de2235",
            ),
            (
                "a",
                DIR_LANG_STRING,
                Some("en--ltr"),
                "48ed723a7c4095808a6feeb07785eaa598e3600d",
            ),
        ] {
            assert_eq!(literal_key(value, datatype, language), key);
        }
        // The parts cannot flow into each other.
        assert_ne!(literal_key("ab", "c", None), literal_key("a", "bc", None));

        assert_eq!(uri_key(&"x".repeat(4096)), None);
        assert_eq!(
            uri_key(&"x".repeat(4097)).as_deref(),
            Some("d2929e46b4b2f5eef6ab3022802471647ac98fba")
        );
        // The limit is in bytes.
        assert!(uri_key(&"é".repeat(2049)).is_some());
    }

    #[test]
    fn test_resource_node() {
        let mut node = ResourceNode::from_iri("http://example.org/Person/1".to_string());
        assert!(!node.is_blank);
        assert_eq!(node.primary_label(), "Resource");

        node.add_label("Person".to_string());
        assert_eq!(node.primary_label(), "Person");
    }

    #[test]
    fn test_blank_node() {
        let node = ResourceNode::blank("b0".to_string());
        assert!(node.is_blank);
    }

    #[test]
    fn test_edge() {
        let edge = Edge::new("http://example.org/knows".to_string(), "knows".to_string());
        assert_eq!(edge.edge_type(), "knows");
    }

    #[test]
    fn test_sanitize_identifier() {
        assert_eq!(sanitize_identifier("Person"), "Person");
        assert_eq!(sanitize_identifier("has-name"), "has_name");
        assert_eq!(sanitize_identifier("123abc"), "_123abc");
        assert_eq!(sanitize_identifier("hello world"), "hello_world");
    }

    #[test]
    fn long_identifiers_end_with_a_hash() {
        // Values of the reference implementation
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"foobar"), 0x8594_4171_f739_67e8);

        let longest = "n".repeat(MAX_NAME_BYTES);
        assert_eq!(sanitize_identifier(&longest), longest);
        let names = ["n", "m", "-", "é"].map(|end| sanitize_identifier(&format!("{longest}{end}")));
        for (index, name) in names.iter().enumerate() {
            assert_eq!(name.len(), MAX_NAME_BYTES);
            assert!(name.starts_with(&longest[..MAX_NAME_BYTES - 17]));
            assert_eq!(&sanitize_identifier(name), name);
            assert!(!names[..index].contains(name));
        }
        // The first character adds one.
        assert_eq!(
            sanitize_identifier(&"1".repeat(MAX_NAME_BYTES)).len(),
            MAX_NAME_BYTES
        );
    }

    #[test]
    fn test_escape_cypher_string_basic() {
        assert_eq!(escape_cypher_string("hello"), "hello");
        assert_eq!(escape_cypher_string("it's"), "it\\'s");
        assert_eq!(escape_cypher_string("say \"hi\""), "say \\\"hi\\\"");
    }

    #[test]
    fn test_escape_cypher_string_whitespace() {
        assert_eq!(escape_cypher_string("line\nbreak"), "line\\nbreak");
        assert_eq!(escape_cypher_string("with\ttab"), "with\\ttab");
        assert_eq!(escape_cypher_string("with\rreturn"), "with\\rreturn");
    }

    #[test]
    fn test_escape_cypher_string_backslash() {
        assert_eq!(escape_cypher_string("path\\to\\file"), "path\\\\to\\\\file");
        assert_eq!(escape_cypher_string("\\' injection"), "\\\\\\' injection");
    }

    #[test]
    fn test_escape_cypher_string_null_byte() {
        assert_eq!(escape_cypher_string("before\0after"), "beforeafter");
    }

    #[test]
    fn test_escape_cypher_string_control_chars() {
        // Control characters should be removed
        assert_eq!(escape_cypher_string("test\x01\x02\x03"), "test");
        assert_eq!(escape_cypher_string("\x7fDEL"), "DEL");
    }

    #[test]
    fn test_escape_cypher_literal_preserves_controls_and_escape_text() {
        assert_eq!(
            escape_cypher_literal("a\x08\x0c\0\x7fb"),
            "a\\u0008\\u000c\\u0000\\u007fb"
        );
        assert_eq!(escape_cypher_literal(r"\u0008'"), r"\\u0008\'");
    }

    #[test]
    fn test_escape_cypher_string_unicode() {
        // Unicode should be preserved
        assert_eq!(escape_cypher_string("日本語"), "日本語");
        assert_eq!(escape_cypher_string("emoji 🎉"), "emoji 🎉");
    }

    #[test]
    fn test_escape_cypher_identifier() {
        assert_eq!(escape_cypher_identifier("Person"), "`Person`");
        assert_eq!(escape_cypher_identifier("My Label"), "`My Label`");
        assert_eq!(escape_cypher_identifier("has`tick"), "`has``tick`");
    }
}
