//! Bounded file reading for secret and TLS material.
//!
//! Guards, for every entry point: a path containing a `..` component is
//! rejected before opening; only regular files are read; and contents
//! larger than [`MAX_READ_FILE_BYTES`] (1 MiB) are rejected, never
//! truncated — the cap is checked against file metadata and again during
//! the read, so files whose reported size under-reports their contents
//! are still rejected. The `..` check is lexical only: symlinks are not
//! resolved, and absolute paths are allowed. Text readers return contents
//! verbatim (no newline trimming) and reject non-UTF-8 content; byte
//! readers accept any bytes. Failures return a human-readable `String`
//! describing the cause.
//!
//! Entry points: [`read_bytes_bounded`] (any bytes, e.g. TLS material)
//! and [`read_file_bounded`] (UTF-8 text, backing the `read()` template
//! function — config-load-time only, see
//! [`crate::render::build_load_environment`] — and `--mqtt-password-file`).
//! The `_with_limit` helpers run the same implementations with an
//! explicit cap, for tests.
//!
//! These functions hold no shared state and are safe to call concurrently.

use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};

/// Maximum size, in bytes, of a file read by [`read_bytes_bounded`] or
/// [`read_file_bounded`]: 1 MiB (1,048,576 bytes). A file of exactly this
/// size is accepted; a larger file is rejected, never truncated. The cap
/// is checked against file metadata before reading and again during the
/// read.
pub(crate) const MAX_READ_FILE_BYTES: u64 = 1 << 20;

/// Fixed-length placeholder substituted for a secret value in logs and
/// `Debug` output. It reveals only that a value is present — never the
/// value, its length, or its type.
pub(crate) const REDACTED_PLACEHOLDER: &str = "**********";

/// Marker substituted when no secret value is present. Like
/// [`REDACTED_PLACEHOLDER`], it reveals presence only — here, absence.
pub(crate) const NONE_PLACEHOLDER: &str = "(none)";

/// Return [`REDACTED_PLACEHOLDER`] if `value` is `Some(..)`, and
/// [`NONE_PLACEHOLDER`] if it is `None`. The contained value is never
/// inspected or formatted, so the result is safe to log for any `T`.
pub(crate) fn redacted_or_none<T>(value: &Option<T>) -> &'static str {
    if value.is_some() {
        REDACTED_PLACEHOLDER
    } else {
        NONE_PLACEHOLDER
    }
}

/// Read `path` as bytes, rejecting it if it exceeds
/// [`MAX_READ_FILE_BYTES`] (rejected, never truncated), contains a `..`
/// component, or is not a regular file. No encoding validation is
/// performed, so text and binary material (TLS certs/keys, PKCS12
/// identity) are both accepted.
pub(crate) fn read_bytes_bounded(path: impl AsRef<Path>) -> Result<Vec<u8>, String> {
    read_bytes_bounded_with_limit(path.as_ref(), MAX_READ_FILE_BYTES)
}

/// Read `path` as UTF-8 text, with the same guards as
/// [`read_bytes_bounded`] plus strict UTF-8 validation (non-UTF-8 content
/// is rejected, not lossily converted). Contents are returned verbatim:
/// trailing newlines are not trimmed.
pub(crate) fn read_file_bounded(path: impl AsRef<Path>) -> Result<String, String> {
    read_text_bounded_with_limit(path.as_ref(), MAX_READ_FILE_BYTES)
}

