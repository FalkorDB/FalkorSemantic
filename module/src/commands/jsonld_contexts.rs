//! JSON-LD contexts that documents refer to by IRI
//!
//! The operator can put copies into a directory, with an `index.json` that maps each IRI to a file
//! name. The server fetches other contexts only if the operator allows their IRI.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use falkorsemantic_parser::formats::ContextDocument;

use super::paths::canonicalize;
use super::remote::{Allowed, Downloads, Purpose, DOCUMENTS_ENV};

/// The environment variable with the directory
const DIRECTORY_ENV: &str = "RDF_JSONLD_CONTEXT_DIR";

/// The environment variable with the time in seconds to keep a context that was fetched
const TTL_ENV: &str = "RDF_JSONLD_CONTEXT_TTL";

const DEFAULT_TTL: Duration = Duration::from_secs(60 * 60);

/// Maximum size of all contexts that are kept
const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// The time to fetch all contexts of a command that has no option for this
pub(super) const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

type Index = Result<(PathBuf, HashMap<String, String>), String>;

/// Finds the contexts for the documents of one command.
pub(super) struct Contexts<'a> {
    directory: Option<OsString>,
    /// The index is read once, when the first context is needed.
    index: OnceCell<Index>,
    allowed: Allowed,
    /// Only a thread without the server's lock can fetch.
    downloads: Option<&'a RefCell<Downloads>>,
    needs_download: Cell<bool>,
    /// Whether no context is loaded, also not from the directory or the cache
    is_empty: bool,
}

impl Contexts<'static> {
    /// No contexts. If a document needs one, [`Self::needs_download`] is true.
    pub fn none() -> Self {
        Self {
            is_empty: true,
            ..Self::new(None)
        }
    }

    /// The contexts that are available without a download
    pub fn available() -> Self {
        Self::new(None)
    }
}

impl<'a> Contexts<'a> {
    /// All contexts. Must be used without the server's lock.
    pub fn with_downloads(downloads: &'a RefCell<Downloads>) -> Self {
        Self::new(Some(downloads))
    }

    fn new(downloads: Option<&'a RefCell<Downloads>>) -> Self {
        Self {
            directory: std::env::var_os(DIRECTORY_ENV),
            index: OnceCell::new(),
            allowed: Allowed::from_env(),
            downloads,
            needs_download: Cell::new(false),
            is_empty: false,
        }
    }

    /// Whether a context was not returned that the server may fetch
    pub fn needs_download(&self) -> bool {
        self.needs_download.get()
    }

    /// Returns the JSON document for the IRI of a context.
    pub fn load(&self, iri: &str) -> Result<ContextDocument, String> {
        if self.is_empty {
            self.needs_download.set(true);
            return Err("it is not loaded".into());
        }
        let index = self
            .index
            .get_or_init(|| read_index(self.directory.clone()))
            .as_ref();
        let missing = match index {
            Ok((directory, index)) => match index.get(iri) {
                Some(name) => return read_file(directory, name).map(Into::into),
                None => format!("index.json in {DIRECTORY_ENV} has no entry for it"),
            },
            Err(error) => error.clone(),
        };
        if !self.allowed.has(iri) {
            return Err(format!("{missing}, and {DOCUMENTS_ENV} does not have it"));
        }
        if let Some(context) = cache().get(iri) {
            return Ok(context);
        }
        let Some(downloads) = self.downloads else {
            self.needs_download.set(true);
            return Err("it must be fetched".into());
        };
        let document = downloads.borrow_mut().get(iri, Purpose::Context)?;
        let context = ContextDocument {
            iri: Some(document.iri),
            text: document.text,
        };
        // Otherwise, the next command asks again, in case that the server is repaired.
        if has_context(&context.text) {
            cache().add(iri, &context, ttl());
        }
        Ok(context)
    }
}

fn has_context(json: &str) -> bool {
    serde_json::from_str::<HashMap<String, serde::de::IgnoredAny>>(json)
        .is_ok_and(|object| object.contains_key("@context"))
}

/// The contexts that were fetched
#[derive(Default)]
struct Cache {
    contexts: HashMap<String, (Instant, ContextDocument)>,
    bytes: usize,
}

fn cache() -> std::sync::MutexGuard<'static, Cache> {
    static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);
    CACHE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn ttl() -> Duration {
    let seconds = std::env::var(TTL_ENV).ok();
    seconds
        .and_then(|seconds| seconds.trim().parse().ok())
        .map_or(DEFAULT_TTL, Duration::from_secs)
}

impl Cache {
    fn get(&self, iri: &str) -> Option<ContextDocument> {
        let (end, context) = self.contexts.get(iri)?;
        (Instant::now() < *end).then(|| context.clone())
    }

    fn add(&mut self, iri: &str, context: &ContextDocument, ttl: Duration) {
        self.remove(iri);
        let bytes = size(iri, context);
        let Some(end) = Instant::now().checked_add(ttl) else {
            return;
        };
        if bytes > MAX_CACHE_BYTES {
            return;
        }
        while self.bytes + bytes > MAX_CACHE_BYTES {
            let first = self.contexts.iter().min_by_key(|(_, (end, _))| *end);
            let Some(first) = first.map(|(iri, _)| iri.clone()) else {
                break;
            };
            self.remove(&first);
        }
        self.bytes += bytes;
        self.contexts.insert(iri.into(), (end, context.clone()));
    }

