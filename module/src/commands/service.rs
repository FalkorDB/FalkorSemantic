//! Queries with `SERVICE` clauses, and the thread for commands that need another server
//!
//! A background thread contacts the other server, so only the client that sent the command waits.
//! The server only contacts the endpoints that the operator allows.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::Read;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use falkorsemantic_parser::results::Term;
use falkorsemantic_parser::sparql::{ServiceCall, ServiceResults, MAX_SERVICES, MAX_SERVICE_CELLS};
use valkey_module::{
    raw, BlockedClient, Context, ContextFlags, ThreadSafeContext, ValkeyError, ValkeyResult,
    ValkeyValue,
};

use super::changes::Watch;
use super::rdf_insert::blank_node_scope;
use super::rdf_query::graph_query_args;
use super::utils::{
    as_client_user, call, falkordb_setting, partial_changes, single_command, start_call, texts,
};

/// The environment variable with the IRIs of the allowed endpoints, separated by white space
const ENDPOINTS_ENV: &str = "RDF_SERVICE_ENDPOINTS";

/// Maximum number of commands at the same time that contact other servers. Each has a thread.
const MAX_TASKS: usize = 16;

/// The threads for queries if `FalkorDB` does not tell how many it has
const DEFAULT_QUERY_THREADS: usize = 4;

/// The error of `FalkorDB` with more waiting queries than `MAX_QUEUED_QUERIES`
const QUEUE_IS_FULL: &str = "Max pending queries exceeded";

/// Most queries that wait for `FalkorDB`. The main thread runs more of them itself, so that the server
/// reads no other commands meanwhile.
const MAX_WAITING: usize = 1_000;

/// Most threads for queries
const MAX_QUERY_THREADS: usize = 64;

/// Maximum number of imports with a thread at the same time. Each can have a whole file in memory.
const MAX_IMPORTS: usize = 4;

/// Maximum size of the data of all `RDF.PARSE` commands with a thread at the same time. This limits their
/// memory: the statements usually need 10 to 50 times as much as their text, but a list of numbers
/// 1,000 times as much.
pub(super) const MAX_CHECKED_BYTES: usize = 1024 * 1024;

/// The least size that counts for such a command, which limits their threads to 16
const MIN_CHECKED_BYTES: usize = MAX_CHECKED_BYTES / 16;

/// The time between two checks if the server accepts writes again
const PAUSE_CHECK: Duration = Duration::from_millis(20);

/// Maximum size of all answers for one query
const MAX_ANSWER_BYTES: usize = 16 * 1024 * 1024;

const UNEXPECTED: ValkeyError = ValkeyError::Str("The command failed unexpectedly");

const RESULTS_JSON: &str = "application/sparql-results+json";

/// Why another server gave no usable answer
pub(super) enum Failure {
    /// The time is over.
    Timeout,
    Other(String),
}

impl From<Failure> for String {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Timeout => "the server did not answer in time".into(),
            Failure::Other(error) => error,
        }
    }
}

static TASKS: AtomicUsize = AtomicUsize::new(0);
static IMPORTS: AtomicUsize = AtomicUsize::new(0);
static CHECKED_BYTES: AtomicUsize = AtomicUsize::new(0);

