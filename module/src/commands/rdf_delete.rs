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

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Write,
};

use falkorsemantic_mapper::graph::{
    escape_cypher_identifier, escape_cypher_literal, sanitize_identifier, NAMED_STATEMENT_TYPE,
};
use falkorsemantic_parser::formats::parse_ntriples;
use falkorsemantic_parser::rdf::{language_datatype, xsd};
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

        // Triple term: <<( subject predicate object )>>
        if s.starts_with("<<") {
            let invalid = || format!("Invalid triple term: {s}");
            let statement = format!("<x:s> <x:p> {s} .");
            let triples = parse_ntriples(&statement).map_err(|_| invalid())?;
            let [triple] = &triples[..] else {
                return Err(invalid());
            };
            let term = triple.object.as_triple().ok_or_else(invalid)?;
            return Ok(Self::Iri(term.term_key()));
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
    /// Whether the deletion can remove elements or links of a list in the default graph.
    fn may_change_lists(&self) -> bool {
        let other = matches!(&self.predicate, PatternComponent::Iri(iri)
            if iri != RDF_FIRST && iri != RDF_REST);
        self.named_graph.is_none() && !other
    }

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
pub(super) fn graph_exists(ctx: &Context, graph_key: &str) -> Result<bool, ValkeyError> {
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

/// Generate the shared match for projection discovery and deletion, after its parameters.
fn generate_match_query(args: &DeleteArgs, ctx: &Context) -> Result<(String, String), ValkeyError> {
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
                let datatype = datatype
                    .as_deref()
                    .or_else(|| language.as_deref().map(language_datatype))
                    .unwrap_or(string_datatype.as_str());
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
        return Ok((params, "MATCH (s)-[r]->(o)".to_string()));
    }
    params.insert_str(0, "CYPHER ");
    let conditions = where_conditions.join(" AND ");
    Ok((params, format!("MATCH (s)-[r]->(o) WHERE {conditions}")))
}

/// The statements whose lists lose an element or a link, by the name of their array property.
/// Each has the ids of its subject and its relationship.
pub(super) type ListOwners = BTreeMap<String, Vec<(i64, i64)>>;

pub(super) const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
pub(super) const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";

/// Steps to the previous nodes of lists, before all links are read at once.
const MAX_LIST_ROUNDS: usize = 1_000;

/// Find the arrays that no longer have the elements of their list after the deletion.
pub(super) fn list_owners(
    ctx: &Context,
    graph: &str,
    matched: &str,
) -> Result<ListOwners, ValkeyError> {
    let read = |query: &str| super::utils::call(ctx, "GRAPH.RO_QUERY", &[graph, query]);
    // Follow the links back to the heads. Cypher would list every route, and their number
    // can grow exponentially if nodes have several links.
    let link = format!("(before)-[link:rest]->(node) WHERE link.predicate = '{RDF_REST}'");
    // All lists end at `rdf:nil`. FalkorDB does not look up a node by its id if the same
    // clause has another condition on it.
    let in_list = format!("WITH before, node WHERE node.uri <> '{RDF_NIL}'");
    let mut nodes: Vec<i64> = id_rows(read(&format!(
        "{matched} WITH s, r WHERE r.predicate IN ['{RDF_FIRST}', '{RDF_REST}'] \
         AND type(r) <> '{NAMED_STATEMENT_TYPE}' RETURN DISTINCT id(s)"
    ))?)?
    .into_iter()
    .map(|[id]| id)
    .collect();
    let mut seen: HashSet<i64> = nodes.iter().copied().collect();
    for _ in 0..MAX_LIST_ROUNDS {
        if nodes.is_empty() {
            break;
        }
        let before = id_rows(read(&format!(
            "CYPHER ids={} UNWIND $ids AS id MATCH {link} AND id(node) = id \
             {in_list} RETURN DISTINCT id(before)",
            id_list(&nodes)
        ))?)?;
        nodes = before.into_iter().map(|[id]| id).collect();
        nodes.retain(|node| seen.insert(*node));
    }
    if !nodes.is_empty() {
        let mut links: HashMap<i64, Vec<i64>> = HashMap::new();
        let query = format!("MATCH {link} {in_list} RETURN id(node), id(before)");
        for [node, before] in id_rows(read(&query)?)? {
            links.entry(node).or_default().push(before);
        }
        while let Some(node) = nodes.pop() {
            let before = links.remove(&node).unwrap_or_default();
            nodes.extend(before.into_iter().filter(|node| seen.insert(*node)));
        }
    }
    if seen.is_empty() {
        return Ok(ListOwners::new());
    }
    owner_rows(read(&format!(
        "CYPHER ids={} UNWIND $ids AS id MATCH (owner)-[e]->(head) WHERE id(head) = id \
         AND e.__FalkorSemanticProperty IS NOT NULL \
         AND typeof(e.__FalkorSemanticValue) = 'List' \
         RETURN DISTINCT e.__FalkorSemanticProperty, id(owner), id(e)",
        id_list(&seen)
    ))?)
}

fn id_list<'a>(ids: impl IntoIterator<Item = &'a i64>) -> String {
    let ids: Vec<_> = ids.into_iter().map(ToString::to_string).collect();
    format!("[{}]", ids.join(","))
}