    fn remove(&mut self, iri: &str) {
        if let Some((_, context)) = self.contexts.remove(iri) {
            self.bytes -= size(iri, &context);
        }
    }
}

fn size(iri: &str, context: &ContextDocument) -> usize {
    iri.len() + context.iri.as_ref().map_or(0, String::len) + context.text.len()
}

fn read_file(directory: &Path, name: &str) -> Result<String, String> {
    let path =
        canonicalize(&directory.join(name)).map_err(|error| unavailable("its file", &error))?;
    if !path.starts_with(directory) || !path.is_file() {
        return Err(unavailable("its file", &"not a file in the directory"));
    }
    std::fs::read_to_string(path).map_err(|error| unavailable("its file", &error))
}

fn unavailable(what: &str, error: &dyn std::fmt::Display) -> String {
    // The client gets no path of the server.
    log::error!("{DIRECTORY_ENV}: {what}: {error}");
    format!("{what} in {DIRECTORY_ENV} cannot be read")
}

fn read_index(directory: Option<OsString>) -> Index {
    let directory = directory
        .filter(|directory| !directory.is_empty())
        .ok_or_else(|| format!("{DIRECTORY_ENV} is not configured"))?;
    let directory = canonicalize(Path::new(&directory))
        .map_err(|error| unavailable("the directory", &error))?;
    let index = std::fs::read_to_string(directory.join("index.json"))
        .map_err(|error| unavailable("index.json", &error))?;
    let index = serde_json::from_str(&index).map_err(|error| unavailable("index.json", &error))?;
    Ok((directory, index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_files_of_the_index_are_read() {
        let root = std::env::temp_dir().join(format!("jsonld-contexts-{}", std::process::id()));
        let directory = root.join("contexts");
        std::fs::create_dir_all(directory.join("sub")).unwrap();
        std::fs::write(root.join("secret"), "secret").unwrap();
        std::fs::write(directory.join("a.json"), "a").unwrap();
        std::fs::write(directory.join("sub/b.json"), "b").unwrap();
        std::fs::write(
            directory.join("index.json"),
            r#"{"http://e.org/a": "a.json", "http://e.org/b": "sub/b.json",
                "http://e.org/up": "../secret", "http://e.org/sub": "sub",
                "http://e.org/none": "none.json", "http://e.org/root": "/etc/hostname"}"#,
        )
        .unwrap();
        let load_from = |directory: Option<OsString>, iri: &str| {
            let contexts = Contexts {
                directory,
                ..Contexts::available()
            };
            contexts.load(iri).map(|context| context.text)
        };
        let load = |iri: &str| load_from(Some(directory.clone().into()), iri);

        assert_eq!(load("http://e.org/a").unwrap(), "a");
        assert_eq!(load("http://e.org/b").unwrap(), "b");
        for iri in ["up", "sub", "none", "root"] {
            let error = load(&format!("http://e.org/{iri}")).unwrap_err();
            assert!(error.contains("its file"), "{error}");
        }
        assert!(load("http://e.org/A").unwrap_err().contains("no entry"));
        std::fs::write(directory.join("index.json"), "[]").unwrap();
        assert!(load("http://e.org/a").unwrap_err().contains("index.json"));
        std::fs::remove_dir_all(&root).unwrap();

        assert!(load("http://e.org/a").unwrap_err().contains("directory"));
        for directory in [None, Some(OsString::new())] {
            let error = load_from(directory, "http://e.org/a").unwrap_err();
            assert!(error.contains("not configured"), "{error}");
        }
    }

    #[test]
    fn test_the_cache_is_limited() {
        let mut cache = Cache::default();
        let hour = Duration::from_secs(3_600);
        let text = |text: &str| ContextDocument::from(text.to_owned());
        cache.add("a", &text("1"), hour);
        cache.add("a", &text("2"), hour);
        assert_eq!(cache.get("a"), Some(text("2")));
        assert_eq!(cache.bytes, 2);
        cache.add("b", &text("1"), Duration::ZERO);
        assert_eq!(cache.get("b"), None);

        cache.add("large", &text(&"x".repeat(MAX_CACHE_BYTES)), hour);
        assert_eq!(cache.get("large"), None);
        assert!(cache.get("a").is_some());
        // The one that ends first makes place, and only this one.
        cache.add("fill", &text(&"x".repeat(MAX_CACHE_BYTES - 6)), 2 * hour);
        assert!(cache.get("a").is_some() && cache.get("fill").is_some());
        assert!(!cache.contexts.contains_key("b"));
        cache.add("c", &text(""), hour);
        assert!(cache.get("a").is_none() && cache.get("fill").is_some());
        let bytes = cache
            .contexts
            .iter()
            .map(|(iri, (_, context))| size(iri, context));
        assert_eq!(cache.bytes, bytes.sum::<usize>());
    }

    #[test]
    fn test_only_documents_with_a_context_are_kept() {
        assert!(has_context(r#" {"x": [1], "@context": {}} "#));
        for json in [
            "{}",
            "",
            "[]",
            r#"{"@context": {}"#,
            r#"[{"@context": {}}]"#,
        ] {
            assert!(!has_context(json), "{json}");
        }
    }
}
