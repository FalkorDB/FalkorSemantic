//! End-to-End Tests for FalkorSemantic Redis Module
//!
//! These tests verify the FalkorSemantic module works correctly when
//! loaded into Redis. They test the full stack from Redis commands
//! through to the parser and back.
//!
//! # Running Tests
//!
//! ## Option 1: Manual Redis Setup
//! ```bash
//! # Build the module
//! cargo build -p falkorsemantic-module
//!
//! # Start FalkorDB with the FalkorSemantic module (in another terminal)
//! docker run --rm -p 6399:6379 -v "$(pwd)/target:/target" --entrypoint redis-server \
//!   falkordb/falkordb:6.2.0 --protected-mode no --loadmodule /var/lib/falkordb/bin/falkordb.so \
//!   --loadmodule /target/debug/libfalkorsemantic_module.so
//!
//! # Run the tests
//! TEST_REDIS_PORT=6399 cargo test --test e2e -- --test-threads=1
//! ```
//!
//! ## Option 2: Automatic (tests manage Redis lifecycle)
//! ```bash
//! cargo build -p falkorsemantic-module
//! cargo test --test e2e -- --test-threads=1
//! ```
//!
//! When using a separately started container, set `TEST_REDIS_FIXTURE_DIR` to a host
//! directory, mount it at `/rdf-fixtures`, and set `RDF_BULK_INSERT_ALLOWED_DIR=/rdf-fixtures`
//! in the container for tests that load RDF files.
//!
//! Note: Tests are ignored by default. Use `--ignored` to run them:
//! ```bash
//! cargo test --test e2e -- --ignored --test-threads=1
//! ```

use std::env;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::Duration;

use redis::{Connection, RedisResult};

/// Default port for test Redis instance
const DEFAULT_TEST_PORT: u16 = 6399;

/// FalkorDB Docker image used when tests manage the server lifecycle
const FALKORDB_IMAGE: &str = "falkordb/falkordb:6.2.0";

/// Path of the FalkorDB module inside the image
const FALKORDB_MODULE_PATH: &str = "/var/lib/falkordb/bin/falkordb.so";

/// How long to wait for Redis to start
const REDIS_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Get the test Redis port from environment or use default
fn get_test_port() -> u16 {
    env::var("TEST_REDIS_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(DEFAULT_TEST_PORT)
}

/// Get the path to the compiled module
fn get_module_path() -> PathBuf {
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string()));
    let workspace_dir = manifest_dir
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest_dir.clone());

    let mut target_dirs = Vec::new();
    if let Ok(target_dir) = env::var("CARGO_TARGET_DIR") {
        let target_dir = PathBuf::from(target_dir);
        if target_dir.is_absolute() {
            target_dirs.push(target_dir);
        } else {
            target_dirs.push(workspace_dir.join(&target_dir));
            target_dirs.push(manifest_dir.join(&target_dir));
        }
    }

    target_dirs.push(workspace_dir.join("target"));
    target_dirs.push(workspace_dir.join("target/llvm-cov-target"));
    target_dirs.push(manifest_dir.join("target"));
    target_dirs.push(manifest_dir.join("target/llvm-cov-target"));

    // Try debug first, then release.
    for target_dir in &target_dirs {
        let debug_path = target_dir.join("debug/libfalkorsemantic_module.so");
        if debug_path.exists() {
            return debug_path;
        }
    }

    for target_dir in &target_dirs {
        let release_path = target_dir.join("release/libfalkorsemantic_module.so");
        if release_path.exists() {
            return release_path;
        }
    }

    // Return a likely debug path for a helpful error message.
    workspace_dir.join("target/debug/libfalkorsemantic_module.so")
}

/// Check if Redis is available on the test port
fn redis_is_available(port: u16) -> bool {
    TcpStream::connect(format!("127.0.0.1:{}", port)).is_ok()
}

/// Wait for Redis and its required modules to become available
fn wait_for_required_modules(port: u16, timeout: Duration) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if redis_is_available(port) && TestRedisServer::verify_required_modules_loaded(port) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Managed Redis server for testing
struct TestRedisServer {
    container_name: Option<String>,
    port: u16,
}

impl TestRedisServer {
    /// Start a new FalkorDB container with the FalkorSemantic module.
    fn start() -> Result<Self, String> {
        let port = get_test_port();

        // Check if Redis is already running on this port
        if redis_is_available(port) {
            // Verify required modules are loaded.
            if Self::verify_required_modules_loaded(port) {
                return Ok(Self {
                    container_name: None,
                    port,
                });
            } else {
                return Err(format!(
                    "Redis is running on port {} but required modules (falkordb + falkorsemantic) are not loaded",
                    port
                ));
            }
        }

        if env::var_os("TEST_REDIS_EXTERNAL_ONLY").is_some() {
            return Err(format!(
                "Required external Redis is unavailable on port {port}"
            ));
        }

        let module_path = get_module_path();
        if !module_path.exists() {
            return Err(format!(
                "Module not found at {:?}. Run 'cargo build -p falkorsemantic-module' first.",
                module_path
            ));
        }

        let module_dir = module_path
            .parent()
            .ok_or_else(|| format!("Invalid module path: {:?}", module_path))?;
        let module_file = module_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("Invalid module file name: {:?}", module_path))?;
        let container_name = format!("falkorsemantic-e2e-{}", port);

        // Clean up any stale container with the same name.
        let _ = Command::new("docker")
            .args(["rm", "-f", &container_name])
            .output();

        // Start FalkorDB with the semantic module loaded.
        let output = Command::new("docker")
            .args([
                "run",
                "-d",
                "--rm",
                "--name",
                &container_name,
                "-p",
                &format!("{}:6379", port),
                "-v",
                &format!("{}:/target", module_dir.display()),
                "-e",
                "RDF_BULK_INSERT_ALLOWED_DIR=/target",
                // The image's run.sh ignores container args, so start the
                // server directly and load FalkorDB before FalkorSemantic.
                "--entrypoint",
                "redis-server",
                FALKORDB_IMAGE,
                "--protected-mode",
                "no",
                "--loadmodule",
                FALKORDB_MODULE_PATH,
                "--loadmodule",
                &format!("/target/{}", module_file),
                "--loglevel",
                "warning",
                "--save",
                "",
                "--appendonly",
                "no",
            ])
            .output()
            .map_err(|e| format!("Failed to start FalkorDB container: {}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            return Err(format!(
                "Failed to start FalkorDB container with Docker: {}",
                stderr.trim()
            ));
        }

        // Wait for Redis to start
        if !wait_for_required_modules(port, REDIS_STARTUP_TIMEOUT) {
            let logs = Command::new("docker")
                .args(["logs", &container_name])
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_else(|| "<failed to collect container logs>".to_string());
            let _ = Command::new("docker")
                .args(["stop", &container_name])
                .output();
            return Err(format!(
                "Redis and required modules failed to start within {:?}. Docker logs:\n{}",
                REDIS_STARTUP_TIMEOUT, logs
            ));
        }

        Ok(Self {
            container_name: Some(container_name),
            port,
        })
    }

    /// Verify that the FalkorSemantic module is loaded
    fn verify_module_loaded(port: u16) -> bool {
        Self::module_loaded(port, "falkorsemantic")
    }

    /// Verify that both FalkorDB and FalkorSemantic modules are loaded.
    fn verify_required_modules_loaded(port: u16) -> bool {
        // FalkorDB registers itself under the module name "graph".
        Self::module_loaded(port, "graph") && Self::module_loaded(port, "falkorsemantic")
    }

    fn module_loaded(port: u16, module_name: &str) -> bool {
        let client = match redis::Client::open(format!("redis://127.0.0.1:{}/", port)) {
            Ok(c) => c,
            Err(_) => return false,
        };
        let mut con = match client.get_connection() {
            Ok(c) => c,
            Err(_) => return false,
        };

        // MODULE LIST returns an array of arrays with key-value pairs
        let result: RedisResult<Vec<redis::Value>> =
            redis::cmd("MODULE").arg("LIST").query(&mut con);
        match result {
            Ok(modules) => {
                for module in modules {
                    if let redis::Value::Array(fields) = module {
                        // Check each field pair for "name" -> "falkorsemantic"
                        let mut iter = fields.iter();
                        while let Some(key) = iter.next() {
                            let is_name_key = match key {
                                redis::Value::BulkString(k) => k == b"name",
                                redis::Value::SimpleString(s) => s == "name",
                                _ => false,
                            };
                            if is_name_key {
                                if let Some(val) = iter.next() {
                                    let matches = match val {
                                        redis::Value::BulkString(v) => v == module_name.as_bytes(),
                                        redis::Value::SimpleString(s) => s == module_name,
                                        _ => false,
                                    };
                                    if matches {
                                        return true;
                                    }
                                }
                            } else {
                                // Skip the value for other keys
                                iter.next();
                            }
                        }
                    }
                }
                false
            }
            Err(_) => false,
        }
    }

    /// Get a Redis connection
    fn connection(&self) -> Result<Connection, String> {
        let client = redis::Client::open(format!("redis://127.0.0.1:{}/", self.port))
            .map_err(|e| format!("Failed to create Redis client: {}", e))?;
        client
            .get_connection()
            .map_err(|e| format!("Failed to connect to Redis: {}", e))
    }

    /// Get the port
    fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for TestRedisServer {
    fn drop(&mut self) {
        if let Some(container_name) = self.container_name.take() {
            let _ = Command::new("docker")
                .args(["rm", "-f", &container_name])
                .output();
        }
    }
}

/// Test fixture that provides a Redis connection
struct TestContext {
    server: TestRedisServer,
    conn: Connection,
    acl_users: Vec<String>,
    registered_graphs: Vec<String>,
}

impl TestContext {
    fn new() -> Result<Self, String> {
        let start = || {
            let server = TestRedisServer::start()?;
            let conn = server.connection()?;
            Ok(Self {
                server,
                conn,
                acl_users: Vec::new(),
                registered_graphs: Vec::new(),
            })
        };
        if env::var_os("TEST_REDIS_EXTERNAL_ONLY").is_some() {
            start().map_err(|error| format!("External E2E fixture unavailable: {error}"))
        } else {
            start()
        }
    }

    fn conn(&mut self) -> &mut Connection {
        &mut self.conn
    }

    #[allow(dead_code)]
    fn port(&self) -> u16 {
        self.server.port()
    }
}

/// Appends a record to `TEST_REDIS_TRANSPORT_FAILURE_LOG` when a test connection is
/// closed or gets no reply to `PING`. Tests may discard or summarize Redis
/// errors, so this lets the coverage runner reject lost connections without
/// relying on the failure text a test prints. Returns whether a failure was recorded.
fn record_transport_failure(conn: &mut Connection) -> bool {
    let Some(path) = env::var_os("TEST_REDIS_TRANSPORT_FAILURE_LOG") else {
        return false;
    };
    let probe_timeout = Some(Duration::from_secs(10));
    let failure = if !redis::ConnectionLike::is_open(conn) {
        "connection closed".to_string()
    } else if let Err(error) = conn
        .set_read_timeout(probe_timeout)
        .and_then(|()| conn.set_write_timeout(probe_timeout))
    {
        format!("could not bound the PING probe: {error}")
    } else {
        match redis::cmd("PING").query::<String>(conn) {
            Ok(reply) if reply == "PONG" => return false,
            // Any server reply, such as an ACL denial of PING, proves the transport works.
            Err(error) if matches!(error.kind(), redis::ErrorKind::Server(_)) => return false,
            Ok(reply) => format!("unexpected PING reply {reply:?}"),
            Err(error) => error.to_string(),
        }
    };
    let test = thread::current().name().unwrap_or("unknown").to_string();
    eprintln!("Redis transport failure in {test}: {failure}");
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| {
            use std::io::Write;
            writeln!(file, "{test}: {failure}")
        });
    if let Err(error) = written {
        eprintln!("Could not record the Redis transport failure: {error}");
    }
    true
}

impl Drop for TestContext {
    fn drop(&mut self) {
        // The first probe also bounds the cleanup commands below with its timeouts.
        let lost = record_transport_failure(&mut self.conn);
        if !self.acl_users.is_empty() {
            let result: RedisResult<()> = redis::cmd("ACL")
                .arg("DELUSER")
                .arg(&self.acl_users)
                .query(&mut self.conn);
            if let Err(error) = result {
                eprintln!("Could not remove test ACL users: {error}");
            }
        }
        for graph in &self.registered_graphs {
            let result: RedisResult<()> = redis::cmd("RDF.GRAPH")
                .arg("DROP")
                .arg(graph)
                .query(&mut self.conn);
            if let Err(error) = result {
                eprintln!("Could not drop test graph {graph}: {error}");
            }
        }
        if !lost {
            record_transport_failure(&mut self.conn);
        }
    }
}

// ============================================================================
// Tests
// ============================================================================

mod module_loading {
    use super::*;

    #[test]
    #[ignore]
    fn test_module_is_loaded() {
        let ctx = TestContext::new().expect("Failed to create test context");
        assert!(
            TestRedisServer::verify_module_loaded(ctx.port()),
            "FalkorSemantic module should be loaded"
        );
    }

    #[test]
    #[ignore]
    fn test_module_version() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let result: RedisResult<Vec<redis::Value>> =
            redis::cmd("MODULE").arg("LIST").query(ctx.conn());

        let modules = result.expect("MODULE LIST should succeed");

        // Find our module and check version
        let mut found = false;
        for module in modules {
            if let redis::Value::Array(fields) = module {
                let fields_str: Vec<String> = fields
                    .iter()
                    .filter_map(|v| match v {
                        redis::Value::BulkString(b) => String::from_utf8(b.clone()).ok(),
                        redis::Value::Int(i) => Some(i.to_string()),
                        _ => None,
                    })
                    .collect();

                if fields_str.contains(&"falkorsemantic".to_string()) {
                    found = true;
                    // Version should be 1
                    assert!(
                        fields_str.contains(&"1".to_string()),
                        "Module version should be 1"
                    );
                }
            }
        }
        assert!(found, "falkorsemantic module should be in MODULE LIST");
    }
}

mod rdf_command_metadata_and_acl {
    use super::*;

    fn command_keys(
        conn: &mut Connection,
        command: &str,
        args: &[&str],
    ) -> RedisResult<Vec<String>> {
        redis::cmd("COMMAND")
            .arg("GETKEYS")
            .arg(command)
            .arg(args)
            .query(conn)
    }

    fn assert_no_command_keys(conn: &mut Connection, command: &str, args: &[&str]) {
        match command_keys(conn, command, args) {
            Ok(keys) => assert!(
                keys.is_empty(),
                "{command} unexpectedly reported keys: {keys:?}"
            ),
            Err(error) => assert!(
                error
                    .to_string()
                    .to_ascii_lowercase()
                    .contains("no key arguments"),
                "{command} should report no keys: {error}"
            ),
        }
    }

    fn command_keys_and_flags(
        conn: &mut Connection,
        command: &str,
        args: &[&str],
    ) -> RedisResult<Vec<(String, Vec<String>)>> {
        redis::cmd("COMMAND")
            .arg("GETKEYSANDFLAGS")
            .arg(command)
            .arg(args)
            .query(conn)
    }

    /// An ACL user's connection, probed on drop like the fixture's own connection so
    /// that a lost connection cannot pass as a permission denial.
    struct AclConnection(Connection);

    impl std::ops::Deref for AclConnection {
        type Target = Connection;

        fn deref(&self) -> &Connection {
            &self.0
        }
    }

    impl std::ops::DerefMut for AclConnection {
        fn deref_mut(&mut self) -> &mut Connection {
            &mut self.0
        }
    }

    impl Drop for AclConnection {
        fn drop(&mut self) {
            record_transport_failure(&mut self.0);
        }
    }

    fn user_connection(port: u16, username: &str, password: &str) -> AclConnection {
        AclConnection(
            redis::Client::open(format!("redis://{username}:{password}@127.0.0.1:{port}/"))
                .expect("valid Redis URL")
                .get_connection()
                .expect("ACL user should authenticate"),
        )
    }

    fn assert_noperm<T: std::fmt::Debug>(result: RedisResult<T>, context: &str) {
        match result {
            Ok(value) => panic!("{context}: unexpectedly succeeded with {value:?}"),
            Err(error) => assert_eq!(
                error.kind(),
                redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
                "{context}: {error}"
            ),
        }
    }

    fn set_acl_user(
        ctx: &mut TestContext,
        username: &str,
        password: &str,
        key_pattern: &str,
        commands: &[&str],
    ) {
        let mut command = redis::cmd("ACL");
        command
            .arg("SETUSER")
            .arg(username)
            .arg("reset")
            .arg("on")
            .arg(format!(">{password}"))
            .arg(key_pattern);
        for acl_command in commands {
            command.arg(acl_command);
        }
        let result: RedisResult<String> = command.query(ctx.conn());
        assert_eq!(result.expect("ACL SETUSER should succeed"), "OK");
        if !ctx.acl_users.iter().any(|user| user == username) {
            ctx.acl_users.push(username.to_string());
        }
    }

    #[test]
    #[ignore]
    fn test_command_key_discovery_and_access_flags() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        assert_no_command_keys(ctx.conn(), "RDF.PARSE", &["RDF data"]);
        assert_eq!(
            command_keys(
                ctx.conn(),
                "RDF.QUERY",
                &[
                    "query_graph",
                    "SELECT ?s WHERE { ?s ?p ?o }",
                    "FORMAT",
                    "json"
                ]
            )
            .unwrap(),
            vec!["query_graph"]
        );
        assert_eq!(
            command_keys(
                ctx.conn(),
                "RDF.INSERT",
                &["insert_graph", "<s> <p> <o> .", "FORMAT", "ntriples"]
            )
            .unwrap(),
            vec!["insert_graph"]
        );
        assert_eq!(
            command_keys(
                ctx.conn(),
                "RDF.BULK_INSERT",
                &["bulk_graph", "/tmp/data.nt", "FORMAT", "ntriples"]
            )
            .unwrap(),
            vec!["bulk_graph"]
        );
        assert_eq!(
            command_keys(
                ctx.conn(),
                "RDF.DELETE",
                &[
                    "delete_graph",
                    "*",
                    "*",
                    "*",
                    "GRAPH",
                    "http://example.org/graph",
                    "ORPHANS"
                ]
            )
            .unwrap(),
            vec!["delete_graph"]
        );
        for args in [
            &["namespace_graph", "ADD", "ex", "http://example.org/"][..],
            &["namespace_graph", "LIST"],
            &["namespace_graph", "REMOVE", "ex"],
        ] {
            assert_no_command_keys(ctx.conn(), "RDF.NAMESPACES", args);
        }
        for subcommand in ["CREATE", "DROP", "CLEAR"] {
            assert_eq!(
                command_keys(ctx.conn(), "RDF.GRAPH", &[subcommand, "graph_name"]).unwrap(),
                vec!["graph_name"]
            );
        }
        assert_no_command_keys(ctx.conn(), "RDF.GRAPH", &["LIST"]);

