//! Bounded, path-sanitized file reading for the `read()` template function.
//!
//! The `read()` template function is registered only in the config-load-time
//! minijinja environment (see `crate::render::build_load_environment`), where
//! templates reference secrets files by path. [`read_file_bounded`] applies
//! the guards that make that safe enough for its purpose: `..`-component
//! rejection, a regular-file check, and a pre-allocation size cap.

use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};

/// Generous cap for secrets/config files, in bytes. Checked from file
/// metadata before allocation and enforced with `Take` during the read.
pub(crate) const MAX_READ_FILE_BYTES: u64 = 1 << 20; // 1 MiB

/// Read a UTF-8 text file up to `max_bytes`, rejecting paths that contain
/// `..` components. Returns `Err(reason)` for every rejection so callers can
/// log the specific cause.
pub(crate) fn read_file_bounded(path: &str, max_bytes: u64) -> Result<String, String> {
    // Path traversal rejection: refuse any path with a `..` component. This
    // is lexical footgun prevention (catching accidental or template-built
    // escaping paths like `/secrets/../etc/shadow`); it is not a sandbox, so
    // symlink targets are not resolved or checked.
    for component in Path::new(path).components() {
        if matches!(component, Component::ParentDir) {
            return Err(format!("path contains '..' component: '{path}'"));
        }
    }

    let file = File::open(path).map_err(|e| format!("could not open: {e}"))?;

    // Regular-file check: metadata must report a plain file. This rejects
    // directories with a clear error, and prevents `read()` on e.g. a FIFO
    // from blocking the daemon while waiting for a writer.
    let metadata = file
        .metadata()
        .map_err(|e| format!("could not stat: {e}"))?;
    if !metadata.is_file() {
        return Err(format!("not a regular file: '{path}'"));
    }

    // Pre-allocation size cap: reject up front when the reported size exceeds
    // the limit, so an oversize file never gets buffered into memory.
    if metadata.len() > max_bytes {
        return Err(format!(
            "file is {} bytes, exceeds max {max_bytes}",
            metadata.len()
        ));
    }

    // Enforce the cap during the read as well: metadata length can lie or be
    // absent (procfs and sysfs files report size 0), so read at most
    // max_bytes + 1 bytes and reject if we actually got more than the cap.
    let mut buf = Vec::new();
    let mut limited = file.take(max_bytes + 1);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("read failed: {e}"))?;
    if buf.len() > max_bytes as usize {
        return Err(format!(
            "file exceeded max {max_bytes} bytes (metadata reported {}).",
            metadata.len()
        ));
    }

    // Explicit non-UTF-8 handling: binary content is a rejection, not a
    // lossy conversion, because silently mangled secrets are worse than an
    // error.
    String::from_utf8(buf).map_err(|e| format!("content is not valid UTF-8: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Small explicit cap so tests stay fast and boundaries are easy to hit.
    const TEST_MAX: u64 = 16;

    fn temp_file(contents: &[u8]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().expect("failed to create temp file");
        file.write_all(contents).expect("failed to write temp file");
        file.flush().expect("failed to flush temp file");
        file
    }

    #[test]
    fn rejects_parent_dir_components() {
        for path in ["/a/../../etc/passwd", "../secret", "a/..", "/tmp/x/.."] {
            let err = read_file_bounded(path, TEST_MAX)
                .expect_err(&format!("'{path}' should be rejected"));
            assert!(err.contains("'..' component"), "unexpected error: {err}");
        }
    }

    #[test]
    fn allows_double_dots_inside_component_names() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let weird_dir = dir.path().join("foo..bar");
        std::fs::create_dir(&weird_dir).expect("failed to create weird dir");
        let file = temp_file(b"ok\n");
        let dest = weird_dir.join(file.path().file_name().unwrap());
        std::fs::copy(file.path(), &dest).expect("failed to copy temp file");

        // `foo..bar` contains ".." as a substring but is a single component,
        // so it must not be rejected as traversal.
        assert_eq!(
            read_file_bounded(dest.to_str().unwrap(), TEST_MAX).unwrap(),
            "ok\n"
        );

        // A plain relative name has no ".." component: it may legitimately
        // fail to open, but the failure must never be a traversal rejection.
        if let Err(err) = read_file_bounded("somefile.txt", TEST_MAX) {
            assert!(!err.contains("'..' component"), "unexpected error: {err}");
        }
    }

    #[test]
    fn rejects_file_exceeding_cap() {
        let file = temp_file(b"x".repeat(TEST_MAX as usize + 1).as_slice());
        let err = read_file_bounded(file.path().to_str().unwrap(), TEST_MAX)
            .expect_err("oversize file should be rejected");
        assert!(err.contains("exceeds max"), "unexpected error: {err}");
    }

    #[test]
    fn accepts_file_exactly_at_cap() {
        let file = temp_file(b"x".repeat(TEST_MAX as usize).as_slice());
        let contents = read_file_bounded(file.path().to_str().unwrap(), TEST_MAX).unwrap();
        assert_eq!(contents.len(), TEST_MAX as usize);
    }

    #[test]
    fn rejects_non_utf8_content() {
        let file = temp_file(&[0xFF, 0xFE]);
        let err = read_file_bounded(file.path().to_str().unwrap(), TEST_MAX)
            .expect_err("non-UTF-8 content should be rejected");
        assert!(err.contains("not valid UTF-8"), "unexpected error: {err}");
    }

    #[test]
    fn rejects_directory() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let err = read_file_bounded(dir.path().to_str().unwrap(), TEST_MAX)
            .expect_err("directory should be rejected");
        assert!(
            err.contains("not a regular file"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_nonexistent_path() {
        let temp = tempfile::NamedTempFile::new().expect("failed to create temp file");
        let path = temp.path().to_path_buf();
        std::fs::remove_file(&path).expect("failed to remove temp file");
        assert!(read_file_bounded(path.to_str().unwrap(), TEST_MAX).is_err());
    }

    #[test]
    fn default_cap_is_one_mib() {
        assert_eq!(MAX_READ_FILE_BYTES, 1 << 20);
    }
}
