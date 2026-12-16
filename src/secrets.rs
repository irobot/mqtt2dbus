//! Bounded, path-sanitized file reading for secret material.
//!
//! This module backs the `read()` template function (registered only in the
//! config-load-time minijinja environment, see
//! [`crate::render::build_load_environment`]), the `--mqtt-password-file`
//! read, and the TLS material reads (CA cert, client cert/key, PKCS12
//! identity). [`read_bytes_bounded`] applies the guards that make reading
//! untrusted or operator-supplied paths safe enough: `..`-component
//! rejection, a regular-file check, and a pre-allocation size cap
//! ([`MAX_READ_FILE_BYTES`]). [`read_file_bounded`] adds strict UTF-8
//! validation for text content. The cap is fixed for all production callers;
//! tests that need a custom cap use the `_with_limit` variants below.

use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};

/// Generous cap for secrets/config files, in bytes. Checked from file
/// metadata before allocation and enforced with `Take` during the read.
pub(crate) const MAX_READ_FILE_BYTES: u64 = 1 << 20; // 1 MiB

/// Placeholder printed in place of secret values in logs and Debug output.
pub(crate) const REDACTED_PLACEHOLDER: &str = "**********";

/// `"**********"` when `value` is `Some`, `"(none)"` when `None`.
pub(crate) fn redacted_or_none<T>(value: &Option<T>) -> &'static str {
    if value.is_some() {
        REDACTED_PLACEHOLDER
    } else {
        "(none)"
    }
}

/// Read a file up to [`MAX_READ_FILE_BYTES`], rejecting paths that contain
/// `..` components. Byte-oriented: no encoding validation, so it works for
/// both text and binary material (TLS certs/keys, PKCS12 identity). Returns
/// `Err(reason)` for every rejection so callers can log the specific cause.
pub(crate) fn read_bytes_bounded(path: impl AsRef<Path>) -> Result<Vec<u8>, String> {
    read_bytes_bounded_with_limit(path.as_ref(), MAX_READ_FILE_BYTES)
}

/// Read a UTF-8 text file up to [`MAX_READ_FILE_BYTES`], rejecting paths
/// that contain `..` components. Same guards as [`read_bytes_bounded`], plus
/// strict UTF-8 validation: binary content is a rejection, not a lossy
/// conversion. Returns `Err(reason)` for every rejection so callers can log
/// the specific cause.
pub(crate) fn read_file_bounded(path: impl AsRef<Path>) -> Result<String, String> {
    let buf = read_bytes_bounded(path)?;
    String::from_utf8(buf).map_err(|e| format!("content is not valid UTF-8: {e}"))
}

/// Core bounded read with an explicit cap. Production code goes through
/// [`read_bytes_bounded`] / [`read_file_bounded`]; only tests use the
/// `_with_limit` variants.
fn read_bytes_bounded_with_limit(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    // Path traversal rejection: refuse any path with a `..` component. This
    // is lexical footgun prevention (catching accidental or template-built
    // escaping paths like `/secrets/../etc/shadow`); it is not a sandbox, so
    // symlink targets are not resolved or checked.
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(format!(
                "path contains '..' component: '{}'",
                path.display()
            ));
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
        return Err(format!("not a regular file: '{}'", path.display()));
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

    Ok(buf)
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

    /// UTF-8-validating counterpart of [`read_bytes_bounded_with_limit`]
    /// for tests.
    fn read_file_bounded_with_limit(
        path: impl AsRef<Path>,
        max_bytes: u64,
    ) -> Result<String, String> {
        let buf = read_bytes_bounded_with_limit(path.as_ref(), max_bytes)?;
        String::from_utf8(buf).map_err(|e| format!("content is not valid UTF-8: {e}"))
    }

    #[test]
    fn rejects_parent_dir_components() {
        for path in ["/a/../../etc/passwd", "../secret", "a/..", "/tmp/x/.."] {
            let err = read_file_bounded(path).expect_err(&format!("'{path}' should be rejected"));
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
        assert_eq!(read_file_bounded(dest.to_str().unwrap()).unwrap(), "ok\n");

        // A plain relative name has no ".." component: it may legitimately
        // fail to open, but the failure must never be a traversal rejection.
        if let Err(err) = read_file_bounded("somefile.txt") {
            assert!(!err.contains("'..' component"), "unexpected error: {err}");
        }
    }

    #[test]
    fn rejects_file_exceeding_cap() {
        let file = temp_file(b"x".repeat(TEST_MAX as usize + 1).as_slice());
        let err = read_file_bounded_with_limit(file.path().to_str().unwrap(), TEST_MAX)
            .expect_err("oversize file should be rejected");
        assert!(err.contains("exceeds max"), "unexpected error: {err}");
    }

    #[test]
    fn accepts_file_exactly_at_cap() {
        let file = temp_file(b"x".repeat(TEST_MAX as usize).as_slice());
        let contents =
            read_file_bounded_with_limit(file.path().to_str().unwrap(), TEST_MAX).unwrap();
        assert_eq!(contents.len(), TEST_MAX as usize);
    }

    #[test]
    fn rejects_non_utf8_content() {
        let file = temp_file(&[0xFF, 0xFE]);
        let err = read_file_bounded(file.path().to_str().unwrap())
            .expect_err("non-UTF-8 content should be rejected");
        assert!(err.contains("not valid UTF-8"), "unexpected error: {err}");
    }

    #[test]
    fn rejects_directory() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let err = read_file_bounded(dir.path().to_str().unwrap())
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
        assert!(read_file_bounded(path.to_str().unwrap()).is_err());
    }

    #[test]
    fn default_cap_is_one_mib() {
        assert_eq!(MAX_READ_FILE_BYTES, 1 << 20);
    }

    // Byte-oriented core (used for TLS material)

    #[test]
    fn read_bytes_bounded_accepts_binary_content() {
        let file = temp_file(&[0xFF, 0xFE, 0x00]);
        let bytes = read_bytes_bounded(file.path()).expect("binary content should be accepted");
        assert_eq!(bytes, vec![0xFF, 0xFE, 0x00]);
    }

    #[test]
    fn read_bytes_bounded_rejects_parent_dir() {
        let err = read_bytes_bounded("../secret")
            .expect_err("path with '..' component should be rejected");
        assert!(err.contains("'..' component"), "unexpected error: {err}");
    }

    #[test]
    fn read_bytes_bounded_rejects_oversize() {
        let file = temp_file(b"x".repeat(TEST_MAX as usize + 1).as_slice());
        let err = read_bytes_bounded_with_limit(file.path(), TEST_MAX)
            .expect_err("oversize file should be rejected");
        assert!(err.contains("exceeds max"), "unexpected error: {err}");
    }

    #[test]
    fn read_bytes_bounded_rejects_directory() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let err = read_bytes_bounded(dir.path()).expect_err("directory should be rejected");
        assert!(
            err.contains("not a regular file"),
            "unexpected error: {err}"
        );
    }

    // Redaction helper

    #[test]
    fn redacted_or_none_some_is_placeholder() {
        assert_eq!(redacted_or_none(&Some("secret".to_string())), "**********");
    }

    #[test]
    fn redacted_or_none_none_is_none_marker() {
        assert_eq!(redacted_or_none::<String>(&None), "(none)");
    }

    #[test]
    fn placeholder_constant_is_stable() {
        assert_eq!(REDACTED_PLACEHOLDER, "**********");
    }
}