        let query_flags = command_keys_and_flags(
            ctx.conn(),
            "RDF.QUERY",
            &[
                "query_graph",
                "SELECT ?s WHERE { ?s ?p ?o }",
                "FORMAT",
                "json",
            ],
        );
        match query_flags {
            Ok(keys) => {
                assert_eq!(keys.len(), 1);
                assert_eq!(keys[0].0, "query_graph");
                assert!(keys[0].1.iter().any(|flag| flag.eq_ignore_ascii_case("RO")));
                let keys = command_keys_and_flags(
                    ctx.conn(),
                    "RDF.INSERT",
                    &["insert_graph", "<s> <p> <o> .", "FORMAT", "ntriples"],
                )
                .expect("GETKEYSANDFLAGS should support RDF.INSERT");
                assert_eq!(keys.len(), 1);
                assert_eq!(keys[0].0, "insert_graph");
                assert!(keys[0].1.iter().any(|flag| flag.eq_ignore_ascii_case("RW")));

                for (subcommand, expected) in [
                    ("CREATE", &["RW", "access", "update"][..]),
                    ("CLEAR", &["RW", "access", "delete"]),
                    ("DROP", &["RM", "delete"]),
                ] {
                    let keys = command_keys_and_flags(
                        ctx.conn(),
                        "RDF.GRAPH",
                        &[subcommand, "graph_name"],
                    )
                    .unwrap();
                    assert_eq!(keys.len(), 1);
                    assert_eq!(keys[0].0, "graph_name");
                    assert_eq!(keys[0].1.len(), expected.len(), "{subcommand}");
                    for flag in expected {
                        assert!(keys[0]
                            .1
                            .iter()
                            .any(|actual| actual.eq_ignore_ascii_case(flag)));
                    }
                }
            }
            Err(error) => {
                let message = error.to_string().to_ascii_lowercase();
                assert!(
                    message.contains("unknown command") || message.contains("unknown subcommand"),
                    "unexpected GETKEYSANDFLAGS error: {error}"
                );
            }
        }
    }

    #[test]
    #[ignore]
    fn test_delete_requires_namespace_read_permission_for_prefixed_names() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = format!("acl_delete_namespace_{}", std::process::id());
        let user = format!("acl_delete_writer_{}", std::process::id());
        let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();
        redis::cmd("RDF.GRAPH")
            .arg("CREATE")
            .arg(&graph)
            .query::<()>(ctx.conn())
            .unwrap();
        for (prefix, uri) in [
            ("ex", "https://example.org/"),
            ("urn", "https://example.org/ns/"),
        ] {
            redis::cmd("RDF.NAMESPACES")
                .arg(&graph)
                .arg(["ADD", prefix, uri].as_slice())
                .query::<()>(ctx.conn())
                .unwrap();
        }
        let inserted: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(&graph)
            .arg(concat!(
                "<urn:s> <https://example.org/p> <urn:o> .\n",
                "<https://example.org/ns/s> <https://example.org/p> <urn:o> .\n",
                "<https://example.org/ns/http://example.org/value> <https://example.org/p> <urn:o> .\n",
                "<mailto:a@example.org> <https://example.org/p> <urn:o> .",
            ))
            .query(ctx.conn())
            .unwrap();
        assert_eq!(inserted, [4, 4, 0]);

        set_acl_user(
            &mut ctx,
            &user,
            &password,
            &format!("~{graph}"),
            &[
                "+rdf.delete",
                "+sismember",
                "+graph.ro_query",
                "+graph.query",
                "+get",
            ],
        );
        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&user)
            .arg("~rdf:graphs")
            .arg(format!("~rdf:ns:{graph}:mailto"))
            .query::<()>(ctx.conn())
            .unwrap();
        let mut writer = user_connection(ctx.port(), &user, &password);
        let delete = |conn: &mut Connection, subject: &str, predicate: &str| {
            redis::cmd("RDF.DELETE")
                .arg(&graph)
                .arg([subject, predicate, "<urn:o>"].as_slice())
                .query::<i64>(conn)
        };

        const PREDICATE: &str = "<https://example.org/p>";
        for (subject, predicate) in [
            ("<urn:s>", "ex:p"),
            ("urn:s", PREDICATE),
            ("urn:http://example.org/value", PREDICATE),
        ] {
            let denied = delete(&mut writer, subject, predicate).unwrap_err();
            assert_eq!(
                denied.kind(),
                redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
                "{denied}"
            );
        }
        // A registered prefix wins for an authorized bare term. Angle brackets
        // select the exact IRI, and a readable missing mapping allows fallback.
        assert_eq!(delete(ctx.conn(), "urn:s", PREDICATE).unwrap(), 1);
        assert_eq!(
            delete(ctx.conn(), "urn:http://example.org/value", PREDICATE).unwrap(),
            1
        );
        assert_eq!(delete(&mut writer, "<urn:s>", PREDICATE).unwrap(), 1);
        assert_eq!(
            delete(&mut writer, "mailto:a@example.org", PREDICATE).unwrap(),
            1
        );
    }

    #[test]
    #[ignore]
    fn test_acl_dryrun_distinguishes_graph_read_and_write_key_permissions() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let suffix = std::process::id();
        let graph = format!("acl_access_{suffix}");
        let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();
        for (access, can_query, can_update, can_drop) in [
            ("R", true, false, false),
            ("W", false, false, true),
            ("RW", true, true, true),
        ] {
            let user = format!("rdf_access_{access}_{suffix}");
            set_acl_user(
                &mut ctx,
                &user,
                &password,
                &format!("%{access}~{graph}"),
                &[
                    "+rdf.query",
                    "+rdf.insert",
                    "+rdf.bulk_insert",
                    "+rdf.delete",
                    "+rdf.graph",
                    "+graph.query",
                ],
            );
            for (command, args, expected) in [
                (
                    "RDF.QUERY",
                    &[graph.as_str(), "SELECT * WHERE { ?s ?p ?o }"][..],
                    can_query,
                ),
                (
                    "RDF.INSERT",
                    &[&graph, "<urn:s> <urn:p> <urn:o> ."],
                    can_update,
                ),
                ("RDF.BULK_INSERT", &[&graph, "fixture.nt"], can_update),
                ("RDF.DELETE", &[&graph, "*", "*", "*"], can_update),
                ("RDF.GRAPH", &["CREATE", &graph], can_update),
                ("RDF.GRAPH", &["CLEAR", &graph], can_update),
                ("RDF.GRAPH", &["DROP", &graph], can_drop),
                ("GRAPH.QUERY", &[&graph, "RETURN 1"], can_update),
            ] {
                let result: String = redis::cmd("ACL")
                    .arg("DRYRUN")
                    .arg(&user)
                    .arg(command)
                    .arg(args)
                    .query(ctx.conn())
                    .unwrap();
                if expected {
                    assert_eq!(result, "OK", "{access} access to {command}");
                } else {
                    assert!(
                        result.contains("access the '") && result.contains(&graph),
                        "{access} access to {command}: {result}"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore]
    fn test_bulk_insert_denies_missing_graph_query_grant_before_file_access() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = format!("acl_bulk_{}", std::process::id());
        let user = format!("acl_bulk_writer_{}", std::process::id());
        let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();

        set_acl_user(
            &mut ctx,
            &user,
            &password,
            &format!("~{graph}"),
            &["+rdf.bulk_insert"],
        );
        let mut writer = user_connection(ctx.port(), &user, &password);
        let denied = redis::cmd("RDF.BULK_INSERT")
            .arg(&graph)
            .arg("unavailable-fixture.nt")
            .query::<Vec<i64>>(&mut writer)
            .unwrap_err();
        assert_eq!(
            denied.kind(),
            redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
            "{denied}"
        );
        assert!(denied.to_string().contains("GRAPH.QUERY"), "{denied}");
        let exists: bool = redis::cmd("EXISTS").arg(&graph).query(ctx.conn()).unwrap();
        assert!(!exists);
    }

    #[test]
    #[ignore]
    fn test_query_missing_dataset_does_not_create_a_graph() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = format!("acl_query_missing_{}", std::process::id());
        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph)
            .arg("SELECT * WHERE { ?s ?p ?o }")
            .query(ctx.conn());
        assert!(
            result.is_err(),
            "missing datasets are not queryable: {result:?}"
        );
        let exists: bool = redis::cmd("EXISTS").arg(&graph).query(ctx.conn()).unwrap();
        assert!(!exists, "a read-only query must not create a dataset");
    }

    #[test]
    #[ignore]
    fn test_graph_list_only_returns_queryable_datasets() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let suffix = std::process::id();
        let visible = format!("acl_list_visible_{suffix}");
        let hidden = format!("acl_list_hidden_{suffix}");
        let user = format!("rdf_list_reader_{suffix}");
        let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();

        for graph in [&visible, &hidden] {
            redis::cmd("RDF.GRAPH")
                .arg("CREATE")
                .arg(graph)
                .query::<()>(ctx.conn())
                .unwrap();
            ctx.registered_graphs.push(graph.clone());
            let inserted: Vec<i64> = redis::cmd("RDF.INSERT")
                .arg(graph)
                .arg("<urn:s> <urn:p> <urn:o> .")
                .query(ctx.conn())
                .unwrap();
            assert_eq!(inserted, [1, 1, 0]);
        }

        set_acl_user(
            &mut ctx,
            &user,
            &password,
            &format!("~{visible}"),
            &["+rdf.graph", "+smembers", "+graph.ro_query", "~rdf:graphs"],
        );
        let mut reader = user_connection(ctx.port(), &user, &password);
        let list = |conn: &mut Connection| {
            redis::cmd("RDF.GRAPH")
                .arg("LIST")
                .query::<Vec<(String, i64)>>(conn)
                .unwrap()
        };
        assert_eq!(list(&mut reader), [(visible.clone(), 2)]);

        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&user)
            .arg("-graph.ro_query")
            .query::<()>(ctx.conn())
            .unwrap();
        assert!(list(&mut reader).is_empty());
    }

    #[test]
    #[ignore]
    fn test_drop_rejects_denied_cleanup_before_any_mutation() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let suffix = std::process::id();
        let graph = format!("acl_drop_{suffix}");
        let user = format!("rdf_drop_{suffix}");
        let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();
        let triple = "<urn:s> <urn:p> <urn:o> .";
        redis::cmd("RDF.GRAPH")
            .arg("CREATE")
            .arg(&graph)
            .query::<()>(ctx.conn())
            .unwrap();
        redis::cmd("RDF.INSERT")
            .arg(&graph)
            .arg(triple)
            .query::<()>(ctx.conn())
            .unwrap();
        let namespaces = [
            ("allowed", "urn:allowed:"),
            ("restricted", "urn:restricted:"),
        ];
        for (prefix, iri) in namespaces {
            redis::cmd("RDF.NAMESPACES")
                .arg(&graph)
                .arg(["ADD", prefix, iri].as_slice())
                .query::<()>(ctx.conn())
                .unwrap();
        }

        for (removal_rule, expected_denial) in [("-srem", "SREM"), ("+srem", "DEL")] {
            set_acl_user(
                &mut ctx,
                &user,
                &password,
                &format!("~{graph}"),
                &[
                    "+rdf.graph",
                    "+sismember",
                    "+scan",
                    "+graph.delete",
                    "+del",
                    removal_rule,
                    "~rdf:graphs",
                    &format!("~rdf:ns:{graph}:allowed"),
                ],
            );
            let mut restricted = user_connection(ctx.port(), &user, &password);
            let error = redis::cmd("RDF.GRAPH")
                .arg("DROP")
                .arg(&graph)
                .query::<()>(&mut restricted)
                .unwrap_err();
            assert_eq!(
                error.kind(),
                redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
                "{error}"
            );
            assert!(error.to_string().contains(expected_denial), "{error}");

            let result: String = redis::cmd("RDF.QUERY")
                .arg(&graph)
                .arg(format!("ASK WHERE {{ {triple} }}"))
                .arg(["FORMAT", "xml"].as_slice())
                .query(ctx.conn())
                .unwrap();
            assert!(
                result.contains("<boolean>true</boolean>"),
                "DROP must preserve the graph: {result}"
            );
            let registered: bool = redis::cmd("SISMEMBER")
                .arg("rdf:graphs")
                .arg(&graph)
                .query(ctx.conn())
                .unwrap();
            assert!(registered, "DROP must preserve the registry entry");
            for (prefix, iri) in namespaces {
                let stored: String = redis::cmd("GET")
                    .arg(format!("rdf:ns:{graph}:{prefix}"))
                    .query(ctx.conn())
                    .unwrap();
                assert_eq!(stored, iri, "DROP must preserve namespace {prefix}");
            }
        }

        redis::cmd("RDF.GRAPH")
            .arg("DROP")
            .arg(&graph)
            .query::<()>(ctx.conn())
            .unwrap();
    }

    #[test]
    #[ignore]
    fn test_drop_cleans_a_registered_graph_that_is_already_absent() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = format!("acl_stale_graph_{}", std::process::id());
        redis::cmd("RDF.GRAPH")
            .arg("CREATE")
            .arg(&graph)
            .query::<()>(ctx.conn())
            .unwrap();
        redis::cmd("RDF.NAMESPACES")
            .arg(&graph)
            .arg(["ADD", "ex", "https://example.org/"].as_slice())
            .query::<()>(ctx.conn())
            .unwrap();
        redis::cmd("GRAPH.DELETE")
            .arg(&graph)
            .query::<()>(ctx.conn())
            .unwrap();
        let dropped: String = redis::cmd("RDF.GRAPH")
            .arg("DROP")
            .arg(&graph)
            .query(ctx.conn())
            .unwrap();
        assert_eq!(dropped, "OK");

        let namespace_exists: bool = redis::cmd("EXISTS")
            .arg(format!("rdf:ns:{graph}:ex"))
            .query(ctx.conn())
            .unwrap();
        assert!(!namespace_exists);
        let registered: bool = redis::cmd("SISMEMBER")
            .arg("rdf:graphs")
            .arg(&graph)
            .query(ctx.conn())
            .unwrap();
        assert!(!registered);
    }

    #[test]
    #[ignore]
    fn test_insert_preflights_graph_registry_permissions() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "acl_insert_registration_preflight";
        let user = "rdf_insert_registration";
        let password: String = redis::cmd("ACL").arg("GENPASS").query(ctx.conn()).unwrap();
        set_acl_user(
            &mut ctx,
            user,
            &password,
            &format!("~{graph}"),
            &["+rdf.insert", "+graph.query", "+sismember", "+sadd"],
        );
        let mut writer = user_connection(ctx.port(), user, &password);
        let insert = |conn: &mut Connection| {
            redis::cmd("RDF.INSERT")
                .arg(graph)
                .arg("<urn:s> <urn:p> <urn:o> .")
                .query::<(i64, i64, i64)>(conn)
        };

        for rule in [None, Some("%R~rdf:graphs")] {
            if let Some(rule) = rule {
                redis::cmd("ACL")
                    .arg("SETUSER")
                    .arg(user)
                    .arg(rule)
                    .query::<()>(ctx.conn())
                    .unwrap();
            }
            let error = insert(&mut writer).expect_err("registry key permission must be checked");
            assert!(
                error.to_string().to_ascii_uppercase().contains("NOPERM"),
                "{error}"
            );
            assert!(!redis::cmd("EXISTS")
                .arg(graph)
                .query::<bool>(ctx.conn())
                .unwrap());
            assert!(!redis::cmd("SISMEMBER")
                .arg("rdf:graphs")
                .arg(graph)
                .query::<bool>(ctx.conn())
                .unwrap());
        }

        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(user)
            .arg("%W~rdf:graphs")
            .query::<()>(ctx.conn())
            .unwrap();
        let result = insert(&mut writer).unwrap();
        ctx.registered_graphs.push(graph.to_owned());
        assert_eq!(result, (1, 1, 0));
        assert!(redis::cmd("SISMEMBER")
            .arg("rdf:graphs")
            .arg(graph)
            .query::<bool>(ctx.conn())
            .unwrap());

        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(user)
            .arg("-sadd")
            .query::<()>(ctx.conn())
            .unwrap();
        assert_eq!(insert(&mut writer).unwrap(), (1, 1, 0));
    }

    #[test]
    #[ignore]
    fn test_restricted_users_can_access_only_permitted_dataset_keys() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let suffix = std::process::id();
        let readable_graph = format!("acl_readable_{suffix}");
        let unreadable_graph = format!("acl_unreadable_{suffix}");
        let writable_graph = format!("acl_writable_{suffix}");
        let denied_graph = format!("acl_denied_{suffix}");
        let internal_denied_graph = format!("acl_internal_denied_{suffix}");
        let namespace_graph = format!("acl_namespace_{suffix}");
        let reader = format!("rdf_reader_{suffix}");
        let writer = format!("rdf_writer_{suffix}");
        let internal_writer = format!("rdf_internal_writer_{suffix}");
        let namespace_writer = format!("rdf_namespace_writer_{suffix}");
        let password: String = redis::cmd("ACL")
            .arg("GENPASS")
            .query(ctx.conn())
            .expect("ACL GENPASS should return an ephemeral password");
        let password = password.as_str();

        let triples = |subject: &str| {
            format!("<http://example.org/{subject}> <http://example.org/p> \"{subject}\" .")
        };
        for graph in [
            &readable_graph,
            &unreadable_graph,
            &writable_graph,
            &denied_graph,
            &internal_denied_graph,
        ] {
            let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
                .arg(graph)
                .arg(triples(graph))
                .arg("FORMAT")
                .arg("ntriples")
                .query(ctx.conn());
            assert!(result.is_ok(), "setup insert should succeed: {result:?}");
        }

        set_acl_user(
            &mut ctx,
            &reader,
            password,
            &format!("~{readable_graph}"),
            &["+rdf.query", "+graph.ro_query"],
        );
        let mut reader_conn = user_connection(ctx.port(), &reader, password);
        let query = "SELECT ?s WHERE { ?s ?p ?o }";
        let permitted: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&readable_graph)
            .arg(query)
            .query(&mut reader_conn);
        assert!(
            permitted.is_ok(),
            "authorized query should succeed: {permitted:?}"
        );
        let denied_write: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg(&readable_graph)
            .arg(triples("reader_write_denied"))
            .arg("FORMAT")
            .arg("ntriples")
            .query(&mut reader_conn);
        assert_noperm(denied_write, "reader should not be allowed to write");
        let denied: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&unreadable_graph)
            .arg(query)
            .query(&mut reader_conn);
        assert_noperm(denied, "querying a forbidden graph should fail");

        set_acl_user(
            &mut ctx,
            &writer,
            password,
            &format!("~{writable_graph}"),
            &["+rdf.insert", "+graph.query", "+sismember", "%R~rdf:graphs"],
        );
        let mut writer_conn = user_connection(ctx.port(), &writer, password);
        let insert: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(&writable_graph)
            .arg(triples("new"))
            .arg("FORMAT")
            .arg("ntriples")
            .query(&mut writer_conn)
            .expect("authorized insert should succeed");
        assert_eq!(insert, vec![1, 1, 0]);

        let before: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&denied_graph)
            .arg(query)
            .query(ctx.conn());
        let writable_before: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&writable_graph)
            .arg(query)
            .query(ctx.conn());
        let denied_insert: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg(&denied_graph)
            .arg(triples("should_not_be_added"))
            .arg("FORMAT")
            .arg("ntriples")
            .query(&mut writer_conn);
        assert_noperm(denied_insert, "insert into a forbidden graph should fail");
        let denied_read: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&writable_graph)
            .arg(query)
            .query(&mut writer_conn);
        assert_noperm(denied_read, "writer should not be allowed to read");
        let after: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&denied_graph)
            .arg(query)
            .query(ctx.conn());
        let writable_after: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&writable_graph)
            .arg(query)
            .query(ctx.conn());
        assert_eq!(
            after.expect("admin query after denied insert should succeed"),
            before.expect("admin query before denied insert should succeed")
        );
        assert_eq!(
            writable_after.expect("admin query after denied insert should succeed"),
            writable_before.expect("admin query before denied insert should succeed")
        );

        set_acl_user(
            &mut ctx,
            &internal_writer,
            password,
            &format!("~{internal_denied_graph}"),
            &["+rdf.insert", "+sismember", "%R~rdf:graphs"],
        );
        let mut internal_writer_conn = user_connection(ctx.port(), &internal_writer, password);
        let internal_before: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&internal_denied_graph)
            .arg(query)
            .query(ctx.conn());
        let denied_internal_insert: RedisResult<Vec<i64>> = redis::cmd("RDF.INSERT")
            .arg(&internal_denied_graph)
            .arg(triples("internal_write_denied"))
            .arg("FORMAT")
            .arg("ntriples")
            .query(&mut internal_writer_conn);
        let denied_stats = denied_internal_insert
            .expect("RDF.INSERT reports internal command errors in its statistics");
        assert_eq!(
            denied_stats,
            vec![1, 0, 1],
            "internal GRAPH.QUERY must honor the caller's command ACL"
        );
        let internal_after: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&internal_denied_graph)
            .arg(query)
            .query(ctx.conn());
        assert_eq!(
            internal_after.expect("admin query after denied internal insert should succeed"),
            internal_before.expect("admin query before denied internal insert should succeed")
        );

        let internal_key = format!("rdf:ns:{namespace_graph}:ex");
        set_acl_user(
            &mut ctx,
            &namespace_writer,
            password,
            &format!("~{internal_key}"),
            &["+rdf.namespaces", "+exists", "+scan", "+get", "+del"],
        );
        let dryrun: String = redis::cmd("ACL")
            .arg("DRYRUN")
            .arg(&namespace_writer)
            .arg("SET")
            .arg(&internal_key)
            .arg("http://example.org/")
            .query(ctx.conn())
            .expect("ACL DRYRUN should return the permission result");
        assert!(
            dryrun.to_ascii_lowercase().contains("no permissions"),
            "ACL DRYRUN should report the SET permission denial: {dryrun}"
        );
        let mut namespace_conn = user_connection(ctx.port(), &namespace_writer, password);
        let denied_internal_write: RedisResult<String> = redis::cmd("RDF.NAMESPACES")
            .arg(&namespace_graph)
            .arg("ADD")
            .arg("ex")
            .arg("http://example.org/")
            .query(&mut namespace_conn);
        assert_noperm(
            denied_internal_write,
            "internal SET should honor the caller's command ACL",
        );
        let namespaces: RedisResult<Vec<redis::Value>> = redis::cmd("RDF.NAMESPACES")
            .arg(&namespace_graph)
            .arg("LIST")
            .query(ctx.conn());
        assert!(
            namespaces
                .expect("admin namespace list should succeed")
                .is_empty(),
            "a denied internal SET must not leave namespace data behind"
        );

        redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&namespace_writer)
            .arg("+set")
            .query::<()>(ctx.conn())
            .unwrap();
        let added: String = redis::cmd("RDF.NAMESPACES")
            .arg(&namespace_graph)
            .arg(["ADD", "ex", "http://example.org/"].as_slice())
            .query(&mut namespace_conn)
            .unwrap();
        assert_eq!(added, "OK");
        let names: Vec<(String, String)> = redis::cmd("RDF.NAMESPACES")
            .arg(&namespace_graph)
            .arg("LIST")
            .query(&mut namespace_conn)
            .unwrap();
        assert_eq!(names, vec![("ex".into(), "http://example.org/".into())]);
        let other_graph = format!("{namespace_graph}:other");
        let denied = redis::cmd("RDF.NAMESPACES")
            .arg(&other_graph)
            .arg(["ADD", "ex", "http://example.org/"].as_slice())
            .query::<()>(&mut namespace_conn)
            .unwrap_err();
        assert_eq!(
            denied.kind(),
            redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm),
            "{denied}"
        );
        let exists: bool = redis::cmd("EXISTS")
            .arg(format!("rdf:ns:{other_graph}:ex"))
            .query(ctx.conn())
            .unwrap();
        assert!(!exists);
        let removed: String = redis::cmd("RDF.NAMESPACES")
            .arg(&namespace_graph)
            .arg(["REMOVE", "ex"].as_slice())
            .query(&mut namespace_conn)
            .unwrap();
        assert_eq!(removed, "OK");
    }
}

