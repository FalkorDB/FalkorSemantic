//! The `FalkorDB` server the live suite talks to.
//!
//! By default the suite owns its server: a container with a fresh name and a
//! free port that loads exactly the module `TEST_REDIS_MODULE` names. Nothing
//! that already runs on this machine is looked at. Setting `TEST_REDIS_PORT`
//! instead uses that server. Only cases that restart a server then start their own.
//! The upgrade test starts whole images of `FalkorSemantic` instead.

use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::{Read, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use redis::{Client, Connection, Value};
use tempfile::TempDir;

use crate::endpoints::{Endpoints, ALLOWED, DOCUMENTS};

/// `FalkorDB` image the module is tested in.
const FALKORDB_IMAGE: &str = "falkordb/falkordb:6.4.2";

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

/// Starts the server again after a `SHUTDOWN`, but not after a crash.
const RESTART: &str = "trap 'kill $!; exit' INT TERM; \
                       while :; do redis-server \"$@\" & wait $! || exit 1; done";

const DOCKER_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const IMAGE_PULL_TIMEOUT: Duration = Duration::from_secs(300);

/// What to start.
#[derive(Clone, Copy)]
enum Launch<'a> {
    /// The server for all cases. `TEST_REDIS_PORT` can name another one.
    Shared,
    /// A server with these options, which can be restarted.
    Restartable(&'a [&'a str]),
    /// A released or new image as users run it.
    Image(&'a Image<'a>),
}

/// An image of `FalkorSemantic` with a data directory of this machine.
pub struct Image<'a> {
    pub name: &'a str,
    pub data: &'a Path,
    /// Options for the server.
    pub options: &'a str,
}

/// A server with both modules loaded.
pub struct TestRedisServer {
    port: u16,
    run_token: String,
    /// Identifies this server process; a restarted server has another one.
    run_id: String,
    /// Host directory for files the server reads.
    fixtures: PathBuf,
    endpoints: Endpoints,
    container: Option<Container>,
    // Dropped after the container, which may still use files in this directory.
    _work_dir: TempDir,
}

impl TestRedisServer {
    /// Start a server, or connect to the one `TEST_REDIS_PORT` names.
    pub fn start() -> Result<Self, String> {
        Self::start_with(Launch::Shared)
    }

    /// Start another server with these options, which [`restart`](Self::restart) can restart.
    pub fn start_restartable(options: &[&str]) -> Result<Self, String> {
        Self::start_with(Launch::Restartable(options))
    }

    /// Start an image with its own entrypoint, and check that the container has this image.
    pub fn start_image(image: &Image) -> Result<Self, String> {
        let expected = image_id(image.name)?;
        let server = Self::start_with(Launch::Image(image))?;
        let actual = server.inspect("{{.Image}}")?;
        if actual == expected {
            return Ok(server);
        }
        let name = image.name;
        Err(format!(
            "the server runs {actual}, but {name} is {expected}"
        ))
    }

