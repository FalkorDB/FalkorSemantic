//! Runs live cases against one server and decides what their outcomes mean.

use std::collections::HashSet;
use std::fmt::Debug;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::ExitCode;
use std::slice;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use libtest_mimic::{Arguments, Failed, Trial};
use redis::{
    Cmd, Connection, ConnectionLike, ErrorKind, FromRedisValue, RedisError, RedisResult,
    ServerErrorKind, Value,
};

use crate::endpoints::Endpoints;
use crate::results::{diff, select, RowOrder, SparqlResults};
use crate::server::TestRedisServer;

/// Limit for one reply. The largest insert takes over a minute in a debug build
/// on a slow machine.
const REPLY_TIMEOUT: Duration = Duration::from_secs(300);

/// Limit for indexes that the server builds in the background.
const INDEX_TIMEOUT: Duration = Duration::from_secs(10);

/// Selects every statement of a graph.
const ALL_STATEMENTS: &str = "SELECT ?s ?p ?o WHERE { ?s ?p ?o }";

/// Whether a case says something about RDF behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseKind {
    /// Checks an exact insert, query or delete result.
    Behaviour,
    /// Checks only that something is there. Never counts as behaviour.
    Smoke,
}

/// One live case. Each gets its own graph and connection.
#[derive(Clone, Copy)]
pub struct Case {
    pub name: &'static str,
    pub kind: CaseKind,
    pub run: &'static (dyn Fn(&mut Live) -> Result<(), Failure> + Sync),
}

/// Build a list of [`Case`]s of one [`CaseKind`], named after their functions.
#[macro_export]
macro_rules! cases {
    ($kind:ident: $($name:ident),* $(,)?) => {
        &[$($crate::suite::Case {
            name: stringify!($name),
            kind: $crate::suite::CaseKind::$kind,
            run: &$name,
        }),*]
    };
}

/// Why a case did not pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The server answered, and the answer is wrong. Can be a known failure.
    Wrong(String),
    /// The server rejected a feature that is documented as not implemented.
    Unsupported(String),
    /// There is no answer to judge: setup failed, or the server crashed, timed
    /// out or could not be reached. Never a known failure.
    Broken(String),
}

impl Failure {
    /// The same problem during setup, where the case has not checked anything.
    #[must_use]
    pub fn in_setup(self) -> Self {
        let (Self::Wrong(message) | Self::Unsupported(message) | Self::Broken(message)) = self;
        Self::Broken(format!("setup failed: {message}"))
    }
}

/// Only an error the server sent as its reply is an answer.
impl From<RedisError> for Failure {
    fn from(error: RedisError) -> Self {
        let message = error.to_string();
        let is_reply = matches!(
            error.kind(),
            ErrorKind::Server(ServerErrorKind::ResponseError) | ErrorKind::Extension
        );
        if is_reply && !is_timeout(&error) {
            Self::Wrong(format!("the server replied with an error: {message}"))
        } else {
            Self::Broken(message)
        }
    }
}

fn is_timeout(error: &RedisError) -> bool {
    error.is_timeout() || {
        let message = error.to_string().to_ascii_lowercase();
        message.contains("timed out") || message.contains("timeout")
    }
}

/// A case that is expected to give a wrong answer today.
#[derive(Debug, Clone, Copy)]
pub struct KnownFailure {
    /// Name of the case.
    pub case: &'static str,
    /// Issues that own the defect; empty when none does.
    pub issues: &'static [u32],
    /// What goes wrong.
    pub reason: &'static str,
}

impl KnownFailure {
    /// The issues as text.
    #[must_use]
    pub fn owner(&self) -> String {
        if self.issues.is_empty() {
            return "no issue".to_owned();
        }
        let issues: Vec<_> = self.issues.iter().map(|i| format!("#{i}")).collect();
        issues.join(", ")
    }
}

/// What an outcome means for the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Passed,
    /// A known failure, with its report.
    Known(String),
    /// An unsupported feature.
    Unsupported(String),
    Failed(String),
}

fn judge(outcome: Result<(), Failure>, known: Option<&KnownFailure>) -> Verdict {
    match (outcome, known) {
        (Ok(()), None) => Verdict::Passed,
        (Ok(()), Some(_)) => Verdict::Failed(
            "listed as a known failure but now passes: \
             remove its entry from the list of known failures in tests-e2e/src"
                .into(),
        ),
        (Err(Failure::Wrong(message)), Some(entry)) => {
            Verdict::Known(format!("{}: {}\n{message}", entry.owner(), entry.reason))
        }
        (Err(Failure::Wrong(message)), None) => Verdict::Failed(message),
        (Err(Failure::Unsupported(feature)), None) => Verdict::Unsupported(feature),
        (Err(Failure::Unsupported(feature)), Some(_)) => Verdict::Failed(format!(
            "listed both as a known failure and as unsupported: {feature}"
        )),
        (Err(Failure::Broken(message)), _) => Verdict::Failed(format!("broken run: {message}")),
    }
}