/// A place among the running commands of one kind, or several places for a large one
pub(super) struct Slot(&'static AtomicUsize, usize);

impl Slot {
    fn for_task() -> Option<Self> {
        Self::take(&TASKS, 1, MAX_TASKS)
    }

    /// Without a place, an import must run in the main thread.
    pub fn for_import() -> Option<Self> {
        Self::take(&IMPORTS, 1, MAX_IMPORTS)
    }

    /// Checks need no permission to write, so they must not use the places of imports.
    pub fn for_check(bytes: usize) -> Option<Self> {
        let places = bytes.max(MIN_CHECKED_BYTES);
        Self::take(&CHECKED_BYTES, places, MAX_CHECKED_BYTES)
    }

    fn take(running: &'static AtomicUsize, places: usize, max: usize) -> Option<Self> {
        // This is dropped, and so gives its places back, if there are too many.
        let slot = Self(running, places);
        (running.fetch_add(places, Ordering::Relaxed) + places <= max).then_some(slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, Ordering::Relaxed);
    }
}

/// Whether the server may contact the endpoint of a call.
pub(super) fn check_endpoint(call: &ServiceCall) -> Result<(), String> {
    if call.endpoint.is_empty() {
        return Err("the value of the variable is no IRI".into());
    }
    let allowed = std::env::var(ENDPOINTS_ENV).unwrap_or_default();
    if is_allowed(&allowed, &call.endpoint) {
        Ok(())
    } else {
        Err(format!(
            "SERVICE <{}> is not allowed. {ENDPOINTS_ENV} must have this exact IRI",
            call.endpoint
        ))
    }
}

/// Whether the list has this exact IRI, and it is one for HTTP.
pub(super) fn is_allowed(allowed: &str, endpoint: &str) -> bool {
    allowed.split_whitespace().any(|iri| iri == endpoint)
        && ["http://", "https://"].iter().any(|scheme| {
            endpoint
                .get(..scheme.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
        })
}

/// The HTTP client. It does not follow redirects, because they could lead to any server.
pub(super) fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .user_agent(concat!("FalkorSemantic/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

pub(super) fn too_many_endpoints() -> ValkeyError {
    ValkeyError::String(format!(
        "SERVICE error: a query can ask at most {MAX_SERVICES} endpoints"
    ))
}

/// Asks the endpoints of a query, one after the other. The limits are for all of them together.
pub(super) struct Endpoints {
    agent: ureq::Agent,
    scope: String,
    deadline: Option<Instant>,
    answers: usize,
    /// How many endpoints from variables can still get a request
    free_requests: usize,
    free_bytes: usize,
    free_cells: usize,
}

impl Endpoints {
    /// `fixed` is the number of clauses with an IRI. They keep their part of the requests, so that too many
    /// endpoints in a variable are an error before any of them has work.
    pub fn new(deadline: Option<Instant>, fixed: usize) -> Result<Self, ValkeyError> {
        Ok(Self {
            agent: agent(),
            scope: blank_node_scope().map_err(ValkeyError::String)?,
            deadline,
            answers: 0,
            free_requests: MAX_SERVICES.saturating_sub(fixed),
            free_bytes: MAX_ANSWER_BYTES,
            free_cells: MAX_SERVICE_CELLS,
        })
    }

    /// Ask the endpoint of a clause.
    pub fn ask(&mut self, call: &ServiceCall) -> Result<ServiceResults, ValkeyError> {
        self.answers += 1;
        // Blank nodes of two answers are different, also with the same label.
        let scope = format!("{}s{}", self.scope, self.answers);
        let results = check_endpoint(call)
            .map_err(Failure::Other)
            .and_then(|()| ask(&self.agent, call, self.deadline, &mut self.free_bytes))
            .and_then(|answer| {
                call.read_results(&answer, &scope, &mut self.free_cells)
                    .map_err(Failure::Other)
            });
        let endpoint = &call.endpoint;
        match results {
            Ok(results) => Ok(results),
            Err(_) if call.silent => Ok(call.empty_solution()),
            Err(Failure::Timeout) => Err(ValkeyError::String(format!(
                "TIMEOUT SERVICE <{endpoint}> did not answer in time"
            ))),
            Err(Failure::Other(error)) => Err(ValkeyError::String(format!(
                "SERVICE error: <{endpoint}>: {error}"
            ))),
        }
    }

    /// Ask all endpoints that the variable of a clause has.
    pub fn ask_each(
        &mut self,
        call: &ServiceCall,
        values: &[Term],
    ) -> Result<ServiceResults, ValkeyError> {
        let free = self.free_requests.checked_sub(values.len());
        self.free_requests = free.ok_or_else(too_many_endpoints)?;
        let results = values.iter().map(|value| {
            let call = call.at(value).ok_or(ValkeyError::Str(
                "SERVICE error: an endpoint is a triple term",
            ))?;
            self.ask(&call)
        });
        Ok(call.all_solutions(results.collect::<Result<_, _>>()?))
    }
}

fn ask(
    agent: &ureq::Agent,
    call: &ServiceCall,
    deadline: Option<Instant>,
    free_bytes: &mut usize,
) -> Result<Vec<u8>, Failure> {
    let timeout = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
    if timeout == Some(Duration::ZERO) {
        return Err(Failure::Timeout);
    }
    let response = agent
        .post(&call.endpoint)
        .config()
        .timeout_global(timeout)
        .build()
        .header("Accept", RESULTS_JSON)
        .send_form([("query", &call.query)])?;
    if response.status() != 200 {
        return Err(Failure::Other(format!(
            "the status is {}",
            response.status()
        )));
    }
    read_body(response, free_bytes, MAX_ANSWER_BYTES)
}

/// Read an answer of at most `free_bytes`, which are what is left of `max_bytes`.
pub(super) fn read_body(
    response: ureq::http::Response<ureq::Body>,
    free_bytes: &mut usize,
    max_bytes: usize,
) -> Result<Vec<u8>, Failure> {
    let mut answer = Vec::new();
    let limit = u64::try_from(*free_bytes).unwrap_or(u64::MAX);
    let read = response
        .into_body()
        .into_reader()
        .take(limit.saturating_add(1))
        .read_to_end(&mut answer);
    // An answer that is incomplete or too large counts too.
    let is_too_large = answer.len() > *free_bytes;
    *free_bytes = free_bytes.saturating_sub(answer.len());
    read.map_err(ureq::Error::from)?;
    if is_too_large {
        return Err(Failure::Other(format!(
            "the answers are larger than {max_bytes} bytes"
        )));
    }
    Ok(answer)
}

impl From<ureq::Error> for Failure {
    fn from(error: ureq::Error) -> Self {
        match error {
            ureq::Error::Timeout(_) => Self::Timeout,
            _ => Self::Other(error.to_string()),
        }
    }
}

/// A command that runs in a thread
pub(super) struct Task {
    /// The feature that needs the thread, for errors
    pub name: &'static str,
    /// Whether the command changes the database
    pub writes: bool,
}

/// Let the main thread look for new timers now. Without clients, it can sleep for 100 ms before.
fn wake_main_thread() {
    extern "C" fn nothing(_: *mut std::ffi::c_void) {}
    // The timer also runs without this, but later.
    if let Some(add) = unsafe { raw::RedisModule_EventLoopAddOneShot } {
        unsafe { add(Some(nothing), std::ptr::null_mut()) };
    }
}

/// Run a command that writes in the server's main thread, and wait for its result. In another thread,
/// FalkorDB would wait forever for the server's lock, which that thread already has.
fn run_on_main_thread<R, F>(
    client: &ThreadSafeContext<BlockedClient>,
    run: F,
) -> Result<R, ValkeyError>
where
    F: FnOnce(&Context) -> Result<R, ValkeyError> + 'static,
{
    let mut run = run;
    loop {
        let (sender, receiver) = mpsc::channel();
        let callback = move |ctx: &Context, run: F| {
            // Before a failover, replicas must get no more changes. The server stops if a module
            // makes one.
            let outcome = if ctx.avoid_replication_traffic() {
                Err(run)
            } else if ctx.get_flags().contains(ContextFlags::READONLY) {
                // The server has become a replica since it accepted the command.
                Ok(Err(ValkeyError::Str(
                    "READONLY You can't write against a read only replica.",
                )))
            } else {
                // The server stops if a panic leaves this callback.
                let run = AssertUnwindSafe(|| single_command(|| run(ctx)));
                Ok(catch_unwind(run).unwrap_or(Err(UNEXPECTED)))
            };
            // The thread waits for this.
            let _ = sender.send(outcome);
        };
        client.lock().create_timer(Duration::ZERO, callback, run);
        wake_main_thread();
        match receiver.recv() {
            Ok(Ok(result)) => return result,
            Ok(Err(paused)) => run = paused,
            Err(_) => return Err(UNEXPECTED),
        }
        std::thread::sleep(PAUSE_CHECK);
    }
}

/// The server, for a command that is in a thread of its own
pub(super) struct MainThread {
    client: ThreadSafeContext<BlockedClient>,
    id: u64,
    user: Vec<u8>,
    database: i32,
}

impl MainThread {
    /// Let the client wait. It must get a reply later.
    fn block(ctx: &Context) -> Result<Self, ValkeyError> {
        let user = ctx.get_current_user();
        if user.inner.is_null() {
            return Err(ValkeyError::Str("NOPERM No Valkey user for the command"));
        }
        Ok(Self {
            id: ctx.get_client_id(),
            user: user.as_slice().to_vec(),
            database: unsafe { raw::RedisModule_GetSelectedDb.unwrap()(ctx.ctx) },
            client: ThreadSafeContext::with_blocked_client(ctx.block_client()),
        })
    }

    fn reply_with(&self, work: impl FnOnce() -> ValkeyResult) {
        // Without a reply, the client would wait forever.
        let result = catch_unwind(AssertUnwindSafe(work)).unwrap_or(Err(UNEXPECTED));
        self.client.reply(result);
    }

    /// Run a part of the command, while no other client can work. Between two parts, they can.
    ///
    /// `run` must use [`super::utils::client_user`] as the user, as all functions there do. The
    /// current user of its context is `default`.
    pub fn run<R: 'static>(
        &self,
        run: impl FnOnce(&Context) -> R + 'static,
    ) -> Result<R, ValkeyError> {
        run_on_main_thread(&self.client, self.for_client(run))
    }

    /// Run a part of a command that only reads, while no other client can work.
    pub fn read<R>(&self, run: impl FnOnce(&Context) -> R) -> Result<R, ValkeyError> {
        self.for_client(run)(&self.client.lock())
    }

    /// This context has neither the user nor the database of the client.
    fn for_client<R>(
        &self,
        run: impl FnOnce(&Context) -> R,
    ) -> impl FnOnce(&Context) -> Result<R, ValkeyError> {
        let (user, database) = (self.user.clone(), self.database);
        move |ctx| {
            if unsafe { raw::RedisModule_SelectDb.unwrap()(ctx.ctx, database) }
                != raw::REDISMODULE_OK as i32
            {
                return Err(ValkeyError::Str("The database cannot be selected"));
            }
            Ok(as_client_user(user, || run(ctx)))
        }
    }
}

/// Where a command runs
pub(super) enum Server<'a> {
    /// In the main thread. Other clients wait for the whole command.
    Here(&'a Context),
    /// In a thread of its own
    MainThread(&'a MainThread),
}

impl Server<'_> {
    pub fn run<R: 'static>(
        &self,
        run: impl FnOnce(&Context) -> R + 'static,
    ) -> Result<R, ValkeyError> {
        match self {
            Self::Here(ctx) => Ok(run(ctx)),
            Self::MainThread(main) => main.run(run),
        }
    }
}

/// Whether the client can wait for a thread. A script and a transaction need the result at once.
pub(super) fn can_block(ctx: &Context) -> bool {
    !ctx.get_flags()
        .intersects(ContextFlags::MULTI | ContextFlags::LUA | ContextFlags::DENY_BLOCKING)
}

/// Whether [`run_query`] can run a query. Servers before 7.2 cannot wait for another command.
pub(super) fn can_run_in_parallel(ctx: &Context) -> bool {
    can_block(ctx)
        && !is_replica(ctx)
        && WAITING.with_borrow(VecDeque::len) < MAX_WAITING
        && unsafe { raw::RedisModule_CallReplyPromiseSetUnblockHandler }.is_some()
}

/// A replica gets the changes of a command one by one from the primary server, so
/// [`partial_changes`] does not count them.
fn is_replica(ctx: &Context) -> bool {
    ctx.get_flags().contains(ContextFlags::SLAVE)
}

/// Whether the client with this ID is still connected
fn is_connected(client: u64) -> bool {
    unsafe { raw::RedisModule_GetClientInfoById }.is_none_or(|get| {
        // SAFETY: Without a place for the information, this only looks for the client.
        unsafe { get(std::ptr::null_mut(), client) == raw::REDISMODULE_OK as i32 }
    })
}

/// Run a command in a thread without the server's lock. The client gets the result.
///
/// Check [`can_block`] before, and that `ctx` is the one of the client. The `slot` limits the threads.
pub(super) fn run_in_thread(
    ctx: &Context,
    name: &'static str,
    slot: Slot,
    work: impl FnOnce(&MainThread) -> ValkeyResult + Send + 'static,
) -> ValkeyResult {
    let main = MainThread::block(ctx)?;
    let work = move || {
        main.reply_with(|| {
            // Its place is free before the client can send the next command.
            let _slot = slot;
            work(&main)
        });
    };
    // If there is no thread, this drops the client, which then gets no other reply than this.
    new_thread("rdf-command", work)
        .map_err(|error| ValkeyError::String(format!("{name} error: no thread: {error}")))?;
    Ok(ValkeyValue::NoReply)
}

/// A query that only reads one graph
pub(super) struct GraphQuery {
    pub graph: String,
    pub text: String,
    pub timeout: Option<Duration>,
}

impl GraphQuery {
    const COMMAND: &str = "GRAPH.RO_QUERY";

    fn args(&self, start: Instant) -> Vec<String> {
        // FalkorDB takes a timeout of 0 as none.
        let left = |timeout: Duration| {
            timeout
                .saturating_sub(start.elapsed())
                .max(Duration::from_millis(1))
        };
        graph_query_args(&self.graph, &self.text, self.timeout.map(left))
    }

    /// Start the query in a thread of `FalkorDB`. `done` gets its result in the main thread.
    fn start(
        self,
        ctx: &Context,
        main: Arc<MainThread>,
        done: impl FnOnce(&Context, Arc<MainThread>, Instant, ValkeyResult) + 'static,
    ) {
        let start = Instant::now();
        let changes = partial_changes(&self.graph);
        let args = self.args(start);
        start_call(ctx, Self::COMMAND, &args, move |ctx, result| {
            let must_repeat = match &result {
                Ok(_) => is_replica(ctx) || changes != partial_changes(&self.graph),
                Err(error) => error.to_string().contains(QUEUE_IS_FULL),
            };
            let result = if must_repeat {
                // Nothing can interrupt this, and it needs no place in the queue.
                let repeat = |ctx: &Context| call(ctx, Self::COMMAND, &texts(&self.args(start)));
                main.for_client(repeat)(ctx).unwrap_or_else(Err)
            } else {
                result
            };
            done(ctx, main, start, result);
        });
    }
}

/// The result of a command that the server ran
struct CallResult(ValkeyResult);

// SAFETY: Only a `ValkeyString` in a value cannot move to another thread. The value of a reply is a
// copy of it that never has one.
unsafe impl Send for CallResult {}

impl CallResult {
    /// This takes all of `self`, so that a closure does too.
    fn into_inner(self) -> ValkeyResult {
        self.0
    }
}

type Start = Box<dyn FnOnce(&Context, Running)>;

thread_local! {
    /// The queries that `FalkorDB` runs for `RDF.QUERY`. Only the main thread uses this.
    static RUNNING: Cell<usize> = const { Cell::new(0) };
    /// The queries that wait until `FalkorDB` has a free thread
    static WAITING: RefCell<VecDeque<Start>> = const { RefCell::new(VecDeque::new()) };
    static IS_STARTING: Cell<bool> = const { Cell::new(false) };
}

/// One of the running queries
struct Running;

impl Running {
    fn new() -> Self {
        RUNNING.set(RUNNING.get() + 1);
        Self
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.set(RUNNING.get() - 1);
    }
}

fn start_waiting(ctx: &Context, threads: usize) {
    // A query can fail at once, and so get here again. The first call then starts the next one.
    if IS_STARTING.replace(true) {
        return;
    }
    while RUNNING.get() < threads {
        let Some(start) = WAITING.with_borrow_mut(VecDeque::pop_front) else {
            break;
        };
        start(ctx, Running::new());
    }
    IS_STARTING.set(false);
}

/// Run a query in a thread of `FalkorDB`, while other clients work. `finish` gets the time of its
/// start and its result in a thread without the server's lock. The client gets the result of that.
///
/// The main thread starts the query, as a thread can wait long for the lock of a busy server.
/// Check [`can_run_in_parallel`] before, and that `ctx` is the one of the client.
pub(super) fn run_query(
    ctx: &Context,
    query: GraphQuery,
    finish: impl FnOnce(Instant, ValkeyResult) -> ValkeyResult + Send + 'static,
) -> ValkeyResult {
    start_when_free(ctx, move |ctx, main, pool, running| {
        let threads = pool.threads;
        let done = move |ctx: &Context, main: Arc<MainThread>, start, result| {
            let result = CallResult(result);
            pool.run(Box::new(move || {
                main.reply_with(|| finish(start, result.into_inner()))
            }));
            drop(running);
            start_waiting(ctx, threads);
        };
        let start = |ctx: &Context| query.start(ctx, Arc::clone(&main), done);
        if let Err(error) = main.for_client(start)(ctx) {
            main.client.reply(Err(error));
        }
    })
}

/// Let the client wait, and call `start` in the main thread when `FalkorDB` has a free thread. It must
/// call [`start_waiting`] after the [`Running`] has ended.
fn start_when_free(
    ctx: &Context,
    start: impl FnOnce(&Context, Arc<MainThread>, Rc<Pool>, Running) + 'static,
) -> ValkeyResult {
    let Some(pool) = query_pool(ctx) else {
        return Err(ValkeyError::Str("RDF.QUERY error: no thread"));
    };
    let threads = pool.threads;
    let main = Arc::new(MainThread::block(ctx)?);
    let start = move |ctx: &Context, running: Running| {
        if is_connected(main.id) {
            start(ctx, main, pool, running);
        }
    };
    if RUNNING.get() < threads {
        start(ctx, Running::new());
    } else {
        WAITING.with_borrow_mut(|waiting| waiting.push_back(Box::new(start)));
    }
    Ok(ValkeyValue::NoReply)
}

/// Run a command that needs several queries for its result, while other clients work. `work` runs in a
/// thread of its own, and the client gets its result.
///
/// Check [`can_run_in_parallel`] before, and that `ctx` is the one of the client.
pub(super) fn run_queries(
    ctx: &Context,
    graph: String,
    work: impl FnOnce(GraphReader) -> ValkeyResult + Send + 'static,
) -> ValkeyResult {
    start_when_free(ctx, move |ctx, main, pool, running| {
        let reader = GraphReader {
            place: Place {
                running: Some(running),
                threads: pool.threads,
                ctx: Some(Arc::new(DetachedContext::new(ctx))),
            },
            main: Arc::clone(&main),
            watch: Arc::new(Watch::new(graph.clone())),
            graph,
            is_interrupted: Cell::new(false),
            start: Instant::now(),
            waited: Cell::new(Duration::ZERO),
        };
        let thread = {
            let main = Arc::clone(&main);
            move || main.reply_with(|| work(reader))
        };
        if let Err(error) = new_thread("rdf-queries", thread) {
            let error = format!("RDF.QUERY error: no thread: {error}");
            main.client.reply(Err(ValkeyError::String(error)));
        }
    })
}

/// A context without a client, for work of another thread in the main thread
struct DetachedContext(*mut raw::RedisModuleCtx);

// SAFETY: Only the main thread uses the context.
unsafe impl Send for DetachedContext {}
unsafe impl Sync for DetachedContext {}

impl DetachedContext {
    fn new(ctx: &Context) -> Self {
        Self(unsafe { raw::RedisModule_GetDetachedThreadSafeContext.unwrap()(ctx.ctx) })
    }

    /// Run something soon in the main thread. If that is not possible, `run` is dropped here.
    ///
    /// The last use must be here, so that the main thread also frees the context.
    fn run(self: Arc<Self>, run: impl FnOnce(&Context) + Send + 'static) {
        type Run = Box<dyn FnOnce() + Send>;
        extern "C" fn start(run: *mut std::ffi::c_void) {
            // SAFETY: This is the pointer from below, and the server calls this once.
            let run = unsafe { Box::from_raw(run.cast::<Run>()) };
            // The server stops if a panic leaves this.
            let _ = catch_unwind(AssertUnwindSafe(run));
        }
        let run: Run = Box::new(move || run(&Context::new(self.0)));
        let run = Box::into_raw(Box::new(run));
        let is_added = unsafe { raw::RedisModule_EventLoopAddOneShot }.is_some_and(|add| {
            // SAFETY: Any thread can call this.
            unsafe { add(Some(start), run.cast()) == raw::REDISMODULE_OK as i32 }
        });
        if !is_added {
            // SAFETY: The server did not take it.
            drop(unsafe { Box::from_raw(run) });
        }
    }
}

impl Drop for DetachedContext {
    fn drop(&mut self) {
        unsafe { raw::RedisModule_FreeThreadSafeContext.unwrap()(self.0) };
    }
}

/// The place of a command among the running queries. When it ends, the next query starts.
struct Place {
    running: Option<Running>,
    threads: usize,
    /// This is only empty at the end.
    ctx: Option<Arc<DetachedContext>>,
}

impl Drop for Place {
    fn drop(&mut self) {
        let (running, threads) = (self.running.take(), self.threads);
        if let Some(ctx) = self.ctx.take() {
            ctx.run(move |ctx| {
                drop(running);
                start_waiting(ctx, threads);
            });
        }
    }
}

/// The time that `FalkorDB` needed for a query, from the statistics in its reply
fn execution_time(reply: &ValkeyValue) -> Duration {
    let ValkeyValue::Array(parts) = reply else {
        return Duration::ZERO;
    };
    let Some(ValkeyValue::Array(statistics)) = parts.last() else {
        return Duration::ZERO;
    };
    let millis = statistics.iter().find_map(|line| match line {
        ValkeyValue::SimpleString(line) | ValkeyValue::BulkString(line) => {
            let time = line.strip_prefix("Query internal execution time:")?;
            time.split_whitespace().next()?.parse::<f64>().ok()
        }
        _ => None,
    });
    let time = millis.and_then(|millis| Duration::try_from_secs_f64(millis / 1000.0).ok());
    time.unwrap_or_default()
}

/// Runs queries for a command in threads of `FalkorDB`, while the thread of the command waits
///
/// All of them see the same graph. If it changes, or if other clients keep the main thread busy, the
/// command must start again with [`GraphReader::run_here`].
pub(super) struct GraphReader {
    place: Place,
    main: Arc<MainThread>,
    graph: String,
    watch: Arc<Watch>,
    is_interrupted: Cell<bool>,
    start: Instant,
    /// How long the queries have waited for the main thread, before they started and after they ended
    waited: Cell<Duration>,
}

impl GraphReader {
    /// Call `ask` in the main thread, and wait for what it sends.
    fn ask<R: Send + 'static>(
        &self,
        ask: impl FnOnce(&Context, mpsc::Sender<R>) + Send + 'static,
    ) -> Result<R, ValkeyError> {
        let (sender, receiver) = mpsc::channel();
        let main = Arc::clone(&self.main);
        let ctx = self.place.ctx.clone().ok_or(UNEXPECTED)?;
        ctx.run(move |ctx| {
            // Nobody needs the result if the client has left.
            if is_connected(main.id) {
                // Without a database, this drops the sender.
                let _ = main.for_client(|ctx| ask(ctx, sender))(ctx);
            }
        });
        receiver.recv().map_err(|_| UNEXPECTED)
    }

    /// Whether the command mostly waits, because other clients use the main thread for long commands. With
    /// 1,000 queries, it could wait 1,000 times, and in the main thread only once.
    fn is_held_up(&self) -> bool {
        const MAX_WAIT: Duration = Duration::from_secs(1);

        let waited = self.waited.get();
        waited > MAX_WAIT && waited > self.start.elapsed() / 3
    }

    /// Run a query that only reads. The result is an error if the command must start again.
    pub fn read(&self, query: &str, timeout: Option<Duration>) -> ValkeyResult {
        const INTERRUPTED: ValkeyError = ValkeyError::Str("The query must start again");

        if self.is_interrupted.get() || self.is_held_up() {
            self.is_interrupted.set(true);
            return Err(INTERRUPTED);
        }
        let start = Instant::now();
        let (graph, query) = (self.graph.clone(), query.to_owned());
        let watch = Arc::clone(&self.watch);
        let answer = self.ask(move |ctx, sender| {
            // The main thread can have been busy with another command.
            let left = timeout.map(|timeout| timeout.saturating_sub(start.elapsed()));
            if left.is_some_and(|left| left < Duration::from_millis(1)) {
                let error = ValkeyError::Str("Query timed out");
                let _ = sender.send(Some(CallResult(Err(error))));
                return;
            }
            let args = graph_query_args(&graph, &query, left);
            start_call(ctx, GraphQuery::COMMAND, &args, move |ctx, result| {
                let is_full =
                    matches!(&result, Err(error) if error.to_string().contains(QUEUE_IS_FULL));
                let is_usable = !is_full && !is_replica(ctx) && watch.is_unchanged();
                // The thread waits for this.
                let _ = sender.send(is_usable.then_some(CallResult(result)));
            });
        });
        match answer {
            Ok(Some(result)) => {
                let result = result.into_inner();
                let own_time = result.as_ref().map_or(Duration::ZERO, execution_time);
                // Every query needs a short time to get to another thread and back.
                let waited = start
                    .elapsed()
                    .saturating_sub(own_time + Duration::from_millis(1));
                self.waited.set(self.waited.get() + waited);
                result
            }
            Ok(None) | Err(_) => {
                self.is_interrupted.set(true);
                Err(INTERRUPTED)
            }
        }
    }

    /// Whether the command must start again, because its results are not usable or take too long
    pub fn is_interrupted(&self) -> bool {
        self.is_interrupted.get()
    }

    /// Run something in the main thread, while no other client can work.
    pub fn run_here<R: Send + 'static>(
        &self,
        run: impl FnOnce(&Context) -> R + Send + 'static,
    ) -> Result<R, ValkeyError> {
        self.ask(|ctx, sender| {
            // The thread waits for this.
            let _ = sender.send(run(ctx));
        })
    }
}

