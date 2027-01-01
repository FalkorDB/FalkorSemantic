//! Utility functions for command handlers

use std::cell::{Cell, RefCell};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use valkey_module::{
    raw, CallOptionsBuilder, CallResult, Context, ContextFlags, PromiseCallReply, ValkeyError,
    ValkeyResult, ValkeyString, ValkeyValue,
};

use super::changes;

static FALKORDB_VERSION: AtomicI64 = AtomicI64::new(0);

/// Remember the version of the `FalkorDB` module, such as 60401 for 6.4.1.
pub fn set_falkordb_version(version: i64) {
    FALKORDB_VERSION.store(version, Ordering::Relaxed);
}

pub(super) fn falkordb_version() -> i64 {
    FALKORDB_VERSION.load(Ordering::Relaxed)
}

/// The start of the key of a [`WorkingCopy`].
const COPY_PREFIX: &str = "rdf:copy:";

thread_local! {
    /// The user of the client, while a command runs without a client in its context
    static CLIENT_USER: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
    /// Whether the running [`single_command`] has changed a graph
    static HAS_CHANGED: Cell<Option<bool>> = const { Cell::new(None) };
    /// The keys of the active working copy and of its graph
    static WORKING_COPY: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
}

/// A copy of a graph that takes all changes of a command and then replaces the graph, so that
/// an error changes nothing and no other client sees a part of the changes.
///
/// The copy has a key that the user may have no access to. While it is active, [`call`] and
/// [`call_replicated`] check a command on the copy as if it was on the graph.
pub(super) struct WorkingCopy<'a> {
    ctx: &'a Context,
    graph: &'a str,
    key: String,
    kept: bool,
}

impl<'a> WorkingCopy<'a> {
    /// Copy the graph, or start an empty one if it does not exist.
    pub fn new(ctx: &'a Context, graph: &'a str) -> Result<Self, ValkeyError> {
        // Every command replaces its copy, so this key is free unless a client uses it.
        let key = format!("{COPY_PREFIX}{graph}");
        let exists = |key: &str| -> Result<bool, ValkeyError> {
            let reply = call_unchecked(ctx, "EXISTS", &[key], false)?;
            Ok(matches!(reply, ValkeyValue::Integer(1)))
        };
        if exists(&key)? {
            return Err(ValkeyError::String(format!("The key '{key}' is in use")));
        }
        check_command_permissions(ctx, "GRAPH.QUERY", &[graph, "RETURN 1"])?;
        let copy = Self {
            ctx,
            graph,
            key,
            kept: false,
        };
        WORKING_COPY.set(Some((copy.key.clone(), graph.to_string())));
        if exists(graph)? {
            call_unchecked(ctx, "GRAPH.COPY", &[graph, &copy.key], true)?;
        } else {
            // Reading a key that does not exist is an error, and this creates it.
            call_unchecked(ctx, "GRAPH.QUERY", &[&copy.key, "RETURN 1"], true)?;
        }
        Ok(copy)
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// Replace the graph by the copy.
    pub fn commit(mut self) -> Result<(), ValkeyError> {
        // The copy has no expiry time, and `RENAME` keeps the one of the copy.
        let expiry = call_unchecked(self.ctx, "PEXPIRETIME", &[self.graph], false)?;
        if let ValkeyValue::Integer(time) = expiry {
            if time > 0 {
                let time = time.to_string();
                call_unchecked(self.ctx, "PEXPIREAT", &[&self.key, &time], true)?;
            }
        }
        call_unchecked(self.ctx, "RENAME", &[&self.key, self.graph], true)?;
        self.kept = true;
        Ok(())
    }
}

impl Drop for WorkingCopy<'_> {
    fn drop(&mut self) {
        WORKING_COPY.set(None);
        if !self.kept {
            if let Err(error) = call_unchecked(self.ctx, "DEL", &[&self.key], true) {
                log::error!("Failed to remove the graph copy '{}': {error}", self.key);
            }
        }
    }
}

