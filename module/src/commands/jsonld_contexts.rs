//! JSON-LD contexts that documents refer to by IRI
//!
//! The server never fetches a context. The operator puts copies into a directory, with an
//! `index.json` that maps each IRI to a file name.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The environment variable with the directory
const DIRECTORY_ENV: &str = "RDF_JSONLD_CONTEXT_DIR";

/// Returns the JSON document for the IRI of a context, from the configured directory. The index is
/// read once, when the first context is needed.
pub(super) fn context_loader() -> impl Fn(&str) -> Result<String, String> {
    loader_from(std::env::var_os(DIRECTORY_ENV))
}

fn loader_from(directory: Option<OsString>) -> impl Fn(&str) -> Result<String, String> {
    let index = OnceCell::new();
    move |iri| {
        let index = index.get_or_init(|| read_index(directory.clone()));
        let (directory, index) = index.as_ref().map_err(String::clone)?;
        let name = index
            .get(iri)
            .ok_or_else(|| format!("index.json in {DIRECTORY_ENV} has no entry for it"))?;
        let path = directory
            .join(name)
            .canonicalize()
            .map_err(|error| unavailable("its file", &error))?;
        if !path.starts_with(directory) || !path.is_file() {
            return Err(unavailable("its file", &"not a file in the directory"));
        }
        std::fs::read_to_string(path).map_err(|error| unavailable("its file", &error))
    }
}

fn unavailable(what: &str, error: &dyn std::fmt::Display) -> String {
    // The client gets no path of the server.
    log::error!("{DIRECTORY_ENV}: {what}: {error}");
    format!("{what} in {DIRECTORY_ENV} cannot be read")
}

fn read_index(directory: Option<OsString>) -> Result<(PathBuf, HashMap<String, String>), String> {
    let directory = directory
        .filter(|directory| !directory.is_empty())
        .ok_or_else(|| {
            format!("the server does not fetch contexts and {DIRECTORY_ENV} is not configured")
        })?;
    let directory = Path::new(&directory)
        .canonicalize()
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
        let load = |iri: &str| loader_from(Some(directory.clone().into()))(iri);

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
            let error = loader_from(directory)("http://e.org/a").unwrap_err();
            assert!(error.contains("not configured"), "{error}");
        }
    }
}
