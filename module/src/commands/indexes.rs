//! The indexes that imports need, and the keys of nodes in graphs of older versions.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use falkorsemantic_mapper::graph::{literal_key, uri_key, MAX_INDEXED_BYTES, NODE_KEY};
use valkey_module::{Context, ValkeyError, ValkeyValue};

use super::rdf_delete::reply_rows;
use super::service::MainThread;
use super::utils::{call, call_replicated};

/// The label and property of each index. The last one shows that all nodes have their keys.
const INDEXES: [(&str, &str); 5] = [
    ("Resource", "uri"),
    ("Resource", NODE_KEY),
    ("BlankNode", "uri"),
    ("BlankNode", NODE_KEY),
    ("Literal", NODE_KEY),
];

/// The node ids to read in one query.
const PAGE: i64 = 10_000;
/// The nodes with long texts to read in one query, which are all kept in memory.
const LONG_PAGE: i64 = 100;

/// The longest time to wait for the indexes. One whose build failed is never ready.
const MAX_WAIT: Duration = Duration::from_secs(60);
const WAIT_CHECK: Duration = Duration::from_millis(1);

/// Create the indexes that the graph does not have. Imports find literals and long IRIs only by
/// their key, so the nodes of an older version get theirs first.
///
/// Returns whether it created any, see [`wait_for_indexes`].
pub(super) fn ensure_indexes(ctx: &Context, graph: &str) -> Result<bool, ValkeyError> {
    // Every user who can write can run `GRAPH.QUERY`, but not always `GRAPH.RO_QUERY`.
    let query = "CALL db.indexes() YIELD label, properties, types, entitytype \
                 UNWIND properties AS property WITH label, property, types, entitytype \
                 WHERE entitytype = 'NODE' AND 'RANGE' IN types[property] \
                 RETURN label, property";
    let present = reply_rows(
        call(ctx, "GRAPH.QUERY", &[graph, query])?,
        |row| match row {
            [label, property] => Some((text(label)?.to_owned(), text(property)?.to_owned())),
            _ => None,
        },
    )?;
    let present: HashSet<_> = present
        .iter()
        .map(|(label, property)| (label.as_str(), property.as_str()))
        .collect();
    let missing = || INDEXES.iter().filter(|index| !present.contains(index));
    if missing().next().is_none() {
        return Ok(false);
    }
    if !present.contains(&("Literal", NODE_KEY)) {
        add_keys(ctx, graph)?;
    }
    for (label, property) in missing() {
        let query = format!("CREATE INDEX FOR (n:{label}) ON (n.{property})");
        call_replicated(ctx, "GRAPH.QUERY", &[graph, &query])?;
    }
    Ok(true)
}

/// Wait until `FalkorDB` uses the indexes that [`ensure_indexes`] created. Since version 6.4, it
/// builds them in the background, which only works while no command has the main thread. Until then,
/// each search reads all nodes.
pub(super) fn wait_for_indexes(main: &MainThread, graph: &str) -> Result<(), ValkeyError> {
    let end = Instant::now() + MAX_WAIT;
    loop {
        let graph = graph.to_owned();
        if !main.run(move |ctx| is_building(ctx, &graph))?? {
            return Ok(());
        }
        if Instant::now() > end {
            // The import is slow, but correct.
            log::warn!("The indexes are not ready after {MAX_WAIT:?}");
            return Ok(());
        }
        std::thread::sleep(WAIT_CHECK);
    }
}

fn is_building(ctx: &Context, graph: &str) -> Result<bool, ValkeyError> {
    let query = "CALL db.indexes() YIELD label, status, entitytype \
                 WHERE entitytype = 'NODE' AND label IN ['Resource', 'BlankNode', 'Literal'] \
                 RETURN status";
    let states = reply_rows(
        call(ctx, "GRAPH.QUERY", &[graph, query])?,
        |row| match row {
            [status] => Some(text(status)? != "OPERATIONAL"),
            _ => None,
        },
    )?;
    Ok(states.contains(&true))
}

