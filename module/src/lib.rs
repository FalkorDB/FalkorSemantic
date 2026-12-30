//! `FalkorSemantic` Redis Module
//!
//! This is the main Redis module that integrates the parser and mapper
//! to provide semantic graph capabilities.

mod commands;

// Only a server has the allocator of the module API, and unit tests run without one.
#[cfg(test)]
use std::alloc::System as Allocator;
#[cfg(not(test))]
use valkey_module::alloc::ValkeyAlloc as Allocator;
use valkey_module::{
    commands::{get_redis_key_spec, BeginSearch, FindKeys, KeySpec, KeySpecFlags},
    raw, valkey_module, Context, Status, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue,
};

/// Initialize the module with Redis
fn init(ctx: &Context, _args: &[ValkeyString]) -> Status {
    // Try to initialize logging, ignore if it fails
    let _ = env_logger::try_init();

    // The SDK's current-user and authentication methods require these APIs.
    let has_acl_apis = matches!(
        unsafe {
            (
                raw::RedisModule_GetCurrentUserName,
                raw::RedisModule_GetModuleUserFromUserName,
                raw::RedisModule_SetContextUser,
                raw::RedisModule_FreeModuleUser,
                raw::RedisModule_ACLCheckCommandPermissions,
            )
        },
        (Some(_), Some(_), Some(_), Some(_), Some(_))
    );
    if !has_acl_apis {
        ctx.log_warning("FalkorSemantic requires the server's module ACL APIs");
        return Status::Err;
    }

    // Check if FalkorDB module is loaded - this is required
    let Some(version) = falkordb_version(ctx) else {
        log::error!(
            "FalkorDB module not detected. FalkorSemantic requires FalkorDB to be loaded first."
        );
        return Status::Err;
    };
    commands::set_falkordb_version(version);

    if let Err(error) = set_graph_key_specs(ctx) {
        ctx.log_warning(&error.to_string());
        return Status::Err;
    }

    log::info!("FalkorDB module detected. FalkorSemantic initialized successfully.");
    Status::Ok
}

/// Add precise access flags to commands with a fixed graph argument.
fn set_graph_key_specs(ctx: &Context) -> Result<(), ValkeyError> {
    let (Some(get_command), Some(set_command_info)) =
        (unsafe { (raw::RedisModule_GetCommand, raw::RedisModule_SetCommandInfo) })
    else {
        // Servers without command info support still use the registered key positions.
        return Ok(());
    };
    let version = raw::RedisModuleCommandInfoVersion {
        version: 1,
        sizeof_historyentry: std::mem::size_of::<raw::RedisModuleCommandHistoryEntry>(),
        sizeof_keyspec: std::mem::size_of::<raw::RedisModuleCommandKeySpec>(),
        sizeof_arg: std::mem::size_of::<raw::RedisModuleCommandArg>(),
    };
    let read = || KeySpecFlags::READ_ONLY | KeySpecFlags::ACCESS;
    let update = || KeySpecFlags::READ_WRITE | KeySpecFlags::ACCESS | KeySpecFlags::UPDATE;
    let delete = KeySpecFlags::READ_WRITE | KeySpecFlags::ACCESS | KeySpecFlags::DELETE;
    for (name, arity, flags) in [
        (c"rdf.query", -3, read()),
        (c"rdf.insert", -3, update()),
        (c"rdf.bulk_insert", -3, update()),
        (c"rdf.delete", -5, delete),
        (c"rdf.update", -3, update()),
        (c"rdf.infer", -2, update()),
        (c"rdf.validate", -2, read()),
        (c"rdf.export", -2, read()),
    ] {
        let command = unsafe { get_command(ctx.ctx, name.as_ptr()) };
        if command.is_null() {
            return Err(ValkeyError::String(format!("Unknown command {name:?}")));
        }

        let mut keys = get_redis_key_spec(vec![KeySpec::new(
            None,
            flags,
            BeginSearch::new_index(1),
            FindKeys::new_range(0, 1, 0),
        )]);
        let info = raw::RedisModuleCommandInfo {
            version: &version,
            summary: std::ptr::null(),
            complexity: std::ptr::null(),
            since: std::ptr::null(),
            history: std::ptr::null_mut(),
            tips: std::ptr::null(),
            arity,
            key_specs: keys.as_mut_ptr(),
            args: std::ptr::null_mut(),
        };
        // Valkey copies the command information and key specs before returning.
        if unsafe { set_command_info(command, &info) } != raw::Status::Ok as i32 {
            return Err(ValkeyError::String(format!(
                "Failed to set key spec for {name:?}"
            )));
        }
    }
    Ok(())
}

fn deinit(_ctx: &Context) -> Status {
    commands::stop_query_threads();
    Status::Ok
}

/// The version of the loaded `FalkorDB` module, such as 60401 for 6.4.1, or 0 if it has none
fn falkordb_version(ctx: &Context) -> Option<i64> {
    match ctx.call("MODULE", &["LIST"]) {
        Ok(ValkeyValue::Array(modules)) => modules.iter().find_map(version_of_falkordb),
        _ => None,
    }
}

/// `module` has pairs, as in `["name", "graph", "ver", 60401, ...]`.
fn version_of_falkordb(module: &ValkeyValue) -> Option<i64> {
    let ValkeyValue::Array(module) = module else {
        return None;
    };
    let value_of = |name: &str| {
        module
            .as_chunks::<2>()
            .0
            .iter()
            .find_map(|pair| match &pair[0] {
                ValkeyValue::SimpleString(key) | ValkeyValue::BulkString(key) if key == name => {
                    Some(&pair[1])
                }
                _ => None,
            })
    };
    let (ValkeyValue::SimpleString(name) | ValkeyValue::BulkString(name)) = value_of("name")?
    else {
        return None;
    };
    let name = name.to_lowercase();
    (name.contains("graph") || name.contains("falkor")).then(|| match value_of("ver") {
        Some(ValkeyValue::Integer(version)) => *version,
        _ => 0,
    })
}

/// Parse semantic data command
fn rdf_parse(_ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    if args.len() < 2 {
        return Err(ValkeyError::WrongArity);
    }

    let input = args[1].try_as_str()?;

    // TODO: Implement actual parsing and mapping
    log::debug!("Parsing RDF data: {input}");

    Ok("OK".into())
}

valkey_module! {
    name: "falkorsemantic",
    version: 1,
    allocator: (Allocator, Allocator),
    data_types: [],
    init: init,
    deinit: deinit,
    commands: [
        ["rdf.parse", rdf_parse, "readonly", 0, 0, 0],
        ["rdf.insert", commands::rdf_insert, "write", 1, 1, 1],
        ["rdf.bulk_insert", commands::rdf_bulk_insert, "write", 1, 1, 1],
        ["rdf.delete", commands::rdf_delete, "write", 1, 1, 1],
        ["rdf.namespaces", commands::rdf_namespaces, "write", 0, 0, 0],
        ["rdf.graph", commands::rdf_graph, "write getkeys-api no-mandatory-keys", 0, 0, 0],
        ["rdf.query", commands::rdf_query, "readonly", 1, 1, 1],
        ["rdf.update", commands::rdf_update, "write", 1, 1, 1],
        ["rdf.infer", commands::rdf_infer, "write", 1, 1, 1],
        ["rdf.validate", commands::rdf_validate, "readonly", 1, 1, 1],
        ["rdf.export", commands::rdf_export, "readonly", 1, 1, 1],
    ],
}