/// The rows of a query reply, each read with `parse`.
pub(super) fn reply_rows<T>(
    reply: ValkeyValue,
    parse: impl Fn(&[ValkeyValue]) -> Option<T>,
) -> Result<Vec<T>, ValkeyError> {
    let rows = match reply {
        ValkeyValue::Array(mut reply) if reply.len() > 1 => reply.swap_remove(1),
        other => other,
    };
    let rows = match rows {
        ValkeyValue::Array(rows) => rows
            .iter()
            .map(|row| match row {
                ValkeyValue::Array(row) => parse(row),
                _ => None,
            })
            .collect(),
        _ => None,
    };
    rows.ok_or(ValkeyError::Str(
        "Unexpected reply for the statements of an RDF deletion",
    ))
}

fn id_rows<const N: usize>(reply: ValkeyValue) -> Result<Vec<[i64; N]>, ValkeyError> {
    reply_rows(reply, |row| {
        let ids: Option<Vec<_>> = row
            .iter()
            .map(|id| match id {
                ValkeyValue::Integer(id) => Some(*id),
                _ => None,
            })
            .collect();
        ids?.try_into().ok()
    })
}

fn owner_rows(reply: ValkeyValue) -> Result<ListOwners, ValkeyError> {
    let rows = reply_rows(reply, |row| match row {
        [ValkeyValue::SimpleString(name) | ValkeyValue::BulkString(name), ValkeyValue::Integer(owner), ValkeyValue::Integer(edge)]
            if is_projected_property(name) =>
        {
            Some((name.clone(), (*owner, *edge)))
        }
        _ => None,
    })?;
    let mut owners = ListOwners::new();
    for (name, owner) in rows {
        owners.entry(name).or_default().push(owner);
    }
    Ok(owners)
}

/// The clauses that remove these arrays, before the deletion in the same query. A property
/// with a removed array gets the value of another statement, unless one has the same array.
pub(super) fn remove_arrays(owners: &ListOwners) -> String {
    let mut query = String::new();
    for (property, owners) in owners {
        let ident = escape_cypher_identifier(property);
        let mut edges: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        for (owner, edge) in owners {
            edges.entry(*owner).or_default().push(*edge);
        }
        let edges: Vec<_> = edges
            .iter()
            .map(|(owner, edges)| format!("[{owner},{}]", id_list(edges)))
            .collect();
        // FalkorDB looks a node up by a variable id only if the same MATCH has the relationship.
        write!(
            query,
            "UNWIND [{}] AS owner WITH owner[0] AS owner, owner[1] AS edges \
             MATCH (s)-[e]->() WHERE id(s) = owner AND e.__FalkorSemanticProperty = '{property}' \
             WITH s, edges, e ORDER BY id(e) WITH s, edges, collect(e) AS all \
             WITH s, [e IN all WHERE id(e) IN edges] AS lost, \
             [e IN all WHERE NOT id(e) IN edges | e.__FalkorSemanticValue] AS others \
             SET s.{ident} = CASE WHEN typeof(s.{ident}) = 'List' \
             AND any(e IN lost WHERE e.__FalkorSemanticValue = s.{ident}) \
             AND NOT any(other IN others WHERE typeof(other) = 'List' AND other = s.{ident}) \
             THEN head(others) ELSE s.{ident} END \
             WITH lost UNWIND lost AS e \
             SET e.__FalkorSemanticProperty = null, e.__FalkorSemanticValue = null \
             WITH count(*) AS removed ",
            edges.join(",")
        )
        .unwrap();
    }
    query
}

/// Whether a stored name can be that of a projected property.
fn is_projected_property(name: &str) -> bool {
    sanitize_identifier(name) == name
        && !name.starts_with("__FalkorSemantic")
        && !["uri", "isBlank"].contains(&name)
}

#[derive(Default)]
struct ProjectionNames {
    properties: BTreeSet<String>,
    labels: BTreeSet<String>,
}

const OWNED_LITERAL: &str = "n:Literal AND n:__FalkorSemanticOwned \
    AND n.__FalkorSemanticOwned = true AND size(labels(n)) = 2 \
    AND n.value IS NOT NULL AND n.datatype IS NOT NULL \
    AND all(k IN keys(n) WHERE k IN ['value', 'datatype', 'language', '__FalkorSemanticOwned', \
        '__FalkorSemanticKey'])";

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