mod semantic_parse_command {
    use super::*;

    #[test]
    #[ignore]
    fn test_parse_returns_ok() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let result: RedisResult<String> =
            redis::cmd("RDF.PARSE").arg("test data").query(ctx.conn());

        assert!(result.is_ok(), "RDF.PARSE should succeed");
        assert_eq!(result.unwrap(), "OK");
    }

    #[test]
    #[ignore]
    fn test_parse_ntriples_data() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let ntriples = r#"<http://example.org/subject> <http://example.org/predicate> <http://example.org/object> ."#;

        let result: RedisResult<String> = redis::cmd("RDF.PARSE").arg(ntriples).query(ctx.conn());

        assert!(result.is_ok(), "RDF.PARSE with N-Triples should succeed");
        assert_eq!(result.unwrap(), "OK");
    }

    #[test]
    #[ignore]
    fn test_parse_with_literal() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let ntriples = r#"<http://example.org/person/1> <http://example.org/name> "John Doe" ."#;

        let result: RedisResult<String> = redis::cmd("RDF.PARSE").arg(ntriples).query(ctx.conn());

        assert!(result.is_ok(), "RDF.PARSE with literal should succeed");
    }

    #[test]
    #[ignore]
    fn test_parse_with_typed_literal() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let ntriples = r#"<http://example.org/person/1> <http://example.org/age> "30"^^<http://www.w3.org/2001/XMLSchema#integer> ."#;

        let result: RedisResult<String> = redis::cmd("RDF.PARSE").arg(ntriples).query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.PARSE with typed literal should succeed"
        );
    }

    #[test]
    #[ignore]
    fn test_parse_with_language_tag() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let ntriples =
            r#"<http://example.org/book/1> <http://example.org/title> "Le Petit Prince"@fr ."#;

        let result: RedisResult<String> = redis::cmd("RDF.PARSE").arg(ntriples).query(ctx.conn());

        assert!(result.is_ok(), "RDF.PARSE with language tag should succeed");
    }

    #[test]
    #[ignore]
    fn test_parse_multiple_triples() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let ntriples = r#"<http://example.org/s1> <http://example.org/p> <http://example.org/o1> .
<http://example.org/s2> <http://example.org/p> <http://example.org/o2> .
<http://example.org/s3> <http://example.org/p> "value" ."#;

        let result: RedisResult<String> = redis::cmd("RDF.PARSE").arg(ntriples).query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.PARSE with multiple triples should succeed"
        );
    }

    #[test]
    #[ignore]
    fn test_parse_blank_nodes() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let ntriples = r#"_:b1 <http://example.org/p> _:b2 .
_:b2 <http://example.org/p> <http://example.org/o> ."#;

        let result: RedisResult<String> = redis::cmd("RDF.PARSE").arg(ntriples).query(ctx.conn());

        assert!(result.is_ok(), "RDF.PARSE with blank nodes should succeed");
    }

    #[test]
    #[ignore]
    fn test_parse_no_args_returns_error() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let result: RedisResult<String> = redis::cmd("RDF.PARSE").query(ctx.conn());

        assert!(result.is_err(), "RDF.PARSE without arguments should fail");
    }

    #[test]
    #[ignore]
    fn test_parse_empty_string() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let result: RedisResult<String> = redis::cmd("RDF.PARSE").arg("").query(ctx.conn());

        // Empty string should be valid (no triples to parse)
        assert!(result.is_ok(), "RDF.PARSE with empty string should succeed");
    }

    #[test]
    #[ignore]
    fn test_parse_unicode_content() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let ntriples = r#"<http://example.org/s> <http://example.org/p> "日本語テスト" ."#;

        let result: RedisResult<String> = redis::cmd("RDF.PARSE").arg(ntriples).query(ctx.conn());

        assert!(result.is_ok(), "RDF.PARSE with unicode should succeed");
    }
}

mod command_help {
    use super::*;

    #[test]
    #[ignore]
    fn test_command_exists() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // Check that RDF.PARSE is a known command
        let result: RedisResult<Vec<redis::Value>> = redis::cmd("COMMAND")
            .arg("INFO")
            .arg("RDF.PARSE")
            .query(ctx.conn());

        assert!(result.is_ok(), "COMMAND INFO RDF.PARSE should succeed");

        let info = result.unwrap();
        assert!(!info.is_empty(), "RDF.PARSE should be a registered command");
    }
}

mod concurrent_access {
    use super::*;
    use std::sync::Arc;

    #[test]
    #[ignore]
    fn test_concurrent_parse_commands() {
        let ctx = Arc::new(std::sync::Mutex::new(
            TestContext::new().expect("Failed to create test context"),
        ));

        let handles: Vec<_> = (0..10)
            .map(|i| {
                let ctx = Arc::clone(&ctx);
                thread::spawn(move || {
                    let ntriples = format!(
                        "<http://example.org/s{}> <http://example.org/p> <http://example.org/o{}> .",
                        i, i
                    );

                    let mut guard = ctx.lock().unwrap();
                    let result: RedisResult<String> = redis::cmd("RDF.PARSE")
                        .arg(&ntriples)
                        .query(guard.conn());

                    result.is_ok()
                })
            })
            .collect();

        let results: Vec<bool> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        assert!(
            results.iter().all(|&r| r),
            "All concurrent RDF.PARSE commands should succeed"
        );
    }
}

mod large_data {
    use super::*;

    #[test]
    #[ignore]
    fn test_parse_many_triples() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // Generate 1000 triples
        let triples: Vec<String> = (0..1000)
            .map(|i| {
                format!(
                    "<http://example.org/s{}> <http://example.org/p> <http://example.org/o{}> .",
                    i, i
                )
            })
            .collect();

        let ntriples = triples.join("\n");

        let result: RedisResult<String> = redis::cmd("RDF.PARSE").arg(&ntriples).query(ctx.conn());

        assert!(result.is_ok(), "RDF.PARSE with 1000 triples should succeed");
    }

    #[test]
    #[ignore]
    fn test_parse_large_literal() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // Create a large literal (100KB)
        let large_text = "x".repeat(100_000);
        let ntriples = format!(
            r#"<http://example.org/s> <http://example.org/p> "{}" ."#,
            large_text
        );

        let result: RedisResult<String> = redis::cmd("RDF.PARSE").arg(&ntriples).query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.PARSE with large literal should succeed"
        );
    }
}

// ============================================================================
// RDF.INSERT Tests
// ============================================================================

mod rdf_insert {
    use super::*;

    const TRIPLE: &str = "<http://example.org/s> <http://example.org/p> <http://example.org/o> .";

    fn list_graphs(ctx: &mut TestContext) -> Vec<(String, i64)> {
        redis::cmd("RDF.GRAPH")
            .arg("LIST")
            .query(ctx.conn())
            .expect("RDF.GRAPH LIST should succeed")
    }

    #[test]
    #[ignore]
    fn test_insert_registers_graph_for_lifecycle_commands() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "test_insert_graph_*\r\nname";
        let other_graphs = [
            "test_insert_graph_other\r\nname",
            "test_insert_graph_*\r\nname:child",
        ];

        for _ in 0..2 {
            let (parsed, executed, errors): (i64, i64, i64) = redis::cmd("RDF.INSERT")
                .arg(graph)
                .arg(TRIPLE)
                .query(ctx.conn())
                .expect("RDF.INSERT should succeed without RDF.GRAPH CREATE");
            assert_eq!(parsed, 1);
            assert!(executed > 0);
            assert_eq!(errors, 0);
        }

        let graphs = list_graphs(&mut ctx);
        let mut listed = graphs.iter().filter(|(name, _)| name == graph);
        let (listed_name, _) = listed
            .next()
            .expect("LIST should preserve the exact graph key");
        assert!(listed.next().is_none());

        let deleted: i64 = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("<http://example.org/s>")
            .arg("<http://example.org/p>")
            .arg("<http://example.org/o>")
            .query(ctx.conn())
            .expect("RDF.DELETE should recognize the inserted graph");
        assert_eq!(deleted, 1);

        for name in [graph].into_iter().chain(other_graphs) {
            redis::cmd("RDF.NAMESPACES")
                .arg(name)
                .arg("ADD")
                .arg("ex")
                .arg("http://example.org/")
                .query::<()>(ctx.conn())
                .expect("RDF.NAMESPACES ADD should succeed");
        }
        let other_data = format!("rdf:ns:{graph}:metadata");
        redis::cmd("HSET")
            .arg(&other_data)
            .arg("field")
            .arg("value")
            .query::<()>(ctx.conn())
            .unwrap();

        let dropped: String = redis::cmd("RDF.GRAPH")
            .arg("DROP")
            .arg(listed_name)
            .query(ctx.conn())
            .expect("RDF.GRAPH DROP should recognize the inserted graph");
        assert_eq!(dropped, "OK");
        assert!(!list_graphs(&mut ctx).iter().any(|(name, _)| name == graph));
        assert_eq!(
            redis::cmd("HGET")
                .arg(&other_data)
                .arg("field")
                .query::<String>(ctx.conn())
                .unwrap(),
            "value"
        );
        for name in [graph].into_iter().chain(other_graphs) {
            let exists: bool = redis::cmd("EXISTS")
                .arg(format!("rdf:ns:{name}:ex"))
                .query(ctx.conn())
                .expect("EXISTS should succeed");
            assert_eq!(exists, name != graph, "namespace ownership for {name}");
        }
    }

    #[test]
    #[ignore]
    fn test_insert_does_not_register_empty_or_failed_writes() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let empty_graph = "test_empty_insert_graph";
        let failed_graph = "test_failed_insert_graph";

        let empty: (i64, i64, i64) = redis::cmd("RDF.INSERT")
            .arg(empty_graph)
            .arg("")
            .query(ctx.conn())
            .expect("Empty RDF.INSERT should succeed without writing");
        assert_eq!(empty, (0, 0, 0));

        redis::cmd("SET")
            .arg(failed_graph)
            .arg("not a graph")
            .query::<()>(ctx.conn())
            .expect("Failed to set up a wrong-type key");
        let (parsed, executed, errors): (i64, i64, i64) = redis::cmd("RDF.INSERT")
            .arg(failed_graph)
            .arg(TRIPLE)
            .query(ctx.conn())
            .expect("RDF.INSERT should report the failed graph writes in its statistics");
        assert_eq!(parsed, 1);
        assert_eq!(executed, 0);
        assert!(errors > 0);

        assert!(!list_graphs(&mut ctx)
            .iter()
            .any(|(name, _)| name == empty_graph || name == failed_graph));
    }

    #[test]
    #[ignore]
    fn test_insert_rejects_registry_conflicts_before_writing() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        redis::cmd("SELECT")
            .arg(15)
            .query::<()>(ctx.conn())
            .unwrap();
        let reserved = "rdf:graphs";
        let reserved_insert: RedisResult<Vec<i64>> = redis::cmd("RDF.INSERT")
            .arg(reserved)
            .arg(TRIPLE)
            .query(ctx.conn());
        assert!(
            reserved_insert.is_err(),
            "the registry key cannot be a graph"
        );
        assert!(!redis::cmd("EXISTS")
            .arg(reserved)
            .query::<bool>(ctx.conn())
            .unwrap());

        let created: Option<String> = redis::cmd("SET")
            .arg(reserved)
            .arg("wrong registry type")
            .arg("NX")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(created.as_deref(), Some("OK"));
        let graph = "test_insert_wrong_registry_type";
        let insert: RedisResult<Vec<i64>> = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(TRIPLE)
            .query(ctx.conn());
        let graph_exists = redis::cmd("EXISTS")
            .arg(graph)
            .query::<bool>(ctx.conn())
            .unwrap();
        redis::cmd("DEL")
            .arg(reserved)
            .query::<()>(ctx.conn())
            .unwrap();
        assert!(
            insert.is_err(),
            "an invalid registry should reject the insert"
        );
        assert!(
            !graph_exists,
            "registry validation must reject before any graph write"
        );
    }

    #[test]
    #[ignore]
    fn test_insert_small_dataset() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // Small N-Triples dataset
        let ntriples = r#"<http://example.org/person/1> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .
<http://example.org/person/1> <http://example.org/name> "Alice" .
<http://example.org/person/1> <http://example.org/age> "30"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://example.org/person/2> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .
<http://example.org/person/2> <http://example.org/name> "Bob" .
<http://example.org/person/2> <http://example.org/knows> <http://example.org/person/1> ."#;

        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg("test_graph")
            .arg(ntriples)
            .arg("FORMAT")
            .arg("ntriples")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.INSERT should succeed: {:?}",
            result.err()
        );
    }

    #[test]
    #[ignore]
    fn test_insert_turtle_format() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let turtle = r#"@prefix ex: <http://example.org/> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .

ex:person/1 rdf:type ex:Person ;
            ex:name "Charlie" ;
            ex:email "charlie@example.org" ."#;

        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg("test_graph_turtle")
            .arg(turtle)
            .arg("FORMAT")
            .arg("turtle")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.INSERT with Turtle should succeed: {:?}",
            result.err()
        );
    }

    #[test]
    #[ignore]
    fn test_insert_format_autodetect() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // N-Triples format should be auto-detected
        let ntriples = r#"<http://example.org/s> <http://example.org/p> <http://example.org/o> ."#;

        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg("test_graph_auto")
            .arg(ntriples)
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.INSERT with auto-detect should succeed: {:?}",
            result.err()
        );
    }

    #[test]
    #[ignore]
    fn test_insert_with_blank_nodes() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let ntriples = r#"_:b1 <http://example.org/name> "Anonymous" .
_:b1 <http://example.org/knows> _:b2 .
_:b2 <http://example.org/name> "Secret Friend" ."#;

        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg("test_graph_blank")
            .arg(ntriples)
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.INSERT with blank nodes should succeed: {:?}",
            result.err()
        );
    }

    #[test]
    #[ignore]
    fn test_insert_with_language_tags() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let ntriples = r#"<http://example.org/book/1> <http://example.org/title> "The Little Prince"@en .
<http://example.org/book/1> <http://example.org/title> "Le Petit Prince"@fr .
<http://example.org/book/1> <http://example.org/title> "Der kleine Prinz"@de ."#;

        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg("test_graph_lang")
            .arg(ntriples)
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.INSERT with language tags should succeed: {:?}",
            result.err()
        );
    }

    #[test]
    #[ignore]
    fn test_insert_missing_graph_key() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT").query(ctx.conn());

        assert!(result.is_err(), "RDF.INSERT without graph key should fail");
    }

    #[test]
    #[ignore]
    fn test_insert_invalid_format() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg("test_graph")
            .arg("some data")
            .arg("FORMAT")
            .arg("invalid_format")
            .query(ctx.conn());

        assert!(
            result.is_err(),
            "RDF.INSERT with invalid format should fail"
        );
    }
}

// ============================================================================
// RDF.BULK_INSERT Tests (Large Dataset)
// ============================================================================

mod named_graph_import {
    use super::multi_subject_insert::try_bulk;
    use super::*;

    const TRIG: &str = include_str!("../fixtures/named-graphs.trig");
    const NQUADS: &str = include_str!("../fixtures/named-graphs.nq");
    const G1: &str = "http://example.org/g1";
    const G2: &str = "urn:g'2";

    fn register_dataset(ctx: &mut TestContext, key: &str) {
        redis::cmd("RDF.GRAPH")
            .arg("CREATE")
            .arg(key)
            .query::<()>(ctx.conn())
            .unwrap();
        ctx.registered_graphs.push(key.to_owned());
    }

    fn rows(ctx: &mut TestContext, key: &str, query: &str) -> Vec<Vec<String>> {
        let reply: Vec<redis::Value> = redis::cmd("GRAPH.RO_QUERY")
            .arg(key)
            .arg(query)
            .query(ctx.conn())
            .unwrap();
        redis::from_redis_value(reply[1].clone()).unwrap()
    }

    fn assert_membership(ctx: &mut TestContext, key: &str) {
        let statements = "MATCH (s)-[r]->(o) RETURN coalesce(r.graph, ''), \
                          s.uri, r.predicate, coalesce(o.uri, o.value) \
                          ORDER BY coalesce(r.graph, ''), r.predicate";
        let default = [
            "",
            "http://example.org/default",
            "http://example.org/p",
            "default",
        ];
        let named = |graph| {
            [
                [
                    graph,
                    "http://example.org/s",
                    "http://example.org/label",
                    "named",
                ],
                [
                    graph,
                    "http://example.org/s",
                    "http://example.org/p",
                    "http://example.org/o",
                ],
            ]
        };
        let [g1_literal, g1_resource] = named(G1);
        let [g2_literal, g2_resource] = named(G2);
        assert_eq!(
            rows(ctx, key, statements),
            [default, g1_literal, g1_resource, g2_literal, g2_resource]
        );

        let reply: String = redis::cmd("RDF.QUERY")
            .arg(key)
            .arg("SELECT ?s ?p ?o WHERE { ?s ?p ?o }")
            .query(ctx.conn())
            .unwrap();
        assert!(reply.contains("http://example.org/default"), "{reply}");
        assert!(!reply.contains("http://example.org/s"), "{reply}");
        assert!(!reply.contains("\"named\""), "{reply}");

        for query in [
            "SELECT ?o WHERE { <http://example.org/s> <http://example.org/p> ?o }",
            "SELECT ?o WHERE { <http://example.org/s> <http://example.org/label> ?o }",
            "ASK { ?s <http://example.org/p> <http://example.org/o> }",
        ] {
            let reply: String = redis::cmd("RDF.QUERY")
                .arg(key)
                .arg(query)
                .query(ctx.conn())
                .unwrap();
            assert!(!reply.contains("http://example.org/o"), "{query}: {reply}");
            assert!(!reply.contains("\"named\""), "{query}: {reply}");
            assert!(!reply.contains("true"), "{query}: {reply}");
        }

        let path_reply: String = redis::cmd("RDF.QUERY")
            .arg(key)
            .arg("SELECT ?o WHERE { <http://example.org/s> <http://example.org/p>+ ?o }")
            .query(ctx.conn())
            .unwrap();
        assert!(!path_reply.contains("http://example.org/o"), "{path_reply}");

        let deleted: i64 = redis::cmd("RDF.DELETE")
            .arg(&[key, "*", "<http://example.org/p>", "*", "GRAPH", G2][..])
            .query(ctx.conn())
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(
            rows(ctx, key, statements),
            [default, g1_literal, g1_resource, g2_literal]
        );

        // Legacy default-graph MERGE must not match an existing named edge.
        let result: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(key)
            .arg("<http://example.org/s> <http://example.org/p> <http://example.org/o> .")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(result, [1, 1, 0]);
        assert_eq!(
            rows(
                ctx,
                key,
                "MATCH (:Resource {uri:'http://example.org/s'})-[r:p]->() \
                            RETURN coalesce(r.graph, ''), r.predicate"
            ),
            [["", "http://example.org/p"]]
        );
    }

