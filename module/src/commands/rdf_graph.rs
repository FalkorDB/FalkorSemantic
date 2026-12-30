//! RDF.GRAPH Command Implementation
//!
//! Manages RDF graphs in `FalkorDB`.
//! Supports CREATE, DROP, LIST, and CLEAR subcommands.

use valkey_module::{raw, Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use super::utils::{call, call_replicated, check_command_permissions, validate_graph_key};

/// Redis key for tracking RDF graphs
pub(super) const RDF_GRAPHS_SET: &str = "rdf:graphs";

/// Subcommands for RDF.GRAPH
#[derive(Debug, Clone, Copy, PartialEq)]
enum Subcommand {
    Create,
    Drop,
    List,
    Clear,
}

impl Subcommand {
    fn from_str(s: &str) -> Option<Self> {
        match s.to_uppercase().as_str() {
            "CREATE" => Some(Self::Create),
            "DROP" | "DELETE" => Some(Self::Drop),
            "LIST" => Some(Self::List),
            "CLEAR" | "EMPTY" => Some(Self::Clear),
            _ => None,
        }
    }
}

/// Validate a graph name
///
/// Graph names must:
/// - Be non-empty
/// - Not contain spaces or control characters
/// - Start with a letter, digit, or underscore
fn validate_graph_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Graph name cannot be empty".into());
    }

    let first_char = name.chars().next().unwrap();
    if !first_char.is_alphanumeric() && first_char != '_' {
        return Err("Graph name must start with a letter, digit, or underscore".into());
    }

    for ch in name.chars() {
        if ch.is_control() || ch == ' ' {
            return Err(format!("Graph name contains invalid character: {ch:?}"));
        }
    }

    Ok(())
}

/// Check registry membership before carrying out a write. An incompatible key
/// type fails here, before a graph can be created or changed.
pub(super) fn is_registered(ctx: &Context, graph_name: &str) -> Result<bool, ValkeyError> {
    validate_graph_key(graph_name)?;
    Ok(matches!(
        call(ctx, "SISMEMBER", &[RDF_GRAPHS_SET, graph_name])?,
        ValkeyValue::Integer(n) if n > 0
    ))
}

fn change_registry(ctx: &Context, command: &str, graph_name: &str) -> Result<(), ValkeyError> {
    call_replicated(ctx, command, &[RDF_GRAPHS_SET, graph_name])?;
    Ok(())
}

pub(super) fn register_graph(ctx: &Context, graph_name: &str) -> Result<(), ValkeyError> {
    change_registry(ctx, "SADD", graph_name)
}

pub(super) fn check_registration_permissions(
    ctx: &Context,
    graph_name: &str,
) -> Result<(), ValkeyError> {
    check_command_permissions(ctx, "SADD", &[RDF_GRAPHS_SET, graph_name])
}

/// Create a new RDF graph
fn create_graph(ctx: &Context, graph_name: &str) -> ValkeyResult {
    validate_graph_name(graph_name)
        .map_err(|e| ValkeyError::String(format!("Invalid graph name: {e}")))?;

    // Check if graph already exists
    if is_registered(ctx, graph_name)? {
        return Err(ValkeyError::String(format!(
            "Graph '{graph_name}' already exists"
        )));
    }

    check_registration_permissions(ctx, graph_name)?;

    // Initialize the graph in FalkorDB by creating an empty node and deleting it
    // This ensures the graph exists in FalkorDB
    let init_query = "CREATE (n:__RDF_INIT__) DELETE n";
    let query_result = call_replicated(ctx, "GRAPH.QUERY", &[graph_name, init_query]);

    if let Err(e) = query_result {
        return Err(ValkeyError::String(format!(
            "Failed to initialize graph in FalkorDB: {e:?}"
        )));
    }

    super::indexes::ensure_indexes(ctx, graph_name)?;

    // Register the graph in our tracking set
    register_graph(ctx, graph_name)?;

    log::info!("Created RDF graph: {graph_name}");

    Ok(ValkeyValue::SimpleStringStatic("OK"))
}

/// Drop (delete) an RDF graph
fn drop_graph(ctx: &Context, graph_name: &str) -> ValkeyResult {
    // Check if graph exists in our tracking
    if !is_registered(ctx, graph_name)? {
        return Err(ValkeyError::String(format!(
            "Graph '{graph_name}' does not exist"
        )));
    }

    let keys = super::utils::scan_keys(ctx, &format!("rdf:ns:{graph_name}:"))?;
    super::utils::check_command_permissions(ctx, "SREM", &[RDF_GRAPHS_SET, graph_name])?;
    for key in &keys {
        super::utils::check_command_permissions(ctx, "DEL", &[key])?;
    }

    super::utils::check_command_permissions(ctx, "GRAPH.DELETE", &[graph_name])?;
    // Authorization still applies when the graph has already been deleted.
    let graph_key = ctx.create_string(graph_name.as_bytes());
    let graph_exists = !ctx.open_key(&graph_key).is_null();
    if graph_exists {
        call_replicated(ctx, "GRAPH.DELETE", &[graph_name])?;
    }
    for key in keys {
        call_replicated(ctx, "DEL", &[&key])?;
    }
    change_registry(ctx, "SREM", graph_name)?;

    log::info!("Dropped RDF graph: {graph_name}");

    Ok(ValkeyValue::SimpleStringStatic("OK"))
}

