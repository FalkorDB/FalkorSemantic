//! The `FalkorDB` server the live suite talks to.
//!
//! By default the suite owns its server: a container with a fresh name and a
//! free port that loads exactly the module `TEST_REDIS_MODULE` names. Nothing
//! that already runs on this machine is looked at. Setting `TEST_REDIS_PORT`
//! instead uses that server and starts none.

use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use redis::{Client, Connection, Value};
use tempfile::TempDir;

/// `FalkorDB` image the module is tested in.
const FALKORDB_IMAGE: &str = "falkordb/falkordb:6.2.0";

/// Path of the `FalkorDB` module inside the image.
const FALKORDB_MODULE_PATH: &str = "/var/lib/falkordb/bin/falkordb.so";

/// Names the required modules register; `FalkorDB` calls itself "graph".
const REQUIRED_MODULES: [&str; 2] = ["graph", "falkorsemantic"];

/// Where the container sees the fixture directory.
const CONTAINER_FIXTURES: &str = "/fixtures";

/// Creating the container alone can take minutes on a busy disk. A server that
/// stops while starting is noticed at once and does not wait for this.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(180);

/// Limit for connecting and for replies to health checks.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(10);

/// A server with both modules loaded.
pub struct TestRedisServer {
    port: u16,
    /// Identifies this server process; a restarted server has another one.
    run_id: String,
    /// Host directory for files the server reads.
    fixtures: PathBuf,
    container: Option<Container>,
    // Dropped after the container, which may still use files in this directory.
    _work_dir: TempDir,
}

impl TestRedisServer {
    /// Start a server, or connect to the one `TEST_REDIS_PORT` names.
    pub fn start() -> Result<Self, String> {
        let work_dir = tempfile::Builder::new()
            .prefix("falkorsemantic-e2e-")
            .tempdir()
            .map_err(|e| format!("cannot create a test directory: {e}"))?;
        let fixtures = work_dir.path().join("fixtures");
        fs::create_dir(&fixtures).map_err(|e| format!("cannot create {fixtures:?}: {e}"))?;
        let fixtures = fixtures
            .canonicalize()
            .map_err(|e| format!("cannot resolve the fixture directory: {e}"))?;

        let log = work_dir.path().join("server.log");
        let name = work_dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut server = Self {
            port: 0,
            run_id: String::new(),
            fixtures,
            container: None,
            _work_dir: work_dir,
        };
        if let Ok(port) = env::var("TEST_REDIS_PORT") {
            server.port = port
                .parse()
                .map_err(|_| format!("TEST_REDIS_PORT is not a port: {port}"))?;
            println!("Using the external server on port {port}");
        } else {
            server.container = Some(Container::run(name, &server.fixtures, log)?);
        }
        server
            .wait_until_ready()
            .map_err(|e| format!("{e}\n{}", server.log()))?;
        println!(
            "Server ready on port {} with modules: {}",
            server.port,
            REQUIRED_MODULES.join(", ")
        );
        Ok(server)
    }

    /// Open a connection whose replies must arrive within `reply_timeout`.
    pub fn connect(&self, reply_timeout: Duration) -> Result<Connection, String> {
        let connect = || {
            let connection = Client::open(("127.0.0.1", self.port))?
                .get_connection_with_timeout(HEALTH_TIMEOUT)?;
            connection.set_read_timeout(Some(reply_timeout))?;
            connection.set_write_timeout(Some(reply_timeout))?;
            Ok(connection)
        };
        connect().map_err(|e: redis::RedisError| format!("cannot connect to the server: {e}"))
    }

    /// Fail unless the server that was started still answers.
    pub fn check_alive(&self) -> Result<(), String> {
        let run_id = self.read_run_id()?;
        if run_id == self.run_id {
            Ok(())
        } else {
            Err("the server restarted".into())
        }
    }

    /// Write a file for the server to read and return its path on the server.
    pub fn write_fixture(&self, name: &str, content: &str) -> Result<String, String> {
        let path = self.fixtures.join(name);
        fs::write(&path, content).map_err(|e| format!("cannot write {path:?}: {e}"))?;
        Ok(match self.container {
            Some(_) => format!("{CONTAINER_FIXTURES}/{name}"),
            None => path.display().to_string(),
        })
    }

    /// What the server printed, for error reports.
    #[must_use]
    pub fn log(&self) -> String {
        self.container.as_ref().map_or_else(
            || "(external server: see its own log)".into(),
            |container| {
                let log = fs::read_to_string(&container.log).unwrap_or_default();
                format!("--- server log ---\n{log}--- end of server log ---")
            },
        )
    }

