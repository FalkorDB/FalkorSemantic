//! RDF.DELETE Command Implementation
//!
//! Deletes RDF triples matching a pattern from a `FalkorDB` graph.
//!
//! Syntax:
//!   RDF.DELETE <`graph_key`> <subject> <predicate> <object> [GRAPH <`named_graph`>] [ORPHANS]
//!
//! Where subject, predicate, and object can be:
//!   - A full URI: <http://example.org/resource>
//!   - A prefixed name: foaf:Person (if namespace registered)
//!   - A literal (for objects): "value" or "value"@lang or "value"^^<datatype>
//!   - A wildcard: * (matches anything)
//!
//! Options:
//!   - GRAPH <`named_graph>`: Scope deletion to a specific named graph
//!   - ORPHANS: Remove safe, disconnected endpoints of deleted relationships

use std::{collections::BTreeSet, fmt::Write};

use falkorsemantic_mapper::graph::{
    escape_cypher_identifier, escape_cypher_literal, sanitize_identifier,
};
use falkorsemantic_parser::rdf::{xsd, RDF_LANG_STRING};
use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

/// Redis key for tracking RDF graphs
const RDF_GRAPHS_SET: &str = "rdf:graphs";

/// A triple pattern component that can be either a specific value or a wildcard
#[derive(Debug, Clone, PartialEq)]
enum PatternComponent {
    /// Matches any value
    Wildcard,
    /// Matches a specific IRI
    Iri(String),
    /// Namespaced spelling that may need to be expanded.
    PrefixedName(String),
    /// Matches a specific literal value
    Literal {
        value: String,
        language: Option<String>,
        datatype: Option<String>,
    },
    /// Matches a blank node
    BlankNode(String),
}

impl PatternComponent {
    /// Parse a pattern component from a string
    fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();

        // Wildcard
        if s == "*" {
            return Ok(Self::Wildcard);
        }

        // Full IRI: <...>
        if s.starts_with('<') && s.ends_with('>') {
            let iri = &s[1..s.len() - 1];
            if iri.is_empty() {
                return Err("Empty IRI".into());
            }
            return Ok(Self::Iri(iri.to_string()));
        }

        // Blank node: _:...
        if let Some(label) = s.strip_prefix("_:") {
            if label.is_empty() {
                return Err("Empty blank node label".into());
            }
            return Ok(Self::BlankNode(format!("_:{label}")));
        }

        // Literal with language tag: "value"@lang
        if let Some(quoted) = s.strip_prefix('"') {
            // Find the closing quote, handling escaped quotes
            let mut quote_end = None;
            let mut chars = quoted.char_indices();
            while let Some((i, c)) = chars.next() {
                if c == '\\' {
                    // Skip the next character (escaped)
                    chars.next();
                } else if c == '"' {
                    quote_end = Some(i);
                    break;
                }
            }

            if let Some(end_pos) = quote_end {
                let value = decode_literal(&quoted[..end_pos])?;
                let rest = &quoted[end_pos + 1..];

                if let Some(lang) = rest.strip_prefix('@') {
                    return Ok(Self::Literal {
                        value,
                        language: Some(lang.to_string()),
                        datatype: None,
                    });
                } else if let Some(dtype_str) = rest.strip_prefix("^^") {
                    // Datatype: "value"^^<type>
                    if dtype_str.starts_with('<') && dtype_str.ends_with('>') {
                        let datatype = dtype_str[1..dtype_str.len() - 1].to_string();
                        return Ok(Self::Literal {
                            value,
                            language: None,
                            datatype: Some(datatype),
                        });
                    }
                    return Err(format!("Invalid datatype format: {dtype_str}"));
                } else if rest.is_empty() {
                    return Ok(Self::Literal {
                        value,
                        language: None,
                        datatype: None,
                    });
                }
            }
            return Err(format!("Invalid literal format: {s}"));
        }

