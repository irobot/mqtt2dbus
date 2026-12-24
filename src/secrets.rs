//! Bounded file reading for config, secret, and TLS material.
//!
//! Entry points are the named [`Reader`] constructors, one per scenario:
//! [`Reader::config_file`] for operator-supplied config files,
//! [`Reader::secret_file`] for secret text (the `read()` template
//! function and `--mqtt-password-file`), and [`Reader::tls_material`]
//! for TLS bytes (CA, client certificate/key, PKCS12 identity).
//!
//! Guards, for every read: only regular files are read; contents larger
//! than the reader's cap are rejected, never truncated — the cap is
//! checked against file metadata and again during the read, so files
//! whose reported size under-reports their contents are still rejected.
//! `Reader<Text>` additionally validates UTF-8 strictly; `Reader<Bytes>`
//! accepts any bytes. Failures return a human-readable `String`
//! describing the cause.
//!
//! Whether a `..` path component is rejected depends on the reader's
//! [`ParentDirPolicy`]: readers for paths assembled from template or
//! relative fragments reject `..` lexically, while readers for paths
//! supplied verbatim by the operator allow it. That check is lexical
//! only: symlinks are followed, and it is not a sandbox.
//!
//! Text readers have both a synchronous `read()` and an asynchronous
//! `read_async()`; byte readers have only `read_async()`, since their
//! sole caller runs asynchronously. The synchronous paths use blocking
//! file I/O; the asynchronous paths use `tokio::fs`, offloading blocking
//! syscalls from the runtime.
//!
//! These readers hold no shared state and are safe to call concurrently.

use std::fs::File;
use std::io::Read;
use std::marker::PhantomData;
use std::path::{Component, Path};

use tokio::io::AsyncReadExt;

/// Maximum size, in bytes, of a secret or TLS file read by
/// [`Reader::secret_file`] or [`Reader::tls_material`]: 1 MiB
/// (1,048,576 bytes). A file of exactly this size is accepted; a larger
/// file is rejected, never truncated. The cap is checked against file
/// metadata before reading and again during the read.
pub(crate) const MAX_READ_FILE_BYTES: u64 = 1 << 20;

/// Maximum size, in bytes, of a config file read by
/// [`Reader::config_file`]: 1 MiB (1,048,576 bytes). A file of exactly
/// this size is accepted; a larger file is rejected, never truncated.
/// The cap is checked against file metadata before reading and again
/// during the read. Distinct from [`MAX_READ_FILE_BYTES`] so a future
/// cap change for one kind of file does not silently change the other.
pub(crate) const MAX_CONFIG_FILE_BYTES: u64 = 1 << 20;

/// Fixed-length placeholder substituted for a secret value in logs and
/// `Debug` output. It reveals only that a value is present — never the
/// value, its length, or its type.
pub(crate) const REDACTED_PLACEHOLDER: &str = "**********";

/// Marker substituted when no secret value is present. Like
/// [`REDACTED_PLACEHOLDER`], it reveals presence only — here, absence.
pub(crate) const NONE_PLACEHOLDER: &str = "(none)";

/// A [`Reader`] returning UTF-8 text.
pub(crate) type TextReader = Reader<Text>;
/// A [`Reader`] returning raw bytes.
pub(crate) type BytesReader = Reader<Bytes>;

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

/// Marker for a reader whose output is UTF-8 text. Text reads validate
/// the contents strictly: non-UTF-8 content is rejected, not lossily
/// converted. Contents are returned verbatim; trailing newlines are not
/// trimmed.
pub(crate) struct Text;

/// Marker for a reader whose output is raw bytes. Byte reads perform no
/// encoding validation, so text and binary material (TLS certs/keys,
/// PKCS12 identity) are both accepted.
pub(crate) struct Bytes;

/// A [`Reader`] output kind: either text or bytes. Only [`Text`] and
/// [`Bytes`] implement this trait, in this module.
pub(crate) trait Kind {
    type Output;
}

impl Kind for Text {
    type Output = String;
}

impl Kind for Bytes {
    type Output = Vec<u8>;
}