    #[test]
    #[ignore]
    fn test_insert_preserves_named_graphs() {
        let mut ctx = TestContext::new().unwrap();
        for (format, fixture) in [("trig", TRIG), ("nquads", NQUADS)] {
            for explicit in [true, false] {
                let key = format!("named_insert_{format}_{explicit}");
                register_dataset(&mut ctx, &key);
                let mut insert = redis::cmd("RDF.INSERT");
                insert.arg(&key).arg(fixture);
                if explicit {
                    insert.arg(&["FORMAT", format, "ATOMIC"][..]);
                }
                for _ in 0..2 {
                    let reply: Vec<i64> = insert.query(ctx.conn()).unwrap();
                    assert_eq!(reply, [6, 6, 0], "{key}");
                }
                assert_membership(&mut ctx, &key);
            }
        }
    }

    #[test]
    #[ignore]
    fn test_bulk_preserves_named_graphs_across_batches() {
        let mut ctx = TestContext::new().unwrap();
        for extension in ["trig", "nq"] {
            for batch_size in [1, 2, 100] {
                let key = format!("named_bulk_{extension}_{batch_size}");
                register_dataset(&mut ctx, &key);
                let fixture = if extension == "trig" { TRIG } else { NQUADS };
                let batch = batch_size.to_string();
                let reply =
                    try_bulk(&mut ctx, &key, fixture, extension, &["BATCH", &batch]).unwrap();
                let batches = (6_usize.div_ceil(batch_size)) as i64;
                assert_eq!(&reply[..4], &[6, 6, 0, batches], "{key}");
                assert_membership(&mut ctx, &key);
            }
        }

        let key = "named_bulk_trig_unsupported_skip";
        let error = try_bulk(&mut ctx, key, TRIG, "trig", &["SKIP", "1"]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("requires a line-based RDF format"),
            "{error}"
        );
        let exists: i64 = redis::cmd("EXISTS").arg(key).query(ctx.conn()).unwrap();
        assert_eq!(exists, 0);
    }

    #[test]
    #[ignore]
    fn test_nquads_skip_resumes_only_without_blank_nodes() {
        let mut ctx = TestContext::new().unwrap();
        let key = "named_bulk_nq_skip";
        register_dataset(&mut ctx, key);
        let reply = try_bulk(&mut ctx, key, NQUADS, "nq", &["SKIP", "3"]).unwrap();
        assert_eq!(reply, [3, 3, 0, 1, 6]);
        let graphs = rows(
            &mut ctx,
            key,
            "MATCH ()-[r]->() RETURN r.graph, r.predicate ORDER BY r.graph, r.predicate",
        );
        assert_eq!(
            graphs,
            [
                [G1, "http://example.org/label"],
                [G2, "http://example.org/label"],
                [G2, "http://example.org/p"],
            ]
        );

        // Blank nodes are scoped to one import, so resuming could not reconnect them.
        let key = "named_bulk_nq_blank_skip";
        let data = "<urn:s> <urn:p> _:b .\n_:b <urn:p> <urn:o> _:g .\n";
        for skip in ["1", "0"] {
            let result = try_bulk(&mut ctx, key, data, "nq", &["SKIP", skip, "BATCH", "1"]);
            if skip == "1" {
                let error = result.unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("resume N-Quads with SKIP: line 2"),
                    "{error}"
                );
                let exists: i64 = redis::cmd("EXISTS").arg(key).query(ctx.conn()).unwrap();
                assert_eq!(exists, 0);
            } else {
                assert_eq!(result.unwrap(), [2, 2, 0, 2, 2]);
            }
        }
        redis::cmd("GRAPH.DELETE")
            .arg(key)
            .query::<()>(ctx.conn())
            .unwrap();
    }

    #[test]
    #[ignore]
    fn test_default_trig_collections_keep_array_projection() {
        let mut ctx = TestContext::new().unwrap();
        let data = "@prefix ex: <http://example.org/> .\n\
                    ex:s ex:items (\"a\" \"b\") .\n\
                    ex:g { ex:t ex:items (\"c\") . }\n";
        let arrays = "MATCH (n:Resource) WHERE n.uri IN ['http://example.org/s', \
                      'http://example.org/t'] RETURN n.uri, CASE WHEN n.items IS NULL THEN '' \
                      ELSE reduce(acc = '', x IN n.items | acc + x + ',') END ORDER BY n.uri";
        let expected = [
            ["http://example.org/s", "a,b,"],
            ["http://example.org/t", ""],
        ];
        // BATCH 1 would split the list across batches; bulk TriG keeps it in one.
        for (key, bulk) in [
            ("named_list_insert", None),
            ("named_list_bulk", Some(&[][..])),
            ("named_list_bulk_batch1", Some(&["BATCH", "1"][..])),
        ] {
            let reply = match bulk {
                Some(extra) => try_bulk(&mut ctx, key, data, "trig", extra).unwrap(),
                None => redis::cmd("RDF.INSERT")
                    .arg(&[key, data, "FORMAT", "trig"][..])
                    .query(ctx.conn())
                    .unwrap(),
            };
            assert_eq!(reply[0], 8, "{key}");
            assert_eq!(reply[2], 0, "{key}");
            if key != "named_list_bulk_batch1" {
                assert_eq!(reply[1], 4, "{key}");
            }
            assert_eq!(rows(&mut ctx, key, arrays), expected, "{key}");
            redis::cmd("GRAPH.DELETE")
                .arg(key)
                .query::<()>(ctx.conn())
                .unwrap();
        }

        // A cyclic default-graph list is kept as plain triples instead of looping forever.
        let key = "named_cyclic_list";
        let cyclic = "<urn:s> <urn:items> _:a .\n\
                      _:a <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> \"x\" .\n\
                      _:a <http://www.w3.org/1999/02/22-rdf-syntax-ns#rest> _:b .\n\
                      _:b <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> \"y\" .\n\
                      _:b <http://www.w3.org/1999/02/22-rdf-syntax-ns#rest> _:a .\n\
                      <urn:s> <urn:p> <urn:o> <urn:g> .\n";
        let reply: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(&[key, cyclic, "FORMAT", "nquads"][..])
            .query(ctx.conn())
            .unwrap();
        assert_eq!(reply, [6, 4, 0]);
        redis::cmd("GRAPH.DELETE")
            .arg(key)
            .query::<()>(ctx.conn())
            .unwrap();
    }

    #[test]
    #[ignore]
    fn test_quad_import_scopes_blank_nodes_and_rejects_invalid_datasets() {
        let mut ctx = TestContext::new().unwrap();
        let key = "named_blank_scope";
        let data = "<urn:s> <urn:p> _:b _:g .\n_:b <urn:p> <urn:o> _:g .";
        for _ in 0..2 {
            let reply: Vec<i64> = redis::cmd("RDF.INSERT")
                .arg(&[key, data, "FORMAT", "nquads", "ATOMIC"][..])
                .query(ctx.conn())
                .unwrap();
            assert_eq!(reply, [2, 2, 0]);
        }
        let groups = rows(
            &mut ctx,
            key,
            "MATCH ()-[r]->() RETURN r.graph, toString(count(r))",
        );
        assert_eq!(groups.len(), 2);
        assert_ne!(groups[0][0], groups[1][0]);
        assert!(groups
            .iter()
            .all(|row| row[0].starts_with("_:") && row[1] == "2"));
        redis::cmd("GRAPH.DELETE")
            .arg(key)
            .query::<()>(ctx.conn())
            .unwrap();

        let key = "named_bad_dataset";
        let error = redis::cmd("RDF.INSERT")
            .arg(
                &[
                    key,
                    "<urn:s> <urn:p> <urn:o> .\n<urn:g> { <urn:s> <urn:p>",
                    "FORMAT",
                    "trig",
                ][..],
            )
            .query::<Vec<i64>>(ctx.conn())
            .unwrap_err();
        assert!(
            error.to_string().contains("premature end of file"),
            "{error}"
        );
        let exists: i64 = redis::cmd("EXISTS").arg(key).query(ctx.conn()).unwrap();
        assert_eq!(exists, 0);
    }
}

mod rdf_bulk_insert {
    use super::*;

    #[test]
    #[ignore]
    fn test_bulk_insert_1000_triples() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // Generate 1000 triples
        let triples: Vec<String> = (0..1000)
            .map(|i| {
                format!(
                    "<http://example.org/item/{}> <http://example.org/value> \"{}\" .",
                    i,
                    i * 10
                )
            })
            .collect();

        let ntriples = triples.join("\n");

        let start = std::time::Instant::now();
        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg("bulk_test_1k")
            .arg(&ntriples)
            .query(ctx.conn());

        let elapsed = start.elapsed();

        assert!(
            result.is_ok(),
            "RDF.INSERT with 1000 triples should succeed: {:?}",
            result.err()
        );
        println!("Inserted 1000 triples in {:?}", elapsed);
    }

    #[test]
    #[ignore]
    fn test_bulk_insert_10000_triples() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // Generate 10000 triples
        let triples: Vec<String> = (0..10000)
            .map(|i| {
                format!(
                    "<http://example.org/entity/{}> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Entity> .",
                    i
                )
            })
            .collect();

        let ntriples = triples.join("\n");

        let start = std::time::Instant::now();
        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg("bulk_test_10k")
            .arg(&ntriples)
            .query(ctx.conn());

        let elapsed = start.elapsed();

        assert!(
            result.is_ok(),
            "RDF.INSERT with 10000 triples should succeed: {:?}",
            result.err()
        );
        println!("Inserted 10000 triples in {:?}", elapsed);
    }

    #[test]
    #[ignore]
    fn test_bulk_insert_complex_graph() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // Generate a more complex graph with relationships
        let mut triples = Vec::new();

        // Create 100 people
        for i in 0..100 {
            triples.push(format!(
                "<http://example.org/person/{}> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .",
                i
            ));
            triples.push(format!(
                "<http://example.org/person/{}> <http://example.org/name> \"Person {}\" .",
                i, i
            ));
            triples.push(format!(
                "<http://example.org/person/{}> <http://example.org/age> \"{}\"^^<http://www.w3.org/2001/XMLSchema#integer> .",
                i, 20 + (i % 50)
            ));
        }

        // Create knows relationships (each person knows 5 others)
        for i in 0..100 {
            for j in 1..=5 {
                let knows = (i + j * 17) % 100;
                triples.push(format!(
                    "<http://example.org/person/{}> <http://example.org/knows> <http://example.org/person/{}> .",
                    i, knows
                ));
            }
        }

        let ntriples = triples.join("\n");

        let start = std::time::Instant::now();
        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg("bulk_test_complex")
            .arg(&ntriples)
            .query(ctx.conn());

        let elapsed = start.elapsed();

        assert!(
            result.is_ok(),
            "RDF.INSERT with complex graph should succeed: {:?}",
            result.err()
        );
        println!(
            "Inserted {} triples (complex graph) in {:?}",
            triples.len(),
            elapsed
        );
    }
}

// ============================================================================
// Inserts Spanning Several Subjects (plain, ATOMIC and bulk)
// ============================================================================

mod multi_subject_insert {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const EX: &str = "https://example.org/";
    const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

    /// Render triples as N-Triples, which is also valid Turtle.
    fn render<S: AsRef<str>, O: AsRef<str>>(triples: &[(S, &str, O)]) -> String {
        triples
            .iter()
            .map(|(s, p, o)| format!("<{EX}{}> <{p}> <{EX}{}> .\n", s.as_ref(), o.as_ref()))
            .collect()
    }

    fn knows() -> String {
        format!("{EX}knows")
    }

    fn insert(
        ctx: &mut TestContext,
        graph: &str,
        data: &str,
        atomic: bool,
    ) -> RedisResult<Vec<i64>> {
        let mut cmd = redis::cmd("RDF.INSERT");
        cmd.arg(graph).arg(data);
        if atomic {
            cmd.arg("ATOMIC");
        }
        cmd.query(ctx.conn())
    }

    /// Directory of the loaded module as the server sees it.
    pub(super) fn server_dir(ctx: &mut TestContext) -> PathBuf {
        let modules: Vec<std::collections::HashMap<String, redis::Value>> = redis::cmd("MODULE")
            .arg("LIST")
            .query(ctx.conn())
            .expect("MODULE LIST should succeed");
        let text = |value: &redis::Value| redis::from_redis_value_ref::<String>(value).unwrap();
        let module = modules
            .iter()
            .find(|module| text(&module["name"]) == "falkorsemantic")
            .expect("falkorsemantic should be loaded");
        PathBuf::from(text(&module["path"]))
            .parent()
            .unwrap()
            .into()
    }

    /// Bulk load `data` from a file with the given extension: `nt` streams, `ttl` loads whole.
    pub(super) fn try_bulk(
        ctx: &mut TestContext,
        graph: &str,
        data: &str,
        ext: &str,
        options: &[&str],
    ) -> RedisResult<Vec<i64>> {
        static FIXTURE_ID: AtomicUsize = AtomicUsize::new(0);
        let id = FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let name = format!("{graph}-{}-{id}.{ext}", std::process::id());
        let (local_dir, server_dir) = if ctx.server.container_name.is_some() {
            (get_module_path().parent().unwrap().into(), server_dir(ctx))
        } else if let Some(dir) = env::var_os("TEST_REDIS_FIXTURE_DIR") {
            (PathBuf::from(dir), PathBuf::from("/rdf-fixtures"))
        } else {
            let directory = server_dir(ctx);
            (directory.clone(), directory)
        };
        let server_path = server_dir.join(&name);
        let local_path = local_dir.join(&name);
        std::fs::write(&local_path, data).expect("fixture directory should be shared and writable");
        let result = redis::cmd("RDF.BULK_INSERT")
            .arg(graph)
            .arg(server_path.to_str().unwrap())
            .arg(options)
            .query(ctx.conn());
        std::fs::remove_file(&local_path).expect("fixture should be removable");
        result
    }

    fn bulk(
        ctx: &mut TestContext,
        graph: &str,
        data: &str,
        ext: &str,
        options: &[&str],
    ) -> Vec<i64> {
        try_bulk(ctx, graph, data, ext, options).expect("RDF.BULK_INSERT should succeed")
    }

    /// Delete the graph, so that a reused server starts clean.
    fn reset(ctx: &mut TestContext, graph: &str) {
        let _: RedisResult<redis::Value> = redis::cmd("GRAPH.DELETE").arg(graph).query(ctx.conn());
    }

    /// Run a query that returns one column.
    fn column(ctx: &mut TestContext, graph: &str, query: &str) -> Vec<String> {
        let (_, rows, _): (redis::Value, Vec<Vec<String>>, redis::Value) =
            redis::cmd("GRAPH.QUERY")
                .arg(graph)
                .arg(query)
                .query(ctx.conn())
                .expect("GRAPH.QUERY should succeed");
        rows.into_iter().flatten().collect()
    }

    fn nodes(ctx: &mut TestContext, graph: &str) -> Vec<String> {
        column(ctx, graph, "MATCH (n) RETURN n.uri ORDER BY n.uri")
    }

    /// Every relationship in the graph, whatever its type.
    fn edges(ctx: &mut TestContext, graph: &str) -> Vec<String> {
        column(
            ctx,
            graph,
            "MATCH (a)-[r]->(b) \
             WITH a.uri + ' ' + type(r) + ' ' + r.predicate + ' ' + b.uri AS edge \
             RETURN edge ORDER BY edge",
        )
    }

    /// The `ex:knows` relationship as [`edges`] returns it.
    fn edge(subject: &str, object: &str) -> String {
        format!("{EX}{subject} knows {EX}knows {EX}{object}")
    }

    fn assert_alive(ctx: &mut TestContext) {
        let pong: String = redis::cmd("PING").query(ctx.conn()).expect("server is up");
        assert_eq!(pong, "PONG");
    }

    #[test]
    #[ignore]
    fn test_multi_subject_paths_agree() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let ctx = &mut ctx;
        let graph = "multi_subject_paths";
        let predicate = knows();