type Work = Box<dyn FnOnce() + Send>;

/// The threads that finish queries
struct Pool {
    queue: mpsc::Sender<Work>,
    threads: usize,
    /// The results that are not finished yet
    results: Arc<AtomicUsize>,
    handles: Vec<JoinHandle<()>>,
}

thread_local! {
    /// Only the main thread uses this.
    static POOL: RefCell<Option<Rc<Pool>>> = const { RefCell::new(None) };
}

/// The pool, which the first query starts, or nothing if there is no thread
fn query_pool(ctx: &Context) -> Option<Rc<Pool>> {
    if let Some(pool) = POOL.with_borrow(Clone::clone) {
        return Some(pool);
    }
    let pool = Rc::new(Pool::start(query_threads(ctx))?);
    POOL.set(Some(Rc::clone(&pool)));
    Some(pool)
}

/// End the threads for queries, before the server removes the code of the module from its memory. It
/// does not do so while a client waits for a query.
pub fn stop_query_threads() {
    let Some(pool) = POOL.take().and_then(Rc::into_inner) else {
        return;
    };
    // Without a sender, a thread ends.
    drop(pool.queue);
    for handle in pool.handles {
        let _ = handle.join();
    }
}

/// As many threads as `FalkorDB` has for queries. More queries would wait in its queue, which can
/// be full, and the time there counts for their timeout.
fn query_threads(ctx: &Context) -> usize {
    let threads = falkordb_setting(ctx, "THREAD_COUNT").and_then(|n| usize::try_from(n).ok());
    threads
        .unwrap_or(DEFAULT_QUERY_THREADS)
        .clamp(1, MAX_QUERY_THREADS)
}

