//! Blank Node implementation
//!
//! Blank nodes are anonymous resources in RDF graphs.

use std::borrow::Cow;
use std::fmt::{self, Write};
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// Global counter for generating unique blank node IDs
static GLOBAL_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A label that no other call returns, also after a restart. Labels are stored in graphs, so a
/// counter alone would repeat the labels of earlier processes.
fn unique_label() -> String {
    static PROCESS: OnceLock<[u64; 2]> = OnceLock::new();
    // The keys of a hasher are random.
    let [high, low] =
        PROCESS.get_or_init(|| [0, 1].map(|half: u64| RandomState::new().hash_one(half)));
    let id = GLOBAL_COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("g{high:016x}{low:016x}_{id}")
}

/// A blank node (anonymous resource)
///
/// Blank nodes are identified by a label that is unique within a scope.
/// They don't have a global identity like IRIs do.
#[derive(Debug, Clone, Eq)]
pub struct BlankNode {
    /// The blank node label (without the "_:" prefix)
    label: String,
}

impl BlankNode {
    /// Create a blank node with a specific label
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
        }
    }

    /// Generate a new unique blank node
    pub fn generate() -> Self {
        Self {
            label: unique_label(),
        }
    }

    /// Get the blank node label (without "_:" prefix)
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The label for N-Triples, N-Quads and Turtle. RDF/XML allows others, such as `b.`, and Cypher
    /// can store any text, which could end the statement and add more. These are written as
    /// digits, which keep different labels apart.
    #[must_use]
    pub fn escaped_label(&self) -> Cow<'_, str> {
        const ESCAPED: &str = "escaped-";
        if !self.label.starts_with(ESCAPED) && oxrdf::BlankNodeRef::new(&self.label).is_ok() {
            return Cow::Borrowed(&self.label);
        }
        let mut label = ESCAPED.to_owned();
        for byte in self.label.bytes() {
            write!(label, "{byte:02x}").expect("writing to a String cannot fail");
        }
        Cow::Owned(label)
    }
}

impl PartialEq for BlankNode {
    fn eq(&self, other: &Self) -> bool {
        self.label == other.label
    }
}

impl Hash for BlankNode {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.label.hash(state);
    }
}

impl fmt::Display for BlankNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "_:{}", self.label)
    }
}

/// A scoped blank node generator
///
/// Generates blank nodes that are unique within a specific scope (e.g., a document).
/// This ensures that blank node labels from different documents don't collide.
#[derive(Debug)]
pub struct BlankNodeScope {
    /// Prefix for this scope
    prefix: String,
    /// Counter for this scope
    counter: AtomicU64,
}

impl BlankNodeScope {
    /// Create a new blank node scope with a prefix
    pub fn new(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            counter: AtomicU64::new(0),
        }
    }

    /// Create a scope with a generated unique prefix
    pub fn generate() -> Self {
        Self::new(unique_label())
    }

    /// Generate a new blank node within this scope
    pub fn next(&self) -> BlankNode {
        let id = self.counter.fetch_add(1, Ordering::SeqCst);
        BlankNode::new(format!("{}_{}", self.prefix, id))
    }

    /// Map an external blank node label to a scoped blank node
    ///
    /// This is useful when parsing RDF documents to ensure blank nodes
    /// from different documents don't collide.
    pub fn map(&self, external_label: &str) -> BlankNode {
        BlankNode::new(format!("{}_{}", self.prefix, external_label))
    }
}

impl Default for BlankNodeScope {
    fn default() -> Self {
        Self::generate()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn test_blank_node_creation() {
        let bn = BlankNode::new("node1");
        assert_eq!(bn.label(), "node1");
        assert_eq!(format!("{}", bn), "_:node1");
    }

    #[test]
    fn test_blank_node_generate() {
        let bn1 = BlankNode::generate();
        let bn2 = BlankNode::generate();
        assert_ne!(bn1.label(), bn2.label());
    }

    #[test]
    fn test_blank_node_equality() {
        let bn1 = BlankNode::new("same");
        let bn2 = BlankNode::new("same");
        let bn3 = BlankNode::new("different");

        assert_eq!(bn1, bn2);
        assert_ne!(bn1, bn3);
    }

    /// Run this test in new processes, which stand for a restarted server.
    #[test]
    fn test_labels_differ_between_processes() {
        const CHILD: &str = "BLANK_NODE_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            println!("label={}", BlankNodeScope::generate().map("n"));
            return;
        }
        let label = || {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture"])
                .arg("rdf::blank_node::tests::test_labels_differ_between_processes")
                .env(CHILD, "1")
                .output()
                .unwrap();
            let output = String::from_utf8(output.stdout).unwrap();
            let (_, label) = output.split_once("label=").expect(&output);
            label.lines().next().unwrap().to_owned()
        };
        let (first, second) = (label(), label());
        assert!(first.starts_with("_:g") && first.ends_with("_n"), "{first}");
        assert_ne!(first, second);
    }

    #[test]
    fn test_blank_node_scope() {
        let scope = BlankNodeScope::new("doc1");
        let bn1 = scope.next();
        let bn2 = scope.next();

        assert!(bn1.label().starts_with("doc1_"));
        assert!(bn2.label().starts_with("doc1_"));
        assert_ne!(bn1.label(), bn2.label());
    }

    #[test]
    fn test_blank_node_scope_map() {
        let scope = BlankNodeScope::new("doc1");
        let mapped = scope.map("external");

        assert_eq!(mapped.label(), "doc1_external");
    }

    #[test]
    fn test_scopes_dont_collide() {
        let scope1 = BlankNodeScope::new("a");
        let scope2 = BlankNodeScope::new("b");

        let bn1 = scope1.next();
        let bn2 = scope2.next();

        assert_ne!(bn1.label(), bn2.label());
    }
}