        let inputs = [
            ("basic", [("a", "b"), ("c", "d")]),
            ("reversed", [("c", "d"), ("a", "b")]),
            ("shared target", [("a", "b"), ("c", "b")]),
            ("shared target reversed", [("c", "b"), ("a", "b")]),
            ("chained", [("a", "b"), ("b", "c")]),
        ];
        for (name, input) in inputs {
            let data = render(&input.map(|(s, o)| (s, predicate.as_str(), o)));
            let mut expected_nodes: Vec<_> = input
                .iter()
                .flat_map(|(s, o)| [s, o])
                .map(|n| format!("{EX}{n}"))
                .collect();
            expected_nodes.sort();
            expected_nodes.dedup();
            let mut expected_edges = input.map(|(s, o)| edge(s, o));
            expected_edges.sort();

            let mut check =
                |path: &str, load: &dyn Fn(&mut TestContext) -> Vec<i64>, reply: &[i64]| {
                    reset(ctx, graph);
                    assert_eq!(load(ctx), reply, "{name}, {path}: counters");
                    assert_eq!(nodes(ctx, graph), expected_nodes, "{name}, {path}: nodes");
                    assert_eq!(edges(ctx, graph), expected_edges, "{name}, {path}: edges");
                };
            check(
                "plain",
                &|ctx| insert(ctx, graph, &data, false).unwrap(),
                &[2, 2, 0],
            );
            check(
                "ATOMIC",
                &|ctx| insert(ctx, graph, &data, true).unwrap(),
                &[2, 2, 0],
            );
            for (ext, last_line) in [("nt", 2), ("ttl", 0)] {
                for (batch, batches) in [("1", 2), ("2", 1)] {
                    check(
                        &format!("bulk {ext} BATCH {batch}"),
                        &|ctx| bulk(ctx, graph, &data, ext, &["BATCH", batch]),
                        &[2, 2, 0, batches, last_line],
                    );
                }
            }
        }
    }

    /// Start an empty graph with a mandatory property on `Bad` nodes.
    fn constrained_graph(ctx: &mut TestContext, graph: &str) {
        reset(ctx, graph);
        let _: redis::Value = redis::cmd("GRAPH.CONSTRAINT")
            .arg("CREATE")
            .arg(graph)
            .arg(&["MANDATORY", "NODE", "Bad", "PROPERTIES", "1", "required"])
            .query(ctx.conn())
            .expect("GRAPH.CONSTRAINT should succeed");
        let status = "CALL db.constraints() YIELD status RETURN status";
        for _ in 0..100 {
            if column(ctx, graph, status) == ["OPERATIONAL"] {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("constraint did not become operational");
    }

    /// The second subject lacks the required property and fails its write.
    fn failing_input(ctx: &mut TestContext, graph: &str) -> String {
        constrained_graph(ctx, graph);
        let predicate = knows();
        render(&[
            ("a", predicate.as_str(), "b"),
            ("c", RDF_TYPE, "Bad"),
            ("d", predicate.as_str(), "e"),
        ])
    }

    #[test]
    #[ignore]
    fn test_multi_subject_keeps_type_and_late_required_property_together() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "subject_required_property";
        let predicate = knows();
        let mut triples = vec![("s", RDF_TYPE, "Bad".to_string())];
        triples.extend((0..110).map(|i| ("s", predicate.as_str(), format!("o{i}"))));
        let data = format!("{}<{EX}s> <{EX}required> \"value\" .", render(&triples));
        let query = "MATCH (n:Bad) RETURN n.required";
        for atomic in [false, true] {
            constrained_graph(&mut ctx, graph);
            assert_eq!(insert(&mut ctx, graph, &data, atomic).unwrap(), [112, 1, 0]);
            assert_eq!(column(&mut ctx, graph, query), ["value"]);
        }

        for (ext, last_line) in [("nt", 112), ("ttl", 0)] {
            constrained_graph(&mut ctx, graph);
            assert_eq!(
                bulk(&mut ctx, graph, &data, ext, &[]),
                [112, 1, 0, 1, last_line]
            );
            assert_eq!(column(&mut ctx, graph, query), ["value"]);
            assert_eq!(
                column(&mut ctx, graph, "MATCH (n:Resource) RETURN n.uri").len(),
                112
            );
        }
    }

    #[test]
    #[ignore]
    fn test_multi_subject_bulk_parse_errors_and_skip() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "multi_subject_bulk_parse_error";
        let predicate = knows();
        let first = render(&[
            ("a", predicate.as_str(), "b"),
            ("c", predicate.as_str(), "d"),
        ]);
        let last = render(&[("e", predicate.as_str(), "f")]);
        let data = format!("{first}malformed\n{last}");
        for stop in [&["STOPONERROR"][..], &["MAXERRORS", "1"]] {
            reset(&mut ctx, graph);
            assert_eq!(
                bulk(
                    &mut ctx,
                    graph,
                    &data,
                    "nt",
                    &[&["BATCH", "2"], stop].concat()
                ),
                [2, 2, 1, 1, 2]
            );
            assert_eq!(edges(&mut ctx, graph), [edge("a", "b"), edge("c", "d")]);
        }
        reset(&mut ctx, graph);
        let data_with_trailing_comment =
            format!("{data}# trailing comment\n").replace('\n', "\r\n");
        assert_eq!(
            bulk(
                &mut ctx,
                graph,
                &data_with_trailing_comment,
                "nt",
                &["SKIP", "3", "STOPONERROR"]
            ),
            [1, 1, 0, 1, 4]
        );
        assert_eq!(edges(&mut ctx, graph), [edge("e", "f")]);

        for ext in ["ttl", "trig"] {
            reset(&mut ctx, graph);
            assert!(try_bulk(&mut ctx, graph, &data, ext, &[]).is_err());
            assert!(try_bulk(&mut ctx, graph, &first, ext, &["SKIP", "1"]).is_err());
            let exists: bool = redis::cmd("EXISTS").arg(graph).query(ctx.conn()).unwrap();
            assert!(!exists);
        }
    }

    #[test]
    #[ignore]
    fn test_multi_subject_turtle_partial_write_and_fresh_graph_recovery() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "multi_subject_bulk_partial_blank_node";
        let data = format!("_:worker <{EX}knows> <{EX}target> .\n<{EX}a> <{RDF_TYPE}> <{EX}Bad> .");
        constrained_graph(&mut ctx, graph);
        assert_eq!(bulk(&mut ctx, graph, &data, "ttl", &[]), [2, 1, 1, 0, 0]);
        let blank_nodes = "MATCH (a:BlankNode)-[:knows]->() RETURN a.uri";
        assert_eq!(column(&mut ctx, graph, blank_nodes).len(), 1);

        let fresh = "multi_subject_bulk_fresh_graph";
        constrained_graph(&mut ctx, fresh);
        let repaired = format!("{data}\n<{EX}a> <{EX}required> \"value\" .");
        assert_eq!(
            bulk(&mut ctx, fresh, &repaired, "ttl", &[]),
            [3, 2, 0, 1, 0]
        );
        assert_eq!(column(&mut ctx, fresh, blank_nodes).len(), 1);
        assert_eq!(
            column(&mut ctx, fresh, "MATCH (n:Bad) RETURN n.required"),
            ["value"]
        );
    }

    #[test]
    #[ignore]
    fn test_multi_subject_registers_only_after_execution_succeeds() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "multi_subject_registry_partial_success";
        let data = failing_input(&mut ctx, graph);
        let registered = |ctx: &mut TestContext| {
            redis::cmd("SISMEMBER")
                .arg("rdf:graphs")
                .arg(graph)
                .query::<bool>(ctx.conn())
                .unwrap()
        };

        assert_eq!(insert(&mut ctx, graph, &data, true).unwrap(), [3, 0, 1]);
        assert!(nodes(&mut ctx, graph).is_empty());
        assert!(!registered(&mut ctx));

        let result = insert(&mut ctx, graph, &data, false).unwrap();
        ctx.registered_graphs.push(graph.to_owned());
        assert_eq!(result, [3, 2, 1]);
        assert_eq!(edges(&mut ctx, graph), [edge("a", "b"), edge("d", "e")]);
        assert!(registered(&mut ctx));
    }

    #[test]
    #[ignore]
    fn test_multi_subject_atomic_failure_writes_nothing() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "multi_subject_rollback";
        let data = failing_input(&mut ctx, graph);
        let existing = format!("<{EX}a> <{EX}knows> <{EX}original> .");
        assert_eq!(
            insert(&mut ctx, graph, &existing, false).unwrap(),
            [1, 1, 0]
        );
        assert_eq!(
            column(
                &mut ctx,
                graph,
                &format!("MATCH (n:Resource {{uri: '{EX}a'}}) SET n.name = 'before' RETURN n.name")
            ),
            ["before"]
        );
        let existing_nodes = nodes(&mut ctx, graph);
        let existing_edges = edges(&mut ctx, graph);
        let data = format!("<{EX}a> <{EX}name> \"after\" .\n{data}");

        assert_eq!(insert(&mut ctx, graph, &data, true).unwrap(), [4, 0, 1]);
        assert_eq!(nodes(&mut ctx, graph), existing_nodes);
        assert_eq!(edges(&mut ctx, graph), existing_edges);
        assert_eq!(
            column(
                &mut ctx,
                graph,
                &format!("MATCH (n:Resource {{uri: '{EX}a'}}) RETURN n.name")
            ),
            ["before"]
        );

        constrained_graph(&mut ctx, graph);
        let predicate = knows();
        let mut triples: Vec<_> = (0..110)
            .map(|i| ("s", predicate.as_str(), format!("o{i}")))
            .collect();
        triples.push(("s", RDF_TYPE, "Bad".to_string()));
        assert_eq!(
            insert(&mut ctx, graph, &render(&triples), true).unwrap(),
            [111, 0, 1]
        );
        assert!(nodes(&mut ctx, graph).is_empty());
        assert!(edges(&mut ctx, graph).is_empty());
    }

    #[test]
    #[ignore]
    fn test_multi_subject_bulk_reports_errors_and_committed_batches() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "multi_subject_bulk_errors";

        // Later successes count, but never advance the checkpoint past a failed batch.
        for (batch, batches, last_line) in [("1", 2, 1), ("2", 1, 0), ("1000", 0, 0)] {
            for (ext, last_line) in [("nt", last_line), ("ttl", 0)] {
                let data = failing_input(&mut ctx, graph);
                assert_eq!(
                    bulk(&mut ctx, graph, &data, ext, &["BATCH", batch]),
                    [3, 2, 1, batches, last_line],
                    "{ext} BATCH {batch}"
                );
                assert_eq!(edges(&mut ctx, graph), [edge("a", "b"), edge("d", "e")]);
                assert_eq!(nodes(&mut ctx, graph).len(), 4);
            }
        }

        for (ext, reply) in [("nt", [2, 1, 1, 1, 1]), ("ttl", [3, 1, 1, 1, 0])] {
            for stop in [&["STOPONERROR"][..], &["MAXERRORS", "1"]] {
                let data = failing_input(&mut ctx, graph);
                let options = [&["BATCH", "1"], stop].concat();
                assert_eq!(
                    bulk(&mut ctx, graph, &data, ext, &options),
                    reply,
                    "{ext} {stop:?}"
                );
                assert_eq!(edges(&mut ctx, graph), [edge("a", "b")]);
            }
        }
    }

    /// `count` triples that each have their own subject.
    fn many_subjects(count: usize) -> String {
        let predicate = knows();
        let triples: Vec<_> = (0..count)
            .map(|i| (format!("s{i}"), predicate.as_str(), format!("o{i}")))
            .collect();
        render(&triples)
    }

    #[test]
    #[ignore]
    fn test_multi_subject_large_input_is_stored_completely() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "multi_subject_large";

        reset(&mut ctx, graph);
        assert_eq!(
            bulk(&mut ctx, graph, &many_subjects(1000), "nt", &[]),
            [1000, 1000, 0, 1, 1000]
        );
        assert_eq!(edges(&mut ctx, graph).len(), 1000);

        let predicate = knows();
        let triples: Vec<_> = (0..1000)
            .map(|i| ("s".to_string(), predicate.as_str(), format!("o{i}")))
            .collect();
        let data = render(&triples);
        reset(&mut ctx, graph);
        assert_eq!(
            bulk(&mut ctx, graph, &data, "nt", &[]),
            [1000, 0, 1000, 0, 0]
        );
        assert!(insert(&mut ctx, graph, &data, false).is_err());
        let exists: bool = redis::cmd("EXISTS").arg(graph).query(ctx.conn()).unwrap();
        assert!(!exists);

        assert_eq!(
            bulk(&mut ctx, graph, &data, "nt", &["BATCH", "100"]),
            [1000, 10, 0, 10, 1000]
        );
        assert_eq!(edges(&mut ctx, graph).len(), 1000);

        assert_alive(&mut ctx);
    }

    #[test]
    #[ignore]
    fn test_multi_subject_atomic_size_limit() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "multi_subject_atomic_limit";

        reset(&mut ctx, graph);
        assert_eq!(
            insert(&mut ctx, graph, &many_subjects(150), true).unwrap(),
            [150, 150, 0]
        );
        assert_eq!(edges(&mut ctx, graph).len(), 150);

        reset(&mut ctx, graph);
        assert!(insert(&mut ctx, graph, &many_subjects(1000), true).is_err());
        let exists: bool = redis::cmd("EXISTS").arg(graph).query(ctx.conn()).unwrap();
        assert!(!exists, "a refused insert should not create the graph");

        assert_alive(&mut ctx);
    }
}

// ============================================================================
// RDF.NAMESPACES Tests
// ============================================================================

mod rdf_namespaces {
    use super::*;

    #[test]
    #[ignore]
    fn test_namespaces_add() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let result: RedisResult<redis::Value> = redis::cmd("RDF.NAMESPACES")
            .arg("test_ns_graph")
            .arg("ADD")
            .arg("ex")
            .arg("http://example.org/")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.NAMESPACES ADD should succeed: {:?}",
            result.err()
        );
    }

    #[test]
    #[ignore]
    fn test_namespaces_add_multiple() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // Add multiple namespaces
        let namespaces = [
            ("rdf", "http://www.w3.org/1999/02/22-rdf-syntax-ns#"),
            ("rdfs", "http://www.w3.org/2000/01/rdf-schema#"),
            ("xsd", "http://www.w3.org/2001/XMLSchema#"),
            ("foaf", "http://xmlns.com/foaf/0.1/"),
        ];

        for (prefix, uri) in namespaces {
            let result: RedisResult<redis::Value> = redis::cmd("RDF.NAMESPACES")
                .arg("test_ns_multi")
                .arg("ADD")
                .arg(prefix)
                .arg(uri)
                .query(ctx.conn());

            assert!(
                result.is_ok(),
                "RDF.NAMESPACES ADD {} should succeed: {:?}",
                prefix,
                result.err()
            );
        }
    }

    #[test]
    #[ignore]
    fn test_namespaces_list() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // First add some namespaces
        let _ = redis::cmd("RDF.NAMESPACES")
            .arg("test_ns_list")
            .arg("ADD")
            .arg("ex")
            .arg("http://example.org/")
            .query::<redis::Value>(ctx.conn());

        let _ = redis::cmd("RDF.NAMESPACES")
            .arg("test_ns_list")
            .arg("ADD")
            .arg("foaf")
            .arg("http://xmlns.com/foaf/0.1/")
            .query::<redis::Value>(ctx.conn());

        // List namespaces
        let result: RedisResult<redis::Value> = redis::cmd("RDF.NAMESPACES")
            .arg("test_ns_list")
            .arg("LIST")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.NAMESPACES LIST should succeed: {:?}",
            result.err()
        );
    }

    #[test]
    #[ignore]
    fn test_namespaces_remove() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // Add a namespace
        let _ = redis::cmd("RDF.NAMESPACES")
            .arg("test_ns_remove")
            .arg("ADD")
            .arg("temp")
            .arg("http://temp.example.org/")
            .query::<redis::Value>(ctx.conn());

        // Remove it
        let result: RedisResult<redis::Value> = redis::cmd("RDF.NAMESPACES")
            .arg("test_ns_remove")
            .arg("REMOVE")
            .arg("temp")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.NAMESPACES REMOVE should succeed: {:?}",
            result.err()
        );
    }

    #[test]
    #[ignore]
    fn test_namespaces_invalid_prefix() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // Invalid prefix (starts with number)
        let result: RedisResult<redis::Value> = redis::cmd("RDF.NAMESPACES")
            .arg("test_ns_invalid")
            .arg("ADD")
            .arg("123prefix")
            .arg("http://example.org/")
            .query(ctx.conn());

        assert!(
            result.is_err(),
            "RDF.NAMESPACES with invalid prefix should fail"
        );
    }

    #[test]
    #[ignore]
    fn test_namespaces_invalid_uri() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // Invalid URI (no scheme)
        let result: RedisResult<redis::Value> = redis::cmd("RDF.NAMESPACES")
            .arg("test_ns_invalid_uri")
            .arg("ADD")
            .arg("ex")
            .arg("not-a-valid-uri")
            .query(ctx.conn());

        assert!(
            result.is_err(),
            "RDF.NAMESPACES with invalid URI should fail"
        );
    }

    #[test]
    #[ignore]
    fn test_namespaces_persistence() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        // Add a namespace
        let _ = redis::cmd("RDF.NAMESPACES")
            .arg("test_ns_persist")
            .arg("ADD")
            .arg("persistent")
            .arg("http://persistent.example.org/")
            .query::<redis::Value>(ctx.conn());

        // List should include it
        let result: RedisResult<Vec<redis::Value>> = redis::cmd("RDF.NAMESPACES")
            .arg("test_ns_persist")
            .arg("LIST")
            .query(ctx.conn());

        assert!(result.is_ok(), "RDF.NAMESPACES LIST should succeed");

        // Verify the namespace is present (implementation-specific check)
        let values = result.unwrap();
        assert!(
            !values.is_empty(),
            "Namespace list should not be empty after adding"
        );
    }
}

// ============================================================================
// RDF.DELETE Command Tests
// ============================================================================

mod rdf_delete {
    use super::*;

    /// Helper to setup test data
    fn setup_test_data(ctx: &mut TestContext, graph: &str) {
        // Create the graph
        let _ = redis::cmd("RDF.GRAPH")
            .arg("CREATE")
            .arg(graph)
            .query::<redis::Value>(ctx.conn());

        // Insert test data
        let turtle_data = r#"
            @prefix ex: <http://example.org/> .
            @prefix foaf: <http://xmlns.com/foaf/0.1/> .
            
            ex:alice a foaf:Person ;
                foaf:name "Alice" ;
                foaf:age "30" ;
                foaf:knows ex:bob, ex:charlie .
            
            ex:bob a foaf:Person ;
                foaf:name "Bob" ;
                foaf:knows ex:charlie .
            
            ex:charlie a foaf:Person ;
                foaf:name "Charlie" .
        "#;

        let _ = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(turtle_data)
            .query::<redis::Value>(ctx.conn());
    }

    #[test]
    #[ignore]
    fn test_delete_specific_triple() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "test_delete_specific";
        setup_test_data(&mut ctx, graph);