/// Run a command as this user. In a context without a client, the current user is `default`, which
/// can have more permissions than the user of the client.
pub(super) fn as_client_user<R>(user: Vec<u8>, run: impl FnOnce() -> R) -> R {
    // The main thread runs commands of other clients later, also after a panic.
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CLIENT_USER.set(None);
        }
    }
    let _reset = Reset;
    CLIENT_USER.set(Some(user));
    run()
}

/// The user of the client. Its pointer is null if there is none.
pub(super) fn client_user(ctx: &Context) -> ValkeyString {
    CLIENT_USER.with_borrow(|user| {
        user.as_ref().map_or_else(
            || ctx.get_current_user(),
            |user| ValkeyString::create_from_slice(std::ptr::null_mut(), user),
        )
    })
}

/// Whether `FalkorDB` stopped a query at its time limit. Other errors can quote text of a query.
pub(super) fn is_falkordb_timeout(error: &ValkeyError) -> bool {
    matches!(error, ValkeyError::Str(_) | ValkeyError::String(_))
        && error.to_string() == "Query timed out"
}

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
    if key.starts_with(COPY_PREFIX) {
        return Err(ValkeyError::Str(
            "Graph keys that start with rdf:copy: are reserved",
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
    if let (true, Some(graph)) = (replicate && command.starts_with("GRAPH."), args.first()) {
        count_change(ctx, graph);
    }
    let user = client_user(ctx);
    if user.inner.is_null() {
        return Err(ValkeyError::Str(
            "NOPERM No Valkey user for internal command",
        ));
    }

    let graph = WORKING_COPY.with_borrow(|copy| {
        copy.as_ref()
            .filter(|(key, _)| args.first() == Some(&key.as_str()))
            .map(|(_, graph)| graph.clone())
    });
    if let Some(graph) = graph {
        // The text of a query has no influence on the permissions.
        check_command_permissions(ctx, command, &[&graph, ""])?;
        return call_unchecked(ctx, command, args, replicate);
    }

    let _user_scope = ctx.authenticate_user(&user)?;
    let options = CallOptionsBuilder::new().verify_acl();
    call_with_options(ctx, command, args, options, replicate)
}

/// The value of a setting of `FalkorDB` that is a number
pub(super) fn falkordb_setting(ctx: &Context, name: &str) -> Option<i64> {
    let reply = call_unchecked(ctx, "GRAPH.CONFIG", &["GET", name], false).ok()?;
    match reply {
        ValkeyValue::Array(values) => match values.as_slice() {
            [_, ValkeyValue::Integer(value)] => Some(*value),
            _ => None,
        },
        _ => None,
    }
}

/// The form in which the functions here take arguments
pub(super) fn texts(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

/// Start a command that another thread can finish later. `done` gets its result in the main thread.
pub(super) fn start_call(
    ctx: &Context,
    command: &str,
    args: &[String],
    done: impl FnOnce(&Context, ValkeyResult) + 'static,
) {
    let user = client_user(ctx);
    if user.inner.is_null() {
        let error = "NOPERM No Valkey user for internal command";
        return done(ctx, Err(ValkeyError::Str(error)));
    }
    let limit = ResultLimit::of(ctx, command, args.get(1).map_or("", String::as_str));
    let done = move |ctx: &Context, result: ValkeyResult| {
        let result = result.and_then(|reply| limit.check(ctx, reply));
        done(ctx, result);
    };
    let reply = match ctx.authenticate_user(&user) {
        Ok(_user_scope) => {
            let options = CallOptionsBuilder::new().verify_acl().errors_as_replies();
            ctx.call_blocking(command, &options.build_blocking(), texts(args).as_slice())
        }
        Err(error) => return done(ctx, Err(error)),
    };
    match reply {
        PromiseCallReply::Resolved(result) => done(ctx, value_of(result)),
        PromiseCallReply::Future(future) => {
            let handler = future.set_unblock_handler(move |ctx, result| {
                // The server stops if a panic leaves this, such as for text that is not UTF-8.
                let value = catch_unwind(AssertUnwindSafe(|| value_of(result)));
                let error = ValkeyError::Str("The result of the command cannot be read");
                done(ctx, value.unwrap_or(Err(error)));
            });
            // The running command has its own reference to the handler.
            handler.dispose(ctx);
        }
    }
}

fn value_of(result: CallResult<'static>) -> ValkeyResult {
    result.map_or_else(
        |error| Err(ValkeyError::from(error)),
        |reply| Ok((&reply).into()),
    )
}

/// For each graph, how often a query could have seen only a part of the changes of a command.
/// Graphs can share a number.
static PARTIAL_CHANGES: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];

fn partial_changes_of(graph: &str) -> &'static AtomicU64 {
    let mut hasher = DefaultHasher::new();
    graph.hash(&mut hasher);
    &PARTIAL_CHANGES[hasher.finish() as usize % PARTIAL_CHANGES.len()]
}

/// If this is the same before and after a query, the query saw all changes of each command or none.
/// Read both in the main thread or with its lock.
pub(super) fn partial_changes(graph: &str) -> u64 {
    partial_changes_of(graph).load(Ordering::Relaxed)
}

/// Run a command that no other command can interrupt. Its first change alone cannot be seen in part.
///
/// Without this, or in a transaction or script, [`call_replicated`] counts every change.
pub(super) fn single_command<R>(run: impl FnOnce() -> R) -> R {
    struct Scope(Option<bool>);
    impl Drop for Scope {
        fn drop(&mut self) {
            HAS_CHANGED.set(self.0);
        }
    }
    let _scope = Scope(HAS_CHANGED.replace(Some(false)));
    run()
}

fn count_change(ctx: &Context, graph: &str) {
    let is_first = HAS_CHANGED.replace(HAS_CHANGED.get().map(|_| true)) == Some(false);
    let is_in_group = ctx
        .get_flags()
        .intersects(ContextFlags::MULTI | ContextFlags::LUA);
    if !is_first || is_in_group {
        partial_changes_of(graph).fetch_add(1, Ordering::Relaxed);
    }
}

/// Call a command without a check of the user's permissions.
fn call_unchecked(ctx: &Context, command: &str, args: &[&str], replicate: bool) -> ValkeyResult {
    call_with_options(ctx, command, args, CallOptionsBuilder::new(), replicate)
}

fn call_with_options(
    ctx: &Context,
    command: &str,
    args: &[&str],
    options: CallOptionsBuilder,
    replicate: bool,
) -> ValkeyResult {
    let options = options.errors_as_replies();
    let run = |options: CallOptionsBuilder| {
        let result: CallResult<'static> = ctx.call_ext(command, &options.build(), args);
        value_of(result)
    };
    if replicate {
        // What a change returns is not in use, and an error would come too late.
        changes::count(command, args, || run(options.replicate()))
    } else {
        let limit = ResultLimit::of(ctx, command, args.get(1).copied().unwrap_or_default());
        run(options).and_then(|reply| limit.check(ctx, reply))
    }
}

/// `FalkorDB` returns only the first rows of a result with more than `RESULTSET_SIZE`, and does not
/// tell. Answers would be wrong, and updates would change only a part of the data.
struct ResultLimit {
    is_query: bool,
    /// The `LIMIT` of the query itself
    wanted: Option<usize>,
    /// The setting before the query
    before: Option<usize>,
}

impl ResultLimit {
    fn of(ctx: &Context, command: &str, query: &str) -> Self {
        let is_query = matches!(command, "GRAPH.QUERY" | "GRAPH.RO_QUERY");
        Self {
            is_query,
            wanted: if is_query { own_limit(query) } else { None },
            before: if is_query { Self::setting(ctx) } else { None },
        }
    }

    /// A negative value is no limit.
    fn setting(ctx: &Context) -> Option<usize> {
        falkordb_setting(ctx, "RESULTSET_SIZE")?.try_into().ok()
    }

    fn check(&self, ctx: &Context, reply: ValkeyValue) -> ValkeyResult {
        let rows = match &reply {
            ValkeyValue::Array(parts) if self.is_query => match parts.as_slice() {
                [_, ValkeyValue::Array(rows), _] => rows.len(),
                _ => return Ok(reply),
            },
            _ => return Ok(reply),
        };
        if self.wanted.is_some_and(|wanted| rows >= wanted) {
            return Ok(reply);
        }
        // Another client can change the setting while the query runs.
        let limit = self.before.into_iter().chain(Self::setting(ctx)).min();
        match limit {
            Some(limit) if rows >= limit => Err(ValkeyError::String(format!(
                "The result can be incomplete, because it has as many rows as FalkorDB's setting \
                 RESULTSET_SIZE allows ({limit}). Run GRAPH.CONFIG SET RESULTSET_SIZE -1"
            ))),
            _ => Ok(reply),
        }
    }
}

/// The `LIMIT` at the end of a query. After a `UNION`, it would be the one of the last part only.
fn own_limit(query: &str) -> Option<usize> {
    let (rest, limit) = query.trim_end().rsplit_once("LIMIT ")?;
    let limit = limit.parse().ok()?;
    let mut depth = 0;
    let mut quote = None;
    let mut is_escaped = false;
    for (i, c) in rest.char_indices() {
        match (quote, c) {
            _ if is_escaped => is_escaped = false,
            (Some('"' | '\''), '\\') => is_escaped = true,
            (Some(end), _) if c == end => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'' | '`') => quote = Some(c),
            (None, '{') => depth += 1,
            (None, '}') => depth -= 1,
            (None, 'U') if depth == 0 && is_word_at(rest, i, "UNION") => return None,
            (None, _) => {}
        }
    }
    Some(limit)
}