        fn decode_literal(value: &str) -> Result<String, String> {
            let mut decoded = String::with_capacity(value.len());
            let mut chars = value.chars();
            while let Some(c) = chars.next() {
                if c != '\\' {
                    decoded.push(c);
                    continue;
                }
                decoded.push(match chars.next() {
                    Some('t') => '\t',
                    Some('b') => '\x08',
                    Some('n') => '\n',
                    Some('r') => '\r',
                    Some('f') => '\x0c',
                    Some(c @ ('"' | '\'' | '\\')) => c,
                    Some(c @ ('u' | 'U')) => {
                        let mut code = 0;
                        for _ in 0..if c == 'u' { 4 } else { 8 } {
                            let digit = chars
                                .next()
                                .and_then(|c| c.to_digit(16))
                                .ok_or("Invalid Unicode escape in RDF literal")?;
                            code = (code << 4) | digit;
                        }
                        char::from_u32(code).ok_or("Invalid Unicode scalar in RDF literal")?
                    }
                    _ => return Err("Invalid escape in RDF literal".into()),
                });
            }
            Ok(decoded)
        }

        if let Some((_, local)) = s.split_once(':').filter(|(prefix, _)| !prefix.is_empty()) {
            return Ok(if local.starts_with("//") {
                Self::Iri(s.to_string())
            } else {
                Self::PrefixedName(s.to_string())
            });
        }

        Err(format!(
            "Invalid pattern component: {s}. Use <uri>, \"literal\", _:blank, or *"
        ))
    }

    /// Check if this is a wildcard
    const fn is_wildcard(&self) -> bool {
        matches!(self, Self::Wildcard)
    }
}

/// Parsed delete arguments
struct DeleteArgs {
    graph_key: String,
    subject: PatternComponent,
    predicate: PatternComponent,
    object: PatternComponent,
    named_graph: Option<String>,
    delete_orphans: bool,
}

impl DeleteArgs {
    fn parse(args: &[ValkeyString]) -> Result<Self, ValkeyError> {
        // Minimum: command, graph, subject, predicate, object
        if args.len() < 5 {
            return Err(ValkeyError::String(
                "Usage: RDF.DELETE <graph> <subject> <predicate> <object> [GRAPH <name>] [ORPHANS]"
                    .into(),
            ));
        }

        let graph_key = args[1]
            .try_as_str()
            .map_err(|_| ValkeyError::String("Invalid graph key".into()))?
            .to_string();

        let subject_str = args[2]
            .try_as_str()
            .map_err(|_| ValkeyError::String("Invalid subject".into()))?;
        let subject = PatternComponent::parse(subject_str)
            .map_err(|e| ValkeyError::String(format!("Invalid subject: {e}")))?;
        if matches!(subject, PatternComponent::Literal { .. }) {
            return Err(ValkeyError::Str(
                "Invalid subject: expected an IRI, blank node, or *",
            ));
        }

        let predicate_str = args[3]
            .try_as_str()
            .map_err(|_| ValkeyError::String("Invalid predicate".into()))?;
        let predicate = PatternComponent::parse(predicate_str)
            .map_err(|e| ValkeyError::String(format!("Invalid predicate: {e}")))?;
        if !matches!(
            predicate,
            PatternComponent::Iri(_)
                | PatternComponent::PrefixedName(_)
                | PatternComponent::Wildcard
        ) {
            return Err(ValkeyError::Str("Invalid predicate: expected an IRI or *"));
        }

        let object_str = args[4]
            .try_as_str()
            .map_err(|_| ValkeyError::String("Invalid object".into()))?;
        let object = PatternComponent::parse(object_str)
            .map_err(|e| ValkeyError::String(format!("Invalid object: {e}")))?;

        // Parse optional arguments
        let mut named_graph = None;
        let mut delete_orphans = false;
        let mut i = 5;

        while i < args.len() {
            let arg = args[i]
                .try_as_str()
                .map_err(|_| ValkeyError::String("Invalid argument".into()))?
                .to_uppercase();

            match arg.as_str() {
                "GRAPH" => {
                    i += 1;
                    if i >= args.len() {
                        return Err(ValkeyError::String("GRAPH requires a value".into()));
                    }
                    let graph_name = args[i]
                        .try_as_str()
                        .map_err(|_| ValkeyError::String("Invalid graph name".into()))?;
                    named_graph = Some(graph_name.to_string());
                }
                "ORPHANS" => {
                    delete_orphans = true;
                }
                _ => {
                    return Err(ValkeyError::String(format!("Unknown option: {arg}")));
                }
            }
            i += 1;
        }

        Ok(Self {
            graph_key,
            subject,
            predicate,
            object,
            named_graph,
            delete_orphans,
        })
    }
}