        // Delete Alice's age
        let result: RedisResult<i64> = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("<http://example.org/alice>")
            .arg("<http://xmlns.com/foaf/0.1/age>")
            .arg("\"30\"")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.DELETE should succeed: {:?}",
            result.err()
        );
        let deleted = result.unwrap();
        assert!(
            deleted >= 0,
            "Should return number of deleted relationships"
        );
    }

    #[test]
    #[ignore]
    fn test_delete_by_subject_wildcard() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "test_delete_subject";
        setup_test_data(&mut ctx, graph);

        // Delete all triples about Alice
        let result: RedisResult<i64> = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("<http://example.org/alice>")
            .arg("*")
            .arg("*")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.DELETE should succeed: {:?}",
            result.err()
        );
        let deleted = result.unwrap();
        assert!(
            deleted > 0,
            "Should delete multiple relationships for alice"
        );
    }

    #[test]
    #[ignore]
    fn test_delete_by_predicate_wildcard() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "test_delete_predicate";
        setup_test_data(&mut ctx, graph);

        // Delete all "knows" relationships
        let result: RedisResult<i64> = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("*")
            .arg("<http://xmlns.com/foaf/0.1/knows>")
            .arg("*")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.DELETE should succeed: {:?}",
            result.err()
        );
        let deleted = result.unwrap();
        assert!(deleted >= 3, "Should delete all knows relationships");
    }

    #[test]
    #[ignore]
    fn test_delete_by_object_wildcard() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "test_delete_object";
        setup_test_data(&mut ctx, graph);

        // Delete all relationships pointing to Charlie
        let result: RedisResult<i64> = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("*")
            .arg("*")
            .arg("<http://example.org/charlie>")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.DELETE should succeed: {:?}",
            result.err()
        );
        let deleted = result.unwrap();
        assert!(
            deleted >= 2,
            "Should delete relationships pointing to charlie"
        );
    }

    #[test]
    #[ignore]
    fn test_delete_with_orphans() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "test_delete_orphans";
        setup_test_data(&mut ctx, graph);

        // Delete all relationships, keeping orphaned nodes
        let result: RedisResult<Vec<i64>> = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("*")
            .arg("*")
            .arg("*")
            .arg("ORPHANS")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.DELETE with ORPHANS should succeed: {:?}",
            result.err()
        );
        let stats = result.unwrap();
        assert_eq!(
            stats.len(),
            2,
            "Should return [rels_deleted, nodes_deleted]"
        );
    }

    #[test]
    #[ignore]
    fn test_delete_orphans_only_removes_safe_affected_endpoints() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "test_delete_orphans_scoped";
        let _ = redis::cmd("RDF.GRAPH")
            .arg("DROP")
            .arg(graph)
            .query::<redis::Value>(ctx.conn());
        let _: redis::Value = redis::cmd("RDF.GRAPH")
            .arg("CREATE")
            .arg(graph)
            .query(ctx.conn())
            .unwrap();
        let inserted: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(
                r#"<urn:a> <http://example.org/knows> <urn:b> .
                   <urn:c> <http://example.org/name> "Carol" .
                   <urn:typed> a <http://example.org/Person> .
                   <urn:typed> <http://example.org/knows> <urn:literal> .
                   <urn:literal> <http://example.org/name> "Alice" .
                   <urn:base> a <http://example.org/Resource> ;
                       <http://example.org/knows> <urn:base-target> .
                   <urn:protected> <http://example.org/isBlank> false ;
                       <http://example.org/knows> <urn:protected-target> .
                   <urn:shared> <http://example.org/knows> <urn:other> ."#,
            )
            .arg("FORMAT")
            .arg("turtle")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(inserted[2], 0);

        let query = |ctx: &mut TestContext, cypher: &str| -> redis::Value {
            redis::cmd("GRAPH.QUERY")
                .arg(graph)
                .arg(cypher)
                .query(ctx.conn())
                .unwrap()
        };
        let count = |ctx: &mut TestContext, cypher: &str| -> i64 {
            let result = query(ctx, cypher);
            match result {
                redis::Value::Array(parts) => match &parts[1] {
                    redis::Value::Array(rows) => match &rows[0] {
                        redis::Value::Array(values) => match values[0] {
                            redis::Value::Int(n) => n,
                            ref value => panic!("Unexpected count: {value:?}"),
                        },
                        ref row => panic!("Unexpected row: {row:?}"),
                    },
                    ref rows => panic!("Unexpected rows: {rows:?}"),
                },
                result => panic!("Unexpected query result: {result:?}"),
            }
        };
        query(
            &mut ctx,
            "CREATE (:Application {name:'keep'}), \
             (:Resource {uri:'urn:app', isBlank:false})-[:knows {predicate:'http://example.org/knows'}]->(:Resource {uri:'urn:target', isBlank:false})",
        );
        let inserted: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg("<urn:app> <http://example.org/knows> <urn:target> .")
            .arg("FORMAT")
            .arg("turtle")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(inserted[2], 0);
        query(
            &mut ctx,
            "MATCH (s:Resource {uri:'urn:shared'})-[r]->(o:Resource {uri:'urn:other'}) \
             SET r.graph = 'urn:g1' \
             CREATE (s)-[:knows {predicate:'http://example.org/knows', graph:'urn:g2'}]->(o)",
        );
        let delete = |ctx: &mut TestContext, subject: &str, object: &str, named: Option<&str>| {
            let mut cmd = redis::cmd("RDF.DELETE");
            cmd.arg(graph)
                .arg(subject)
                .arg("<http://example.org/knows>")
                .arg(object);
            if let Some(name) = named {
                cmd.arg("GRAPH").arg(name);
            }
            cmd.arg("ORPHANS").query::<Vec<i64>>(ctx.conn()).unwrap()
        };

        let initial_nodes = count(&mut ctx, "MATCH (n) RETURN count(n)");
        assert_eq!(delete(&mut ctx, "<urn:missing>", "<urn:b>", None), [0, 0]);
        assert_eq!(count(&mut ctx, "MATCH (n) RETURN count(n)"), initial_nodes);
        assert_eq!(delete(&mut ctx, "<urn:a>", "<urn:b>", None), [1, 2]);
        assert_eq!(
            delete(&mut ctx, "<urn:typed>", "<urn:literal>", None),
            [1, 0]
        );
        assert_eq!(delete(&mut ctx, "<urn:app>", "<urn:target>", None), [1, 0]);
        assert_eq!(
            delete(&mut ctx, "<urn:base>", "<urn:base-target>", None),
            [1, 1]
        );
        assert_eq!(
            delete(&mut ctx, "<urn:protected>", "<urn:protected-target>", None),
            [1, 1]
        );
        assert_eq!(
            delete(&mut ctx, "<urn:shared>", "<urn:other>", Some("urn:g1")),
            [1, 0]
        );
        assert_eq!(
            count(
                &mut ctx,
                "MATCH (n) WHERE (n:Resource AND ((n.uri = 'urn:c' AND n.name = 'Carol') \
                 OR (n.uri = 'urn:typed' AND n:Person) \
                 OR (n.uri = 'urn:literal' AND n.name = 'Alice') \
                 OR n.uri = 'urn:base' OR n.uri = 'urn:protected' \
                 OR n.uri = 'urn:app' OR n.uri = 'urn:target' \
                 OR n.uri = 'urn:shared' OR n.uri = 'urn:other')) \
                 OR (n:Application AND n.name = 'keep') RETURN count(n)"
            ),
            10
        );
        assert_eq!(
            count(
                &mut ctx,
                "MATCH (:Resource {uri:'urn:shared'})-[r]->(:Resource {uri:'urn:other'}) \
                 WHERE r.graph = 'urn:g2' RETURN count(r)"
            ),
            1
        );

        let inserted: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg("<urn:self> <http://example.org/knows> <urn:self> .")
            .arg("FORMAT")
            .arg("turtle")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(inserted[2], 0);
        query(
            &mut ctx,
            "MATCH (s:Resource {uri:'urn:self'}) \
             CREATE (s)-[:name {predicate:'http://example.org/name'}]->(:Literal {value:'test'})",
        );
        let stats: Vec<i64> = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("<urn:self>")
            .arg("*")
            .arg("*")
            .arg("ORPHANS")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(stats, [2, 1]);

        query(
            &mut ctx,
            "CREATE (:Resource:__FalkorSemanticOwned \
                     {uri:'urn:legacy-owned', isBlank:false}) \
                 -[:knows {predicate:'http://example.org/knows'}]-> \
                 (:Resource {uri:'urn:legacy-target', isBlank:false})",
        );
        assert_eq!(
            delete(&mut ctx, "<urn:legacy-owned>", "<urn:legacy-target>", None),
            [1, 0]
        );

        let inserted: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(
                r#"<urn:literal-one> <http://example.org/label> "shared literal" .
                   <urn:literal-two> <http://example.org/label> "shared literal" ."#,
            )
            .arg("FORMAT")
            .arg("turtle")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(inserted[2], 0);
        let delete_literal = |ctx: &mut TestContext, subject: &str| {
            redis::cmd("RDF.DELETE")
                .arg(graph)
                .arg(subject)
                .arg("<http://example.org/label>")
                .arg("\"shared literal\"")
                .arg("ORPHANS")
                .query::<Vec<i64>>(ctx.conn())
                .unwrap()
        };
        assert_eq!(delete_literal(&mut ctx, "<urn:literal-one>"), [1, 0]);
        assert_eq!(
            count(
                &mut ctx,
                "MATCH (n:Literal {value:'shared literal'}) RETURN count(n)"
            ),
            1
        );
        assert_eq!(delete_literal(&mut ctx, "<urn:literal-two>"), [1, 1]);
        assert_eq!(
            count(
                &mut ctx,
                "MATCH (n:Literal {value:'shared literal'}) RETURN count(n)"
            ),
            0
        );
        let inserted: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg("<urn:literal-language> <http://example.org/label> \"bonjour\"@fr .")
            .arg("FORMAT")
            .arg("turtle")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(inserted[2], 0);
        let stats: Vec<i64> = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("<urn:literal-language>")
            .arg("<http://example.org/label>")
            .arg("\"bonjour\"@fr")
            .arg("ORPHANS")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(stats, [1, 1]);
        assert_eq!(
            count(
                &mut ctx,
                "MATCH (n:Literal {value:'bonjour', language:'fr'}) RETURN count(n)"
            ),
            0
        );

        query(
            &mut ctx,
            "CREATE (s:Resource {uri:'urn:literal-guard'}), \
             (s)-[:label {predicate:'http://example.org/label'}]->\
                 (:Literal {value:'guard-unowned', datatype:'urn:datatype'}), \
             (s)-[:label {predicate:'http://example.org/label'}]->\
                 (:Literal:__FalkorSemanticOwned {value:'guard-extra', datatype:'urn:datatype', \
                     __FalkorSemanticOwned:true, custom:'keep'}), \
             (s)-[:label {predicate:'http://example.org/label'}]->\
                 (:Literal:__FalkorSemanticOwned {value:'guard-connected', datatype:'urn:datatype', \
                     __FalkorSemanticOwned:true})-[:custom]->(:Application), \
             (s)-[:label {predicate:'http://example.org/label'}]->\
                 (:Literal:__FalkorSemanticOwned {value:'guard-clean', datatype:'urn:datatype', \
                     __FalkorSemanticOwned:true})",
        );
        let deleted: i64 = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("<urn:literal-guard>")
            .arg("<http://example.org/label>")
            .arg("*")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(deleted, 4);
        let redis::Value::Array(reply) = query(
            &mut ctx,
            "MATCH (n:Literal) WHERE n.value STARTS WITH 'guard-' \
             RETURN n.value ORDER BY n.value",
        ) else {
            panic!("Expected literal query rows");
        };
        let survivors: Vec<Vec<String>> = redis::from_redis_value(reply[1].clone()).unwrap();
        assert_eq!(
            survivors,
            [["guard-connected"], ["guard-extra"], ["guard-unowned"]]
        );
        assert_eq!(
            count(
                &mut ctx,
                "MATCH (:Literal {value:'guard-connected'})-[:custom]->(:Application) \
                 RETURN count(*)"
            ),
            1
        );

        query(
            &mut ctx,
            "CREATE (:Resource:__FalkorSemanticOwned:__FalkorSemanticPendingOrphanCleanup \
                     {uri:'urn:marker-collision', isBlank:false, \
                      __FalkorSemanticOwned:true, \
                      __FalkorSemanticPendingOrphanCleanup:true})",
        );
        assert_eq!(delete(&mut ctx, "<urn:missing>", "<urn:b>", None), [0, 0]);
        assert_eq!(
            count(
                &mut ctx,
                "MATCH (n:Resource {uri:'urn:marker-collision'}) \
                 WHERE n.__FalkorSemanticPendingOrphanCleanup = true RETURN count(n)"
            ),
            1
        );

        let _: redis::Value = redis::cmd("RDF.GRAPH")
            .arg("DROP")
            .arg(graph)
            .query(ctx.conn())
            .unwrap();
    }

    #[test]
    #[ignore]
    fn test_delete_updates_literal_properties_and_type_labels() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "test_delete_projections";
        let _: redis::Value = redis::cmd("RDF.GRAPH")
            .arg("CREATE")
            .arg(graph)
            .query(ctx.conn())
            .unwrap();
        let inserted: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(
                r#"@prefix ex: <https://example.org/> .
                   @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
                   ex:a a ex:Person, ex:Employee, <urn:other#Employee> ;
                       ex:name "Alicia"@es, "Alice"@fr, "Alice"@en ;
                       ex:code "42", "42"^^xsd:integer ;
                       ex:knows ex:b ."#,
            )
            .arg("FORMAT")
            .arg("turtle")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(inserted[2], 0);

        let delete = |ctx: &mut TestContext, subject, predicate, object, scope: Option<&str>| {
            let mut command = redis::cmd("RDF.DELETE");
            command.arg(graph).arg(subject).arg(predicate).arg(object);
            if let Some(scope) = scope {
                command.arg("GRAPH").arg(scope);
            }
            command.query::<i64>(ctx.conn()).unwrap()
        };
        let count = |ctx: &mut TestContext, pattern: &str| {
            let result: Vec<redis::Value> = redis::cmd("GRAPH.RO_QUERY")
                .arg(graph)
                .arg(format!("{pattern} RETURN count(*)"))
                .query(ctx.conn())
                .unwrap();
            let rows: Vec<Vec<i64>> = redis::from_redis_value(result[1].clone()).unwrap();
            rows[0][0]
        };
        let subject = "<https://example.org/a>";
        let name = "<https://example.org/name>";
        let rdf_type = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>";

        // Tag default-graph edges directly, like data stored before named graphs were kept.
        let _: redis::Value = redis::cmd("GRAPH.QUERY")
            .arg(graph)
            .arg(
                "MATCH (s:Resource {uri:'https://example.org/a'})-[r]->(o) \
                 WHERE (type(r) = 'name' AND o.value IN ['Alice', 'Alicia']) \
                    OR (type(r) = 'type' AND o.uri IN ['https://example.org/Employee', 'urn:other#Employee']) \
                 SET r.graph = CASE WHEN o.value = 'Alice' OR o.uri = 'https://example.org/Employee' \
                                    THEN 'urn:g1' ELSE 'urn:g2' END",
            )
            .query(ctx.conn())
            .unwrap();
        assert_eq!(
            delete(&mut ctx, subject, name, "\"Alice\"@en", Some("urn:g2")),
            0
        );
        assert_eq!(
            delete(&mut ctx, subject, name, "\"Alice\"@en", Some("urn:g1")),
            1
        );
        assert_eq!(delete(&mut ctx, subject, name, "\"Alice\"@en", None), 0);
        assert_eq!(
            count(
                &mut ctx,
                "MATCH (:Resource {uri:'https://example.org/a', name:'Alice'}) \
                 -[:name {graph:'urn:g1'}]->(:Literal {value:'Alice', language:'fr'})"
            ),
            1
        );
        assert_eq!(
            delete(&mut ctx, subject, name, "\"Alice\"@fr", Some("urn:g1")),
            1
        );
        assert_eq!(
            count(
                &mut ctx,
                "MATCH (s:Resource:Person:Employee {uri:'https://example.org/a', name:'Alicia'}) \
                 -[:name {graph:'urn:g2'}]->(:Literal {value:'Alicia', language:'es'}) \
                 MATCH (s)-[:knows]->(:Resource {uri:'https://example.org/b'})"
            ),
            1
        );
        assert_eq!(
            delete(
                &mut ctx,
                subject,
                rdf_type,
                "<https://example.org/Person>",
                None
            ),
            1
        );
        assert_eq!(
            delete(
                &mut ctx,
                subject,
                "*",
                "<https://example.org/Employee>",
                Some("urn:g1")
            ),
            1
        );
        assert_eq!(
            count(
                &mut ctx,
                "MATCH (s:Employee {uri:'https://example.org/a'}) \
                 -[:type {graph:'urn:g2'}]->(:Resource {uri:'urn:other#Employee'}) \
                 WHERE NOT s:Person"
            ),
            1
        );
        let surviving_types: String = redis::cmd("RDF.QUERY")
            .arg(graph)
            .arg("SELECT ?class WHERE { <https://example.org/a> a ?class }")
            .arg("FORMAT")
            .arg("csv")
            .query(ctx.conn())
            .unwrap();
        assert_eq!(
            surviving_types.lines().collect::<Vec<_>>(),
            ["class", "urn:other#Employee"]
        );
        assert_eq!(delete(&mut ctx, "*", rdf_type, "*", Some("urn:g2")), 1);
        assert_eq!(
            delete(
                &mut ctx,
                "*",
                "*",
                "\"42\"^^<http://www.w3.org/2001/XMLSchema#integer>",
                None
            ),
            1
        );
        assert_eq!(
            count(
                &mut ctx,
                "MATCH (s:Resource {uri:'https://example.org/a', code:42})-[:code]->\
                 (:Literal {value:'42', datatype:'http://www.w3.org/2001/XMLSchema#string'}) \
                 WHERE NOT s:Person AND NOT s:Employee"
            ),
            1
        );
        assert_eq!(delete(&mut ctx, "*", name, "*", None), 1);
        assert_eq!(
            count(
                &mut ctx,
                "MATCH (s:Resource {uri:'https://example.org/a'}) WHERE s.name IS NULL"
            ),
            1
        );
        assert_eq!(
            delete(&mut ctx, subject, "*", "<https://example.org/b>", None),
            1
        );

        let _: redis::Value = redis::cmd("RDF.GRAPH")
            .arg("DROP")
            .arg(graph)
            .query(ctx.conn())
            .unwrap();
    }

    #[test]
    #[ignore]
    fn test_delete_literal_with_language() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "test_delete_lang";

        // Create graph and insert data with language tags
        let _ = redis::cmd("RDF.GRAPH")
            .arg("CREATE")
            .arg(graph)
            .query::<redis::Value>(ctx.conn());

        let turtle_data = r#"
            @prefix ex: <http://example.org/> .
            @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
            
            ex:paris rdfs:label "Paris"@en ;
                     rdfs:label "Paris"@fr .
        "#;

        let _ = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(turtle_data)
            .query::<redis::Value>(ctx.conn());

        // Delete only the English label
        let result: RedisResult<i64> = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("<http://example.org/paris>")
            .arg("<http://www.w3.org/2000/01/rdf-schema#label>")
            .arg("\"Paris\"@en")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.DELETE with language tag should succeed: {:?}",
            result.err()
        );
    }

    #[test]
    #[ignore]
    fn test_delete_typed_literal() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "test_delete_typed";

        // Create graph and insert data with typed literals
        let _ = redis::cmd("RDF.GRAPH")
            .arg("CREATE")
            .arg(graph)
            .query::<redis::Value>(ctx.conn());

        let turtle_data = r#"
            @prefix ex: <http://example.org/> .
            @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
            
            ex:product1 ex:price "29.99"^^xsd:decimal ;
                        ex:quantity "100"^^xsd:integer .
        "#;

        let _ = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(turtle_data)
            .query::<redis::Value>(ctx.conn());

        // Delete the price
        let result: RedisResult<i64> = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("<http://example.org/product1>")
            .arg("<http://example.org/price>")
            .arg("\"29.99\"^^<http://www.w3.org/2001/XMLSchema#decimal>")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.DELETE with typed literal should succeed: {:?}",
            result.err()
        );
    }

    #[test]
    #[ignore]
    fn test_delete_nonexistent_graph() {
        let mut ctx = TestContext::new().expect("Failed to create test context");

        let result: RedisResult<i64> = redis::cmd("RDF.DELETE")
            .arg("nonexistent_graph_delete")
            .arg("<http://example.org/s>")
            .arg("<http://example.org/p>")
            .arg("<http://example.org/o>")
            .query(ctx.conn());

        assert!(
            result.is_err(),
            "RDF.DELETE on nonexistent graph should fail"
        );
    }

    #[test]
    #[ignore]
    fn test_delete_invalid_pattern() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "test_delete_invalid";

        let _ = redis::cmd("RDF.GRAPH")
            .arg("CREATE")
            .arg(graph)
            .query::<redis::Value>(ctx.conn());

        for (subject, predicate) in [
            ("invalid-uri", "<http://example.org/p>"),
            ("\"literal\"", "*"),
            ("*", "_:not-a-predicate"),
            ("*", "\"literal\""),
        ] {
            let result: RedisResult<i64> = redis::cmd("RDF.DELETE")
                .arg(graph)
                .arg(subject)
                .arg(predicate)
                .arg("*")
                .query(ctx.conn());
            assert!(
                result.is_err(),
                "Unexpected match for {subject} {predicate}"
            );
        }
    }

    #[test]
    #[ignore]
    fn test_delete_no_matches() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph = "test_delete_nomatch";
        setup_test_data(&mut ctx, graph);

        // Delete a triple that doesn't exist
        let result: RedisResult<i64> = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("<http://example.org/nonexistent>")
            .arg("<http://example.org/nonexistent>")
            .arg("<http://example.org/nonexistent>")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.DELETE with no matches should succeed: {:?}",
            result.err()
        );
        let deleted = result.unwrap();
        assert_eq!(deleted, 0, "Should delete 0 relationships when no match");
    }
}

// ============================================================================
// Test Runner Helper
// ============================================================================

/// Main test that can be run to verify the test infrastructure works
#[test]
#[ignore]
fn test_infrastructure_works() {
    // This test just verifies we can start Redis and connect
    let ctx = TestContext::new();
    assert!(
        ctx.is_ok(),
        "Should be able to create test context: {:?}",
        ctx.err()
    );

    let mut ctx = ctx.unwrap();
    let pong: RedisResult<String> = redis::cmd("PING").query(ctx.conn());
    assert_eq!(pong.unwrap(), "PONG");
}

// ============================================================================
// RDF.QUERY insertion regression
// ============================================================================

