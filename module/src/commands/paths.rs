//! Resolves paths with memory of the module only.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Like [`Path::canonicalize`], which must not run in a server.
///
/// The standard library lets `realpath` allocate the result, and frees it. A server loads modules
/// with `RTLD_DEEPBIND`, so their `free` is that of libc. `malloc` inside of libc is that of the
/// server, which can come from another library, such as `libjemalloc.so`. The server then aborts.
pub(super) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut resolved = [0; libc::PATH_MAX as usize];
    // SAFETY: `path` ends with a NUL, and the buffer has the size that `realpath` requires.
    let result = unsafe { libc::realpath(path.as_ptr(), resolved.as_mut_ptr()) };
    if result.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `realpath` succeeded, so it wrote a string with a NUL to the buffer.
    let resolved = unsafe { CStr::from_ptr(resolved.as_ptr()) };
    Ok(OsStr::from_bytes(resolved.to_bytes()).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    #[expect(clippy::disallowed_methods, reason = "no server runs here")]
    fn paths_are_resolved_like_in_the_standard_library() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("é.nt");
        std::fs::write(&file, "").unwrap();
        let link = directory.path().join("link");
        symlink(&file, &link).unwrap();
        for path in [
            &file,
            &link,
            &directory.path().join("./../"),
            Path::new("."),
        ] {
            assert_eq!(canonicalize(path).unwrap(), path.canonicalize().unwrap());
        }
        for path in [&*directory.path().join("missing"), Path::new("")] {
            let error = canonicalize(path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound, "{path:?}");
        }
        let nul = canonicalize(Path::new("a\0b")).unwrap_err();
        assert_eq!(nul.kind(), io::ErrorKind::InvalidInput);
    }
}
