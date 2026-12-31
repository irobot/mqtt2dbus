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
//! accepts any bytes. Failures return a [`ReadError`] describing the
//! cause.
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

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::marker::PhantomData;
use std::path::{Component, Path, PathBuf};
use std::string::FromUtf8Error;

use tokio::io::AsyncReadExt;

use crate::template::Rendered;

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

/// A secret value produced by load-time template rendering or by a
/// deliberate literal supplied on the command line.
///
/// `Debug` formatting always prints [`REDACTED_PLACEHOLDER`] and never
/// inspects the value, so struct formatting cannot leak a secret.
/// The only way to read the value is [`Self::as_str`], at the point
/// where it is actually consumed. Absence is represented by the
/// enclosing `Option`, never by an empty value.
#[derive(Clone)]
pub(crate) struct SecretString(Rendered);

impl SecretString {
    /// Wrap a rendered or literal value as a secret. This is the only
    /// way to construct one.
    pub(crate) fn new(rendered: Rendered) -> Self {
        Self(rendered)
    }

    /// The secret value, for the consumer that actually needs it.
    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{REDACTED_PLACEHOLDER:?}")
    }
}

/// A [`Reader`] returning UTF-8 text.
pub(crate) type TextReader = Reader<Text>;
/// A [`Reader`] returning raw bytes.
pub(crate) type BytesReader = Reader<Bytes>;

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

