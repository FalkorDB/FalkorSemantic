//! RDF.NAMESPACES Command Implementation
//!
//! Manages namespace prefix mappings for RDF data.
//! Supports LIST, ADD, and REMOVE subcommands.

use valkey_module::{raw, Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

/// Redis key prefix for storing namespace mappings
const NAMESPACE_KEY_PREFIX: &str = "rdf:ns:";

/// Subcommands for RDF.NAMESPACES
#[derive(Debug, Clone, Copy, PartialEq)]
enum Subcommand {
    List,
    Add,
    Remove,
}

impl Subcommand {
    fn from_str(s: &str) -> Option<Self> {
        match s.to_uppercase().as_str() {
            "LIST" => Some(Self::List),
            "ADD" => Some(Self::Add),
            "REMOVE" | "DELETE" | "DEL" => Some(Self::Remove),
            _ => None,
        }
    }
}

/// Validate a namespace prefix
///
/// Prefixes must:
/// - Be non-empty
/// - Start with a letter or underscore
/// - Contain only letters, digits, underscores, and hyphens
fn validate_prefix(prefix: &str) -> Result<(), String> {
    if prefix.is_empty() {
        return Err("Prefix cannot be empty".into());
    }

    let first_char = prefix.chars().next().unwrap();
    if !first_char.is_alphabetic() && first_char != '_' {
        return Err("Prefix must start with a letter or underscore".into());
    }

    for ch in prefix.chars() {
        if !ch.is_alphanumeric() && ch != '_' && ch != '-' {
            return Err(format!(
                "Prefix contains invalid character: '{ch}'. Only letters, digits, underscores, and hyphens are allowed"
            ));
        }
    }

    Ok(())
}

/// Validate a namespace URI
///
/// URIs must:
/// - Be non-empty
/// - Contain a scheme (have a colon)
/// - Not contain spaces or control characters
/// - Typically end with # or / (warning if not)
fn validate_uri(uri: &str) -> Result<(), String> {
    if uri.is_empty() {
        return Err("URI cannot be empty".into());
    }

    if !uri.contains(':') {
        return Err("URI must contain a scheme (no ':' found)".into());
    }

    for ch in uri.chars() {
        if ch.is_control() || ch == ' ' {
            return Err(format!("URI contains invalid character: {ch:?}"));
        }
    }

    // Warn but don't fail if URI doesn't end with # or /
    // This is just a convention, not a requirement
    if !uri.ends_with('#') && !uri.ends_with('/') {
        log::warn!(
            "Namespace URI '{uri}' does not end with '#' or '/'. This may cause issues with IRI resolution."
        );
    }

    Ok(())
}

/// Get the Redis key for a namespace prefix
fn namespace_key(graph_key: &str, prefix: &str) -> String {
    format!("{NAMESPACE_KEY_PREFIX}{graph_key}:{prefix}")
}

/// List all namespace prefixes for a graph
fn list_namespaces(ctx: &Context, graph_key: &str) -> ValkeyResult {
    let prefix = namespace_key(graph_key, "");

    // Use SCAN to find namespace keys (non-blocking, production-safe)
    let keys = super::utils::scan_keys(ctx, &prefix)?;

    let mut namespaces: Vec<ValkeyValue> = Vec::new();
    let prefix_offset = prefix.len();

    for key_str in keys {
        // Extract prefix from key
        if key_str.len() > prefix_offset {
            let prefix = &key_str[prefix_offset..];

            // Get the URI value
            let uri_result = super::utils::call(ctx, "GET", &[key_str.as_str()])?;

            if let ValkeyValue::SimpleString(uri) | ValkeyValue::BulkString(uri) = uri_result {
                namespaces.push(ValkeyValue::Array(vec![
                    ValkeyValue::SimpleString(prefix.to_string()),
                    ValkeyValue::SimpleString(uri),
                ]));
            }
        }
    }

    Ok(ValkeyValue::Array(namespaces))
}

/// Add a namespace prefix mapping
fn add_namespace(ctx: &Context, graph_key: &str, prefix: &str, uri: &str) -> ValkeyResult {
    // Validate inputs
    validate_prefix(prefix).map_err(|e| ValkeyError::String(format!("Invalid prefix: {e}")))?;
    validate_uri(uri).map_err(|e| ValkeyError::String(format!("Invalid URI: {e}")))?;

    let key = namespace_key(graph_key, prefix);

    // Store the mapping
    super::utils::call(ctx, "SET", &[&key, uri])?;

    log::debug!("Added namespace: {prefix} -> {uri} (graph: {graph_key})");

    Ok(ValkeyValue::SimpleStringStatic("OK"))
}

/// Remove a namespace prefix mapping
fn remove_namespace(ctx: &Context, graph_key: &str, prefix: &str) -> ValkeyResult {
    let key = namespace_key(graph_key, prefix);

    // Check if the key exists
    let exists_result = super::utils::call(ctx, "EXISTS", &[&key])?;
    let exists = match exists_result {
        ValkeyValue::Integer(n) => n > 0,
        _ => false,
    };

    if !exists {
        return Err(ValkeyError::String(format!(
            "Namespace prefix '{prefix}' not found in graph '{graph_key}'"
        )));
    }

    // Delete the mapping
    super::utils::call(ctx, "DEL", &[&key])?;

    log::debug!("Removed namespace: {prefix} (graph: {graph_key})");

    Ok(ValkeyValue::SimpleStringStatic("OK"))
}

/// RDF.NAMESPACES command handler
///
/// Syntax:
/// - RDF.NAMESPACES <`graph_key`> LIST
/// - RDF.NAMESPACES <`graph_key`> ADD <prefix> <uri>
/// - RDF.NAMESPACES <`graph_key`> REMOVE <prefix>
///
/// Arguments:
/// - `graph_key`: The `FalkorDB` graph name
/// - LIST: List all registered namespace prefixes
/// - ADD: Add a new namespace prefix mapping
/// - REMOVE: Remove an existing namespace prefix mapping
///
/// Returns:
/// - LIST: Array of [prefix, uri] pairs
/// - ADD: "OK" on success
/// - REMOVE: "OK" on success
pub fn rdf_namespaces(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    // Minimum args: command, graph_key, subcommand
    if args.len() < 3 {
        return Err(ValkeyError::WrongArity);
    }

    let graph_key = args[1]
        .try_as_str()
        .map_err(|_| ValkeyError::String("Invalid graph key".into()))?;

    let subcommand_str = args[2]
        .try_as_str()
        .map_err(|_| ValkeyError::String("Invalid subcommand".into()))?;

    let subcommand = Subcommand::from_str(subcommand_str).ok_or_else(|| {
        ValkeyError::String(format!(
            "Unknown subcommand '{subcommand_str}'. Use: LIST, ADD, REMOVE"
        ))
    })?;

    if ctx.is_keys_position_request() {
        let flags = match subcommand {
            Subcommand::List => raw::REDISMODULE_CMD_KEY_RO | raw::REDISMODULE_CMD_KEY_ACCESS,
            Subcommand::Add => raw::REDISMODULE_CMD_KEY_RW | raw::REDISMODULE_CMD_KEY_UPDATE,
            Subcommand::Remove => raw::REDISMODULE_CMD_KEY_RW | raw::REDISMODULE_CMD_KEY_DELETE,
        };
        super::utils::key_at_pos(ctx, 1, flags);
        return Ok(ValkeyValue::NoReply);
    }

    match subcommand {
        Subcommand::List => {
            if args.len() != 3 {
                return Err(ValkeyError::String(
                    "Usage: RDF.NAMESPACES <graph_key> LIST".into(),
                ));
            }
            list_namespaces(ctx, graph_key)
        }
        Subcommand::Add => {
            if args.len() != 5 {
                return Err(ValkeyError::String(
                    "Usage: RDF.NAMESPACES <graph_key> ADD <prefix> <uri>".into(),
                ));
            }
            let prefix = args[3]
                .try_as_str()
                .map_err(|_| ValkeyError::String("Invalid prefix".into()))?;
            let uri = args[4]
                .try_as_str()
                .map_err(|_| ValkeyError::String("Invalid URI".into()))?;
            add_namespace(ctx, graph_key, prefix, uri)
        }
        Subcommand::Remove => {
            if args.len() != 4 {
                return Err(ValkeyError::String(
                    "Usage: RDF.NAMESPACES <graph_key> REMOVE <prefix>".into(),
                ));
            }
            let prefix = args[3]
                .try_as_str()
                .map_err(|_| ValkeyError::String("Invalid prefix".into()))?;
            remove_namespace(ctx, graph_key, prefix)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_subcommand_parsing() {
        assert_eq!(Subcommand::from_str("LIST"), Some(Subcommand::List));
        assert_eq!(Subcommand::from_str("list"), Some(Subcommand::List));
        assert_eq!(Subcommand::from_str("ADD"), Some(Subcommand::Add));
        assert_eq!(Subcommand::from_str("add"), Some(Subcommand::Add));
        assert_eq!(Subcommand::from_str("REMOVE"), Some(Subcommand::Remove));
        assert_eq!(Subcommand::from_str("DELETE"), Some(Subcommand::Remove));
        assert_eq!(Subcommand::from_str("DEL"), Some(Subcommand::Remove));
        assert_eq!(Subcommand::from_str("UNKNOWN"), None);
    }

    #[test]
    fn test_validate_prefix_valid() {
        assert!(validate_prefix("rdf").is_ok());
        assert!(validate_prefix("rdfs").is_ok());
        assert!(validate_prefix("ex").is_ok());
        assert!(validate_prefix("my_prefix").is_ok());
        assert!(validate_prefix("my-prefix").is_ok());
        assert!(validate_prefix("_private").is_ok());
        assert!(validate_prefix("prefix123").is_ok());
    }

    #[test]
    fn test_validate_prefix_invalid() {
        assert!(validate_prefix("").is_err());
        assert!(validate_prefix("123prefix").is_err());
        assert!(validate_prefix("-prefix").is_err());
        assert!(validate_prefix("pre fix").is_err());
        assert!(validate_prefix("pre:fix").is_err());
    }

    #[test]
    fn test_validate_uri_valid() {
        assert!(validate_uri("http://example.org/").is_ok());
        assert!(validate_uri("http://www.w3.org/1999/02/22-rdf-syntax-ns#").is_ok());
        assert!(validate_uri("https://example.com/ontology#").is_ok());
        assert!(validate_uri("urn:isbn:0451450523").is_ok());
    }

    #[test]
    fn test_validate_uri_invalid() {
        assert!(validate_uri("").is_err());
        assert!(validate_uri("no-scheme").is_err());
        assert!(validate_uri("http://example.org/with space").is_err());
    }

    #[test]
    fn test_namespace_key() {
        assert_eq!(namespace_key("mygraph", "rdf"), "rdf:ns:mygraph:rdf");
        assert_eq!(namespace_key("test", "ex"), "rdf:ns:test:ex");
    }

    #[test]
    fn test_namespace_pattern() {
        assert_eq!(namespace_pattern("mygraph"), "rdf:ns:mygraph:*");
    }
}
