//! Utility functions for command handlers

use valkey_module::{
    raw, CallOptionsBuilder, CallResult, Context, ValkeyError, ValkeyResult, ValkeyValue,
};

/// Reject graph keys that the graph engine cannot use as binary-safe keys.
pub(super) fn validate_graph_key(key: &str) -> Result<(), ValkeyError> {
    if key.contains('\0') {
        return Err(ValkeyError::Str("Graph keys cannot contain NUL bytes"));
    }
    if key == super::rdf_graph::RDF_GRAPHS_SET {
        return Err(ValkeyError::Str(
            "rdf:graphs is reserved for the RDF graph registry",
        ));
    }
    Ok(())
}

pub fn call(ctx: &Context, command: &str, args: &[&str]) -> ValkeyResult {
    call_with_acl(ctx, command, args, false)
}

pub(super) fn call_replicated(ctx: &Context, command: &str, args: &[&str]) -> ValkeyResult {
    call_with_acl(ctx, command, args, true)
}

fn call_with_acl(ctx: &Context, command: &str, args: &[&str], replicate: bool) -> ValkeyResult {
    let user = ctx.get_current_user();
    if user.inner.is_null() {
        return Err(ValkeyError::Str(
            "NOPERM No Valkey user for internal command",
        ));
    }

    let _user_scope = ctx.authenticate_user(&user)?;
    let options = CallOptionsBuilder::new().verify_acl().errors_as_replies();
    let options = if replicate {
        options.replicate()
    } else {
        options
    }
    .build();
    let result: CallResult<'static> = ctx.call_ext(command, &options, args);
    result.map_or_else(
        |err| Err(ValkeyError::from(err)),
        |reply| Ok((&reply).into()),
    )
}

/// Remove a graph that the running command has created and not filled. The user needs no
/// permission to delete keys for this.
pub(super) fn remove_empty_graph(ctx: &Context, key: &str) -> Result<(), ValkeyError> {
    let options = CallOptionsBuilder::new()
        .replicate()
        .errors_as_replies()
        .build();
    let result: CallResult<'static> = ctx.call_ext("DEL", &options, &[key]);
    result.map(drop).map_err(ValkeyError::from)
}

pub fn check_command_permissions(
    ctx: &Context,
    command: &str,
    args: &[&str],
) -> Result<(), ValkeyError> {
    let (Some(get_user), Some(check), Some(free_user)) = (unsafe {
        (
            raw::RedisModule_GetModuleUserFromUserName,
            raw::RedisModule_ACLCheckCommandPermissions,
            raw::RedisModule_FreeModuleUser,
        )
    }) else {
        return Err(ValkeyError::Str(
            "NOPERM Valkey command ACL API unavailable",
        ));
    };
    let name = ctx.get_current_user();
    if name.inner.is_null() {
        return Err(ValkeyError::Str(
            "NOPERM No Valkey user for internal command",
        ));
    }

    let command_args: Vec<_> = std::iter::once(command)
        .chain(args.iter().copied())
        .map(|arg| ctx.create_string(arg.as_bytes()))
        .collect();
    let mut argv: Vec<_> = command_args.iter().map(|arg| arg.inner).collect();

    // The current user name and all command arguments are valid for the permission check.
    let user = unsafe { get_user(name.inner) };
    if user.is_null() {
        return Err(ValkeyError::Str("NOPERM Valkey user is unavailable"));
    }
    let status = unsafe { check(user, argv.as_mut_ptr(), argv.len() as i32) };
    unsafe { free_user(user) };
    if status != raw::Status::Ok as i32 {
        return Err(ValkeyError::String(format!(
            "NOPERM Valkey ACL denied internal command '{command}'"
        )));
    }
    Ok(())
}

pub fn key_at_pos(ctx: &Context, position: i32, flags: u32) {
    // On versions without the flags API, Valkey can still discover the key position.
    if let Some(key_at_pos) = unsafe { raw::RedisModule_KeyAtPosWithFlags } {
        unsafe { key_at_pos(ctx.ctx, position, flags as i32) };
    } else {
        ctx.key_at_pos(position);
    }
}

/// Scan for namespace string keys matching a literal prefix.
///
/// SCAN is preferred over KEYS for production use because:
/// - KEYS blocks Redis while scanning all keys (O(n) blocking)
/// - SCAN is incremental and returns results in batches
///
/// Returns a vector of matching key names as strings.
pub fn scan_keys(ctx: &Context, prefix: &str) -> Result<Vec<String>, ValkeyError> {
    let mut pattern = String::new();
    for ch in prefix.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '\\') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push('*');
    let mut keys = Vec::new();
    let mut cursor = "0".to_string();

    loop {
        let result = call(
            ctx,
            "SCAN",
            &[&cursor, "MATCH", &pattern, "COUNT", "100", "TYPE", "string"],
        )?;

        match result {
            ValkeyValue::Array(arr) if arr.len() >= 2 => {
                // First element is the next cursor
                cursor = match &arr[0] {
                    ValkeyValue::SimpleString(s) | ValkeyValue::BulkString(s) => s.clone(),
                    ValkeyValue::Integer(i) => i.to_string(),
                    _ => break,
                };

                // Second element is the array of keys
                if let ValkeyValue::Array(key_arr) = &arr[1] {
                    for key in key_arr {
                        match key {
                            ValkeyValue::SimpleString(k) | ValkeyValue::BulkString(k)
                                if k.strip_prefix(prefix)
                                    .is_some_and(|suffix| !suffix.contains(':')) =>
                            {
                                keys.push(k.clone());
                            }
                            _ => {}
                        }
                    }
                }

                // If cursor is "0", we've completed the full iteration
                if cursor == "0" {
                    break;
                }
            }
            _ => break,
        }
    }

    Ok(keys)
}

#[cfg(test)]
mod tests {
    // Note: scan_keys requires a Redis context to test
    // Integration tests should be in a separate test module
}