    fn start_with(launch: Launch) -> Result<Self, String> {
        let is_shared = matches!(launch, Launch::Shared);
        let setting = |name| env::var(name).ok().filter(|_| is_shared);
        let work_dir = tempfile::Builder::new()
            .prefix("falkorsemantic-e2e-")
            .tempdir()
            .map_err(|e| format!("cannot create a test directory: {e}"))?;
        // A server that this does not start has to know the directory before.
        let fixtures = setting("TEST_REDIS_FIXTURES")
            .map_or_else(|| work_dir.path().join("fixtures"), PathBuf::from);
        fs::create_dir_all(&fixtures).map_err(|e| format!("cannot create {fixtures:?}: {e}"))?;
        let fixtures = fixtures
            .canonicalize()
            .map_err(|e| format!("cannot resolve the fixture directory: {e}"))?;

        // A server that this does not start has to know the address before.
        let endpoints = match setting("TEST_SERVICE_PROXY") {
            Some(address) => Endpoints::start(&address)?,
            None if setting("TEST_REDIS_PORT").is_some() => Endpoints::start("127.0.0.1:0")?,
            None => Endpoints::start(&format!("{}:0", bridge_gateway()?))?,
        };

        let log = work_dir.path().join("server.log");
        let name = work_dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut server = Self {
            port: 0,
            run_token: match launch {
                // Another server has to find the graphs again.
                Launch::Image(_) => "upgrade".into(),
                _ => name.clone(),
            },
            run_id: String::new(),
            fixtures,
            endpoints,
            container: None,
            _work_dir: work_dir,
        };
        if let Some(port) = setting("TEST_REDIS_PORT") {
            server.port = port
                .parse()
                .map_err(|_| format!("TEST_REDIS_PORT is not a port: {port}"))?;
            println!("Using the external server on port {port}");
        } else {
            if setting("TEST_REDIS_EXTERNAL_ONLY").is_some() {
                return Err("TEST_REDIS_EXTERNAL_ONLY requires TEST_REDIS_PORT".into());
            }
            server.container = Some(Container::run(
                name,
                &server.fixtures,
                server.endpoints.address(),
                log,
                launch,
            )?);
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

    /// Stop the server, with a snapshot of its data or without one, and wait until it is back.
    pub fn restart(&mut self, with_snapshot: bool) -> Result<(), String> {
        let save = if with_snapshot { "SAVE" } else { "NOSAVE" };
        let mut connection = self.connect(HEALTH_TIMEOUT)?;
        match redis::cmd("SHUTDOWN")
            .arg(save)
            .query::<()>(&mut connection)
        {
            // The server closes the connection instead of a reply.
            Err(e) if e.is_io_error() && !e.is_timeout() => self
                .wait_until_ready()
                .map_err(|e| format!("{e}\n{}", self.log())),
            reply => Err(format!(
                "SHUTDOWN {save} did not stop the server: {reply:?}"
            )),
        }
    }

    /// Stop the server as `docker stop` does, and fail unless it exits without an error.
    pub fn stop(mut self) -> Result<(), String> {
        let container = self.container.as_mut().ok_or("the server is external")?;
        let arguments = ["stop", "-t", "60", &container.name];
        docker_output(&arguments, Duration::from_secs(70))?;
        match wait_for_child(&mut container.child, HEALTH_TIMEOUT) {
            Ok(Some(status)) if status.success() => Ok(()),
            status => Err(format!(
                "the server did not stop cleanly: {status:?}\n{}",
                self.log()
            )),
        }
    }

    /// The address of the server for other containers. It listens on port 6379 there.
    pub fn address(&self) -> Result<String, String> {
        self.inspect("{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}")
    }

    /// What `docker inspect` prints for the container.
    fn inspect(&self, format: &str) -> Result<String, String> {
        let container = self.container.as_ref().ok_or("the server is external")?;
        let arguments = ["inspect", "--format", format, &container.name];
        let output = docker_output(&arguments, DOCKER_COMMAND_TIMEOUT)?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if text.is_empty() {
            return Err(format!("the container has no {format}"));
        }
        Ok(text)
    }

    pub(crate) fn run_token(&self) -> &str {
        &self.run_token
    }

    /// What answers when the server asks another endpoint.
    #[must_use]
    pub fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }

    /// The port the server listens on at 127.0.0.1.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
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
                Ok(run_id) if run_id != self.run_id => {
                    self.run_id = run_id;
                    return Ok(());
                }
                Ok(_) => "it did not restart yet".into(),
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

/// The address of this machine in Docker's default network.
fn bridge_gateway() -> Result<String, String> {
    let format = "{{range .IPAM.Config}}{{.Gateway}} {{end}}";
    let output = docker_output(
        &["network", "inspect", "bridge", "--format", format],
        DOCKER_COMMAND_TIMEOUT,
    )?;
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .find(|address| address.parse::<std::net::Ipv4Addr>().is_ok())
        .map(str::to_owned)
        .ok_or_else(|| "Docker's bridge network has no gateway".into())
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
    fn run(
        name: String,
        fixtures: &Path,
        proxy: &str,
        log: PathBuf,
        launch: Launch,
    ) -> Result<Self, String> {
        let mut command = Command::new("docker");
        command.args(["run", "--rm", "--name", &name, "-p", "127.0.0.1::6379"]);
        match launch {
            Launch::Shared => Self::add_module(&mut command, fixtures, proxy, None)?,
            Launch::Restartable(options) => {
                Self::add_module(&mut command, fixtures, proxy, Some(options))?;
            }
            Launch::Image(image) => Self::add_image(&mut command, image)?,
        }
        let output = File::create(&log).map_err(|e| format!("cannot create {log:?}: {e}"))?;
        let errors = output.try_clone().map_err(|e| e.to_string())?;
        let child = command
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(errors)
            .spawn()
            .map_err(|e| format!("cannot run docker: {e}"))?;
        Ok(Self { name, child, log })
    }

    /// Run the entrypoint of the image as the user of this process, who can then read the data.
    fn add_image(command: &mut Command, image: &Image) -> Result<(), String> {
        let (name, data) = (image.name, image.data);
        let user = fs::metadata(data).map_err(|e| format!("cannot read {data:?}: {e}"))?;
        command
            .args(["--user", &format!("{}:{}", user.uid(), user.gid())])
            .arg("-v")
            .arg(format!("{}:/var/lib/falkordb/data", data.display()))
            .args(["-e", "BROWSER=0"])
            .args(["-e", &format!("VALKEY_ARGS={}", image.options)])
            .arg(name);
        Ok(())
    }

    /// Run `FalkorDB` with the module under test.
    fn add_module(
        command: &mut Command,
        fixtures: &Path,
        proxy: &str,
        restartable: Option<&[&str]>,
    ) -> Result<(), String> {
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
        image_id(FALKORDB_IMAGE)?;

        // The image's run.sh ignores container args, so start the server directly.
        let (entrypoint, first, options) = match restartable {
            None => ("redis-server", &[][..], &["--appendonly", "no"][..]),
            Some(options) => ("sh", &["-c", RESTART, "sh"][..], options),
        };
        command
            .arg("-v")
            .arg(format!("{}:/falkorsemantic.so:ro", module.display()))
            .arg("-v")
            .arg(format!("{}:{CONTAINER_FIXTURES}:ro", fixtures.display()))
            .arg("-e")
            .arg(format!("RDF_BULK_INSERT_ALLOWED_DIR={CONTAINER_FIXTURES}"))
            .arg("-e")
            .arg(format!("RDF_JSONLD_CONTEXT_DIR={CONTAINER_FIXTURES}"))
            .arg("-e")
            .arg(format!("RDF_SERVICE_ENDPOINTS={ALLOWED}"))
            .args(["-e", &format!("RDF_REMOTE_DOCUMENTS={DOCUMENTS}")])
            .args(["-e", &format!("HTTP_PROXY=http://{proxy}")])
            .args(["-e", &format!("HTTPS_PROXY=http://{proxy}")])
            .args(["--entrypoint", entrypoint, FALKORDB_IMAGE])
            .args(first)
            .args(["--protected-mode", "no"])
            // FalkorDB has to be loaded before FalkorSemantic.
            .args(["--loadmodule", FALKORDB_MODULE_PATH])
            .args(["--loadmodule", "/falkorsemantic.so"])
            .args(["--loglevel", "warning", "--save", ""])
            .args(options);
        Ok(())
    }

    fn published_port(&self) -> Result<u16, String> {
        let output = docker_output(&["port", &self.name, "6379/tcp"], DOCKER_COMMAND_TIMEOUT)?;
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| line.rsplit(':').next()?.parse().ok())
            .ok_or_else(|| "the container has no published port yet".into())
    }

    fn remove(&self) -> Result<(), String> {
        let output = docker_output(&["rm", "-f", &self.name], DOCKER_COMMAND_TIMEOUT)?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "docker rm exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }

    fn is_absent(&self) -> bool {
        let filter = format!("name=^/{}$", self.name);
        docker_output(
            &["container", "ls", "--all", "--quiet", "--filter", &filter],
            DOCKER_COMMAND_TIMEOUT,
        )
        .is_ok_and(|output| output.status.success() && output.stdout.is_empty())
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        // The container may still be starting. Allow a few bounded removal attempts.
        for _ in 0..3 {
            if self.remove().is_ok() {
                if !matches!(
                    wait_for_child(&mut self.child, Duration::from_secs(1)),
                    Ok(Some(_))
                ) {
                    terminate_child(&mut self.child);
                }
                return;
            }
            // Client exit is not proof of removal. Check with the daemon.
            if matches!(
                wait_for_child(&mut self.child, Duration::from_millis(250)),
                Ok(Some(_))
            ) && self.is_absent()
            {
                return;
            }
        }
        terminate_child(&mut self.child);
        if let Err(error) = self.remove() {
            if !self.is_absent() {
                eprintln!(
                    "Unable to confirm removal of test container {}: {error}",
                    self.name
                );
            }
        }
    }
}

fn wait_for_child(child: &mut Child, timeout: Duration) -> std::io::Result<Option<ExitStatus>> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if start.elapsed() >= timeout {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn terminate_child(child: &mut Child) {
    let _ = child.kill();
    let _ = wait_for_child(child, Duration::from_secs(1));
}

fn docker_output(args: &[&str], timeout: Duration) -> Result<Output, String> {
    let failed = |error| format!("cannot run Docker: {error}");
    // Files avoid a pipe filling while this thread polls the child.
    let mut stdout = tempfile::tempfile().map_err(failed)?;
    let mut stderr = tempfile::tempfile().map_err(failed)?;
    let mut child = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .stdout(stdout.try_clone().map_err(failed)?)
        .stderr(stderr.try_clone().map_err(failed)?)
        .spawn()
        .map_err(failed)?;
    let status = match wait_for_child(&mut child, timeout) {
        Ok(Some(status)) => status,
        Ok(None) => {
            terminate_child(&mut child);
            return Err(format!("docker {} timed out after {timeout:?}", args[0]));
        }
        Err(error) => {
            terminate_child(&mut child);
            return Err(failed(error));
        }
    };
    let mut output = Output {
        status,
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    stdout.rewind().map_err(failed)?;
    stdout.read_to_end(&mut output.stdout).map_err(failed)?;
    stderr.rewind().map_err(failed)?;
    stderr.read_to_end(&mut output.stderr).map_err(failed)?;
    Ok(output)
}

/// The digest that identifies the content of an image on this machine.
///
/// This downloads the image if it is missing, so that a slow download does not count as a slow
/// server start.
pub fn image_id(image: &str) -> Result<String, String> {
    let inspect = || {
        let format = "{{.Id}} {{.RepoDigests}}";
        let arguments = ["image", "inspect", "--format", format, image];
        let output = docker_output(&arguments, DOCKER_COMMAND_TIMEOUT)?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok::<_, String>(text.split_once(' ').map(|(id, digests)| {
            println!("Image {image} is {id} {digests}");
            id.to_owned()
        }))
    };
    if let Some(id) = inspect()? {
        return Ok(id);
    }
    println!("Pulling {image}");
    let pulled = docker_output(&["pull", "--quiet", image], IMAGE_PULL_TIMEOUT)?;
    inspect()?.ok_or_else(|| {
        let error = String::from_utf8_lossy(&pulled.stderr);
        format!("cannot pull {image}: {}", error.trim())
    })
}