/// Whether this word starts at `at`, and is not a part of a longer name.
fn is_word_at(text: &str, at: usize, word: &str) -> bool {
    let is_name = |c: char| c.is_alphanumeric() || c == '_';
    !text[..at].ends_with(is_name)
        && text[at..]
            .strip_prefix(word)
            .is_some_and(|rest| !rest.starts_with(is_name))
}

/// Remove a graph that the running command has created and not filled. The user needs no
/// permission to delete keys for this.
pub(super) fn remove_empty_graph(ctx: &Context, key: &str) -> Result<(), ValkeyError> {
    call_unchecked(ctx, "DEL", &[key], true).map(drop)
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
    let name = client_user(ctx);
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

/// For commands that only read, but share their code with one that writes
pub(super) fn check_only_lists(subcommand: Option<&ValkeyString>) -> Result<(), ValkeyError> {
    let subcommand = subcommand.ok_or(ValkeyError::WrongArity)?.try_as_str()?;
    if subcommand.eq_ignore_ascii_case("LIST") {
        Ok(())
    } else {
        Err(ValkeyError::String(format!(
            "Unknown subcommand '{subcommand}'. This command only supports LIST"
        )))
    }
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
    use super::own_limit;

    #[test]
    fn only_a_limit_of_the_whole_query_counts() {
        for (query, limit) in [
            ("MATCH (n) RETURN n\nSKIP 2\nLIMIT 10", Some(10)),
            ("MATCH (n) RETURN n LIMIT 10 ", Some(10)),
            ("MATCH (n) WITH n LIMIT 10 RETURN n", None),
            ("MATCH (n) RETURN 'LIMIT 10'", None),
            (
                "RETURN 1 AS n UNION ALL MATCH (m) RETURN m AS n LIMIT 10",
                None,
            ),
            ("MATCH (n) RETURN n", None),
            (
                "CALL { RETURN 1 AS n UNION RETURN 2 AS n } RETURN n LIMIT 10",
                Some(10),
            ),
            (r#"MATCH (n {v: "a\" UNION "}) RETURN n LIMIT 10"#, Some(10)),
            ("MATCH (`UNION`) RETURN 1 LIMIT 10", Some(10)),
            ("MATCH (n) RETURN n AS UNIONED LIMIT 10", Some(10)),
            ("MATCH (n) RETURN n AS MY_UNION LIMIT 10", Some(10)),
            ("MATCH (n) RETURN n AS UNION2 LIMIT 10", Some(10)),
            ("RETURN 1 AS n\nUNION\nRETURN 2 AS n LIMIT 10", None),
        ] {
            assert_eq!(own_limit(query), limit, "{query}");
        }
    }
}