impl Pool {
    fn start(count: usize) -> Option<Self> {
        let (queue, receiver) = mpsc::channel::<Work>();
        let receiver = Arc::new(Mutex::new(receiver));
        let results = Arc::new(AtomicUsize::new(0));
        let threads = (0..count).map(|_| {
            let (receiver, results) = (Arc::clone(&receiver), Arc::clone(&results));
            new_thread("rdf-query", move || loop {
                // The lock ends before the work starts.
                let work = receiver.lock().map(|receiver| receiver.recv());
                let Ok(Ok(work)) = work else { return };
                work();
                results.fetch_sub(1, Ordering::Relaxed);
            })
        });
        let handles: Vec<_> = threads.filter_map(Result::ok).collect();
        let threads = handles.len();
        (threads > 0).then_some(Self {
            queue,
            threads,
            results,
            handles,
        })
    }

    /// Finish a result. If many wait, the main thread does it, and starts no other query meanwhile.
    fn run(&self, work: Work) {
        if self.results.load(Ordering::Relaxed) >= 2 * self.threads {
            return work();
        }
        self.results.fetch_add(1, Ordering::Relaxed);
        if let Err(mpsc::SendError(work)) = self.queue.send(work) {
            work();
        }
    }
}

fn new_thread(name: &str, work: impl FnOnce() + Send + 'static) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name(name.into()).spawn(work)
}