/// Bounded byte read with an explicit cap, as used by
/// [`read_bytes_bounded`]. Rejects `..` components before opening,
/// non-regular files, and contents larger than `max_bytes` (rejected,
/// never truncated); the cap is checked against metadata and again
/// during the read.
fn read_bytes_bounded_with_limit(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    // Reject any `..` component lexically, before opening the file. This
    // catches template-built paths that escape the intended directory; it
    // is not a sandbox: symlinks are not resolved, so a symlink whose
    // target lies elsewhere is still followed.
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(format!(
                "path contains '..' component: '{}'",
                path.display()
            ));
        }
    }

    let file = File::open(path).map_err(|e| format!("could not open: {e}"))?;

    // Regular-file check: reject directories and other non-regular files
    // (devices, sockets) with a clear error. This runs after `File::open`,
    // so it does not prevent a blocking open on a FIFO; it only rejects a
    // FIFO once opened.
    let metadata = file
        .metadata()
        .map_err(|e| format!("could not stat: {e}"))?;
    if !metadata.is_file() {
        return Err(format!("not a regular file: '{}'", path.display()));
    }

    // Pre-allocation size cap: reject up front when the reported size exceeds
    // the cap, so an oversize file never gets buffered into memory.
    if metadata.len() > max_bytes {
        return Err(format!(
            "file is {} bytes, exceeds max {max_bytes}",
            metadata.len()
        ));
    }

    // Enforce the cap during the read as well: metadata length can
    // under-report (procfs and sysfs files report size 0), so read at most
    // `max_bytes + 1` bytes and reject if more is actually returned.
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

/// Bounded UTF-8 text read with an explicit cap:
/// [`read_bytes_bounded_with_limit`] plus strict UTF-8 validation.
/// [`read_file_bounded`] delegates here with [`MAX_READ_FILE_BYTES`].
fn read_text_bounded_with_limit(path: &Path, max_bytes: u64) -> Result<String, String> {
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
            let file = temp_file(b"x".repeat(TEST_MAX as usize + 1).as_slice());
            let err = read_text_bounded_with_limit(file.path(), TEST_MAX)
                .expect_err("oversize file should be rejected");
            assert!(err.contains("exceeds max"), "unexpected error: {err}");
        }

        #[test]
        fn rejects_file_exceeding_default_cap() {
            let file = temp_file(&vec![b'x'; MAX_READ_FILE_BYTES as usize + 1]);
            let err = read_file_bounded(file.path().to_str().unwrap())
                .expect_err("oversize file should be rejected");
            assert!(err.contains("exceeds max"), "unexpected error: {err}");
        }

        #[test]
        fn read_bytes_bounded_with_limit_rejects_oversize() {
            let file = temp_file(b"x".repeat(TEST_MAX as usize + 1).as_slice());
            let err = read_bytes_bounded_with_limit(file.path(), TEST_MAX)
                .expect_err("oversize file should be rejected");
            assert!(err.contains("exceeds max"), "unexpected error: {err}");
        }

        #[test]
        fn accepts_file_exactly_at_custom_cap() {
            let file = temp_file(b"x".repeat(TEST_MAX as usize).as_slice());
            let contents = read_text_bounded_with_limit(file.path(), TEST_MAX).unwrap();
            assert_eq!(contents.len(), TEST_MAX as usize);
        }

        #[test]
        fn default_cap_is_one_mib() {
            assert_eq!(MAX_READ_FILE_BYTES, 1 << 20);
        }

        // During-read cap enforcement (metadata under-reporting): a Linux
        // pseudo-file reports size 0 in its metadata but yields content, so
        // the metadata pre-check passes and the `Take`-based check during
        // the read is what rejects it.
        //
        // Regular temp files always report their true size, so every other
        // cap test triggers the pre-check instead.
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

    #[test]
    fn redacted_or_none_some_is_placeholder() {
        assert_eq!(redacted_or_none(&Some("secret".to_string())), "**********");
    }

    #[test]
    fn redacted_or_none_none_is_none_marker() {
        assert_eq!(redacted_or_none::<String>(&None), NONE_PLACEHOLDER);
    }

    #[test]
    fn placeholder_constant_is_stable() {
        assert_eq!(REDACTED_PLACEHOLDER, "**********");
    }

    #[test]
    fn none_placeholder_constant_is_stable() {
        assert_eq!(NONE_PLACEHOLDER, "(none)");
    }
}