    fn wait_until_ready(&mut self) -> Result<(), String> {
        let start = Instant::now();
        loop {
            let last_error = match self.probe() {
                Ok(run_id) => {
                    self.run_id = run_id;
                    return Ok(());
                }
                Err(e) => e,
            };
            if let Some(container) = &mut self.container {
                if let Ok(Some(status)) = container.child.try_wait() {
                    return Err(format!("the server stopped while starting ({status})"));
                }
            }
            if start.elapsed() > STARTUP_TIMEOUT {
                return Err(format!(
                    "the server was not ready within {STARTUP_TIMEOUT:?}: {last_error}"
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Check that the server answers and has the required modules.
    fn probe(&mut self) -> Result<String, String> {
        if let Some(container) = &self.container {
            self.port = container.published_port()?;
        }
        let modules: Vec<HashMap<String, Value>> = redis::cmd("MODULE")
            .arg("LIST")
            .query(&mut self.connect(HEALTH_TIMEOUT)?)
            .map_err(|e| e.to_string())?;
        for required in REQUIRED_MODULES {
            let is_required = |m: &HashMap<String, Value>| {
                m.get("name")
                    .and_then(|name| redis::from_redis_value_ref::<String>(name).ok())
                    .is_some_and(|name| name == required)
            };
            if !modules.iter().any(is_required) {
                return Err(format!("module {required} is not loaded"));
            }
        }
        self.read_run_id()
    }

    fn read_run_id(&self) -> Result<String, String> {
        let info: String = redis::cmd("INFO")
            .arg("server")
            .query(&mut self.connect(HEALTH_TIMEOUT)?)
            .map_err(|e| e.to_string())?;
        info.lines()
            .find_map(|line| line.strip_prefix("run_id:"))
            .map(str::to_owned)
            .ok_or_else(|| "INFO server has no run_id".into())
    }
}

/// A container this process started. It runs in the foreground of a child
/// process, so its output survives a server that aborts while loading, and
/// Ctrl-C stops it.
struct Container {
    name: String,
    child: Child,
    log: PathBuf,
}

impl Container {
    fn run(name: String, fixtures: &Path, log: PathBuf) -> Result<Self, String> {
        let module = env::var_os("TEST_REDIS_MODULE")
            .map(PathBuf::from)
            .filter(|path| path.is_file())
            .ok_or(
                "TEST_REDIS_MODULE does not name a built module. \
                 Run ./scripts/run-e2e-tests.sh, which builds it.",
            )?;
        let module = module
            .canonicalize()
            .map_err(|e| format!("cannot resolve {module:?}: {e}"))?;
        println!("Testing module {}", module.display());
        pull_image_if_missing()?;

        let output = File::create(&log).map_err(|e| format!("cannot create {log:?}: {e}"))?;
        let errors = output.try_clone().map_err(|e| e.to_string())?;
        let child = Command::new("docker")
            .args(["run", "--rm", "--name", &name, "-p", "127.0.0.1::6379"])
            .arg("-v")
            .arg(format!("{}:/falkorsemantic.so:ro", module.display()))
            .arg("-v")
            .arg(format!("{}:{CONTAINER_FIXTURES}:ro", fixtures.display()))
            // The image's run.sh ignores container args, so start the server
            // directly and load FalkorDB before FalkorSemantic.
            .args(["--entrypoint", "redis-server", FALKORDB_IMAGE])
            .args(["--protected-mode", "no"])
            .args(["--loadmodule", FALKORDB_MODULE_PATH])
            .args(["--loadmodule", "/falkorsemantic.so"])
            .args(["--loglevel", "warning", "--save", "", "--appendonly", "no"])
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(errors)
            .spawn()
            .map_err(|e| format!("cannot run docker: {e}"))?;
        Ok(Self { name, child, log })
    }

    fn published_port(&self) -> Result<u16, String> {
        let output = Command::new("docker")
            .args(["port", &self.name, "6379/tcp"])
            .output()
            .map_err(|e| format!("cannot run docker: {e}"))?;
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| line.rsplit(':').next()?.parse().ok())
            .ok_or_else(|| "the container has no published port yet".into())
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        // `docker run` may still be creating the container, and then there is
        // nothing to remove yet. Repeat until it has ended.
        while let Ok(None) = self.child.try_wait() {
            let _ = Command::new("docker")
                .args(["rm", "-f", &self.name])
                .output();
            thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Download the image first, so that a slow download does not count as a slow
/// server start.
fn pull_image_if_missing() -> Result<(), String> {
    let docker = |args: &[&str]| Command::new("docker").args(args).output();
    let failed = |e| format!("cannot run docker: {e}");
    let inspected = docker(&["image", "inspect", FALKORDB_IMAGE]).map_err(failed)?;
    if inspected.status.success() {
        return Ok(());
    }
    println!("Pulling {FALKORDB_IMAGE}");
    let pulled = docker(&["pull", "--quiet", FALKORDB_IMAGE]).map_err(failed)?;
    if pulled.status.success() {
        return Ok(());
    }
    Err(format!(
        "cannot pull {FALKORDB_IMAGE}: {}",
        String::from_utf8_lossy(&pulled.stderr).trim()
    ))
}