/// Run `prepare`, which can contact other servers, in a thread without the server's lock, then `run`
/// with the lock, and then `finish` without the lock. The client gets the result.
///
/// For the user in `run`, see [`MainThread::run`].
pub(super) fn run_in_background<P: 'static, R: 'static>(
    ctx: &Context,
    task: &Task,
    prepare: impl FnOnce() -> Result<P, ValkeyError> + Send + 'static,
    run: impl FnOnce(&Context, P) -> R + Send + 'static,
    finish: impl FnOnce(R) -> ValkeyResult + Send + 'static,
) -> ValkeyResult {
    let writes = task.writes;
    run_remote(ctx, task, move |main| {
        let prepared = prepare()?;
        let run = move |ctx: &Context| run(ctx, prepared);
        finish(if writes {
            main.run(run)?
        } else {
            main.read(run)?
        })
    })
}

/// Run a command that contacts other servers in a thread.
pub(super) fn run_remote(
    ctx: &Context,
    task: &Task,
    work: impl FnOnce(&MainThread) -> ValkeyResult + Send + 'static,
) -> ValkeyResult {
    let name = task.name;
    if !can_block(ctx) {
        return Err(ValkeyError::String(format!(
            "Translation error: {name} is not supported in transactions and scripts"
        )));
    }
    let slot = Slot::for_task().ok_or_else(|| too_many_tasks(name))?;
    run_in_thread(ctx, name, slot, work)
}