/// Check if a graph exists
fn graph_exists(ctx: &Context, graph_key: &str) -> Result<bool, ValkeyError> {
    let exists_result = super::utils::call(ctx, "SISMEMBER", &[RDF_GRAPHS_SET, graph_key])?;
    Ok(match exists_result {
        ValkeyValue::Integer(n) => n > 0,
        _ => false,
    })
}

/// Expand a prefixed name using registered namespaces
fn expand_prefix(
    ctx: &Context,
    graph_key: &str,
    prefixed: &str,
) -> Result<Option<String>, ValkeyError> {
    let Some((prefix, local)) = prefixed.split_once(':') else {
        return Ok(None);
    };
    let ns_key = format!("rdf:ns:{graph_key}:{prefix}");
    match super::utils::call(ctx, "GET", &[&ns_key])? {
        ValkeyValue::SimpleString(uri) | ValkeyValue::BulkString(uri) => {
            Ok(Some(format!("{uri}{local}")))
        }
        ValkeyValue::Null => Ok(None),
        _ => Err(ValkeyError::Str("Invalid namespace lookup result")),
    }
}

/// Generate the shared match for projection discovery and deletion.
fn generate_match_query(args: &DeleteArgs, ctx: &Context) -> Result<String, ValkeyError> {
    let mut params = String::new();
    let mut where_conditions = Vec::new();
    let mut bind = |key: &str, value: &str| {
        write!(params, "{key}='{}' ", escape_cypher_literal(value)).unwrap();
    };
    for (component, key, condition, blank) in [
        (
            &args.subject,
            "subject",
            "s.uri = $subject",
            "s.isBlank = true",
        ),
        (&args.predicate, "predicate", "r.predicate = $predicate", ""),
        (
            &args.object,
            "object",
            "o.uri = $object",
            "o.isBlank = true",
        ),
    ] {
        match component {
            PatternComponent::Wildcard => {}
            PatternComponent::Iri(iri) | PatternComponent::PrefixedName(iri) => {
                let expanded = if matches!(component, PatternComponent::PrefixedName(_)) {
                    expand_prefix(ctx, &args.graph_key, iri)?
                } else {
                    None
                };
                bind(key, expanded.as_deref().unwrap_or(iri));
                where_conditions.push(condition);
            }
            PatternComponent::BlankNode(id) => {
                bind(key, id);
                where_conditions.extend([condition, blank]);
            }
            PatternComponent::Literal {
                value,
                language,
                datatype,
            } => {
                let string_datatype = xsd::string();
                let datatype = datatype.as_deref().unwrap_or(if language.is_some() {
                    RDF_LANG_STRING
                } else {
                    string_datatype.as_str()
                });
                bind("lexical", value);
                bind("datatype", datatype);
                where_conditions.extend([
                    "o:Literal",
                    "o.value = $lexical",
                    "o.datatype = $datatype",
                ]);
                if let Some(language) = language {
                    bind("language", &language.to_ascii_lowercase());
                    where_conditions.push("toLower(o.language) = $language");
                } else {
                    where_conditions.push("o.language IS NULL");
                }
            }
        }
    }

    if let Some(named_graph) = &args.named_graph {
        bind("graph", named_graph);
        where_conditions.push("r.graph = $graph");
    }

    if where_conditions.is_empty() {
        Ok("MATCH (s)-[r]->(o)".to_string())
    } else {
        Ok(format!(
            "CYPHER {params}MATCH (s)-[r]->(o) WHERE {}",
            where_conditions.join(" AND ")
        ))
    }
}