/// Whether a `..` path component is rejected before opening a file.
///
/// This policy is lexical only: it inspects path components without
/// resolving symlinks, and absolute paths are allowed. It is not a
/// sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParentDirPolicy {
    /// The path is assembled from template or relative fragments, so a
    /// `..` component may escape the intended directory; reject any
    /// such component before opening the file.
    Assembled,
    /// The path is supplied verbatim by the operator (for example a
    /// `--config-file` flag or the default config path), so `..`
    /// components are the operator's own choice and are allowed.
    Verbatim,
}

/// A bounded file reader for one scenario. The kind parameter selects
/// the output: [`Text`] readers return UTF-8 strings, [`Bytes`] readers
/// return raw bytes. The cap and parent-directory policy are fixed by
/// the named constructors — [`Reader::config_file`],
/// [`Reader::secret_file`], and [`Reader::tls_material`] — so callers
/// cannot widen a scenario's limits.
pub(crate) struct Reader<K: Kind> {
    max_bytes: u64,
    parent_dir: ParentDirPolicy,
    _kind: PhantomData<K>,
}

impl Reader<Text> {
    /// A text reader for operator-supplied config files: capped at
    /// [`MAX_CONFIG_FILE_BYTES`], and `..` components are allowed
    /// ([`ParentDirPolicy::Verbatim`]) since the operator supplied the
    /// path.
    pub(crate) fn config_file() -> Self {
        Self {
            max_bytes: MAX_CONFIG_FILE_BYTES,
            parent_dir: ParentDirPolicy::Verbatim,
            _kind: PhantomData,
        }
    }

    /// A text reader for secret files: capped at
    /// [`MAX_READ_FILE_BYTES`], and `..` components are rejected
    /// ([`ParentDirPolicy::Assembled`]) since paths may be assembled
    /// from template fragments.
    pub(crate) fn secret_file() -> Self {
        Self {
            max_bytes: MAX_READ_FILE_BYTES,
            parent_dir: ParentDirPolicy::Assembled,
            _kind: PhantomData,
        }
    }

    /// Read `path` synchronously as UTF-8 text, enforcing this reader's
    /// cap and parent-directory policy. Non-UTF-8 content is rejected.
    /// Contents are returned verbatim, without newline trimming.
    pub(crate) fn read(&self, path: impl AsRef<Path>) -> Result<String, String> {
        let buf = read_bytes_sync(path.as_ref(), self.max_bytes, self.parent_dir)?;
        String::from_utf8(buf).map_err(|e| format!("content is not valid UTF-8: {e}"))
    }

    /// Read `path` as UTF-8 text, asynchronously and with the same
    /// guards as [`Reader::read`]. File I/O runs on the blocking pool
    /// via `tokio::fs`.
    pub(crate) async fn read_async(&self, path: impl AsRef<Path>) -> Result<String, String> {
        let buf = read_bytes_async(path.as_ref(), self.max_bytes, self.parent_dir).await?;
        String::from_utf8(buf).map_err(|e| format!("content is not valid UTF-8: {e}"))
    }
}

impl Reader<Bytes> {
    /// A byte reader for TLS material: capped at
    /// [`MAX_READ_FILE_BYTES`], and `..` components are rejected
    /// ([`ParentDirPolicy::Assembled`]) since paths are operator-authored
    /// fragments resolved at connect time.
    pub(crate) fn tls_material() -> Self {
        Self {
            max_bytes: MAX_READ_FILE_BYTES,
            parent_dir: ParentDirPolicy::Assembled,
            _kind: PhantomData,
        }
    }

    /// Read `path` asynchronously as raw bytes, enforcing this reader's
    /// cap and parent-directory policy. No encoding validation is
    /// performed. File I/O runs on the blocking pool via `tokio::fs`.
    pub(crate) async fn read_async(&self, path: impl AsRef<Path>) -> Result<Vec<u8>, String> {
        read_bytes_async(path.as_ref(), self.max_bytes, self.parent_dir).await
    }
}

#[cfg(test)]
impl<K: Kind> Reader<K> {
    /// A reader with an explicit cap and parent-directory policy, for
    /// tests that need to hit boundaries without writing megabyte files.
    fn with_cap(max_bytes: u64, parent_dir: ParentDirPolicy) -> Self {
        Self {
            max_bytes,
            parent_dir,
            _kind: PhantomData,
        }
    }
}