fn too_many_tasks(name: &str) -> ValkeyError {
    ValkeyError::String(format!(
        "{name} error: too many commands that contact other servers are running"
    ))
}

/// Contact other servers in a command that already has a thread.
pub(super) fn with_slot<R>(task: &Task, run: impl FnOnce() -> R) -> Result<R, ValkeyError> {
    let _slot = Slot::for_task().ok_or_else(|| too_many_tasks(task.name))?;
    Ok(run())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_checks_share_their_bytes() {
        assert!(Slot::for_check(MAX_CHECKED_BYTES + 1).is_none());
        let all = Slot::for_check(MAX_CHECKED_BYTES).unwrap();
        assert!(Slot::for_check(1).is_none());
        drop(all);
        let half = Slot::for_check(MAX_CHECKED_BYTES / 2).unwrap();
        assert!(Slot::for_check(MAX_CHECKED_BYTES / 2 + 1).is_none());
        let small: Vec<_> = (0..20).filter_map(|_| Slot::for_check(1)).collect();
        assert_eq!(small.len(), 8);
        drop((half, small));
        assert!(Slot::for_check(MAX_CHECKED_BYTES).is_some());
    }

    #[test]
    fn test_only_exact_endpoints_are_allowed() {
        let allowed = " http://e.org/sparql\nHTTPS://e.org/a?b=c  file:///etc/passwd ";
        for iri in ["http://e.org/sparql", "HTTPS://e.org/a?b=c"] {
            assert!(is_allowed(allowed, iri), "{iri}");
        }
        for iri in [
            "http://e.org/sparql/",
            "http://e.org/sparql?query=x",
            "http://e.org/",
            "https://e.org/sparql",
            "http://e.org@evil.org/sparql",
            "file:///etc/passwd",
            "",
        ] {
            assert!(!is_allowed(allowed, iri), "{iri}");
        }
        assert!(!is_allowed("", "http://e.org/sparql"));
    }

    #[test]
    fn test_the_number_of_tasks_is_limited() {
        for (take, max) in [
            (Slot::for_task as fn() -> Option<Slot>, MAX_TASKS),
            (Slot::for_import, MAX_IMPORTS),
        ] {
            let slots: Vec<_> = std::iter::from_fn(take).collect();
            assert_eq!(slots.len(), max);
            drop(slots);
            assert!(take().is_some());
        }
    }
}