fn generate_delete_query(mut query: String, cleanup: Cleanup, names: ProjectionNames) -> String {
    if !names.properties.is_empty() || !names.labels.is_empty() {
        // A property has the name of the relationship type, and labels come from `rdf:type`. To
        // follow relationships of all types takes far longer.
        let mut types: BTreeSet<_> = names.properties.iter().map(String::as_str).collect();
        if !names.labels.is_empty() {
            types.insert("type");
        }
        let types: Vec<_> = types.into_iter().map(escape_cypher_identifier).collect();
        write!(
            query,
            " WITH s, collect({{edge: r, target: o}}) AS matched, collect(DISTINCT r) AS removed \
             OPTIONAL MATCH (s)-[remaining:{}]->() WHERE NOT remaining IN removed \
             WITH s, matched, removed, remaining ORDER BY id(remaining) \
             WITH s, matched, removed, collect(remaining) AS survivors",
            types.join("|")
        )
        .unwrap();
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

    if cleanup == Cleanup::Endpoints {
        write!(
            query,
            " DELETE r WITH collect(DISTINCT s) + collect(DISTINCT o) AS endpoints \
             UNWIND endpoints AS n WITH DISTINCT n \
             OPTIONAL MATCH (n)-[remaining]-() \
             WITH n, count(remaining) AS degree \
             WHERE degree = 0 AND ( \
                 (n:__FalkorSemanticOwned AND n.__FalkorSemanticOwned = true \
                  AND all(label IN labels(n) WHERE label IN ['Resource', 'BlankNode', \
                      '__FalkorSemanticOwned', '__FalkorSemanticTyped', \
                      '__FalkorSemanticProperties']) \
                  AND ((n:Resource AND n.isBlank = false) OR (n:BlankNode AND n.isBlank = true)) \
                  AND n.uri IS NOT NULL \
                  AND all(k IN keys(n) WHERE k IN ['uri', 'isBlank', '__FalkorSemanticOwned', \
                      '__FalkorSemanticKey'])) \
                 OR ({OWNED_LITERAL}) \
             ) DELETE n"
        )
        .unwrap();
    } else {
        query.push_str(" DELETE r");
        if cleanup == Cleanup::Literals {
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

/// A number from the statistics of a `FalkorDB` reply, or 0 if it is not there
pub(super) fn statistic(reply: &ValkeyValue, name: &str) -> i64 {
    // The statistics are the last element.
    let ValkeyValue::Array(parts) = reply else {
        return 0;
    };
    let Some(ValkeyValue::Array(statistics)) = parts.last() else {
        return 0;
    };
    statistics
        .iter()
        .find_map(|line| match line {
            ValkeyValue::SimpleString(line) | ValkeyValue::BulkString(line) => {
                line.strip_prefix(name)?.trim().parse().ok()
            }
            _ => None,
        })
        .unwrap_or(0)
}

/// Extract deletion statistics from `FalkorDB` result
fn extract_delete_stats(result: &ValkeyValue) -> (i64, i64) {
    (
        statistic(result, "Relationships deleted:"),
        statistic(result, "Nodes deleted:"),
    )
}

/// The nodes to remove if a deletion leaves them without a statement.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Cleanup {
    None,
    Literals,
    /// Subjects and objects of all kinds
    Endpoints,
}

/// Delete the statements that `matched` binds as `s`, `r` and `o`, and update the projected
/// arrays, properties and labels. Returns the numbers of relationships and nodes deleted.
pub(super) fn delete_matched(
    ctx: &Context,
    graph: &str,
    params: &str,
    matched: &str,
    may_change_lists: bool,
    cleanup: Cleanup,
) -> Result<(i64, i64), ValkeyError> {
    let read = format!("{params}{matched}");
    let owners = if may_change_lists {
        list_owners(ctx, graph, &read)?
    } else {
        ListOwners::new()
    };
    let projections = projection_names(ctx, graph, &read)?;
    let query = format!("{params}{}{matched}", remove_arrays(&owners));
    let delete_query = generate_delete_query(query, cleanup, projections);
    log::debug!("Executing delete query: {delete_query}");
    let result = super::utils::call_replicated(ctx, "GRAPH.QUERY", &[graph, &delete_query])?;
    Ok(extract_delete_stats(&result))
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

    let (params, matched) = generate_match_query(&parsed, ctx)?;
    let cleanup = if parsed.delete_orphans {
        Cleanup::Endpoints
    } else if matches!(parsed.object, PatternComponent::Literal { .. })
        || parsed.object.is_wildcard()
    {
        Cleanup::Literals
    } else {
        Cleanup::None
    };
    let (deleted_rels, deleted_nodes) = delete_matched(
        ctx,
        &parsed.graph_key,
        &params,
        &matched,
        parsed.may_change_lists(),
        cleanup,
    )?;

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