/// Why a bounded file read failed.
///
/// Each variant names one guard enforced by [`Reader`]: a rejected `..`
/// path component, a non-regular file, the size cap (checked against
/// file metadata and again during the read), an underlying I/O failure,
/// or non-UTF-8 content in a text read. The `Display` text identifies
/// the guard and, where applicable, the path, sizes, or underlying
/// error; [`std::error::Error::source`] exposes the wrapped I/O and
/// UTF-8 errors for programmatic inspection.
#[derive(Debug)]
pub(crate) enum ReadError {
    /// The path contains a `..` component and the reader's
    /// [`ParentDirPolicy`] is [`ParentDirPolicy::Assembled`].
    ParentDir { path: PathBuf },
    /// The path does not name a regular file (for example, a directory).
    NotRegularFile { path: PathBuf },
    /// The size reported by file metadata exceeds the reader's cap.
    TooLarge { reported: u64, max: u64 },
    /// Metadata reported a size within the cap, but the contents
    /// actually read exceeded it (for example, a pseudo-file whose
    /// metadata under-reports its contents).
    TooLargeDuringRead { reported: u64, max: u64 },
    /// An underlying I/O operation failed. `operation` is the
    /// human-readable prefix of the operation that failed: "could not
    /// open", "could not stat", or "read failed".
    Io {
        operation: &'static str,
        source: io::Error,
    },
    /// A text read produced bytes that are not valid UTF-8.
    InvalidUtf8(FromUtf8Error),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::ParentDir { path } => {
                write!(f, "path contains '..' component: '{}'", path.display())
            }
            ReadError::NotRegularFile { path } => {
                write!(f, "not a regular file: '{}'", path.display())
            }
            ReadError::TooLarge { reported, max } => {
                write!(f, "file is {reported} bytes, exceeds max {max}")
            }
            ReadError::TooLargeDuringRead { reported, max } => write!(
                f,
                "file exceeded max {max} bytes (metadata reported {reported})."
            ),
            ReadError::Io { operation, source } => write!(f, "{operation}: {source}"),
            ReadError::InvalidUtf8(source) => write!(f, "content is not valid UTF-8: {source}"),
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ReadError::Io { source, .. } => Some(source),
            ReadError::InvalidUtf8(source) => Some(source),
            _ => None,
        }
    }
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
    pub(crate) fn read(&self, path: impl AsRef<Path>) -> Result<String, ReadError> {
        let buf = read_bytes_sync(path.as_ref(), self.max_bytes, self.parent_dir)?;
        String::from_utf8(buf).map_err(ReadError::InvalidUtf8)
    }

    /// Read `path` as UTF-8 text, asynchronously and with the same
    /// guards as [`Reader::read`]. File I/O runs on the blocking pool
    /// via `tokio::fs`.
    pub(crate) async fn read_async(&self, path: impl AsRef<Path>) -> Result<String, ReadError> {
        let buf = read_bytes_async(path.as_ref(), self.max_bytes, self.parent_dir).await?;
        String::from_utf8(buf).map_err(ReadError::InvalidUtf8)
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
    pub(crate) async fn read_async(&self, path: impl AsRef<Path>) -> Result<Vec<u8>, ReadError> {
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
fn check_parent_dir(policy: ParentDirPolicy, path: &Path) -> Result<(), ReadError> {
    if matches!(policy, ParentDirPolicy::Assembled) {
        for component in path.components() {
            if matches!(component, Component::ParentDir) {
                return Err(ReadError::ParentDir {
                    path: path.to_path_buf(),
                });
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
) -> Result<Vec<u8>, ReadError> {
    check_parent_dir(parent_dir, path)?;

    let file = File::open(path).map_err(|source| ReadError::Io {
        operation: "could not open",
        source,
    })?;

    // Regular-file check: reject directories and other non-regular files
    // (devices, sockets) with a clear error. This runs after `File::open`,
    // so it does not prevent a blocking open on a FIFO; it only rejects a
    // FIFO once opened.
    let metadata = file.metadata().map_err(|source| ReadError::Io {
        operation: "could not stat",
        source,
    })?;
    if !metadata.is_file() {
        return Err(ReadError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }

    // Pre-allocation size cap: reject up front when the reported size exceeds
    // the cap, so an oversize file never gets buffered into memory.
    if metadata.len() > max_bytes {
        return Err(ReadError::TooLarge {
            reported: metadata.len(),
            max: max_bytes,
        });
    }

    // Enforce the cap during the read as well: metadata length can
    // under-report (procfs and sysfs files report size 0), so read at most
    // `max_bytes + 1` bytes and reject if more is actually returned.
    let mut buf = Vec::new();
    let mut limited = file.take(max_bytes + 1);
    limited
        .read_to_end(&mut buf)
        .map_err(|source| ReadError::Io {
            operation: "read failed",
            source,
        })?;
    if buf.len() > max_bytes as usize {
        return Err(ReadError::TooLargeDuringRead {
            reported: metadata.len(),
            max: max_bytes,
        });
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
) -> Result<Vec<u8>, ReadError> {
    check_parent_dir(parent_dir, path)?;

    let file = tokio::fs::File::open(path)
        .await
        .map_err(|source| ReadError::Io {
            operation: "could not open",
            source,
        })?;

    // Regular-file check: reject directories and other non-regular files
    // (devices, sockets) with a clear error. This runs after opening the
    // file, so it does not prevent a blocking open on a FIFO; it only
    // rejects a FIFO once opened.
    let metadata = file.metadata().await.map_err(|source| ReadError::Io {
        operation: "could not stat",
        source,
    })?;
    if !metadata.is_file() {
        return Err(ReadError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }

    // Pre-allocation size cap: reject up front when the reported size exceeds
    // the cap, so an oversize file never gets buffered into memory.
    if metadata.len() > max_bytes {
        return Err(ReadError::TooLarge {
            reported: metadata.len(),
            max: max_bytes,
        });
    }

    // Enforce the cap during the read as well: metadata length can
    // under-report (procfs and sysfs files report size 0), so read at most
    // `max_bytes + 1` bytes and reject if more is actually returned.
    let mut buf = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .await
        .map_err(|source| ReadError::Io {
            operation: "read failed",
            source,
        })?;
    if buf.len() > max_bytes as usize {
        return Err(ReadError::TooLargeDuringRead {
            reported: metadata.len(),
            max: max_bytes,
        });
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
            assert!(
                matches!(
                    err,
                    ReadError::TooLarge {
                        reported: size,
                        max
                    } if size == TEST_MAX + 1 && max == TEST_MAX
                ),
                "unexpected error: {err}"
            );
        }

        #[test]
        fn rejects_file_exceeding_default_cap() {
            let file = temp_file(&vec![b'x'; MAX_READ_FILE_BYTES as usize + 1]);
            let err = Reader::<Text>::secret_file()
                .read(file.path())
                .expect_err("oversize file should be rejected");
            assert!(
                matches!(
                    err,
                    ReadError::TooLarge {
                        reported,
                        max
                    } if reported == MAX_READ_FILE_BYTES + 1 && max == MAX_READ_FILE_BYTES
                ),
                "unexpected error: {err}"
            );
        }

        #[test]
        fn rejects_file_exceeding_default_config_cap() {
            let file = temp_file(&vec![b'x'; MAX_CONFIG_FILE_BYTES as usize + 1]);
            let err = Reader::<Text>::config_file()
                .read(file.path())
                .expect_err("oversize file should be rejected");
            assert!(
                matches!(
                    err,
                    ReadError::TooLarge {
                        reported,
                        max
                    } if reported == MAX_CONFIG_FILE_BYTES + 1 && max == MAX_CONFIG_FILE_BYTES
                ),
                "unexpected error: {err}"
            );
        }

        #[tokio::test]
        async fn bytes_rejects_file_exceeding_custom_cap() {
            let file = temp_file(b"x".repeat(TEST_MAX as usize + 1).as_slice());
            let err = Reader::<Bytes>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read_async(file.path())
                .await
                .expect_err("oversize file should be rejected");
            assert!(
                matches!(
                    err,
                    ReadError::TooLarge {
                        reported,
                        max
                    } if reported == TEST_MAX + 1 && max == TEST_MAX
                ),
                "unexpected error: {err}"
            );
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
                matches!(
                    err,
                    ReadError::TooLargeDuringRead { reported, max }
                        if reported == 0 && max == TEST_MAX
                ),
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
                assert!(
                    matches!(err, ReadError::ParentDir { .. }),
                    "unexpected error: {err}"
                );
            }
        }

        #[tokio::test]
        async fn bytes_rejects_parent_dir() {
            let err = Reader::<Bytes>::tls_material()
                .read_async("../secret")
                .await
                .expect_err("path with '..' component should be rejected");
            assert!(
                matches!(err, ReadError::ParentDir { .. }),
                "unexpected error: {err}"
            );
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
                    .is_err_and(|err| matches!(err, ReadError::ParentDir { .. })),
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
                assert!(
                    !matches!(err, ReadError::ParentDir { .. }),
                    "unexpected error: {err}"
                );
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
                matches!(err, ReadError::NotRegularFile { .. }),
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
                matches!(err, ReadError::NotRegularFile { .. }),
                "unexpected error: {err}"
            );
        }

        #[test]
        fn rejects_nonexistent_path() {
            let temp = tempfile::NamedTempFile::new().expect("failed to create temp file");
            let path = temp.path().to_path_buf();
            std::fs::remove_file(&path).expect("failed to remove temp file");
            assert!(matches!(
                Reader::<Text>::secret_file().read(&path),
                Err(ReadError::Io {
                    operation: "could not open",
                    ..
                })
            ));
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
            assert!(
                matches!(err, ReadError::InvalidUtf8(_)),
                "unexpected error: {err}"
            );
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
            assert!(
                matches!(
                    err,
                    ReadError::TooLarge {
                        reported,
                        max
                    } if reported == TEST_MAX + 1 && max == TEST_MAX
                ),
                "unexpected error: {err}"
            );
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
            assert!(
                matches!(err, ReadError::ParentDir { .. }),
                "unexpected error: {err}"
            );
        }

        #[tokio::test]
        async fn text_rejects_non_utf8_content() {
            let file = temp_file(&[0xFF, 0xFE]);
            let err = Reader::<Text>::secret_file()
                .read_async(file.path())
                .await
                .expect_err("non-UTF-8 content should be rejected");
            assert!(
                matches!(err, ReadError::InvalidUtf8(_)),
                "unexpected error: {err}"
            );
        }

        #[tokio::test]
        async fn text_rejects_directory() {
            let dir = tempfile::tempdir().expect("failed to create temp dir");
            let err = Reader::<Text>::secret_file()
                .read_async(dir.path())
                .await
                .expect_err("directory should be rejected");
            assert!(
                matches!(err, ReadError::NotRegularFile { .. }),
                "unexpected error: {err}"
            );
        }

        #[tokio::test]
        async fn text_rejects_nonexistent_path() {
            let temp = tempfile::NamedTempFile::new().expect("failed to create temp file");
            let path = temp.path().to_path_buf();
            std::fs::remove_file(&path).expect("failed to remove temp file");
            assert!(matches!(
                Reader::<Text>::secret_file().read_async(&path).await,
                Err(ReadError::Io {
                    operation: "could not open",
                    ..
                })
            ));
        }

        #[tokio::test]
        async fn bytes_rejects_file_exceeding_custom_cap() {
            let file = temp_file(b"x".repeat(TEST_MAX as usize + 1).as_slice());
            let err = Reader::<Bytes>::with_cap(TEST_MAX, ParentDirPolicy::Assembled)
                .read_async(file.path())
                .await
                .expect_err("oversize file should be rejected");
            assert!(
                matches!(
                    err,
                    ReadError::TooLarge {
                        reported,
                        max
                    } if reported == TEST_MAX + 1 && max == TEST_MAX
                ),
                "unexpected error: {err}"
            );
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
            assert!(
                matches!(err, ReadError::ParentDir { .. }),
                "unexpected error: {err}"
            );
        }

        #[tokio::test]
        async fn bytes_rejects_directory() {
            let dir = tempfile::tempdir().expect("failed to create temp dir");
            let err = Reader::<Bytes>::tls_material()
                .read_async(dir.path())
                .await
                .expect_err("directory should be rejected");
            assert!(
                matches!(err, ReadError::NotRegularFile { .. }),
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
            assert!(
                matches!(
                    err,
                    ReadError::TooLarge {
                        reported,
                        max
                    } if reported == MAX_READ_FILE_BYTES + 1 && max == MAX_READ_FILE_BYTES
                ),
                "unexpected error: {err}"
            );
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
                matches!(
                    err,
                    ReadError::TooLargeDuringRead { reported, max }
                        if reported == 0 && max == TEST_MAX
                ),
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
                matches!(
                    err,
                    ReadError::TooLargeDuringRead { reported, max }
                        if reported == 0 && max == TEST_MAX
                ),
                "expected during-read rejection, got: {err}"
            );
        }
    }

    mod error_display {
        use super::*;
        use std::io;

        #[test]
        fn parent_dir_and_not_regular_file_messages() {
            assert_eq!(
                ReadError::ParentDir {
                    path: PathBuf::from("../secret")
                }
                .to_string(),
                "path contains '..' component: '../secret'"
            );
            assert_eq!(
                ReadError::NotRegularFile {
                    path: PathBuf::from("/tmp/dir")
                }
                .to_string(),
                "not a regular file: '/tmp/dir'"
            );
        }

        #[test]
        fn too_large_messages() {
            assert_eq!(
                ReadError::TooLarge {
                    reported: 17,
                    max: 16
                }
                .to_string(),
                "file is 17 bytes, exceeds max 16"
            );
            assert_eq!(
                ReadError::TooLargeDuringRead {
                    reported: 0,
                    max: 16
                }
                .to_string(),
                "file exceeded max 16 bytes (metadata reported 0)."
            );
        }

        #[test]
        fn io_message_and_source() {
            let err = ReadError::Io {
                operation: "could not open",
                source: io::Error::from(io::ErrorKind::NotFound),
            };
            assert_eq!(err.to_string(), "could not open: entity not found");
            assert!(
                std::error::Error::source(&err)
                    .is_some_and(|source| { source.downcast_ref::<io::Error>().is_some() })
            );
            assert_eq!(
                ReadError::Io {
                    operation: "read failed",
                    source: io::Error::from(io::ErrorKind::Other),
                }
                .to_string(),
                "read failed: other error"
            );
        }

        #[test]
        fn invalid_utf8_message_and_source() {
            let err = ReadError::InvalidUtf8(String::from_utf8(vec![0xFF, 0xFE]).unwrap_err());
            assert!(err.to_string().starts_with("content is not valid UTF-8: "));
            assert!(
                std::error::Error::source(&err)
                    .is_some_and(|source| { source.downcast_ref::<FromUtf8Error>().is_some() })
            );
        }

        #[test]
        fn non_wrapped_variants_have_no_source() {
            assert!(
                std::error::Error::source(&ReadError::TooLarge {
                    reported: 17,
                    max: 16
                })
                .is_none()
            );
            assert!(
                std::error::Error::source(&ReadError::ParentDir {
                    path: PathBuf::from("../secret")
                })
                .is_none()
            );
        }
    }

    #[test]
    fn placeholder_constant_is_stable() {
        assert_eq!(REDACTED_PLACEHOLDER, "**********");
    }

    mod secret_string {
        use super::*;

        fn secret(s: &str) -> SecretString {
            SecretString::new(Rendered::literal(s))
        }

        #[test]
        fn as_str_returns_underlying_value() {
            assert_eq!(secret("s3cret").as_str(), "s3cret");
            assert_eq!(SecretString::new(Rendered::EMPTY).as_str(), "");
        }

        #[test]
        fn debug_is_quoted_placeholder_never_the_value() {
            let debug = format!("{:?}", secret("s3cret"));
            assert_eq!(debug, "\"**********\"");
            assert!(!debug.contains("s3cret"));
        }

        #[test]
        fn debug_of_empty_secret_is_still_placeholder() {
            let debug = format!("{:?}", SecretString::new(Rendered::EMPTY));
            assert_eq!(debug, "\"**********\"");
        }

        #[test]
        fn option_debug_none_has_no_placeholder() {
            let none: Option<SecretString> = None;
            let debug = format!("{none:?}");
            assert_eq!(debug, "None");
            assert!(!debug.contains(REDACTED_PLACEHOLDER));
        }

        #[test]
        fn option_debug_some_is_placeholder() {
            let some = Some(secret("s3cret"));
            let debug = format!("{some:?}");
            assert_eq!(debug, "Some(\"**********\")");
            assert!(!debug.contains("s3cret"));
        }
    }
}