/// Give the nodes of a graph from an older version their keys.
fn add_keys(ctx: &Context, graph: &str) -> Result<(), ValkeyError> {
    let last = reply_rows(
        call(ctx, "GRAPH.QUERY", &[graph, "MATCH (n) RETURN max(id(n))"])?,
        |row| match row {
            [ValkeyValue::Integer(id)] => Some(Some(*id)),
            // The graph is empty.
            _ => Some(None),
        },
    )?;
    let Some(last) = last.into_iter().next().flatten() else {
        return Ok(());
    };
    // A character has at most four bytes.
    let short = MAX_INDEXED_BYTES / 4;
    let mut count = 0;
    for first in (0..=last).step_by(PAGE as usize) {
        // `FalkorDB` scans all nodes if the condition on the id is not the only one.
        let nodes = format!(
            "UNWIND range({first}, {}) AS id MATCH (n) WHERE id(n) = id \
             WITH n WHERE n.{NODE_KEY} IS NULL",
            last.min(first + PAGE - 1)
        );
        let literal = "n:Literal AND typeOf(n.value) = 'String' AND typeOf(n.datatype) = 'String'";
        let returned = "RETURN id(n), n.value, n.datatype, n.language";
        let query = format!("{nodes} AND {literal} AND size(n.value) <= {short} {returned}");
        let keys = read_keys(ctx, graph, &query, literal_of)?;
        count += write_keys(ctx, graph, &keys)?;

        // Read only the ids first, because the texts can be of any size.
        for (condition, returned, key_of) in [
            (
                format!("{literal} AND size(n.value) > {short}"),
                returned,
                literal_of as fn(&[ValkeyValue]) -> Option<String>,
            ),
            (
                format!(
                    "(n:Resource OR n:BlankNode) AND typeOf(n.uri) = 'String' \
                     AND size(n.uri) > {short}"
                ),
                "RETURN id(n), n.uri",
                uri_of,
            ),
        ] {
            let query = format!("{nodes} AND {condition} RETURN id(n)");
            let ids = reply_rows(
                call(ctx, "GRAPH.QUERY", &[graph, &query])?,
                |row| match row {
                    [ValkeyValue::Integer(id)] => Some(id.to_string()),
                    _ => None,
                },
            )?;
            for ids in ids.chunks(LONG_PAGE as usize) {
                let query = format!(
                    "UNWIND [{}] AS id MATCH (n) WHERE id(n) = id {returned}",
                    ids.join(",")
                );
                let keys = read_keys(ctx, graph, &query, key_of)?;
                count += write_keys(ctx, graph, &keys)?;
            }
        }
    }
    if count > 0 {
        log::info!("Added keys to {count} nodes of graph {graph}");
    }
    Ok(())
}

fn text(value: &ValkeyValue) -> Option<&str> {
    match value {
        ValkeyValue::SimpleString(text) | ValkeyValue::BulkString(text) => Some(text),
        _ => None,
    }
}

fn literal_of(row: &[ValkeyValue]) -> Option<String> {
    let [value, datatype, language] = row else {
        return None;
    };
    Some(literal_key(text(value)?, text(datatype)?, text(language)))
}

fn uri_of(row: &[ValkeyValue]) -> Option<String> {
    let [uri] = row else {
        return None;
    };
    // Many characters can still be few bytes.
    Some(uri_key(text(uri)?).unwrap_or_default())
}

/// Run a query for ids and what the keys are made of. Returns `[id, key]` lists in Cypher.
fn read_keys(
    ctx: &Context,
    graph: &str,
    query: &str,
    key_of: impl Fn(&[ValkeyValue]) -> Option<String>,
) -> Result<Vec<String>, ValkeyError> {
    let keys = reply_rows(call(ctx, "GRAPH.QUERY", &[graph, query])?, |row| {
        let [ValkeyValue::Integer(id), values @ ..] = row else {
            return None;
        };
        Some((*id, key_of(values)?))
    })?;
    Ok(keys
        .into_iter()
        .filter(|(_, key)| !key.is_empty())
        .map(|(id, key)| format!("[{id},'{key}']"))
        .collect())
}

fn write_keys(ctx: &Context, graph: &str, keys: &[String]) -> Result<usize, ValkeyError> {
    if !keys.is_empty() {
        let query = format!(
            "CYPHER rows=[{}] UNWIND $rows AS row MATCH (n) WHERE id(n) = row[0] \
             SET n.{NODE_KEY} = row[1]",
            keys.join(",")
        );
        call_replicated(ctx, "GRAPH.QUERY", &[graph, &query])?;
    }
    Ok(keys.len())
}