/// List all RDF graphs
fn list_graphs(ctx: &Context) -> ValkeyResult {
    let members_result = super::utils::call(ctx, "SMEMBERS", &[RDF_GRAPHS_SET])?;

    match members_result {
        ValkeyValue::Array(arr) => {
            // Return graph names with additional info
            let mut graphs: Vec<ValkeyValue> = Vec::new();

            for member in arr {
                if let ValkeyValue::SimpleString(graph_name) | ValkeyValue::BulkString(graph_name) =
                    member
                {
                    if super::utils::validate_graph_key(&graph_name).is_err() {
                        continue;
                    }
                    let count_query = "MATCH (n) RETURN count(n) as count";
                    if super::utils::check_command_permissions(
                        ctx,
                        "GRAPH.RO_QUERY",
                        &[&graph_name, count_query],
                    )
                    .is_err()
                    {
                        continue;
                    }

                    let count_result = super::utils::call(
                        ctx,
                        "GRAPH.RO_QUERY",
                        &[graph_name.as_str(), count_query],
                    );

                    let node_count = match count_result {
                        Ok(ValkeyValue::Array(ref result_arr)) if result_arr.len() >= 2 => {
                            // Result format: [headers, [data rows], stats]
                            if let Some(ValkeyValue::Array(ref rows)) = result_arr.get(1) {
                                if let Some(ValkeyValue::Array(ref first_row)) = rows.first() {
                                    if let Some(ValkeyValue::Integer(count)) = first_row.first() {
                                        *count
                                    } else {
                                        -1
                                    }
                                } else {
                                    0
                                }
                            } else {
                                -1
                            }
                        }
                        _ => -1,
                    };

                    graphs.push(ValkeyValue::Array(vec![
                        ValkeyValue::BulkString(graph_name),
                        ValkeyValue::Integer(node_count),
                    ]));
                }
            }

            Ok(ValkeyValue::Array(graphs))
        }
        _ => Ok(ValkeyValue::Array(vec![])),
    }
}

