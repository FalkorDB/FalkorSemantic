//! Queries with `SERVICE` clauses, and the thread for commands that need another server
//!
//! A background thread contacts the other server, so only the client that sent the command waits.
//! The server only contacts the endpoints that the operator allows.

use std::io::Read;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use falkorsemantic_parser::sparql::{ServiceCall, ServiceResults, MAX_SERVICE_CELLS};
use valkey_module::{
    raw, BlockedClient, Context, ContextFlags, ThreadSafeContext, ValkeyError, ValkeyResult,
    ValkeyValue, MODULE_CONTEXT,
};

use super::utils::{as_client_user, falkordb_setting, partial_changes, single_command, start_call};

/// The environment variable with the IRIs of the allowed endpoints, separated by white space
const ENDPOINTS_ENV: &str = "RDF_SERVICE_ENDPOINTS";

/// Maximum number of commands at the same time that contact other servers. Each has a thread.
const MAX_TASKS: usize = 16;

/// The threads for queries if `FalkorDB` does not tell how many it has
const DEFAULT_QUERY_THREADS: usize = 4;

/// Most threads for queries
const MAX_QUERY_THREADS: usize = 64;

/// The stack of a thread. Translating a deep query needs almost all of the 8 MiB of the main thread.
const STACK_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of imports with a thread at the same time. Each can have a whole file in memory.
const MAX_IMPORTS: usize = 4;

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

/// A place among the running commands of one kind
pub(super) struct Slot(&'static AtomicUsize);

impl Slot {
    fn for_task() -> Option<Self> {
        Self::take(&TASKS, MAX_TASKS)
    }

    /// Without a place, an import must run in the main thread.
    pub fn for_import() -> Option<Self> {
        Self::take(&IMPORTS, MAX_IMPORTS)
    }

    fn take(running: &'static AtomicUsize, max: usize) -> Option<Self> {
        // This is dropped, and so gives its place back, if there are too many.
        let slot = Self(running);
        (running.fetch_add(1, Ordering::Relaxed) < max).then_some(slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Whether the server may contact the endpoint of a call.
pub(super) fn check_endpoint(call: &ServiceCall) -> Result<(), String> {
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

/// Ask the endpoint of each call, one after the other.
pub(super) fn ask_all(
    calls: &[ServiceCall],
    deadline: Option<Instant>,
) -> Result<Vec<ServiceResults>, ValkeyError> {
    let agent = agent();
    let mut free_bytes = MAX_ANSWER_BYTES;
    let mut free_cells = MAX_SERVICE_CELLS;
    calls
        .iter()
        .map(|call| {
            let endpoint = &call.endpoint;
            let results = check_endpoint(call)
                .map_err(Failure::Other)
                .and_then(|()| ask(&agent, call, deadline, &mut free_bytes))
                .and_then(|answer| {
                    call.read_results(&answer, &mut free_cells)
                        .map_err(Failure::Other)
                });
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
        })
        .collect()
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
    user: Vec<u8>,
    database: i32,
}

impl MainThread {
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

    /// Run a query of `graph` that only reads in a thread of `FalkorDB`, while other clients work.
    ///
    /// Returns nothing if it could have seen a part of the changes of another command.
    pub fn read_in_parallel(
        &self,
        graph: &str,
        command: &str,
        args: &[&str],
    ) -> Result<Option<ValkeyValue>, ValkeyError> {
        let (sender, receiver) = mpsc::channel();
        let key = graph.to_owned();
        let changes = {
            // Only a context of the module can start such a call.
            let ctx = MODULE_CONTEXT.lock();
            let start = |ctx: &Context| {
                let changes = partial_changes(graph);
                start_call(ctx, command, args, move |result| {
                    // The thread waits for this.
                    let _ = sender.send((result, partial_changes(&key)));
                })?;
                Ok::<_, ValkeyError>(changes)
            };
            self.for_client(start)(&ctx)??
        };
        let (result, changes_after) = receiver.recv().map_err(|_| UNEXPECTED)?;
        Ok((changes == changes_after).then_some(result?))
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
    can_block(ctx) && unsafe { raw::RedisModule_CallReplyPromiseSetUnblockHandler }.is_some()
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
    let work = without_lock(ctx, move |main| {
        let _slot = slot;
        work(main)
    })?;
    // If there is no thread, this drops the client, which then gets no other reply than this.
    new_thread("rdf-command", work)
        .map_err(|error| ValkeyError::String(format!("{name} error: no thread: {error}")))?;
    Ok(ValkeyValue::NoReply)
}

/// Run a query in one of the threads for queries. The client gets the result.
///
/// Check [`can_run_in_parallel`] before, and that `ctx` is the one of the client.
pub(super) fn run_query(
    ctx: &Context,
    work: impl FnOnce(&MainThread) -> ValkeyResult + Send + 'static,
) -> ValkeyResult {
    let Some(queue) = QUERIES.get_or_init(|| start_query_threads(query_threads(ctx))) else {
        return Err(ValkeyError::Str("RDF.QUERY error: no thread"));
    };
    queue
        .send(Box::new(without_lock(ctx, work)?))
        .map_err(|_| UNEXPECTED)?;
    Ok(ValkeyValue::NoReply)
}

type Work = Box<dyn FnOnce() + Send>;

/// The queue of the threads for queries, or nothing if there is no thread
static QUERIES: OnceLock<Option<mpsc::Sender<Work>>> = OnceLock::new();

/// As many threads as `FalkorDB` has for queries. More queries would wait in its queue, which can
/// be full, and the time there counts for their timeout. They wait for one of our threads instead.
fn query_threads(ctx: &Context) -> usize {
    let threads = falkordb_setting(ctx, "THREAD_COUNT").and_then(|n| usize::try_from(n).ok());
    threads
        .unwrap_or(DEFAULT_QUERY_THREADS)
        .clamp(1, MAX_QUERY_THREADS)
}

fn start_query_threads(count: usize) -> Option<mpsc::Sender<Work>> {
    let (sender, receiver) = mpsc::channel::<Work>();
    let receiver = Arc::new(Mutex::new(receiver));
    let threads = (0..count).map(|_| {
        let receiver = Arc::clone(&receiver);
        new_thread("rdf-query", move || loop {
            // The lock ends before the work starts.
            let work = receiver.lock().map(|receiver| receiver.recv());
            let Ok(Ok(work)) = work else { return };
            work();
        })
    });
    let started = threads.filter(Result::is_ok).count();
    (started > 0).then_some(sender)
}

fn new_thread(name: &str, work: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(STACK_BYTES)
        .spawn(work)
        .map(drop)
}

/// Block the client, and return the work that another thread must do. It gives the client the
/// result.
fn without_lock(
    ctx: &Context,
    work: impl FnOnce(&MainThread) -> ValkeyResult + Send + 'static,
) -> Result<impl FnOnce() + Send + 'static, ValkeyError> {
    let user = ctx.get_current_user();
    if user.inner.is_null() {
        return Err(ValkeyError::Str("NOPERM No Valkey user for the command"));
    }
    let main = MainThread {
        user: user.as_slice().to_vec(),
        database: unsafe { raw::RedisModule_GetSelectedDb.unwrap()(ctx.ctx) },
        client: ThreadSafeContext::with_blocked_client(ctx.block_client()),
    };
    Ok(move || {
        // Without a reply, the client would wait forever.
        let result = catch_unwind(AssertUnwindSafe(|| work(&main))).unwrap_or(Err(UNEXPECTED));
        main.client.reply(result);
    })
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