#[derive(Default)]
struct ProjectionNames {
    properties: BTreeSet<String>,
    labels: BTreeSet<String>,
}

const OWNED_LITERAL: &str = "n:Literal AND n:__FalkorSemanticOwned \
    AND n.__FalkorSemanticOwned = true AND size(labels(n)) = 2 \
    AND n.value IS NOT NULL AND n.datatype IS NOT NULL \
    AND size(keys(n)) IN [3, 4] \
    AND all(k IN keys(n) WHERE k IN ['value', 'datatype', 'language', '__FalkorSemanticOwned'])";

fn projection_names(
    ctx: &Context,
    graph: &str,
    matched: &str,
) -> Result<ProjectionNames, ValkeyError> {
    // FalkorDB requires static identifiers for SET and REMOVE.
    let query = format!(
        "{matched} RETURN DISTINCT r.__FalkorSemanticProperty, r.__FalkorSemanticTypeLabel"
    );
    let reply = super::utils::call(ctx, "GRAPH.RO_QUERY", &[graph, query.as_str()])?;
    let ValkeyValue::Array(reply) = reply else {
        return Err(ValkeyError::Str(
            "Unexpected RDF projection discovery reply",
        ));
    };
    let Some(ValkeyValue::Array(rows)) = reply.get(1) else {
        return Err(ValkeyError::Str("Missing RDF projection discovery rows"));
    };
    let mut names = ProjectionNames::default();
    for row in rows {
        let ValkeyValue::Array(row) = row else {
            return Err(ValkeyError::Str("Invalid RDF projection discovery row"));
        };
        let [property, label] = row.as_slice() else {
            return Err(ValkeyError::Str("Invalid RDF projection discovery columns"));
        };
        for (value, reserved, names) in [
            (property, &["uri", "isBlank"][..], &mut names.properties),
            (
                label,
                &["Resource", "BlankNode", "Literal"][..],
                &mut names.labels,
            ),
        ] {
            match value {
                ValkeyValue::Null => {}
                ValkeyValue::SimpleString(name) | ValkeyValue::BulkString(name)
                    if sanitize_identifier(name) == *name
                        && !name.starts_with("__FalkorSemantic")
                        && !reserved.contains(&name.as_str()) =>
                {
                    names.insert(name.clone());
                }
                _ => return Err(ValkeyError::Str("Invalid RDF projection identifier")),
            }
        }
    }
    Ok(names)
}