/// Reject a `..` component lexically when the policy is
/// [`ParentDirPolicy::Assembled`]. Lexical only: symlinks are not
/// resolved, and absolute paths are allowed.
fn check_parent_dir(policy: ParentDirPolicy, path: &Path) -> Result<(), String> {
    if matches!(policy, ParentDirPolicy::Assembled) {
        for component in path.components() {
            if matches!(component, Component::ParentDir) {
                return Err(format!(
                    "path contains '..' component: '{}'",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Bounded byte read with blocking file I/O. Rejects `..` components
/// before opening when the policy requires it, non-regular files, and
/// contents larger than `max_bytes` (rejected, never truncated); the
/// cap is checked against metadata and again during the read.
fn read_bytes_sync(
    path: &Path,
    max_bytes: u64,
    parent_dir: ParentDirPolicy,
) -> Result<Vec<u8>, String> {
    check_parent_dir(parent_dir, path)?;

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

/// Bounded byte read via `tokio::fs`, with the same guards and error
/// strings as [`read_bytes_sync`]. Blocking syscalls run on the
/// blocking pool rather than the async runtime.
async fn read_bytes_async(
    path: &Path,
    max_bytes: u64,
    parent_dir: ParentDirPolicy,
) -> Result<Vec<u8>, String> {
    check_parent_dir(parent_dir, path)?;

    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("could not open: {e}"))?;

    // Regular-file check: reject directories and other non-regular files
    // (devices, sockets) with a clear error. This runs after opening the
    // file, so it does not prevent a blocking open on a FIFO; it only
    // rejects a FIFO once opened.
    let metadata = file
        .metadata()
        .await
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
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .await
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

    mod size_limits {
        use super::*;

        #[test]
        fn rejects_file_exceeding_custom_cap() {
            let file = temp_file(b"x".repeat(TEST_MAX as usize + 1).as_slice());
            let err = Reader::<Text>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read(file.path())
                .expect_err("oversize file should be rejected");
            assert!(err.contains("exceeds max"), "unexpected error: {err}");
        }

        #[test]
        fn rejects_file_exceeding_default_cap() {
            let file = temp_file(&vec![b'x'; MAX_READ_FILE_BYTES as usize + 1]);
            let err = Reader::<Text>::secret_file()
                .read(file.path())
                .expect_err("oversize file should be rejected");
            assert!(err.contains("exceeds max"), "unexpected error: {err}");
        }

        #[test]
        fn rejects_file_exceeding_default_config_cap() {
            let file = temp_file(&vec![b'x'; MAX_CONFIG_FILE_BYTES as usize + 1]);
            let err = Reader::<Text>::config_file()
                .read(file.path())
                .expect_err("oversize file should be rejected");
            assert!(err.contains("exceeds max"), "unexpected error: {err}");
        }

        #[tokio::test]
        async fn bytes_rejects_file_exceeding_custom_cap() {
            let file = temp_file(b"x".repeat(TEST_MAX as usize + 1).as_slice());
            let err = Reader::<Bytes>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read_async(file.path())
                .await
                .expect_err("oversize file should be rejected");
            assert!(err.contains("exceeds max"), "unexpected error: {err}");
        }

        #[test]
        fn accepts_file_exactly_at_custom_cap() {
            let file = temp_file(b"x".repeat(TEST_MAX as usize).as_slice());
            let contents = Reader::<Text>::with_cap(TEST_MAX, ParentDirPolicy::Verbatim)
                .read(file.path())
                .unwrap();
            assert_eq!(contents.len(), TEST_MAX as usize);
        }

        #[test]
        fn default_caps_are_one_mib() {
            assert_eq!(MAX_READ_FILE_BYTES, 1 << 20);
            assert_eq!(MAX_CONFIG_FILE_BYTES, 1 << 20);
        }

        #[test]
        fn named_constructors_set_cap_and_policy() {
            let config = Reader::<Text>::config_file();
            assert_eq!(config.max_bytes, MAX_CONFIG_FILE_BYTES);
            assert_eq!(config.parent_dir, ParentDirPolicy::Verbatim);

            let secret = Reader::<Text>::secret_file();
            assert_eq!(secret.max_bytes, MAX_READ_FILE_BYTES);
            assert_eq!(secret.parent_dir, ParentDirPolicy::Assembled);

            let tls = Reader::<Bytes>::tls_material();
            assert_eq!(tls.max_bytes, MAX_READ_FILE_BYTES);
            assert_eq!(tls.parent_dir, ParentDirPolicy::Assembled);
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
            let err = match Reader::<Text>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read(Path::new("/proc/self/status"))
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
                let err = Reader::<Text>::secret_file()
                    .read(path)
                    .expect_err(&format!("'{path}' should be rejected"));
                assert!(err.contains("'..' component"), "unexpected error: {err}");
            }
        }

        #[tokio::test]
        async fn bytes_rejects_parent_dir() {
            let err = Reader::<Bytes>::tls_material()
                .read_async("../secret")
                .await
                .expect_err("path with '..' component should be rejected");
            assert!(err.contains("'..' component"), "unexpected error: {err}");
        }

        #[test]
        fn verbatim_policy_allows_parent_dir_components() {
            let dir = tempfile::tempdir().expect("failed to create temp dir");
            let sub = dir.path().join("sub");
            std::fs::create_dir(&sub).expect("failed to create sub dir");
            let mut file =
                tempfile::NamedTempFile::new_in(dir.path()).expect("failed to create temp file");
            file.write_all(b"ok\n").expect("failed to write temp file");
            file.flush().expect("failed to flush temp file");

            let path = dir
                .path()
                .join("sub/../")
                .join(file.path().file_name().unwrap());
            assert!(
                Reader::<Text>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                    .read(&path)
                    .is_err_and(|err| err.contains("'..' component")),
                "'..' path should be rejected under Assembled"
            );
            assert_eq!(Reader::<Text>::config_file().read(&path).unwrap(), "ok\n");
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
            assert_eq!(Reader::<Text>::secret_file().read(&dest).unwrap(), "ok\n");

            // A plain relative name has no ".." component: it may legitimately
            // fail to open, but the failure must never be a traversal rejection.
            if let Err(err) = Reader::<Text>::secret_file().read("somefile.txt") {
                assert!(!err.contains("'..' component"), "unexpected error: {err}");
            }
        }
    }

    mod file_types {
        use super::*;

        #[test]
        fn rejects_directory() {
            let dir = tempfile::tempdir().expect("failed to create temp dir");
            let err = Reader::<Text>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read(dir.path())
                .expect_err("directory should be rejected");
            assert!(
                err.contains("not a regular file"),
                "unexpected error: {err}"
            );
        }

        #[tokio::test]
        async fn bytes_rejects_directory() {
            let dir = tempfile::tempdir().expect("failed to create temp dir");
            let err = Reader::<Bytes>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read_async(dir.path())
                .await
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
            assert!(Reader::<Text>::secret_file().read(&path).is_err());
        }
    }

    mod content {
        use super::*;

        #[test]
        fn rejects_non_utf8_content() {
            let file = temp_file(&[0xFF, 0xFE]);
            let err = Reader::<Text>::secret_file()
                .read(file.path())
                .expect_err("non-UTF-8 content should be rejected");
            assert!(err.contains("not valid UTF-8"), "unexpected error: {err}");
        }

        // The byte-oriented reader (used for TLS material) accepts what
        // the text reader rejects.
        #[tokio::test]
        async fn bytes_accepts_binary_content() {
            let file = temp_file(&[0xFF, 0xFE, 0x00]);
            let bytes = Reader::<Bytes>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read_async(file.path())
                .await
                .expect("binary content should be accepted");
            assert_eq!(bytes, vec![0xFF, 0xFE, 0x00]);
        }
    }

    mod async_readers {
        use super::*;

        #[tokio::test]
        async fn text_rejects_file_exceeding_custom_cap() {
            let file = temp_file(b"x".repeat(TEST_MAX as usize + 1).as_slice());
            let err = Reader::<Text>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read_async(file.path())
                .await
                .expect_err("oversize file should be rejected");
            assert!(err.contains("exceeds max"), "unexpected error: {err}");
        }

        #[tokio::test]
        async fn text_accepts_file_exactly_at_custom_cap() {
            let file = temp_file(b"x".repeat(TEST_MAX as usize).as_slice());
            let contents = Reader::<Text>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read_async(file.path())
                .await
                .unwrap();
            assert_eq!(contents.len(), TEST_MAX as usize);
        }

        #[tokio::test]
        async fn text_rejects_parent_dir_components() {
            let err = Reader::<Text>::secret_file()
                .read_async("../secret")
                .await
                .expect_err("path with '..' component should be rejected");
            assert!(err.contains("'..' component"), "unexpected error: {err}");
        }

        #[tokio::test]
        async fn text_rejects_non_utf8_content() {
            let file = temp_file(&[0xFF, 0xFE]);
            let err = Reader::<Text>::secret_file()
                .read_async(file.path())
                .await
                .expect_err("non-UTF-8 content should be rejected");
            assert!(err.contains("not valid UTF-8"), "unexpected error: {err}");
        }

        #[tokio::test]
        async fn text_rejects_directory() {
            let dir = tempfile::tempdir().expect("failed to create temp dir");
            let err = Reader::<Text>::secret_file()
                .read_async(dir.path())
                .await
                .expect_err("directory should be rejected");
            assert!(
                err.contains("not a regular file"),
                "unexpected error: {err}"
            );
        }

        #[tokio::test]
        async fn text_rejects_nonexistent_path() {
            let temp = tempfile::NamedTempFile::new().expect("failed to create temp file");
            let path = temp.path().to_path_buf();
            std::fs::remove_file(&path).expect("failed to remove temp file");
            assert!(
                Reader::<Text>::secret_file()
                    .read_async(&path)
                    .await
                    .is_err()
            );
        }

        #[tokio::test]
        async fn bytes_rejects_file_exceeding_custom_cap() {
            let file = temp_file(b"x".repeat(TEST_MAX as usize + 1).as_slice());
            let err = Reader::<Bytes>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read_async(file.path())
                .await
                .expect_err("oversize file should be rejected");
            assert!(err.contains("exceeds max"), "unexpected error: {err}");
        }

        #[tokio::test]
        async fn bytes_accepts_file_exactly_at_custom_cap() {
            let file = temp_file(b"x".repeat(TEST_MAX as usize).as_slice());
            let bytes = Reader::<Bytes>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read_async(file.path())
                .await
                .unwrap();
            assert_eq!(bytes.len(), TEST_MAX as usize);
        }

        #[tokio::test]
        async fn bytes_rejects_parent_dir_components() {
            let err = Reader::<Bytes>::tls_material()
                .read_async("../secret")
                .await
                .expect_err("path with '..' component should be rejected");
            assert!(err.contains("'..' component"), "unexpected error: {err}");
        }

        #[tokio::test]
        async fn bytes_rejects_directory() {
            let dir = tempfile::tempdir().expect("failed to create temp dir");
            let err = Reader::<Bytes>::tls_material()
                .read_async(dir.path())
                .await
                .expect_err("directory should be rejected");
            assert!(
                err.contains("not a regular file"),
                "unexpected error: {err}"
            );
        }

        #[tokio::test]
        async fn bytes_accepts_binary_content() {
            let file = temp_file(&[0xFF, 0xFE, 0x00]);
            let bytes = Reader::<Bytes>::tls_material()
                .read_async(file.path())
                .await
                .expect("binary content should be accepted");
            assert_eq!(bytes, vec![0xFF, 0xFE, 0x00]);
        }

        #[tokio::test]
        async fn tls_material_rejects_file_exceeding_default_cap() {
            let file = temp_file(&vec![b'x'; MAX_READ_FILE_BYTES as usize + 1]);
            let err = Reader::<Bytes>::tls_material()
                .read_async(file.path())
                .await
                .expect_err("oversize file should be rejected");
            assert!(err.contains("exceeds max"), "unexpected error: {err}");
        }

        // During-read cap enforcement for the async core: same
        // under-reporting pseudo-file as the sync test.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn text_rejects_content_over_cap_when_metadata_under_reports_size() {
            let err = match Reader::<Text>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read_async(Path::new("/proc/self/status"))
                .await
            {
                Ok(_) => panic!("oversize /proc content should be rejected"),
                Err(err) => err,
            };
            assert!(
                err.contains("file exceeded max"),
                "expected during-read rejection, got: {err}"
            );
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn bytes_rejects_content_over_cap_when_metadata_under_reports_size() {
            let err = match Reader::<Bytes>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read_async(Path::new("/proc/self/status"))
                .await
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
