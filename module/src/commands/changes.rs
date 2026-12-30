//! Whether a graph has changed between the queries of one command
//!
//! The server counts all changes of its data, but not for each key. So this also counts the changes that RDF
//! commands make, and those of them that belong to a graph. While nothing else writes to the server, only
//! changes of the same graph matter.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};

use valkey_module::ServerInfo;

/// For each graph, the changes by RDF commands while there was a [`Watch`]. Graphs can share a number.
static GRAPH_CHANGES: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];

/// How much RDF commands raised the number of the server while there was a [`Watch`]
static RDF_CHANGES: AtomicI64 = AtomicI64::new(0);

static WATCHES: AtomicUsize = AtomicUsize::new(0);

fn changes_of(graph: &str) -> &'static AtomicU64 {
    let mut hasher = DefaultHasher::new();
    graph.hash(&mut hasher);
    &GRAPH_CHANGES[hasher.finish() as usize % GRAPH_CHANGES.len()]
}

/// How often the server started to save its data, and whether it is doing that in the background. The
/// number of changes becomes smaller when a save ends, so it only means something if this stays the same.
type Saves = (i64, i64);

/// The changes since the last save
fn server_changes() -> Option<(i64, Saves)> {
    let info = ServerInfo::new("persistence");
    let number = |field| info.field_signed(field);
    let saves = (number("rdb_saves")?, number("rdb_bgsave_in_progress")?);
    Some((number("rdb_changes_since_last_save")?, saves))
}

/// The changes that no RDF command made
fn other_changes() -> Option<(i64, Saves)> {
    server_changes().map(|(changes, saves)| (changes - RDF_CHANGES.load(Ordering::Relaxed), saves))
}

/// Tells whether a graph has changed. Use it in the main thread. Only its end can be in another one.
pub(super) struct Watch {
    graph: String,
    changes: u64,
    others: Option<(i64, Saves)>,
}

impl Watch {
    pub fn new(graph: String) -> Self {
        WATCHES.fetch_add(1, Ordering::Relaxed);
        Self {
            changes: changes_of(&graph).load(Ordering::Relaxed),
            others: other_changes(),
            graph,
        }
    }

    /// Whether the graph is certainly the same as at the start
    pub fn is_unchanged(&self) -> bool {
        self.changes == changes_of(&self.graph).load(Ordering::Relaxed)
            && self.others.is_some()
            && self.others == other_changes()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        WATCHES.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Run a command that writes, and count its changes.
pub(super) fn count<R>(command: &str, args: &[&str], run: impl FnOnce() -> R) -> R {
    if WATCHES.load(Ordering::Relaxed) == 0 {
        return run();
    }
    let before = server_changes();
    let result = run();
    // The second argument of a query is its text. Other commands can have several keys.
    let keys = match command {
        "GRAPH.QUERY" => 1,
        _ => args.len(),
    };
    for key in args.iter().take(keys) {
        changes_of(key).fetch_add(1, Ordering::Relaxed);
    }
    if let (Some((before, saves)), Some((after, saves_after))) = (before, server_changes()) {
        if saves == saves_after {
            RDF_CHANGES.fetch_add(after - before, Ordering::Relaxed);
        }
    }
    result
}