/// Mistakes in the lists themselves, which would make a rule silently not apply.
fn list_errors(cases: &[Case], known: &[KnownFailure], required: &[&str]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut names = HashSet::new();
    for case in cases {
        if !names.insert(case.name) {
            errors.push(format!("two cases are named {}", case.name));
        }
    }
    let mut listed = HashSet::new();
    for entry in known {
        let name = entry.case;
        if !listed.insert(name) {
            errors.push(format!("{name} is listed twice as a known failure"));
        }
        match cases.iter().find(|c| c.name == name) {
            None => errors.push(format!("known failure {name} names no case")),
            Some(case) if case.kind == CaseKind::Smoke => {
                errors.push(format!("smoke check {name} cannot be a known failure"));
            }
            Some(_) => {}
        }
    }
    let mut required_names = HashSet::new();
    for &name in required {
        if !required_names.insert(name) {
            errors.push(format!("required live case {name} is listed twice"));
        }
        if !names.contains(name) {
            errors.push(format!("required live case {name} is missing"));
        }
        if listed.contains(name) {
            errors.push(format!(
                "required live case {name} cannot be a known failure"
            ));
        }
    }
    errors
}

/// The server and what has happened on it so far.
struct Session {
    server: TestRedisServer,
    /// The case during which the server was lost.
    lost_during: Option<&'static str>,
    passed: usize,
    failed: usize,
    not_run: usize,
    smoke: usize,
    unsupported: usize,
    /// Known failures, reported together at the end.
    known: Vec<String>,
    /// What came out of each case that ran.
    verdicts: Vec<(&'static str, Verdict)>,
}

impl Session {
    fn run(&mut self, case: &Case, known: Option<&KnownFailure>) -> Result<(), Failed> {
        let is_smoke = case.kind == CaseKind::Smoke;
        if let Some(name) = self.lost_during {
            if !is_smoke {
                self.not_run += 1;
            }
            return Err(format!("not run: server lost during {name}").into());
        }

        let mut outcome = with_live(&self.server, case.name, |live| {
            let outcome = catch_unwind(AssertUnwindSafe(|| (case.run)(live)))
                .unwrap_or_else(|_| Err(Failure::Broken("the case panicked, see above".into())));
            // The handler of the case can have a connection that reports errors.
            self.server.endpoints().reset();
            outcome
        });
        if let Err(e) = self.server.check_alive() {
            self.lost_during = Some(case.name);
            let during = outcome.err().map_or(String::new(), |f| format!("\n{f:?}"));
            outcome = Err(Failure::Broken(format!(
                "server lost: {e}{during}\n{}",
                self.server.log()
            )));
        }

        let verdict = judge(outcome, known);
        if is_smoke {
            self.smoke += 1;
        } else {
            match &verdict {
                Verdict::Passed => self.passed += 1,
                Verdict::Known(report) => self.known.push(format!("{}\n{report}", case.name)),
                Verdict::Unsupported(_) => self.unsupported += 1,
                Verdict::Failed(_) => self.failed += 1,
            }
        }
        self.verdicts.push((case.name, verdict.clone()));
        match verdict {
            Verdict::Passed | Verdict::Known(_) | Verdict::Unsupported(_) => Ok(()),
            Verdict::Failed(message) => Err(message.into()),
        }
    }