fn generate_delete_query(mut query: String, args: &DeleteArgs, names: ProjectionNames) -> String {
    if !names.properties.is_empty() || !names.labels.is_empty() {
        query.push_str(
            " WITH s, collect({edge: r, target: o}) AS matched, collect(DISTINCT r) AS removed \
             OPTIONAL MATCH (s)-[remaining]->() WHERE NOT remaining IN removed \
             WITH s, matched, removed, remaining ORDER BY id(remaining) \
             WITH s, matched, removed, collect(remaining) AS survivors",
        );
        for property in names.properties {
            let ident = escape_cypher_identifier(&property);
            write!(
                query,
                " FOREACH (_ IN CASE WHEN any(edge IN removed WHERE \
                    edge.__FalkorSemanticProperty = '{property}' AND edge.__FalkorSemanticValue = s.{ident} \
                    AND typeof(edge.__FalkorSemanticValue) = typeof(s.{ident})) \
                    AND size([edge IN survivors WHERE \
                    edge.__FalkorSemanticProperty = '{property}' AND edge.__FalkorSemanticValue = s.{ident} \
                    AND typeof(edge.__FalkorSemanticValue) = typeof(s.{ident})]) = 0 \
                    THEN [1] ELSE [] END | SET s.{ident} = \
                    head([edge IN survivors WHERE edge.__FalkorSemanticProperty = '{property}' \
                         | edge.__FalkorSemanticValue]))"
            )
            .unwrap();
        }
        for label in names.labels {
            let ident = escape_cypher_identifier(&label);
            write!(
                query,
                " FOREACH (_ IN CASE WHEN any(edge IN removed WHERE edge.__FalkorSemanticTypeLabel = '{label}') \
                    AND size([edge IN survivors WHERE edge.__FalkorSemanticTypeLabel = '{label}']) = 0 \
                    THEN [1] ELSE [] END | REMOVE s:{ident})"
            )
            .unwrap();
        }
        query.push_str(
            " WITH s, matched UNWIND matched AS pair WITH s, pair.edge AS r, pair.target AS o",
        );
    }

    if args.delete_orphans {
        write!(
            query,
            " WITH collect(DISTINCT s) AS subjects, collect(DISTINCT o) AS objects, \
             collect(DISTINCT r) AS relationships \
             UNWIND relationships AS deleted DELETE deleted \
             WITH DISTINCT subjects + objects AS endpoints, objects \
             UNWIND endpoints AS n WITH DISTINCT n, objects \
             OPTIONAL MATCH (n)-[remaining]-() \
             WITH n, objects, count(remaining) AS degree \
             WHERE degree = 0 AND ( \
                 (n:__FalkorSemanticOwned AND n.__FalkorSemanticOwned = true \
                  AND size(labels(n)) = 2 \
                  AND ((n:Resource AND n.isBlank = false) OR (n:BlankNode AND n.isBlank = true)) \
                  AND n.uri IS NOT NULL AND size(keys(n)) = 3) \
                 OR (n IN objects AND {OWNED_LITERAL}) \
             ) DELETE n"
        )
        .unwrap();
    } else {
        query.push_str(" DELETE r");
        if matches!(args.object, PatternComponent::Literal { .. }) || args.object.is_wildcard() {
            write!(
                query,
                " WITH DISTINCT o AS n OPTIONAL MATCH (n)-[remaining]-() \
                 WITH n, count(remaining) AS degree WHERE degree = 0 AND {OWNED_LITERAL} DELETE n"
            )
            .unwrap();
        }
    }

    query
}