#[test]
#[ignore]
fn test_query_result_decoding_preserves_rdf_types() {
    use serde_json::{json, Value};

    let mut ctx = TestContext::new().expect("Failed to create test context");
    let graph = "test_query_result_decoding";
    // Blank-node scopes differ per insert, so a reused graph would add bindings.
    let _: RedisResult<redis::Value> = redis::cmd("RDF.GRAPH")
        .arg("DROP")
        .arg(graph)
        .query(ctx.conn());
    let _: RedisResult<redis::Value> = redis::cmd("GRAPH.DELETE").arg(graph).query(ctx.conn());
    let _: String = redis::cmd("RDF.GRAPH")
        .arg("CREATE")
        .arg(graph)
        .query(ctx.conn())
        .unwrap();
    let data = r#"
        <urn:a> <urn:knows> <urn:b> ;
            <urn:word> "word" ;
            <urn:rank> 10, 2 ;
            <urn:blank> _:class ;
            <urn:label> "Bonjour"@fr ;
            <urn:code> "01"^^<http://www.w3.org/2001/XMLSchema#integer> ;
            <https://example.org/value> 42 .
    "#;
    assert_eq!(
        redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(data)
            .arg(&["FORMAT", "turtle"])
            .query::<Vec<i64>>(ctx.conn())
            .unwrap(),
        [8, 1, 0]
    );

    let select = "SELECT ?s ?o WHERE { ?s <urn:knows> ?o }";
    let parsed = falkorsemantic_parser::SparqlParser::new()
        .parse(select)
        .unwrap();
    let cypher = falkorsemantic_mapper::query::SparqlToCypher::new()
        .translate(&parsed)
        .unwrap();
    type CompactRow = Vec<(i64, Vec<redis::Value>)>;
    let (columns, rows, _): (Vec<(i64, String)>, Vec<CompactRow>, redis::Value) =
        redis::cmd("GRAPH.QUERY")
            .arg(graph)
            .arg(cypher.query)
            .arg("--compact")
            .query(ctx.conn())
            .unwrap();
    assert_eq!(columns, [(1, "s".into()), (1, "o".into())]);
    let [row] = rows.as_slice() else {
        panic!("expected one raw FalkorDB row, got {rows:?}");
    };
    assert_eq!(row.len(), 2);
    for ((tag, properties), uri) in row.iter().zip(["urn:a", "urn:b"]) {
        assert_eq!(*tag, 10);
        let value = properties.chunks_exact(2).find_map(|entry| {
            if redis::from_redis_value_ref::<String>(&entry[0])
                .ok()
                .as_deref()
                == Some("uri")
            {
                redis::from_redis_value_ref::<(i64, String)>(&entry[1]).ok()
            } else {
                None
            }
        });
        assert_eq!(value, Some((2, uri.to_string())));
    }

    let mut query = |sparql: &str| -> Value {
        let result: String = redis::cmd("RDF.QUERY")
            .arg(graph)
            .arg(sparql)
            .arg(&["TIMEOUT", "5000"])
            .query(ctx.conn())
            .unwrap();
        serde_json::from_str(&result).unwrap()
    };

    let terms = query(select);
    assert_eq!(
        terms,
        json!({"head": {"vars": ["s", "o"]}, "results": {"bindings": [{
            "s": {"type": "uri", "value": "urn:a"},
            "o": {"type": "uri", "value": "urn:b"}
        }]}})
    );

    let metadata = query(
        "SELECT ?blank ?repeat ?label ?code ?missing ?decimal ?boolean ?asText WHERE {
            <urn:a> <urn:blank> ?blank, ?repeat ; <urn:label> ?label ; <urn:code> ?code .
            OPTIONAL { <urn:a> <urn:missing> ?missing }
            BIND(2.50 AS ?decimal)
            BIND(1 < 2 AS ?boolean)
            BIND(STR(<urn:word>) AS ?asText)
        }",
    );
    let bindings = metadata["results"]["bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 1);
    let row = bindings[0].as_object().unwrap();
    assert_eq!(row.len(), 7);
    assert_eq!(row["blank"]["type"], "bnode");
    assert!(row["blank"]["value"]
        .as_str()
        .is_some_and(|label| !label.is_empty()));
    assert_eq!(row["blank"], row["repeat"]);
    assert_eq!(
        row["label"],
        json!({"type": "literal", "xml:lang": "fr", "value": "Bonjour"})
    );
    assert_eq!(
        row["code"],
        json!({"type": "literal", "datatype": "http://www.w3.org/2001/XMLSchema#integer", "value": "01"})
    );
    assert_eq!(
        row["decimal"],
        json!({"type": "literal", "datatype": "http://www.w3.org/2001/XMLSchema#decimal", "value": "2.50"})
    );
    assert_eq!(
        row["boolean"],
        json!({"type": "literal", "datatype": "http://www.w3.org/2001/XMLSchema#boolean", "value": "true"})
    );
    assert_eq!(
        row["asText"],
        json!({"type": "literal", "value": "urn:word"})
    );
    assert!(!row.contains_key("missing"));
    assert_eq!(
        query("ASK { <urn:a> <urn:knows> <urn:b> }")["boolean"],
        true
    );

    let mut rows = |sparql: &str| -> Vec<Value> {
        let result = query(sparql);
        result["results"]["bindings"].as_array().unwrap().clone()
    };
    let iri = |value: &str| json!({"type": "uri", "value": value});
    let row = rows(
        "SELECT ?iri ?text ?node ?fallback ?tagged WHERE {
            <urn:a> <urn:knows> ?o
            OPTIONAL { <urn:a> <urn:missing> ?missing }
            BIND(IF(true, <urn:c>, \"text\") AS ?iri)
            BIND(IF(false, <urn:c>, \"text\") AS ?text)
            BIND(COALESCE(?o, <urn:fallback>) AS ?node)
            BIND(COALESCE(?missing, <urn:fallback>) AS ?fallback)
            BIND(COALESCE(\"a\"@en, \"b\"@fr) AS ?tagged)
        }",
    );
    let [row] = row.as_slice() else {
        panic!("expected one row, got {row:?}");
    };
    assert_eq!(row["iri"], iri("urn:c"));
    assert_eq!(row["text"], json!({"type": "literal", "value": "text"}));
    assert_eq!(row["node"], iri("urn:b"));
    assert_eq!(row["fallback"], iri("urn:fallback"));
    assert_eq!(
        row["tagged"],
        json!({"type": "literal", "xml:lang": "en", "value": "a"})
    );

    // Stored, constant and computed forms of one RDF term are not distinct.
    assert_eq!(
        rows("SELECT DISTINCT ?x WHERE { { <urn:a> <urn:word> ?x } UNION { BIND(\"word\" AS ?x) } UNION { BIND(STR(\"word\") AS ?x) } }"),
        [json!({"x": {"type": "literal", "value": "word"}})]
    );
    assert_eq!(
        rows("SELECT DISTINCT ?x WHERE { { BIND(<urn:c> AS ?x) } UNION { BIND(IF(true, <urn:c>, \"text\") AS ?x) } }"),
        [json!({"x": iri("urn:c")})]
    );
    // Sort keys of non-projected variables do not split DISTINCT rows.
    assert_eq!(
        rows("SELECT DISTINCT ?s WHERE { ?s <urn:rank> ?n } ORDER BY ?n"),
        [json!({"s": iri("urn:a")})]
    );
    assert_eq!(
        rows("SELECT ?x WHERE { ?s <urn:knows> ?o BIND(COALESCE(?o, \"fallback\") AS ?x) } ORDER BY ?x"),
        [json!({"x": iri("urn:b")})]
    );

    let mut ordered = |sparql: &str| -> Vec<Value> {
        rows(sparql)
            .iter()
            .map(|row| row["x"]["value"].clone())
            .collect()
    };
    assert_eq!(
        ordered(
            "SELECT ?x WHERE { { BIND(\"b\" AS ?x) } UNION { BIND(\"a\" AS ?x) } } ORDER BY STR(?x)"
        ),
        ["a", "b"]
    );
    assert_eq!(
        ordered(
            "SELECT ?x WHERE { { BIND(\"a\" AS ?x) } UNION { BIND(\"b\" AS ?x) } } ORDER BY DESC(UCASE(?x))"
        ),
        ["b", "a"]
    );
    assert_eq!(
        ordered("SELECT ?x WHERE { BIND(2 AS ?x) } ORDER BY (?x + 1)"),
        ["2"]
    );
    // Typed numbers order by value, not by their lexical form, and integers stay exact.
    assert_eq!(
        ordered("SELECT ?x WHERE { <urn:a> <urn:rank> ?x } ORDER BY ?x"),
        ["2", "10"]
    );
    assert_eq!(
        ordered("SELECT ?x WHERE { { BIND(9007199254740993 AS ?x) } UNION { BIND(9007199254740992 AS ?x) } } ORDER BY ?x DESC(STR(?x)) LIMIT 1"),
        ["9007199254740992"]
    );
    // DISTINCT keeps the first complete sort-key tuple of each binding.
    assert_eq!(
        rows(
            "SELECT DISTINCT ?s WHERE {
            { BIND(<urn:a> AS ?s) BIND(1 AS ?n) BIND(100 AS ?m) } UNION
            { BIND(<urn:a> AS ?s) BIND(2 AS ?n) BIND(0 AS ?m) } UNION
            { BIND(<urn:b> AS ?s) BIND(1 AS ?n) BIND(50 AS ?m) }
        } ORDER BY ?n ?m LIMIT 1"
        ),
        [json!({"s": iri("urn:b")})]
    );
    // A sort variable bound in only some branches is unbound, and sorts first.
    let sorted =
        rows("SELECT ?s ?n WHERE { { ?s <urn:rank> ?n } UNION { ?s <urn:word> ?w } } ORDER BY ?n");
    assert_eq!(sorted.len(), 3);
    assert!(sorted[0].get("n").is_none(), "{sorted:?}");
    assert_eq!(sorted[1]["n"]["value"], "2");
}

#[test]
#[ignore]
fn test_insert_preserves_rdf_literal_and_predicate_identity() {
    use serde_json::{json, Value};

    let mut ctx = TestContext::new().expect("Failed to create test context");
    let fixtures = [
        (
            "https://example.org/name",
            r#""Alice"@en"#,
            json!({"value": "Alice", "xml:lang": "en"}),
        ),
        (
            "https://example.org/name",
            r#""אליס"@he"#,
            json!({"value": "אליס", "xml:lang": "he"}),
        ),
        (
            "https://other.example/name",
            r#""Alice Smith""#,
            json!({"value": "Alice Smith"}),
        ),
        (
            "https://example.org/code",
            "01",
            json!({"value": "01", "datatype": "http://www.w3.org/2001/XMLSchema#integer"}),
        ),
        (
            "https://example.org/code",
            r#""1"^^<http://www.w3.org/2001/XMLSchema#integer>"#,
            json!({"value": "1", "datatype": "http://www.w3.org/2001/XMLSchema#integer"}),
        ),
        (
            "https://example.org/uri",
            r#""external identifier""#,
            json!({"value": "external identifier"}),
        ),
        (
            "https://example.org/isBlank",
            r#""user supplied""#,
            json!({"value": "user supplied"}),
        ),
        (
            "https://example.org/first-name",
            r#""hyphen""#,
            json!({"value": "hyphen"}),
        ),
        (
            "https://example.org/first_name",
            r#""underscore""#,
            json!({"value": "underscore"}),
        ),
        (
            "https://example.org/decimal",
            "+0.250",
            json!({"value": "+0.250", "datatype": "http://www.w3.org/2001/XMLSchema#decimal"}),
        ),
        (
            "https://example.org/double",
            "1.E+03",
            json!({"value": "1.E+03", "datatype": "http://www.w3.org/2001/XMLSchema#double"}),
        ),
    ];
    let mut expected: Vec<_> = fixtures
        .iter()
        .map(|(predicate, _, object)| {
            let mut object = object.clone();
            object["type"] = json!("literal");
            json!({"p": {"type": "uri", "value": predicate}, "o": object}).to_string()
        })
        .collect();
    expected.sort();
    let lines: Vec<_> = fixtures
        .iter()
        .map(|(predicate, lexical, _)| format!("<urn:alice> <{predicate}> {lexical}."))
        .collect();
    let graph = "test_literal_identity_round_trip";
    let blank_graph = "test_literal_identity_blank_subject";
    let list_graph = "test_literal_identity_numeric_collection";
    // Start from empty graphs so reruns against a shared server stay independent.
    for name in [graph, blank_graph, list_graph] {
        let _: RedisResult<i64> = redis::cmd("DEL").arg(name).query(ctx.conn());
        ctx.registered_graphs.push(name.to_string());
    }
    let initial: Vec<i64> = redis::cmd("RDF.INSERT")
        .arg(graph)
        .arg(lines.join("\n"))
        .arg(&["FORMAT", "turtle"])
        .query(ctx.conn())
        .unwrap();
    assert_eq!(initial, [11, 1, 0]);

    let expect_terms = |ctx: &mut TestContext| {
        let raw: String = redis::cmd("RDF.QUERY")
            .arg(graph)
            .arg("SELECT ?p ?o WHERE { <urn:alice> ?p ?o }")
            .query(ctx.conn())
            .unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        let mut actual: Vec<_> = parsed["results"]["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .map(Value::to_string)
            .collect();
        actual.sort();
        assert_eq!(actual, expected);
    };
    expect_terms(&mut ctx);

    // Repeated writes in reverse order must leave the same RDF statements.
    for line in lines.iter().rev() {
        let reply: Vec<i64> = redis::cmd("RDF.INSERT")
            .arg(graph)
            .arg(line)
            .arg(&["FORMAT", "turtle"])
            .query(ctx.conn())
            .unwrap();
        assert_eq!(reply, [1, 1, 0]);
    }
    expect_terms(&mut ctx);

    // Check the stored graph directly, independently of the SPARQL translator.
    let count = |ctx: &mut TestContext, graph: &str, cypher: &str| -> i64 {
        let reply: redis::Value = redis::cmd("GRAPH.QUERY")
            .arg(graph)
            .arg(cypher)
            .query(ctx.conn())
            .unwrap();
        match reply {
            redis::Value::Array(parts) => match &parts[1] {
                redis::Value::Array(rows) => match &rows[..] {
                    [redis::Value::Array(values)] => match values[..] {
                        [redis::Value::Int(n)] => n,
                        ref values => panic!("Unexpected row: {values:?}"),
                    },
                    rows => panic!("Unexpected rows: {rows:?}"),
                },
                rows => panic!("Unexpected rows: {rows:?}"),
            },
            reply => panic!("Unexpected reply: {reply:?}"),
        }
    };
    assert_eq!(
        count(
            &mut ctx,
            graph,
            "MATCH (s:Resource {uri: 'urn:alice'}) WHERE s.isBlank = false RETURN count(s)"
        ),
        1
    );
    assert_eq!(
        count(
            &mut ctx,
            graph,
            "MATCH (:Resource {uri: 'urn:alice'})-[r]->(:Literal) RETURN count(r)"
        ),
        11
    );

    // `uri` and `isBlank` predicates must not overwrite blank-node metadata.
    let reply: Vec<i64> = redis::cmd("RDF.INSERT")
        .arg(blank_graph)
        .arg(
            r#"_:b <https://example.org/uri> "external identifier" ;
                   <https://example.org/isBlank> "user supplied" ."#,
        )
        .arg(&["FORMAT", "turtle"])
        .query(ctx.conn())
        .unwrap();
    assert_eq!(reply, [2, 1, 0]);
    assert_eq!(
        count(
            &mut ctx,
            blank_graph,
            "MATCH (b:BlankNode)-[r]->(:Literal) \
             WHERE b.isBlank = true AND b.uri STARTS WITH '_:' RETURN count(r)"
        ),
        2
    );

    // Collection members are emitted as native Cypher values, not source spellings
    // (`010` would otherwise be read as octal and `09` rejected).
    let reply: Vec<i64> = redis::cmd("RDF.INSERT")
        .arg(list_graph)
        .arg("<urn:list> <https://example.org/items> (010 09 .5 1.E+03) .")
        .arg(&["FORMAT", "turtle"])
        .query(ctx.conn())
        .unwrap();
    assert_eq!(reply[2], 0);
    assert_eq!(
        count(
            &mut ctx,
            list_graph,
            "MATCH (s:Resource {uri: 'urn:list'}) \
             WHERE s.items = [10, 9, 0.5, 1000.0] RETURN count(s)"
        ),
        1
    );
}

#[test]
#[ignore]
fn test_query_inserted_literals_and_variable_predicates() {
    let mut ctx = TestContext::new().unwrap();
    let graph = "test_query_inserted_literals";
    let _: RedisResult<redis::Value> = redis::cmd("RDF.GRAPH")
        .arg("DROP")
        .arg(graph)
        .query(ctx.conn());
    let _: String = redis::cmd("RDF.GRAPH")
        .arg("CREATE")
        .arg(graph)
        .query(ctx.conn())
        .unwrap();
    let turtle = r#"@prefix ex: <http://example.org/> .
        ex:Alice ex:name "Alice" .
        ex:Bob ex:name "Bob" .
        ex:Alice ex:knows ex:Bob ."#;
    let inserted: Vec<i64> = redis::cmd("RDF.INSERT")
        .arg(graph)
        .arg(turtle)
        .arg("FORMAT")
        .arg("turtle")
        .query(ctx.conn())
        .unwrap();
    assert_eq!(inserted[0], 3);
    assert_eq!(inserted[2], 0);

    let query = |ctx: &mut TestContext, sparql: &str| -> String {
        redis::cmd("RDF.QUERY")
            .arg(graph)
            .arg(sparql)
            .query(ctx.conn())
            .unwrap()
    };
    let names = query(
        &mut ctx,
        "SELECT ?subject ?name WHERE { ?subject <http://example.org/name> ?name } LIMIT 10",
    );
    assert!(names.contains("http://example.org/Alice"), "{names}");
    assert!(names.contains("http://example.org/Bob"), "{names}");
    assert!(names.contains("\"Alice\""), "{names}");
    assert!(names.contains("\"Bob\""), "{names}");
    assert_eq!(names.matches("\"subject\":").count(), 2, "{names}");
    assert_eq!(
        names.matches("\"name\":{\"type\":\"literal\"").count(),
        2,
        "{names}"
    );

    let all = query(&mut ctx, "SELECT * WHERE { ?s ?p ?o } LIMIT 10");
    assert!(all.contains("http://example.org/name"), "{all}");
    assert!(all.contains("http://example.org/knows"), "{all}");
    assert!(all.contains("\"Alice\""), "{all}");
    assert!(all.contains("\"Bob\""), "{all}");
    assert_eq!(all.matches("\"p\":{\"type\":\"uri\"").count(), 3, "{all}");
    let _: Vec<i64> = redis::cmd("RDF.INSERT")
        .arg(graph)
        .arg(turtle)
        .arg("FORMAT")
        .arg("turtle")
        .query(ctx.conn())
        .unwrap();
    let all = query(&mut ctx, "SELECT * WHERE { ?s ?p ?o }");
    assert_eq!(all.matches("\"p\":{\"type\":\"uri\"").count(), 3, "{all}");

    let predicates = query(&mut ctx, "SELECT DISTINCT ?p WHERE { ?s ?p ?o }");
    assert_eq!(
        predicates.matches("\"p\":{\"type\":\"uri\"").count(),
        2,
        "{predicates}"
    );
    let optional = query(&mut ctx, "PREFIX ex: <http://example.org/> SELECT ?p ?v WHERE { ex:Alice ?p ex:Bob OPTIONAL { ex:Bob ?p ?v } }");
    assert!(optional.contains("http://example.org/knows"), "{optional}");
    assert!(!optional.contains("\"v\":"), "{optional}");
    let late_optional = query(&mut ctx, "PREFIX ex: <http://example.org/> SELECT ?p WHERE { ex:Alice ex:name \"Alice\" OPTIONAL { ex:Alice ?p ex:Missing } OPTIONAL { ex:Alice ?p \"Alice\" } }");
    assert!(
        late_optional.contains("http://example.org/name"),
        "{late_optional}"
    );

    for pattern in [
        "?s ?p ?o VALUES ?p { ex:name }",
        "VALUES ?p { ex:name } ?s ?p ?o",
    ] {
        let restricted = query(
            &mut ctx,
            &format!("PREFIX ex: <http://example.org/> SELECT DISTINCT ?p WHERE {{ {pattern} }}"),
        );
        assert_eq!(
            restricted.matches("\"p\":{\"type\":\"uri\"").count(),
            1,
            "{restricted}"
        );
        assert!(
            restricted.contains("http://example.org/name"),
            "{restricted}"
        );
    }

    let iri_union = query(&mut ctx, "PREFIX ex: <http://example.org/> SELECT DISTINCT ?p WHERE { { ex:Alice ?p \"Alice\" } UNION { BIND(ex:name AS ?p) } }");
    let ordered_union = query(&mut ctx, "PREFIX ex: <http://example.org/> SELECT ?p WHERE { { ex:Alice ?p \"Alice\" } UNION { ex:Alice ex:name ?p } } ORDER BY DESC(COALESCE(STR(?p), \"z\")) LIMIT 1");
    assert!(
        ordered_union.contains("\"value\":\"http://example.org/name\""),
        "{ordered_union}"
    );
    let repeated_values = query(&mut ctx, "PREFIX ex: <http://example.org/> SELECT ?p WHERE { ex:Alice ?p \"Alice\" VALUES ?p { ex:name ex:name } }");
    assert_eq!(
        repeated_values.matches("\"p\":{\"type\":\"uri\"").count(),
        2,
        "{repeated_values}"
    );
    assert_eq!(
        iri_union.matches("\"p\":{\"type\":\"uri\"").count(),
        1,
        "{iri_union}"
    );
    let literal_join = query(
        &mut ctx,
        "SELECT ?p WHERE { BIND(\"http://example.org/name\" AS ?p) ?s ?p ?o }",
    );
    assert!(literal_join.contains("\"bindings\":[]"), "{literal_join}");
    let filtered = query(&mut ctx, "PREFIX ex: <http://example.org/> SELECT DISTINCT ?p WHERE { ?s ?p ?o FILTER(?p = ex:name && isIRI(?p) && STR(?p) = \"http://example.org/name\") }");
    let with_undef = query(
        &mut ctx,
        "PREFIX ex: <http://example.org/> SELECT ?p WHERE { ?s ?p ?o VALUES ?p { UNDEF ex:name } }",
    );
    assert_eq!(
        with_undef.matches("\"p\":{\"type\":\"uri\"").count(),
        5,
        "{with_undef}"
    );
    assert_eq!(
        filtered.matches("\"p\":{\"type\":\"uri\"").count(),
        1,
        "{filtered}"
    );
    assert!(filtered.contains("http://example.org/name"), "{filtered}");
    for expression in [
        r#"sameTerm(?p, "http://example.org/name")"#,
        r#"?p = "http://example.org/name""#,
        r#"?p IN ("http://example.org/name")"#,
    ] {
        let result = query(
            &mut ctx,
            &format!("SELECT ?p WHERE {{ ?s ?p ?o FILTER({expression}) }}"),
        );
        assert!(result.contains("\"bindings\":[]"), "{result}");
    }
    for expression in [r#"?p != "x""#, r#"?p NOT IN ("x")"#] {
        let result = query(&mut ctx, &format!("PREFIX ex: <http://example.org/> SELECT ?s WHERE {{ ?s ex:name ?n OPTIONAL {{ ?s ?p ex:Missing }} FILTER({expression}) }}"));
        assert!(result.contains("\"bindings\":[]"), "{expression}: {result}");
        let result = query(
            &mut ctx,
            &format!("SELECT ?s WHERE {{ ?s ?p ?n FILTER({expression}) }}"),
        );
        assert_eq!(
            result.matches("\"s\":{\"type\":\"uri\"").count(),
            3,
            "{expression}: {result}"
        );
    }
    let optional_values = query(
        &mut ctx,
        r#"PREFIX ex: <http://example.org/> SELECT ?s ?x WHERE { ?s ex:name ?n OPTIONAL { ?s ex:name ?x VALUES ?x { "Alice" } } }"#,
    );
    assert_eq!(
        optional_values.matches("\"s\":{\"type\":\"uri\"").count(),
        2,
        "{optional_values}"
    );
    assert_eq!(
        optional_values
            .matches("\"x\":{\"type\":\"literal\",\"value\":\"Alice\"")
            .count(),
        1,
        "{optional_values}"
    );
    let coalesce_iri = query(&mut ctx, "PREFIX ex: <http://example.org/> SELECT DISTINCT ?p WHERE { BIND(COALESCE(ex:name, ex:knows) AS ?p) ?s ?p ?o }");
    assert!(
        coalesce_iri.contains("http://example.org/name"),
        "{coalesce_iri}"
    );

    let deleted: i64 = redis::cmd("RDF.DELETE")
        .arg(graph)
        .arg("<http://example.org/Alice>")
        .arg("<http://example.org/name>")
        .arg("\"Alice\"")
        .query(ctx.conn())
        .unwrap();
    assert_eq!(deleted, 1);
    let names = query(
        &mut ctx,
        "SELECT ?name WHERE { ?s <http://example.org/name> ?name }",
    );
    assert!(!names.contains("\"Alice\""), "{names}");
    assert!(names.contains("\"Bob\""), "{names}");
    let literals = r#"@prefix ex: <http://example.org/> .
        ex:Alice ex:value "42", 42, "hello"@EN, "hello"@en, "hello"@fr .
        ex:name ex:name "self" ; ex:label "name" .
        ex:Alice <mailto:predicate@example.org> "mail predicate" ."#;
    let inserted: Vec<i64> = redis::cmd("RDF.INSERT")
        .arg(graph)
        .arg(literals)
        .arg("FORMAT")
        .arg("turtle")
        .query(ctx.conn())
        .unwrap();
    assert_eq!(inserted[2], 0);
    let values = query(
        &mut ctx,
        "SELECT ?value WHERE { <http://example.org/Alice> <http://example.org/value> ?value }",
    );
    assert_eq!(
        values.matches("\"value\":{\"type\":\"literal\"").count(),
        4,
        "{values}"
    );
    assert!(values.contains("\"xml:lang\":\"en\""), "{values}");
    assert!(values.contains("\"xml:lang\":\"fr\""), "{values}");
    for values_clause in [
        r#"VALUES ?value { "42" }"#,
        r#"VALUES (?value ?s) { ("42" UNDEF) }"#,
    ] {
        let result = query(&mut ctx, &format!("PREFIX ex: <http://example.org/> SELECT ?value WHERE {{ ?s ex:value ?value {values_clause} }}"));
        assert_eq!(
            result.matches("\"value\":{\"type\":\"literal\"").count(),
            1,
            "{result}"
        );
        assert!(!result.contains("#integer"), "{result}");
    }
    assert!(
        values.contains("http://www.w3.org/2001/XMLSchema#integer"),
        "{values}"
    );
    for literal in ["\"42\"", "42", "\"hello\"@en", "\"hello\"@fr"] {
        let matches = query(
            &mut ctx,
            &format!("SELECT ?s WHERE {{ ?s <http://example.org/value> {literal} }}"),
        );
        assert_eq!(
            matches.matches("\"s\":{\"type\":\"uri\"").count(),
            1,
            "{matches}"
        );
    }
    let no_match = query(
        &mut ctx,
        "SELECT ?s WHERE { ?s <http://example.org/value> \"hello\"@de }",
    );
    assert!(!no_match.contains("\"s\":{\"type\":\"uri\""), "{no_match}");

    for object in ["\"42\"", "\"hello\"@EN"] {
        let deleted: i64 = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("*")
            .arg("<http://example.org/value>")
            .arg(object)
            .query(ctx.conn())
            .unwrap();
        assert_eq!(deleted, 1);
    }
    let remaining = query(
        &mut ctx,
        "PREFIX ex: <http://example.org/> SELECT ?value WHERE { ex:Alice ex:value ?value }",
    );
    assert_eq!(
        remaining.matches("\"value\":{\"type\":\"literal\"").count(),
        2,
        "{remaining}"
    );
    assert!(remaining.contains("#integer"), "{remaining}");
    assert!(remaining.contains("\"xml:lang\":\"fr\""), "{remaining}");

    for pattern in [
        "?p ?p \"self\"",
        "?p ex:label \"name\" . ex:Bob ?p \"Bob\"",
        "ex:Bob ?p \"Bob\" . ?p ex:label \"name\"",
        "{ ex:Bob ?p \"Bob\" } UNION { ?p ex:label \"name\" }",
    ] {
        let result = query(
            &mut ctx,
            &format!("PREFIX ex: <http://example.org/> SELECT DISTINCT ?p WHERE {{ {pattern} }}"),
        );
        assert_eq!(
            result.matches("\"p\":{\"type\":\"uri\"").count(),
            1,
            "{result}"
        );
        assert!(result.contains("http://example.org/name"), "{result}");
    }
    let arbitrary_iri = query(
        &mut ctx,
        "PREFIX ex: <http://example.org/> SELECT ?p WHERE { ex:Alice ?p \"mail predicate\" }",
    );
    assert!(
        arbitrary_iri.contains("\"type\":\"uri\",\"value\":\"mailto:predicate@example.org\""),
        "{arbitrary_iri}"
    );

    let _: Vec<i64> = redis::cmd("RDF.INSERT")
        .arg(graph)
        .arg(
            r#"<http://example.org/Alice> <http://example.org/text> "a\bb" .
<http://example.org/Alice> <http://example.org/text> "ab" .
<http://example.org/Alice> <http://example.org/text> "a\"b" .
<http://example.org/Alice> <http://example.org/text> "a\\b" ."#,
        )
        .arg("FORMAT")
        .arg("ntriples")
        .query(ctx.conn())
        .unwrap();
    let text = query(
        &mut ctx,
        "PREFIX ex: <http://example.org/> SELECT ?value WHERE { ex:Alice ex:text ?value }",
    );
    assert!(text.contains(r#""value":"a\u0008b""#), "{text}");
    assert!(text.contains(r#""value":"ab""#), "{text}");
    let exact = query(
        &mut ctx,
        r#"PREFIX ex: <http://example.org/> SELECT ?s WHERE { ?s ex:text "a\bb" }"#,
    );
    assert_eq!(
        exact.matches("\"s\":{\"type\":\"uri\"").count(),
        1,
        "{exact}"
    );
    for object in [r#""a\bb""#, r#""a\"b""#, r#""a\\b""#] {
        let deleted: i64 = redis::cmd("RDF.DELETE")
            .arg(graph)
            .arg("*")
            .arg("<http://example.org/text>")
            .arg(object)
            .query(ctx.conn())
            .unwrap();
        assert_eq!(deleted, 1, "{object}");
    }
    let remaining = query(
        &mut ctx,
        "PREFIX ex: <http://example.org/> SELECT ?value WHERE { ex:Alice ex:text ?value }",
    );
    assert!(remaining.contains(r#""value":"ab""#), "{remaining}");
    assert_eq!(
        remaining.matches("\"type\":\"literal\"").count(),
        1,
        "{remaining}"
    );
    let _: String = redis::cmd("RDF.GRAPH")
        .arg("DROP")
        .arg(graph)
        .query(ctx.conn())
        .unwrap();
}

// ============================================================================
// RDF.QUERY E2E Tests - Arithmetic & NOT IN (#65, #66)
// ============================================================================

mod rdf_query_arithmetic {
    use super::*;

    /// Insert test data and return the graph key used
    fn setup_test_data(ctx: &mut TestContext, suffix: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let graph_key = format!("test_query_arithmetic_{suffix}_{nanos}");
        let ntriples = r#"<http://example.org/person/1> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .
<http://example.org/person/1> <http://example.org/name> "Alice" .
<http://example.org/person/1> <http://example.org/age> "30"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://example.org/person/1> <http://example.org/score> "85"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://example.org/person/2> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .
<http://example.org/person/2> <http://example.org/name> "Bob" .
<http://example.org/person/2> <http://example.org/age> "25"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://example.org/person/2> <http://example.org/score> "92"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://example.org/person/3> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .
<http://example.org/person/3> <http://example.org/name> "Charlie" .
<http://example.org/person/3> <http://example.org/age> "35"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://example.org/person/3> <http://example.org/score> "78"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://example.org/person/3> <http://example.org/status> "inactive" ."#;

        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg(&graph_key)
            .arg(ntriples)
            .arg("FORMAT")
            .arg("ntriples")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.INSERT setup should succeed: {:?}",
            result.err()
        );
        graph_key
    }

    #[test]
    #[ignore]
    fn test_query_addition_filter() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "addition");

        // SPARQL: Find persons where age + 10 > 40
        let sparql = r#"SELECT ?name WHERE {
            ?s <http://example.org/name> ?name .
            ?s <http://example.org/age> ?age .
            FILTER(?age + 10 > 40)
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with addition filter should succeed: {:?}",
            result.err()
        );
        let json = result.unwrap();
        // Should return Charlie (35+10=45>40) and Alice (30+10=40, not >40)
        assert!(
            json.contains("Charlie"),
            "Should find Charlie (age 35 + 10 > 40), got: {}",
            json
        );
    }

    #[test]
    #[ignore]
    fn test_query_multiplication_filter() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "multiplication");

        // SPARQL: Find persons where score * 2 > 170
        let sparql = r#"SELECT ?name WHERE {
            ?s <http://example.org/name> ?name .
            ?s <http://example.org/score> ?score .
            FILTER(?score * 2 > 170)
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with multiplication should succeed: {:?}",
            result.err()
        );
        let json = result.unwrap();
        // Bob has score 92*2=184>170, Alice has 85*2=170 (not >170)
        assert!(
            json.contains("Bob"),
            "Should find Bob (score 92*2 > 170), got: {}",
            json
        );
    }

    #[test]
    #[ignore]
    fn test_query_not_in_filter() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "not_in");

        // SPARQL: Find persons whose name is NOT IN ("Alice", "Charlie")
        let sparql = r#"SELECT ?name WHERE {
            ?s <http://example.org/name> ?name .
            FILTER(?name NOT IN ("Alice", "Charlie"))
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with NOT IN should succeed: {:?}",
            result.err()
        );
        let json = result.unwrap();
        assert!(
            json.contains("Bob"),
            "Should find Bob (not in Alice/Charlie), got: {}",
            json
        );
        assert!(
            !json.contains("Alice"),
            "Should NOT find Alice, got: {}",
            json
        );
    }
}

// ============================================================================
// RDF.QUERY E2E Tests - String & Type-Checking Functions (#73, #74)
// ============================================================================

mod rdf_query_string_functions {
    use super::*;

    fn setup_test_data(ctx: &mut TestContext, suffix: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let graph_key = format!("test_query_strings_{suffix}_{nanos}");
        let ntriples = r#"<http://example.org/person/1> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .
<http://example.org/person/1> <http://example.org/name> "Alice Smith" .
<http://example.org/person/1> <http://example.org/label> "Hello World"@en .
<http://example.org/person/2> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .
<http://example.org/person/2> <http://example.org/name> "Bob Jones" .
<http://example.org/person/2> <http://example.org/label> "Bonjour"@fr .
<http://example.org/person/3> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .
<http://example.org/person/3> <http://example.org/name> "Charlie Brown" .
<http://example.org/person/3> <http://example.org/age> "30"^^<http://www.w3.org/2001/XMLSchema#integer> ."#;

        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg(&graph_key)
            .arg(ntriples)
            .arg("FORMAT")
            .arg("ntriples")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.INSERT setup should succeed: {:?}",
            result.err()
        );
        graph_key
    }

    #[test]
    #[ignore]
    fn test_query_substr() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "substr");

        let sparql = r#"SELECT ?name WHERE {
            ?s <http://example.org/name> ?name .
            FILTER(SUBSTR(?name, 1, 5) = "Alice")
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with SUBSTR should succeed: {:?}",
            result.err()
        );
        let json = result.unwrap();
        assert!(
            json.contains("Alice"),
            "Should find Alice Smith, got: {}",
            json
        );
    }

    #[test]
    #[ignore]
    fn test_query_concat() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "concat");

        let sparql = r#"SELECT ?name WHERE {
            ?s <http://example.org/name> ?name .
            FILTER(CONTAINS(CONCAT(?name, "!"), "Alice"))
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with CONCAT should succeed: {:?}",
            result.err()
        );
    }

    #[test]
    #[ignore]
    fn test_query_replace() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "replace");

        let sparql = r#"SELECT ?name WHERE {
            ?s <http://example.org/name> ?name .
            FILTER(REPLACE(?name, "Smith", "Johnson") = "Alice Johnson")
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with REPLACE should succeed: {:?}",
            result.err()
        );
        let json = result.unwrap();
        assert!(
            json.contains("Alice"),
            "Should find Alice Smith via REPLACE, got: {}",
            json
        );
    }

    #[test]
    #[ignore]
    fn test_query_lang_filter() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "lang");

        let sparql = r#"SELECT ?label WHERE {
            ?s <http://example.org/label> ?label .
            FILTER(LANG(?label) = "en")
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with LANG filter should succeed: {:?}",
            result.err()
        );
        let json = result.unwrap();
        assert!(
            json.contains("Hello World"),
            "Should find English label, got: {}",
            json
        );
    }

    #[test]
    #[ignore]
    fn test_query_is_literal() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "is_literal");

        let sparql = r#"SELECT ?o WHERE {
            ?s ?p ?o .
            FILTER(isLiteral(?o))
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with isLiteral should succeed: {:?}",
            result.err()
        );
    }

    #[test]
    #[ignore]
    fn test_query_is_iri() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "is_iri");

        let sparql = r#"SELECT ?o WHERE {
            ?s ?p ?o .
            FILTER(isIRI(?o))
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with isIRI should succeed: {:?}",
            result.err()
        );
    }
}

