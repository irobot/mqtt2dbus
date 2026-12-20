//! Bounded, path-sanitized file reading for secret material.
//!
//! This module backs the `read()` template function (registered only in the
//! config-load-time minijinja environment, see
//! [`crate::render::build_load_environment`]), the `--mqtt-password-file`
//! read, and the TLS material reads (CA cert, client cert/key, PKCS12
//! identity).
//!
//! Layering (each level adds one thing on top of the previous):
//!
//! 1. `read_bytes_bounded_with_limit` — core: `..`-component rejection,
//!    regular-file check, and a size cap enforced from metadata and again
//!    during the read.
//! 2. `read_bytes_bounded` / `read_file_bounded_with_limit` — production
//!    entry points using the [`MAX_READ_FILE_BYTES`] cap; the latter adds strict
//!    UTF-8 validation for text content.
//! 3. `read_file_bounded` — thin wrapper over
//!    `read_file_bounded_with_limit` with the default cap.
//!
//! Tests that need a custom cap call the `_with_limit` functions; tests of
//! production behavior call the default-cap entry points.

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
    read_file_bounded_with_limit(path.as_ref(), MAX_READ_FILE_BYTES)
}

/// Core bounded read with an explicit cap: `..`-component rejection,
/// regular-file check, and size enforcement. [`read_bytes_bounded`] and
/// [`read_file_bounded_with_limit`] are the production entry points on top
/// of this; tests that need a custom cap call it directly.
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

/// UTF-8-validating counterpart of [`read_bytes_bounded_with_limit`]: core
/// bounded read plus strict UTF-8 validation. [`read_file_bounded`] delegates
/// here with [`MAX_READ_FILE_BYTES`], so tests of this function exercise the
/// exact composition production runs. Returns `Err(reason)` for every
/// rejection so callers can log the specific cause.
fn read_file_bounded_with_limit(path: &Path, max_bytes: u64) -> Result<String, String> {
    let buf = read_bytes_bounded_with_limit(path, max_bytes)?;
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

    mod size_limits {
        use super::*;

        #[test]
        fn rejects_file_exceeding_custom_cap() {
            // Custom-cap path through the real `read_file_bounded_with_limit`
            // that production `read_file_bounded()` delegates to.
            let file = temp_file(b"x".repeat(TEST_MAX as usize + 1).as_slice());
            let err = read_file_bounded_with_limit(file.path(), TEST_MAX)
                .expect_err("oversize file should be rejected");
            assert!(err.contains("exceeds max"), "unexpected error: {err}");
        }

        #[test]
        fn rejects_file_exceeding_default_cap() {
            // Production entry point: a file above `MAX_READ_FILE_BYTES` must be
            // rejected by `read_file_bounded()` itself, not just by a test helper.
            let file = temp_file(&vec![b'x'; MAX_READ_FILE_BYTES as usize + 1]);
            let err = read_file_bounded(file.path().to_str().unwrap())
                .expect_err("oversize file should be rejected");
            assert!(err.contains("exceeds max"), "unexpected error: {err}");
        }

        #[test]
        fn read_bytes_bounded_rejects_oversize() {
            let file = temp_file(b"x".repeat(TEST_MAX as usize + 1).as_slice());
            let err = read_bytes_bounded_with_limit(file.path(), TEST_MAX)
                .expect_err("oversize file should be rejected");
            assert!(err.contains("exceeds max"), "unexpected error: {err}");
        }

        #[test]
        fn accepts_file_exactly_at_custom_cap() {
            let file = temp_file(b"x".repeat(TEST_MAX as usize).as_slice());
            let contents = read_file_bounded_with_limit(file.path(), TEST_MAX).unwrap();
            assert_eq!(contents.len(), TEST_MAX as usize);
        }

        #[test]
        fn default_cap_is_one_mib() {
            assert_eq!(MAX_READ_FILE_BYTES, 1 << 20);
        }

        // During-read cap enforcement (metadata under-reporting): a Linux
        // pseudo-file reports size 0 in its metadata but yields content, so
        // the metadata pre-check passes and the `Take`-based check during the
        // read is what rejects it. Regular temp files always report their
        // true size, so every other cap test triggers the pre-check instead.
        #[cfg(target_os = "linux")]
        #[test]
        fn rejects_content_over_cap_when_metadata_under_reports_size() {
            // /proc files are regular files whose metadata length is 0; this
            // one is always well over 16 bytes.
            let err = match read_bytes_bounded_with_limit(Path::new("/proc/self/status"), TEST_MAX)
            {
                Ok(_) => panic!("oversize /proc content should be rejected"),
                Err(err) => err,
            };
            assert!(
                err.contains("file exceeded max"),
                "expected during-read rejection, got: {err}"
            );
        }
    }

    mod traversal {
        use super::*;

        #[test]
        fn rejects_parent_dir_components() {
            for path in ["/a/../../etc/passwd", "../secret", "a/..", "/tmp/x/.."] {
                let err =
                    read_file_bounded(path).expect_err(&format!("'{path}' should be rejected"));
                assert!(err.contains("'..' component"), "unexpected error: {err}");
            }
        }

        #[test]
        fn read_bytes_bounded_rejects_parent_dir() {
            let err = read_bytes_bounded("../secret")
                .expect_err("path with '..' component should be rejected");
            assert!(err.contains("'..' component"), "unexpected error: {err}");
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
    }

    mod file_types {
        use super::*;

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
        fn read_bytes_bounded_rejects_directory() {
            let dir = tempfile::tempdir().expect("failed to create temp dir");
            let err = read_bytes_bounded(dir.path()).expect_err("directory should be rejected");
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
    }

    mod content {
        use super::*;

        #[test]
        fn rejects_non_utf8_content() {
            let file = temp_file(&[0xFF, 0xFE]);
            let err = read_file_bounded(file.path().to_str().unwrap())
                .expect_err("non-UTF-8 content should be rejected");
            assert!(err.contains("not valid UTF-8"), "unexpected error: {err}");
        }

        // The byte-oriented core (used for TLS material) accepts what the
        // text reader rejects.
        #[test]
        fn read_bytes_bounded_accepts_binary_content() {
            let file = temp_file(&[0xFF, 0xFE, 0x00]);
            let bytes = read_bytes_bounded(file.path()).expect("binary content should be accepted");
            assert_eq!(bytes, vec![0xFF, 0xFE, 0x00]);
        }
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