/// Clear all data from an RDF graph (keep the graph, remove all nodes/edges)
fn clear_graph(ctx: &Context, graph_name: &str) -> ValkeyResult {
    // Check if graph exists in our tracking
    if !is_registered(ctx, graph_name)? {
        return Err(ValkeyError::String(format!(
            "Graph '{graph_name}' does not exist"
        )));
    }

    // Delete all nodes and relationships from the graph
    // Using MATCH (n) DETACH DELETE n to remove everything
    let clear_query = "MATCH (n) DETACH DELETE n";
    let result = call_replicated(ctx, "GRAPH.QUERY", &[graph_name, clear_query]);

    match result {
        Ok(ValkeyValue::Array(ref arr)) => {
            // Try to extract the number of deleted nodes from stats
            let mut deleted_nodes = 0i64;
            let mut deleted_relationships = 0i64;

            // Stats are typically the last element in the result array
            if let Some(ValkeyValue::Array(stats)) = arr.last() {
                for stat in stats {
                    if let ValkeyValue::SimpleString(stat_str) = stat {
                        if stat_str.starts_with("Nodes deleted:") {
                            if let Some(num_str) = stat_str.strip_prefix("Nodes deleted:") {
                                deleted_nodes = num_str.trim().parse().unwrap_or(0);
                            }
                        } else if stat_str.starts_with("Relationships deleted:") {
                            if let Some(num_str) = stat_str.strip_prefix("Relationships deleted:") {
                                deleted_relationships = num_str.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }

            log::info!(
                "Cleared RDF graph '{graph_name}': {deleted_nodes} nodes, {deleted_relationships} relationships deleted"
            );

            Ok(ValkeyValue::Array(vec![
                ValkeyValue::Integer(deleted_nodes),
                ValkeyValue::Integer(deleted_relationships),
            ]))
        }
        Ok(_) => {
            log::info!("Cleared RDF graph: {graph_name}");
            Ok(ValkeyValue::Array(vec![
                ValkeyValue::Integer(0),
                ValkeyValue::Integer(0),
            ]))
        }
        Err(e) => Err(ValkeyError::String(format!(
            "Failed to clear graph '{graph_name}': {e:?}"
        ))),
    }
}

/// RDF.GRAPH command handler
///
/// Syntax:
/// - RDF.GRAPH CREATE <`graph_name`>
/// - RDF.GRAPH DROP <`graph_name`>
/// - RDF.GRAPH LIST
/// - RDF.GRAPH CLEAR <`graph_name`>
///
/// Returns:
/// - CREATE: "OK" on success
/// - DROP: "OK" on success
/// - LIST: Array of [`graph_name`, `node_count`] pairs
/// - CLEAR: [`nodes_deleted`, `relationships_deleted`]
pub fn rdf_graph(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    // Minimum args: command, subcommand
    if args.len() < 2 {
        return Err(ValkeyError::WrongArity);
    }

    let subcommand_str = args[1]
        .try_as_str()
        .map_err(|_| ValkeyError::String("Invalid subcommand".into()))?;

    let subcommand = Subcommand::from_str(subcommand_str).ok_or_else(|| {
        ValkeyError::String(format!(
            "Unknown subcommand '{subcommand_str}'. Use: CREATE, DROP, LIST, CLEAR"
        ))
    })?;

    if ctx.is_keys_position_request() {
        if args.len() == 3 {
            let flags = match subcommand {
                Subcommand::Create => {
                    raw::REDISMODULE_CMD_KEY_RW
                        | raw::REDISMODULE_CMD_KEY_ACCESS
                        | raw::REDISMODULE_CMD_KEY_UPDATE
                }
                Subcommand::Drop => raw::REDISMODULE_CMD_KEY_RM | raw::REDISMODULE_CMD_KEY_DELETE,
                Subcommand::Clear => {
                    raw::REDISMODULE_CMD_KEY_RW
                        | raw::REDISMODULE_CMD_KEY_ACCESS
                        | raw::REDISMODULE_CMD_KEY_DELETE
                }
                Subcommand::List => return Ok(ValkeyValue::NoReply),
            };
            super::utils::key_at_pos(ctx, 2, flags);
        }
        return Ok(ValkeyValue::NoReply);
    }

    match subcommand {
        Subcommand::Create => {
            if args.len() != 3 {
                return Err(ValkeyError::String(
                    "Usage: RDF.GRAPH CREATE <graph_name>".into(),
                ));
            }
            let graph_name = args[2]
                .try_as_str()
                .map_err(|_| ValkeyError::String("Invalid graph name".into()))?;
            super::utils::validate_graph_key(graph_name)?;
            create_graph(ctx, graph_name)
        }
        Subcommand::Drop => {
            if args.len() != 3 {
                return Err(ValkeyError::String(
                    "Usage: RDF.GRAPH DROP <graph_name>".into(),
                ));
            }
            let graph_name = args[2]
                .try_as_str()
                .map_err(|_| ValkeyError::String("Invalid graph name".into()))?;
            super::utils::validate_graph_key(graph_name)?;
            drop_graph(ctx, graph_name)
        }
        Subcommand::List => {
            if args.len() != 2 {
                return Err(ValkeyError::String("Usage: RDF.GRAPH LIST".into()));
            }
            list_graphs(ctx)
        }
        Subcommand::Clear => {
            if args.len() != 3 {
                return Err(ValkeyError::String(
                    "Usage: RDF.GRAPH CLEAR <graph_name>".into(),
                ));
            }
            let graph_name = args[2]
                .try_as_str()
                .map_err(|_| ValkeyError::String("Invalid graph name".into()))?;
            super::utils::validate_graph_key(graph_name)?;
            clear_graph(ctx, graph_name)
        }
    }
}

/// `RDF.GRAPH_RO` command handler
///
/// Syntax: `RDF.GRAPH_RO` LIST
///
/// The server rejects `RDF.GRAPH` on a read-only replica, because it can write.
pub fn rdf_graph_ro(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    super::utils::check_only_lists(args.get(1))?;
    rdf_graph(ctx, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_subcommand_parsing() {
        assert_eq!(Subcommand::from_str("CREATE"), Some(Subcommand::Create));
        assert_eq!(Subcommand::from_str("create"), Some(Subcommand::Create));
        assert_eq!(Subcommand::from_str("DROP"), Some(Subcommand::Drop));
        assert_eq!(Subcommand::from_str("DELETE"), Some(Subcommand::Drop));
        assert_eq!(Subcommand::from_str("LIST"), Some(Subcommand::List));
        assert_eq!(Subcommand::from_str("CLEAR"), Some(Subcommand::Clear));
        assert_eq!(Subcommand::from_str("EMPTY"), Some(Subcommand::Clear));
        assert_eq!(Subcommand::from_str("UNKNOWN"), None);
    }

    #[test]
    fn test_validate_graph_key_rejects_reserved_and_binary_names() {
        assert!(validate_graph_key(RDF_GRAPHS_SET).is_err());
        assert!(validate_graph_key("example\0graph").is_err());
        assert!(validate_graph_key("example:graph").is_ok());
    }

    #[test]
    fn test_validate_graph_name_valid() {
        assert!(validate_graph_name("mygraph").is_ok());
        assert!(validate_graph_name("my_graph").is_ok());
        assert!(validate_graph_name("MyGraph123").is_ok());
        assert!(validate_graph_name("_private").is_ok());
        assert!(validate_graph_name("123graph").is_ok());
        assert!(validate_graph_name("graph-name").is_ok());
    }

    #[test]
    fn test_validate_graph_name_invalid() {
        assert!(validate_graph_name("").is_err());
        assert!(validate_graph_name("my graph").is_err());
        assert!(validate_graph_name("-graph").is_err());
        assert!(validate_graph_name(".graph").is_err());
    }
}