// ============================================================================
// RDF.QUERY E2E Tests - EXISTS / NOT EXISTS (#67)
// ============================================================================

mod rdf_query_exists {
    use super::*;

    fn setup_test_data(ctx: &mut TestContext, suffix: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let graph_key = format!("test_query_exists_{suffix}_{nanos}");
        let ntriples = r#"<http://example.org/person/1> <http://example.org/name> "Alice" .
<http://example.org/person/1> <http://example.org/email> "alice@example.org" .
<http://example.org/person/2> <http://example.org/name> "Bob" .
<http://example.org/person/3> <http://example.org/name> "Charlie" .
<http://example.org/person/3> <http://example.org/email> "charlie@example.org" ."#;

        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg(&graph_key)
            .arg(ntriples)
            .arg("FORMAT")
            .arg("ntriples")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.INSERT setup should succeed: {:?}",
            result.err()
        );
        graph_key
    }

    #[test]
    #[ignore]
    fn test_query_filter_exists() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "exists");

        let sparql = r#"SELECT ?name WHERE {
            ?s <http://example.org/name> ?name .
            FILTER EXISTS { ?s <http://example.org/email> ?email }
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with EXISTS should succeed: {:?}",
            result.err()
        );
        let json = result.unwrap();
        assert!(
            json.contains("Alice") && json.contains("Charlie"),
            "Should find Alice and Charlie (both have email), got: {}",
            json
        );
        assert!(
            !json.contains("Bob"),
            "Should NOT find Bob (no email), got: {}",
            json
        );
    }

    #[test]
    #[ignore]
    fn test_query_filter_not_exists() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "not_exists");

        let sparql = r#"SELECT ?name WHERE {
            ?s <http://example.org/name> ?name .
            FILTER NOT EXISTS { ?s <http://example.org/email> ?email }
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with NOT EXISTS should succeed: {:?}",
            result.err()
        );
        let json = result.unwrap();
        assert!(
            json.contains("Bob"),
            "Should find Bob (no email), got: {}",
            json
        );
        assert!(
            !json.contains("Alice"),
            "Should NOT find Alice (has email), got: {}",
            json
        );
    }
}

// ============================================================================
// RDF.QUERY E2E Tests - BIND / Extend (#69)
// ============================================================================

mod rdf_query_bind {
    use super::*;

    fn setup_test_data(ctx: &mut TestContext, suffix: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let graph_key = format!("test_query_bind_{suffix}_{nanos}");
        let ntriples = r#"<http://example.org/person/1> <http://example.org/name> "alice" .
<http://example.org/person/1> <http://example.org/age> "30"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://example.org/person/2> <http://example.org/name> "bob" .
<http://example.org/person/2> <http://example.org/age> "25"^^<http://www.w3.org/2001/XMLSchema#integer> ."#;

        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg(&graph_key)
            .arg(ntriples)
            .arg("FORMAT")
            .arg("ntriples")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.INSERT setup should succeed: {:?}",
            result.err()
        );
        graph_key
    }

    #[test]
    #[ignore]
    fn test_query_bind_ucase() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "ucase");

        let sparql = r#"SELECT ?name ?upper WHERE {
            ?s <http://example.org/name> ?name .
            BIND(UCASE(?name) AS ?upper)
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with BIND(UCASE) should succeed: {:?}",
            result.err()
        );
        let json = result.unwrap();
        assert!(
            json.contains("ALICE"),
            "Expected UCASE transformation to produce ALICE, got: {}",
            json
        );
    }

    #[test]
    #[ignore]
    fn test_query_bind_str_function() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "str");

        let sparql = r#"SELECT ?s ?label WHERE {
            ?s <http://example.org/name> ?name .
            BIND(STR(?name) AS ?label)
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with BIND(STR) should succeed: {:?}",
            result.err()
        );
    }
}

// ============================================================================
// RDF.QUERY E2E Tests - VALUES Inline Data (#70)
// ============================================================================

mod rdf_query_values {
    use super::*;

    fn setup_test_data(ctx: &mut TestContext, suffix: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let graph_key = format!("test_query_values_{suffix}_{nanos}");
        let ntriples = r#"<http://example.org/person/1> <http://example.org/name> "Alice" .
<http://example.org/person/1> <http://example.org/age> "30"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://example.org/person/2> <http://example.org/name> "Bob" .
<http://example.org/person/2> <http://example.org/age> "25"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://example.org/person/3> <http://example.org/name> "Charlie" .
<http://example.org/person/3> <http://example.org/age> "35"^^<http://www.w3.org/2001/XMLSchema#integer> ."#;

        let result: RedisResult<redis::Value> = redis::cmd("RDF.INSERT")
            .arg(&graph_key)
            .arg(ntriples)
            .arg("FORMAT")
            .arg("ntriples")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.INSERT setup should succeed: {:?}",
            result.err()
        );
        graph_key
    }

    #[test]
    #[ignore]
    fn test_query_values_single_variable() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "single");

        let sparql = r#"SELECT ?name WHERE {
            VALUES ?s { <http://example.org/person/1> <http://example.org/person/3> }
            ?s <http://example.org/name> ?name .
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with VALUES should succeed: {:?}",
            result.err()
        );
        let json = result.unwrap();
        assert!(
            json.contains("Alice") && json.contains("Charlie"),
            "Should find Alice and Charlie, got: {}",
            json
        );
        assert!(!json.contains("Bob"), "Should NOT find Bob, got: {}", json);
    }

    #[test]
    #[ignore]
    fn test_query_values_multi_variable() {
        let mut ctx = TestContext::new().expect("Failed to create test context");
        let graph_key = setup_test_data(&mut ctx, "multi");

        let sparql = r#"SELECT ?name ?age WHERE {
            VALUES (?name ?age) { ("Alice" 30) ("Charlie" 35) }
            ?s <http://example.org/name> ?name .
            ?s <http://example.org/age> ?age .
        }"#;

        let result: RedisResult<String> = redis::cmd("RDF.QUERY")
            .arg(&graph_key)
            .arg(sparql)
            .arg("FORMAT")
            .arg("json")
            .query(ctx.conn());

        assert!(
            result.is_ok(),
            "RDF.QUERY with multi-variable VALUES should succeed: {:?}",
            result.err()
        );
        let json = result.unwrap();
        assert!(
            json.contains("Alice") || json.contains("Charlie"),
            "Should find Alice or Charlie, got: {}",
            json
        );
    }
}

/// Coverage smoke test that avoids external FalkorDB runtime dependencies.
#[test]
#[ignore]
fn test_module_binary_exists_for_coverage() {
    let module_path = get_module_path();
    assert!(
        module_path.exists(),
        "Expected compiled module binary at {:?}. Run 'cargo build -p falkorsemantic-module' first.",
        module_path
    );
}