    /// Print the known failures and the counts. Returns whether any behavioural
    /// case ran.
    fn report(&self) -> bool {
        for entry in &self.known {
            println!("known failure: {}\n", entry.replace('\n', "\n    "));
        }
        let ran = self.passed + self.known.len() + self.unsupported + self.failed;
        println!(
            "Live behaviour: {ran} ran, {} passed, {} known failures, {} unsupported, \
             {} failed, {} not run \
             (smoke checks: {})",
            self.passed,
            self.known.len(),
            self.unsupported,
            self.failed,
            self.not_run,
            self.smoke
        );
        ran > 0
    }
}

/// Run the cases the command line selects.
///
/// It takes the options of `cargo test`. As with an `#[ignore]`d test, cases
/// run only with `--ignored` or `--include-ignored`, so a plain
/// `cargo test --workspace` needs no server.
///
/// `check` sees the verdict of every case that ran, and fails the run if it
/// returns an error.
pub fn run(
    cases: &[Case],
    known: &[KnownFailure],
    required: &[&str],
    check: impl FnOnce(&[(&'static str, Verdict)]) -> Result<(), String>,
) -> ExitCode {
    run_on(TestRedisServer::start, cases, known, required, check)
}

/// Whether the command line asks for the cases to run, and not only for their names.
#[must_use]
pub fn is_live() -> bool {
    let args = Arguments::from_args();
    !args.list && (args.ignored || args.include_ignored)
}

/// Like [`run`], on the server that `start` gives.
pub fn run_on(
    start: impl FnOnce() -> Result<TestRedisServer, String>,
    cases: &[Case],
    known: &[KnownFailure],
    required: &[&str],
    check: impl FnOnce(&[(&'static str, Verdict)]) -> Result<(), String>,
) -> ExitCode {
    let mut args = Arguments::from_args();
    args.test_threads = Some(1);

    if !is_live() {
        let trials = cases
            .iter()
            .map(|case| Trial::test(case.name, || Ok(())).with_ignored_flag(true));
        return libtest_mimic::run(&args, trials.collect()).exit_code();
    }

    let errors = list_errors(cases, known, required);
    if !errors.is_empty() {
        eprintln!("error: {}", errors.join("\nerror: "));
        return ExitCode::FAILURE;
    }
    let server = match start() {
        Ok(server) => server,
        Err(e) => {
            eprintln!("error: the live suite has no server: {e}");
            return ExitCode::FAILURE;
        }
    };
    let session = Arc::new(Mutex::new(Session {
        server,
        lost_during: None,
        passed: 0,
        failed: 0,
        not_run: 0,
        smoke: 0,
        unsupported: 0,
        known: Vec::new(),
        verdicts: Vec::new(),
    }));
    let trials = cases.iter().map(|&case| {
        let session = Arc::clone(&session);
        let entry = known.iter().find(|entry| entry.case == case.name).copied();
        Trial::test(case.name, move || lock(&session).run(&case, entry.as_ref()))
            .with_ignored_flag(true)
    });
    let conclusion = libtest_mimic::run(&args, trials.collect());

    if !lock(&session).report() {
        eprintln!("error: no behavioural case ran");
        return ExitCode::FAILURE;
    }
    if let Err(e) = check(&lock(&session).verdicts) {
        eprintln!("error: {e}");
        return ExitCode::FAILURE;
    }
    conclusion.exit_code()
}

fn lock<T>(session: &Mutex<T>) -> MutexGuard<'_, T> {
    session.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a case uses to talk to the server.
///
/// [`create`](Self::create) and [`load`](Self::load) are setup: if they fail,
/// the case is broken. The others are operations under test: an error reply is
/// a wrong answer.
pub struct Live<'a> {
    server: &'a TestRedisServer,
    connection: CheckedConnection,
    graph: String,
    connection_errors: Arc<Mutex<Vec<String>>>,
}

impl<'a> Live<'a> {
    fn new(server: &'a TestRedisServer, case: &str) -> Result<Self, Failure> {
        let connection_errors = Arc::default();
        Ok(Self {
            server,
            connection: CheckedConnection::new(server, &connection_errors)?,
            graph: format!("{}_{}", server.run_token(), case),
            connection_errors,
        })
    }

    /// Use the same graph key on another server.
    pub fn on<'b>(&self, server: &'b TestRedisServer) -> Result<Live<'b>, Failure> {
        Ok(Live {
            server,
            connection: CheckedConnection::new(server, &self.connection_errors)?,
            graph: self.graph.clone(),
            connection_errors: Arc::clone(&self.connection_errors),
        })
    }

    /// Record a fixture cleanup error that occurred on a checked connection.
    pub fn record_cleanup_error(&self, operation: &str, error: RedisError) {
        match Failure::from(error) {
            Failure::Broken(message) => {
                lock(&self.connection_errors).push(format!("{operation}: {message}"))
            }
            Failure::Wrong(message) | Failure::Unsupported(message) => {
                eprintln!("{operation}: {message}");
            }
        }
    }

    /// Record that a fixture outside the server failed, which breaks the case.
    pub fn record_broken(&self, operation: &str, message: &str) {
        lock(&self.connection_errors).push(format!("{operation}: {message}"));
    }

    /// The graph key of this case. No other case or run uses it.
    #[must_use]
    pub fn graph(&self) -> &str {
        &self.graph
    }

    /// Continue with the graph of another case, on a server that has the data of all cases.
    pub fn use_graph_of(&mut self, case: &str) {
        self.graph = format!("{}_{case}", self.run_token());
    }

    /// Identifies this harness run, even when a repeat run reuses a server or PID.
    #[must_use]
    pub fn run_token(&self) -> &str {
        self.server.run_token()
    }

    /// The server's port at 127.0.0.1, for clients other than the harness.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.server.port()
    }

    /// What answers when the server asks another endpoint.
    #[must_use]
    pub fn endpoints(&self) -> &Endpoints {
        self.server.endpoints()
    }

    /// Open another connection to the same server.
    pub fn connect(&self) -> Result<CheckedConnection, Failure> {
        CheckedConnection::new(self.server, &self.connection_errors)
    }

    /// Continue on a new connection.
    pub fn reconnect(&mut self) -> Result<(), Failure> {
        self.connection = self.connect()?;
        Ok(())
    }

    /// Send any command.
    pub fn send<T: FromRedisValue>(&mut self, command: &Cmd) -> Result<T, Failure> {
        Ok(command.query(&mut self.connection)?)
    }

    /// Setup: register the graph, which `RDF.DELETE` requires.
    pub fn create(&mut self) -> Result<(), Failure> {
        let mut command = redis::cmd("RDF.GRAPH");
        command.arg("CREATE").arg(&self.graph);
        self.send::<String>(&command)
            .map(drop)
            .map_err(Failure::in_setup)
    }

    /// Setup: insert Turtle.
    pub fn load(&mut self, turtle: &str) -> Result<(), Failure> {
        let counts = self
            .insert(turtle, &["FORMAT", "turtle"])
            .map_err(Failure::in_setup)?;
        check_fixture_insert(counts)
    }

    /// `RDF.INSERT`. Returns triples parsed, statements executed (one per
    /// subject) and errors.
    pub fn insert(&mut self, data: &str, options: &[&str]) -> Result<[i64; 3], Failure> {
        let mut command = redis::cmd("RDF.INSERT");
        command.arg(&self.graph).arg(data).arg(options);
        let counts = self.send::<[i64; 3]>(&command)?;
        check_write_errors("RDF.INSERT", &counts)?;
        Ok(counts)
    }

    /// `RDF.BULK_INSERT` of a file with this extension and content. Returns
    /// triples parsed, statements executed, errors, batches and last line.
    pub fn bulk_insert(
        &mut self,
        extension: &str,
        content: &str,
        batch: usize,
    ) -> Result<[i64; 5], Failure> {
        let counts = self.bulk_insert_counts(extension, content, batch)?;
        check_write_errors("RDF.BULK_INSERT", &counts)?;
        Ok(counts)
    }

    /// Run `action`, and return the commands that the server got meanwhile for the graph of this
    /// case, also from the module, as `MONITOR` prints them.
    pub fn commands_during(
        &mut self,
        action: impl FnOnce(&mut Self) -> Result<(), Failure>,
    ) -> Result<Vec<String>, Failure> {
        let broken = |error: RedisError| Failure::Broken(format!("MONITOR: {error}"));
        let mut monitor = self
            .server
            .connect(REPLY_TIMEOUT)
            .map_err(Failure::Broken)?;
        redis::cmd("MONITOR")
            .query::<()>(&mut monitor)
            .map_err(broken)?;
        action(self)?;
        let end = format!("end of {}", self.graph);
        self.send::<String>(redis::cmd("ECHO").arg(&end))?;
        let graph = format!("\"{}\"", self.graph);
        let mut commands = Vec::new();
        loop {
            let line: String = redis::from_redis_value(monitor.recv_response().map_err(broken)?)
                .map_err(|error| Failure::Broken(format!("MONITOR: {error}")))?;
            if line.contains(&end) {
                return Ok(commands);
            }
            if line.contains(&graph) {
                commands.push(line);
            }
        }
    }

    /// Wait until the indexes of the graph are ready. `FalkorDB` builds them in the background, and
    /// does not use them before.
    pub fn wait_for_indexes(&mut self) -> Result<(), Failure> {
        let start = Instant::now();
        loop {
            let states = self.cypher::<String>("CALL db.indexes() YIELD status RETURN status")?;
            if states.concat().iter().all(|state| state == "OPERATIONAL") {
                return Ok(());
            }
            if start.elapsed() > INDEX_TIMEOUT {
                return Err(Failure::Broken(format!(
                    "the indexes of {} are not ready: {states:?}",
                    self.graph
                )));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The Cypher queries for a SPARQL query that match something, each with its execution plan.
    pub fn plans(&mut self, sparql: &str) -> Result<Vec<String>, Failure> {
        let commands = self.commands_during(|live| live.query(sparql).map(drop))?;
        let queries = commands
            .iter()
            .filter_map(|command| command.split_once("\"GRAPH.RO_QUERY\" "))
            .filter_map(|(_, rest)| rest.split("\" \"").nth(1))
            .filter(|cypher| cypher.contains("MATCH"));
        let mut plans = Vec::new();
        for cypher in queries {
            // `MONITOR` escapes these.
            let cypher = cypher
                .trim_end_matches('"')
                .replace("\\n", "\n")
                .replace("\\\"", "\"");
            let mut explain = redis::cmd("GRAPH.EXPLAIN");
            let plan: Vec<String> = self.send(explain.arg(&self.graph).arg(&cypher))?;
            plans.push(format!("{cypher}\n{plan:#?}\n"));
        }
        if plans.is_empty() {
            return Err(Failure::Wrong(format!(
                "no query for {sparql}: {commands:?}"
            )));
        }
        Ok(plans)
    }

    /// Write a fixture and return its path as seen by the server.
    pub fn write_fixture(&self, name: &str, content: &str) -> Result<String, Failure> {
        self.server
            .write_fixture(name, content)
            .map_err(Failure::Broken)
    }

    /// Read the counters for a bulk case that tests a specific parser error.
    pub fn bulk_insert_counts(
        &mut self,
        extension: &str,
        content: &str,
        batch: usize,
    ) -> Result<[i64; 5], Failure> {
        let name = format!("{}.{extension}", self.graph);
        let path = self.write_fixture(&name, content)?;
        let mut command = redis::cmd("RDF.BULK_INSERT");
        command.arg(&self.graph).arg(path).arg("BATCH").arg(batch);
        // A command error gives no counters and leaves the fixture unverified.
        self.send(&command).map_err(Failure::in_setup)
    }

    /// `RDF.UPDATE`. Returns the numbers of operations, statements deleted and inserted.
    pub fn update(&mut self, sparql: &str) -> Result<[i64; 3], Failure> {
        let mut command = redis::cmd("RDF.UPDATE");
        command.arg(&self.graph).arg(sparql);
        self.send(&command)
    }

    /// `RDF.DELETE` of a pattern. Returns the number of statements deleted.
    pub fn delete(&mut self, pattern: [&str; 3]) -> Result<i64, Failure> {
        let command = self.delete_command(pattern, &[]);
        self.send(&command)
    }

    /// `RDF.DELETE` limited to a named graph.
    pub fn delete_in(&mut self, pattern: [&str; 3], graph: &str) -> Result<i64, Failure> {
        let command = self.delete_command(pattern, &["GRAPH", graph]);
        self.send(&command)
    }

    /// `RDF.DELETE` with `ORPHANS`. Returns statements and nodes deleted.
    pub fn delete_orphans(
        &mut self,
        pattern: [&str; 3],
        options: &[&str],
    ) -> Result<[i64; 2], Failure> {
        let mut command = self.delete_command(pattern, options);
        self.send(command.arg("ORPHANS"))
    }

    fn delete_command(&self, pattern: [&str; 3], options: &[&str]) -> Cmd {
        let mut command = redis::cmd("RDF.DELETE");
        command.arg(&self.graph).arg(&pattern).arg(options);
        command
    }

    /// `RDF.QUERY`, parsed.
    pub fn query(&mut self, sparql: &str) -> Result<SparqlResults, Failure> {
        let mut command = redis::cmd("RDF.QUERY");
        command.arg(&self.graph).arg(sparql);
        let json: String = self.send(&command)?;
        SparqlResults::from_json(&json)
            .map_err(|e| Failure::Wrong(format!("invalid SPARQL JSON results: {e}\n{json}")))
    }

    /// Check the result of a query, ignoring row order.
    pub fn expect(&mut self, sparql: &str, expected: &SparqlResults) -> Result<(), Failure> {
        self.expect_with(sparql, expected, RowOrder::Any)
    }

    /// Check the result of a query that orders its rows.
    pub fn expect_ordered(
        &mut self,
        sparql: &str,
        expected: &SparqlResults,
    ) -> Result<(), Failure> {
        self.expect_with(sparql, expected, RowOrder::Exact)
    }

    fn expect_with(
        &mut self,
        sparql: &str,
        expected: &SparqlResults,
        order: RowOrder,
    ) -> Result<(), Failure> {
        let in_query = |message: String| format!("{sparql}\n{message}");
        let actual = self.query(sparql).map_err(|failure| match failure {
            Failure::Broken(m) => Failure::Broken(in_query(m)),
            Failure::Wrong(m) | Failure::Unsupported(m) => Failure::Wrong(in_query(m)),
        })?;
        diff(expected, &actual, order).map_or(Ok(()), |text| Err(Failure::Wrong(in_query(text))))
    }

    /// Check that the graph holds exactly these statements, through SPARQL.
    pub fn expect_statements<R: AsRef<[C]>, C: AsRef<str>>(
        &mut self,
        statements: &[R],
    ) -> Result<(), Failure> {
        self.expect(ALL_STATEMENTS, &select(&["s", "p", "o"], statements))
    }

    /// Check that the server rejects a command.
    pub fn expect_error(&mut self, command: &Cmd) -> Result<(), Failure> {
        match self.send::<redis::Value>(command) {
            Ok(reply) => Err(Failure::Wrong(format!(
                "expected an error reply, got {reply:?}"
            ))),
            Err(Failure::Wrong(_)) => Ok(()),
            Err(broken) => Err(broken),
        }
    }

    /// Rows of a Cypher query, for checks of what is stored.
    pub fn cypher<T: FromRedisValue>(&mut self, query: &str) -> Result<Vec<Vec<T>>, Failure> {
        let mut command = redis::cmd("GRAPH.QUERY");
        command.arg(&self.graph).arg(query);
        let (_header, rows, _stats): (redis::Value, Vec<Vec<T>>, redis::Value) =
            self.send(&command)?;
        Ok(rows)
    }

    /// Setup: change the stored graph directly.
    pub fn cypher_setup(&mut self, query: &str) -> Result<(), Failure> {
        let mut command = redis::cmd("GRAPH.QUERY");
        command.arg(&self.graph).arg(query);
        self.send::<redis::Value>(&command)
            .map(drop)
            .map_err(Failure::in_setup)
    }
}

/// A test connection that reports transport failures even if a case discards a reply.
pub struct CheckedConnection {
    inner: Connection,
    errors: Arc<Mutex<Vec<String>>>,
    probe_failed: bool,
}

impl CheckedConnection {
    fn new(server: &TestRedisServer, errors: &Arc<Mutex<Vec<String>>>) -> Result<Self, Failure> {
        let inner = server.connect(REPLY_TIMEOUT).map_err(|message| {
            lock(errors).push(message.clone());
            Failure::Broken(message)
        })?;
        Ok(Self {
            inner,
            errors: Arc::clone(errors),
            probe_failed: false,
        })
    }

    fn observe<T>(
        &self,
        result: RedisResult<T>,
        replies: impl Fn(&T) -> &[Value],
    ) -> RedisResult<T> {
        // An error that the server sends is a reply here, and becomes an error later.
        match &result {
            Ok(value) => replies(value).iter().for_each(|reply| {
                for error in server_errors(reply) {
                    record_connection_error(&self.errors, &error, self.inner.is_open());
                }
            }),
            Err(error) => record_connection_error(&self.errors, error, self.inner.is_open()),
        }
        result
    }

    /// Send a command that must stop at its own time limit. Returns the error, which must have the
    /// code `TIMEOUT`, or `PARTIAL` if the reason has the code `TIMEOUT`.
    pub fn expect_timeout(&mut self, command: &Cmd) -> Result<RedisError, Failure> {
        match self.expect_timeout_or_reply(command)? {
            Ok(error) => Ok(error),
            Err(reply) => Err(Failure::Wrong(format!("no time limit reached: {reply:?}"))),
        }
    }

    /// The same for a command that can also be fast enough. Then, returns its reply.
    pub fn expect_timeout_or_reply(
        &mut self,
        command: &Cmd,
    ) -> Result<Result<RedisError, redis::Value>, Failure> {
        let has_code = |error: &RedisError| match error.code() {
            Some("PARTIAL") => error
                .detail()
                .and_then(|text| text.split_once(": "))
                .is_some_and(|(_, reason)| reason.starts_with("TIMEOUT ")),
            code => code == Some("TIMEOUT"),
        };
        let reply = self.inner.req_command(command);
        match &reply {
            Ok(value) => {
                let mut errors = server_errors(value);
                if let Some(at) = errors.iter().position(has_code) {
                    return Ok(Ok(errors.swap_remove(at)));
                }
                if let Some(error) = errors.pop() {
                    return Err(Failure::Wrong(format!(
                        "an error without the code: {error}"
                    )));
                }
            }
            Err(error) => record_connection_error(&self.errors, error, self.inner.is_open()),
        }
        Ok(Err(reply?))
    }

    /// Bound cleanup commands and verify this same connection can still answer.
    pub fn probe(&mut self) {
        if self.probe_failed {
            return;
        }
        let error = if !self.inner.is_open() {
            "connection closed".to_owned()
        } else {
            let deadline = Some(Duration::from_secs(10));
            match self
                .inner
                .set_read_timeout(deadline)
                .and_then(|()| self.inner.set_write_timeout(deadline))
                .and_then(|()| redis::cmd("PING").query::<String>(&mut self.inner))
            {
                Ok(reply) if reply == "PONG" => return,
                // ACL users can legitimately be denied PING.
                Err(error)
                    if matches!(error.kind(), ErrorKind::Server(_)) && !is_timeout(&error) =>
                {
                    return;
                }
                Ok(reply) => format!("unexpected PING reply: {reply:?}"),
                Err(error) => error.to_string(),
            }
        };
        self.probe_failed = true;
        lock(&self.errors).push(format!("connection teardown probe: {error}"));
    }
}

/// The errors in a reply, which can have several results
fn server_errors(reply: &Value) -> Vec<RedisError> {
    match reply {
        Value::ServerError(error) => vec![error.clone().into()],
        Value::Array(replies) => replies.iter().flat_map(server_errors).collect(),
        _ => Vec::new(),
    }
}

fn record_connection_error(errors: &Mutex<Vec<String>>, error: &RedisError, is_open: bool) {
    if error.is_io_error() || is_timeout(error) || !is_open {
        lock(errors).push(error.to_string());
    }
}

impl ConnectionLike for CheckedConnection {
    fn req_command(&mut self, command: &Cmd) -> RedisResult<Value> {
        let result = self.inner.req_command(command);
        self.observe(result, slice::from_ref)
    }

    fn req_packed_command(&mut self, command: &[u8]) -> RedisResult<Value> {
        let result = self.inner.req_packed_command(command);
        self.observe(result, slice::from_ref)
    }

    fn req_packed_commands(
        &mut self,
        command: &[u8],
        offset: usize,
        count: usize,
    ) -> RedisResult<Vec<Value>> {
        let result = self.inner.req_packed_commands(command, offset, count);
        self.observe(result, Vec::as_slice)
    }

    fn get_db(&self) -> i64 {
        self.inner.get_db()
    }

    fn check_connection(&mut self) -> bool {
        self.inner.check_connection()
    }

    fn is_open(&self) -> bool {
        self.inner.is_open()
    }
}

impl Drop for CheckedConnection {
    fn drop(&mut self) {
        self.probe();
    }
}

/// Let `action` talk to `server` about the graph of this case. It fails if a connection had an
/// error, also while it was closed.
pub fn with_live(
    server: &TestRedisServer,
    case: &str,
    action: impl FnOnce(&mut Live) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let mut live = Live::new(server, case)?;
    let outcome = action(&mut live);
    let errors = Arc::clone(&live.connection_errors);
    drop(live);
    let errors = std::mem::take(&mut *lock(&errors));
    with_cleanup_errors(outcome, errors)
}

fn with_cleanup_errors(
    outcome: Result<(), Failure>,
    cleanup_errors: Vec<String>,
) -> Result<(), Failure> {
    if cleanup_errors.is_empty() {
        return outcome;
    }
    let original = outcome
        .err()
        .map_or(String::new(), |error| format!("\n{error:?}"));
    Err(Failure::Broken(format!(
        "test connection or fixture cleanup failed:\n{}{original}",
        cleanup_errors.join("\n")
    )))
}

pub(crate) fn check_fixture_insert(counts: [i64; 3]) -> Result<(), Failure> {
    if counts[0] > 0 && counts[1] > 0 {
        Ok(())
    } else {
        Err(Failure::Broken(format!(
            "RDF.INSERT fixture parsed no triples or executed no statements: {counts:?}"
        )))
    }
}

pub fn check_write_errors(command: &str, counts: &[i64]) -> Result<(), Failure> {
    if counts[2] == 0 {
        return Ok(());
    }
    Err(Failure::Broken(format!(
        "{command} reported write errors without their underlying causes: {counts:?}"
    )))
}

/// Compare a reply that is not a SPARQL result.
pub fn check_eq<T: PartialEq + Debug>(what: &str, expected: &T, actual: &T) -> Result<(), Failure> {
    if expected == actual {
        return Ok(());
    }
    Err(Failure::Wrong(format!(
        "{what}\nexpected: {expected:?}\nactual:   {actual:?}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teardown_connection_error_cannot_be_waived() {
        let outcome = with_cleanup_errors(
            Err(Failure::Wrong("query mismatch".into())),
            vec!["drop graph: connection reset".into()],
        );
        assert!(
            matches!(judge(outcome, Some(&ENTRY)), Verdict::Failed(message)
            if message.contains("connection reset") && message.contains("query mismatch"))
        );
        assert!(matches!(
            with_cleanup_errors(Ok(()), vec!["timeout".into()]),
            Err(Failure::Broken(_))
        ));
    }

    #[test]
    fn discarded_server_timeout_still_breaks_an_open_connection_case() {
        let errors = Mutex::default();
        let reply = ErrorKind::Server(ServerErrorKind::ResponseError);
        for (kind, text) in [
            (reply, "Query timed out"),
            (ErrorKind::Extension, "TIMEOUT Query execution"),
            (reply, "Parse error"),
        ] {
            let error = RedisError::from((kind, "failed", text.to_owned()));
            record_connection_error(&errors, &error, true);
        }
        let recorded = errors.into_inner().unwrap();
        assert_eq!(recorded.len(), 2);
        assert!(
            matches!(judge(with_cleanup_errors(Ok(()), recorded), None), Verdict::Failed(message)
            if message.contains("Query timed out") && message.contains("TIMEOUT Query execution"))
        );
    }

    #[test]
    fn errors_are_found_in_replies() {
        let reply = b"*3\r\n:1\r\n-ERR other\r\n*1\r\n-TIMEOUT too long\r\n";
        // Parsing alone does not make an error of it.
        let errors = server_errors(&redis::parse_redis_value(reply).unwrap());
        assert_eq!(errors.len(), 2);
        assert!(is_timeout(&errors[1]), "{errors:?}");
        let reply = redis::parse_redis_value(b"*1\r\n$7\r\nTIMEOUT\r\n").unwrap();
        assert!(server_errors(&reply).is_empty());
    }

    #[test]
    fn an_empty_or_unexecuted_fixture_is_broken_setup() {
        for counts in [[0, 0, 0], [1, 0, 0]] {
            assert!(matches!(
                check_fixture_insert(counts),
                Err(Failure::Broken(_))
            ));
        }
        assert!(check_fixture_insert([1, 1, 0]).is_ok());
    }

    const ENTRY: KnownFailure = KnownFailure {
        case: "listed",
        issues: &[177, 122],
        reason: "graphs are flattened",
    };

    fn case(name: &'static str, kind: CaseKind) -> Case {
        Case {
            name,
            kind,
            run: &|_| Ok(()),
        }
    }

    #[test]
    fn a_pass_is_good_only_when_not_listed() {
        assert_eq!(judge(Ok(()), None), Verdict::Passed);
        let Verdict::Failed(message) = judge(Ok(()), Some(&ENTRY)) else {
            panic!("a listed case that passes must fail the run");
        };
        assert!(message.contains("remove its entry"), "{message}");
    }

    #[test]
    fn a_wrong_answer_is_excused_only_when_listed() {
        let wrong = || Err(Failure::Wrong("mismatch".into()));
        assert_eq!(judge(wrong(), None), Verdict::Failed("mismatch".into()));
        assert_eq!(
            judge(wrong(), Some(&ENTRY)),
            Verdict::Known("#177, #122: graphs are flattened\nmismatch".into())
        );
    }

    #[test]
    fn an_unsupported_feature_is_neither_a_pass_nor_a_known_failure() {
        let unsupported = || Err(Failure::Unsupported("SERVICE".into()));
        assert_eq!(
            judge(unsupported(), None),
            Verdict::Unsupported("SERVICE".into())
        );
        assert!(matches!(
            judge(unsupported(), Some(&ENTRY)),
            Verdict::Failed(_)
        ));
    }

    #[test]
    fn a_broken_run_is_never_excused() {
        for known in [None, Some(&ENTRY)] {
            let verdict = judge(Err(Failure::Broken("connection lost".into())), known);
            assert_eq!(
                verdict,
                Verdict::Failed("broken run: connection lost".into())
            );
        }
        let setup = Failure::Wrong("rejected".into()).in_setup();
        assert_eq!(setup, Failure::Broken("setup failed: rejected".into()));
    }

    #[test]
    fn only_an_error_reply_is_an_answer() {
        let failure = |kind, text: &str| -> Failure {
            RedisError::from((kind, "failed", text.to_owned())).into()
        };
        let reply = ErrorKind::Server(ServerErrorKind::ResponseError);
        assert!(matches!(failure(reply, "Parse error"), Failure::Wrong(_)));
        assert!(matches!(
            failure(ErrorKind::Extension, "Query error"),
            Failure::Wrong(_)
        ));

        let io = RedisError::from(std::io::Error::from(std::io::ErrorKind::TimedOut));
        for broken in [
            failure(reply, "FalkorDB error: Query timed out"),
            failure(ErrorKind::Extension, "TIMEOUT Query execution"),
            failure(ErrorKind::Io, "broken pipe"),
            failure(ErrorKind::Parse, "bad reply"),
            failure(ErrorKind::Server(ServerErrorKind::BusyLoading), "loading"),
            io.into(),
        ] {
            assert!(matches!(broken, Failure::Broken(_)), "{broken:?}");
        }
    }

    #[test]
    fn write_error_counters_cannot_excuse_a_failure() {
        assert!(check_write_errors("RDF.INSERT", &[2, 2, 0]).is_ok());
        for (command, counts) in [
            ("RDF.INSERT", &[2, 0, 1][..]),
            ("RDF.BULK_INSERT", &[2, 0, 1, 0, 0][..]),
        ] {
            assert!(matches!(
                judge(check_write_errors(command, counts), Some(&ENTRY)),
                Verdict::Failed(_)
            ));
        }
    }

    #[test]
    fn list_mistakes_are_reported() {
        let cases = [
            case("listed", CaseKind::Behaviour),
            case("smoke", CaseKind::Smoke),
        ];
        assert!(list_errors(&cases, &[ENTRY], &["smoke"]).is_empty());
        assert_eq!(
            list_errors(&cases, &[ENTRY], &["missing", "listed"]).len(),
            2
        );
        assert_eq!(list_errors(&cases, &[], &["smoke", "smoke"]).len(), 1);

        let entry = |case| KnownFailure { case, ..ENTRY };
        let twice = [cases[0], cases[0]];
        for (cases, known) in [
            (&cases, vec![entry("missing")]),
            (&cases, vec![entry("smoke")]),
            (&cases, vec![ENTRY, ENTRY]),
            (&twice, vec![]),
        ] {
            assert_eq!(list_errors(cases, &known, &[]).len(), 1, "{known:?}");
        }
    }
}