/// Extract deletion statistics from `FalkorDB` result
fn extract_delete_stats(result: &ValkeyValue) -> (i64, i64) {
    let mut deleted_rels = 0i64;
    let mut deleted_nodes = 0i64;

    if let ValkeyValue::Array(arr) = result {
        // Stats are typically the last element
        if let Some(ValkeyValue::Array(stats)) = arr.last() {
            for stat in stats {
                if let ValkeyValue::SimpleString(stat_str) = stat {
                    if stat_str.starts_with("Relationships deleted:") {
                        if let Some(num_str) = stat_str.strip_prefix("Relationships deleted:") {
                            deleted_rels = num_str.trim().parse().unwrap_or(0);
                        }
                    } else if stat_str.starts_with("Nodes deleted:") {
                        if let Some(num_str) = stat_str.strip_prefix("Nodes deleted:") {
                            deleted_nodes = num_str.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
        }
    }

    (deleted_rels, deleted_nodes)
}

/// RDF.DELETE command handler
///
/// Syntax:
///   RDF.DELETE <`graph_key`> <subject> <predicate> <object> [GRAPH <`named_graph`>] [ORPHANS]
///
/// Pattern components:
///   - <uri>: Full IRI
///   - prefix:name: Prefixed name (expanded using registered namespaces)
///   - "literal": Plain literal
///   - "literal"@lang: Language-tagged literal
///   - "literal"^^<datatype>: Typed literal
///   - _:id: Blank node
///   - *: Wildcard (matches anything)
///
/// Options:
///   - GRAPH <name>: Only delete from named graph
///   - ORPHANS: Remove safe, disconnected endpoints of deleted relationships
///
/// Returns:
///   - Integer: Number of relationships deleted
///   - Or array [`relationships_deleted`, `nodes_deleted`] if ORPHANS specified
pub fn rdf_delete(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    let parsed = DeleteArgs::parse(&args)?;
    super::utils::validate_graph_key(&parsed.graph_key)?;

    // Check if graph exists
    if !graph_exists(ctx, &parsed.graph_key)? {
        return Err(ValkeyError::String(format!(
            "Graph '{}' does not exist",
            parsed.graph_key
        )));
    }

    // Generate and execute the delete query
    let matched = generate_match_query(&parsed, ctx)?;
    let projections = projection_names(ctx, &parsed.graph_key, &matched)?;
    let delete_query = generate_delete_query(matched, &parsed, projections);
    log::debug!("Executing delete query: {delete_query}");

    let result =
        super::utils::call_replicated(ctx, "GRAPH.QUERY", &[&parsed.graph_key, &delete_query])?;
    let (deleted_rels, deleted_nodes) = extract_delete_stats(&result);

    if parsed.delete_orphans {
        log::info!(
            "RDF.DELETE on '{}': {} relationships, {} nodes deleted",
            parsed.graph_key,
            deleted_rels,
            deleted_nodes
        );

        return Ok(ValkeyValue::Array(vec![
            ValkeyValue::Integer(deleted_rels),
            ValkeyValue::Integer(deleted_nodes),
        ]));
    }

    log::info!(
        "RDF.DELETE on '{}': {} relationships deleted",
        parsed.graph_key,
        deleted_rels
    );

    Ok(ValkeyValue::Integer(deleted_rels))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pattern_component_wildcard() {
        assert_eq!(
            PatternComponent::parse("*").unwrap(),
            PatternComponent::Wildcard
        );
    }

    #[test]
    fn test_pattern_component_iri() {
        assert_eq!(
            PatternComponent::parse("<http://example.org/test>").unwrap(),
            PatternComponent::Iri("http://example.org/test".to_string())
        );
    }

    #[test]
    fn test_pattern_component_blank_node() {
        assert_eq!(
            PatternComponent::parse("_:b1").unwrap(),
            PatternComponent::BlankNode("_:b1".to_string())
        );
    }

    #[test]
    fn test_pattern_component_plain_literal() {
        assert_eq!(
            PatternComponent::parse("\"hello\"").unwrap(),
            PatternComponent::Literal {
                value: "hello".to_string(),
                language: None,
                datatype: None,
            }
        );
    }

    #[test]
    fn test_pattern_component_lang_literal() {
        assert_eq!(
            PatternComponent::parse("\"hello\"@en").unwrap(),
            PatternComponent::Literal {
                value: "hello".to_string(),
                language: Some("en".to_string()),
                datatype: None,
            }
        );
    }

    #[test]
    fn test_pattern_component_typed_literal() {
        assert_eq!(
            PatternComponent::parse("\"42\"^^<http://www.w3.org/2001/XMLSchema#integer>").unwrap(),
            PatternComponent::Literal {
                value: "42".to_string(),
                language: None,
                datatype: Some("http://www.w3.org/2001/XMLSchema#integer".to_string()),
            }
        );
    }

    #[test]
    fn test_pattern_component_prefixed() {
        assert_eq!(
            PatternComponent::parse("foaf:Person").unwrap(),
            PatternComponent::PrefixedName("foaf:Person".to_string())
        );
    }

    #[test]
    fn test_pattern_component_invalid() {
        assert!(PatternComponent::parse("").is_err());
        assert!(PatternComponent::parse("<>").is_err());
        assert!(PatternComponent::parse("_:").is_err());
    }

    #[test]
    fn test_is_wildcard() {
        assert!(PatternComponent::Wildcard.is_wildcard());
        assert!(!PatternComponent::Iri("test".to_string()).is_wildcard());
    }

    #[test]
    fn test_pattern_component_escaped_quotes() {
        // Test literal with escaped quote
        assert_eq!(
            PatternComponent::parse(r#""hello \"world\"""#).unwrap(),
            PatternComponent::Literal {
                value: r#"hello "world""#.to_string(),
                language: None,
                datatype: None,
            }
        );
    }

    #[test]
    fn test_pattern_component_escaped_backslash() {
        // Test literal with escaped backslash
        assert_eq!(
            PatternComponent::parse(r#""path\\to\\file""#).unwrap(),
            PatternComponent::Literal {
                value: r#"path\to\file"#.to_string(),
                language: None,
                datatype: None,
            }
        );
    }
}
