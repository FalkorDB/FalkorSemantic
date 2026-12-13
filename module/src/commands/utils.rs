//! Utility functions for command handlers

use redis_module::{
    raw, CallOptionsBuilder, CallResult, Context, RedisError, RedisResult, RedisString, RedisValue,
};

pub fn call(ctx: &Context, command: &str, args: &[&str]) -> RedisResult {
    let current_user = ctx.get_current_user();
    let user = unsafe { raw::RedisModule_GetModuleUserFromUserName.unwrap()(current_user.inner) };
    if user.is_null() {
        return Err(RedisError::String(format!(
            "Unable to resolve Valkey user for internal command '{command}'"
        )));
    }

    let mut command_args = Vec::with_capacity(args.len() + 1);
    command_args.push(ctx.create_string(command.as_bytes().to_vec()));
    command_args.extend(
        args.iter()
            .map(|arg| ctx.create_string(arg.as_bytes().to_vec())),
    );
    let mut argv: Vec<*mut raw::RedisModuleString> = command_args
        .iter()
        .map(|arg: &RedisString| arg.inner)
        .collect();
    let permission = unsafe {
        raw::RedisModule_ACLCheckCommandPermissions.unwrap()(
            user,
            argv.as_mut_ptr(),
            argv.len() as i32,
        )
    };
    unsafe {
        raw::RedisModule_FreeModuleUser.unwrap()(user);
    }
    if permission != raw::Status::Ok as i32 {
        return Err(RedisError::String(format!(
            "Valkey ACL denied internal command '{command}'"
        )));
    }

    let _user_scope = ctx.authenticate_user(&current_user)?;
    let options = CallOptionsBuilder::new().verify_acl().build();
    let result: CallResult<'static> = ctx.call_ext(command, &options, args);
    result.map_or_else(|e| Err(RedisError::from(e)), |v| Ok((&v).into()))
}

/// Scan for keys matching a pattern using SCAN (non-blocking)
///
/// SCAN is preferred over KEYS for production use because:
/// - KEYS blocks Redis while scanning all keys (O(n) blocking)
/// - SCAN is incremental and returns results in batches
///
/// Returns a vector of matching key names as strings.
pub fn scan_keys(ctx: &Context, pattern: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut cursor = "0".to_string();

    loop {
        // SCAN cursor MATCH pattern COUNT 100
        let result = call(ctx, "SCAN", &[&cursor, "MATCH", pattern, "COUNT", "100"]);

        match result {
            Ok(RedisValue::Array(arr)) if arr.len() >= 2 => {
                // First element is the next cursor
                cursor = match &arr[0] {
                    RedisValue::SimpleString(s) | RedisValue::BulkString(s) => s.clone(),
                    RedisValue::Integer(i) => i.to_string(),
                    _ => break,
                };

                // Second element is the array of keys
                if let RedisValue::Array(key_arr) = &arr[1] {
                    for key in key_arr {
                        match key {
                            RedisValue::SimpleString(k) | RedisValue::BulkString(k) => {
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

    keys
}

#[cfg(test)]
mod tests {
    // Note: scan_keys requires a Redis context to test
    // Integration tests should be in a separate test module
}
