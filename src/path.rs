//! Parsing and extraction of dotted JSON paths
//! (`after.data.detections[0]` style) used by config validation and payload
//! lookups.

use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::Deserialize;
use serde_json::Value;
use tracing::warn;

/// Dotted JSON path from a topic rule's `event_key`/`renotify_on` fields
/// (`after.data.detections[0]` style). Never template-rendered: values of
/// this type reach [`key_at`]/[`value_at`] verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(transparent)]
pub struct DottedPath(String);

impl DottedPath {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DottedPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for DottedPath {
    fn from(s: &str) -> Self {
        DottedPath(s.to_string())
    }
}

impl From<String> for DottedPath {
    fn from(s: String) -> Self {
        DottedPath(s)
    }
}

/// Event key resolved from a payload via [`key_at`]: the stringified value
/// at the topic rule's `event_key` path. Used as the dedup key in
/// [`crate::emit::EventStore`] and as the namespace for retained-payload
/// records in [`crate::active::ActiveEvents`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EventKey(String);

impl fmt::Display for EventKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for EventKey {
    fn from(s: &str) -> Self {
        EventKey(s.to_string())
    }
}

impl From<String> for EventKey {
    fn from(s: String) -> Self {
        EventKey(s)
    }
}

/// One segment of a dotted path.
#[derive(Debug)]
enum PathSegment {
    Field(String),
    Index(usize),
}

/// Parse a dotted path (`after.data.detections[0]` style) into segments.
///
/// Splits on `.`; a segment may carry a trailing `[N]` integer array index.
/// Empty segments, empty fields before `[N]`, and malformed indices are
/// rejected.
fn parse_path(path: &str) -> Option<Vec<PathSegment>> {
    let mut segments = Vec::new();
    for part in path.split('.') {
        if let Some(bracket) = part.find('[') {
            let field = &part[..bracket];
            let rest = &part[bracket + 1..];
            if field.is_empty() || !rest.ends_with(']') {
                return None;
            }
            let index: usize = rest[..rest.len() - 1].parse().ok()?;
            segments.push(PathSegment::Field(field.to_string()));
            segments.push(PathSegment::Index(index));
        } else {
            if part.is_empty() {
                return None;
            }
            segments.push(PathSegment::Field(part.to_string()));
        }
    }
    if segments.is_empty() {
        return None;
    }
    Some(segments)
}

/// Validate a dotted path at config-load time. Returns an error describing
/// the problem when the path cannot be parsed.
pub fn validate_path(path: &DottedPath) -> Result<(), String> {
    parse_path(path.as_str())
        .map(|_| ())
        .ok_or_else(|| format!("invalid path: {path:?}"))
}

/// Return a reference to the value at a dotted path in a JSON payload.
///
/// Returns `None` for malformed paths, missing intermediates, missing leaves,
/// and non-object/non-array steps.
pub fn value_at<'a>(value: &'a Value, path: &DottedPath) -> Option<&'a Value> {
    let segments = parse_path(path.as_str())?;
    let mut current = value;
    for segment in &segments {
        current = match segment {
            PathSegment::Field(field) => current.get(field)?,
            PathSegment::Index(index) => current.get(*index)?,
        };
    }
    Some(current)
}

/// Outcome of feeding one occurrence into a [`RateLimitedWarn`].
enum WarnOutcome {
    /// Log the warning verbatim.
    Log,
    /// Log a summary of this many suppressed occurrences.
    Summarize(usize),
    /// Drop the warning silently.
    Suppress,
}

/// Occurrence counter that logs the first `burst` occurrences verbatim and
/// then emits a summary warn for each block of `interval` suppressed
/// occurrences, bounding the log volume from a misconfigured or hostile
/// payload source. The counter is a monotonic `AtomicUsize` and is never
/// reset; counter wrap-around (once per ~2^64 occurrences) would only
/// distort a single summary.
struct RateLimitedWarn {
    count: AtomicUsize,
    burst: usize,
    interval: usize,
}

impl RateLimitedWarn {
    const fn new(burst: usize, interval: usize) -> Self {
        Self {
            count: AtomicUsize::new(0),
            burst,
            interval,
        }
    }

    fn record(&self) -> WarnOutcome {
        let n = self.count.fetch_add(1, Ordering::Relaxed);
        let n = n.wrapping_add(1); // 1-based occurrence number
        if n <= self.burst {
            WarnOutcome::Log
        } else {
            let suppressed = n - self.burst;
            if suppressed.is_multiple_of(self.interval) {
                WarnOutcome::Summarize(suppressed)
            } else {
                WarnOutcome::Suppress
            }
        }
    }
}

/// Global limiter shared by both `key_at` warn branches, so a single
/// pathological payload source cannot flood the log from either branch.
static KEY_AT_WARN: RateLimitedWarn = RateLimitedWarn::new(10, 100);

/// Resolve a dotted path and coerce the value at it to a string key.
///
/// Coercion rules:
/// - String values are used as-is.
/// - Numbers and booleans are stringified (e.g. `42` → `"42"`,
///   `true` → `"true"`).
/// - Objects, arrays, and `null` values return `None` and log a `warn!`.
///   An object-valued (or array-valued) event key is a configuration error;
///   silently stringifying it caused silent dedup failure, so it is rejected
///   instead.
///
/// A path that does not resolve (or is malformed) also returns `None` and
/// logs a `warn!`.
///
/// Both warn paths are rate-limited via [`KEY_AT_WARN`]: the initial burst of
/// occurrences logs verbatim, and further occurrences are reported as periodic
/// summaries rather than one `warn!` per occurrence.
pub fn key_at(value: &Value, path: &DottedPath) -> Option<EventKey> {
    match value_at(value, path) {
        None => {
            log_key_at_warn(path, "did not resolve in payload");
            None
        }
        Some(Value::String(s)) => Some(EventKey::from(s.as_str())),
        Some(Value::Number(n)) => Some(EventKey::from(n.to_string())),
        Some(Value::Bool(b)) => Some(EventKey::from(b.to_string())),
        Some(other) => {
            let kind = match other {
                Value::Object(_) => "object",
                Value::Array(_) => "array",
                Value::Null => "null",
                _ => unreachable!("scalar variants handled above"),
            };
            log_key_at_warn(
                path,
                &format!(
                    "resolved to a non-scalar JSON value ({kind}); it cannot be used as a dedup key"
                ),
            );
            None
        }
    }
}

/// Logs one `key_at` warning subject to [`KEY_AT_WARN`] rate limiting.
/// `detail` distinguishes the two warning conditions.
fn log_key_at_warn(path: &DottedPath, detail: &str) {
    match KEY_AT_WARN.record() {
        WarnOutcome::Log => {
            warn!("event key path {path:?} {detail}");
        }
        WarnOutcome::Summarize(n) => {
            warn!(
                "event key path {path:?} warnings rate-limited: \
                 {n} more occurrence(s) suppressed since last report"
            );
        }
        WarnOutcome::Suppress => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn p(s: &str) -> DottedPath {
        DottedPath(s.to_string())
    }

    #[test]
    fn rate_limited_warn_state_machine() {
        // Uses a fresh instance rather than the production `KEY_AT_WARN`
        // static, which is global and not reset between tests.
        let lw = RateLimitedWarn::new(3, 2);
        assert!(matches!(lw.record(), WarnOutcome::Log));
        assert!(matches!(lw.record(), WarnOutcome::Log));
        assert!(matches!(lw.record(), WarnOutcome::Log));
        assert!(matches!(lw.record(), WarnOutcome::Suppress));
        assert!(matches!(lw.record(), WarnOutcome::Summarize(2)));
        assert!(matches!(lw.record(), WarnOutcome::Suppress));
        assert!(matches!(lw.record(), WarnOutcome::Summarize(4)));
    }

    #[test]
    fn extract_simple_path() {
        let value = json!({ "after": { "id": "1792172898.843291-4hxi8f" } });
        assert_eq!(
            value_at(&value, &p("after.id")),
            Some(&json!("1792172898.843291-4hxi8f"))
        );
    }

    #[test]
    fn extract_nested_path() {
        let value = json!({ "after": { "data": { "objects": ["bird"] } } });
        assert_eq!(
            value_at(&value, &p("after.data.objects")),
            Some(&json!(["bird"]))
        );
    }

    #[test]
    fn extract_array_index() {
        let value = json!({
            "after": {
                "data": {
                    "detections": ["1792172898.045754-qydnh4"],
                },
            },
        });
        assert_eq!(
            value_at(&value, &p("after.data.detections[0]")),
            Some(&json!("1792172898.045754-qydnh4"))
        );
    }

    #[test]
    fn extract_missing_intermediate() {
        let value = json!({ "after": {} });
        assert_eq!(value_at(&value, &p("after.nope.id")), None);
    }

    #[test]
    fn extract_missing_leaf() {
        let value = json!({ "after": { "id": "abc" } });
        assert_eq!(value_at(&value, &p("after.severity")), None);
    }

    #[test]
    fn extract_non_object_or_array_step() {
        assert_eq!(value_at(&json!("plain string"), &p("a")), None);
        assert_eq!(value_at(&json!({ "a": {} }), &p("a[0]")), None);
        assert_eq!(value_at(&json!({ "a": [1] }), &p("a[0].b")), None);
    }

    #[test]
    fn extract_rejects_malformed_paths() {
        let value = json!({ "a": { "b": [1, 2] } });
        assert_eq!(value_at(&value, &p("")), None);
        assert_eq!(value_at(&value, &p("a..b")), None);
        assert_eq!(value_at(&value, &p("a[b]")), None);
        assert_eq!(value_at(&value, &p("a[1")), None);
        assert_eq!(value_at(&value, &p("a[]")), None);
        assert_eq!(value_at(&value, &p("a[-1]")), None);
        assert_eq!(value_at(&value, &p("a[0][1]")), None);
        assert_eq!(value_at(&value, &p("[0]")), None);
    }

    #[test]
    fn key_at_coerces_scalars() {
        let value = json!({
            "s": "abc",
            "i": 42,
            "f": 1792172900.5,
            "t": true,
            "falsy": false,
        });
        assert_eq!(key_at(&value, &p("s")), Some("abc".into()));
        assert_eq!(key_at(&value, &p("i")), Some("42".into()));
        assert_eq!(key_at(&value, &p("f")), Some("1792172900.5".into()));
        assert_eq!(key_at(&value, &p("t")), Some("true".into()));
        assert_eq!(key_at(&value, &p("falsy")), Some("false".into()));
    }

    #[test]
    fn key_at_rejects_composite_and_null_values() {
        let value = json!({
            "obj": { "id": "1" },
            "arr": [1, 2],
            "nil": null,
        });
        assert_eq!(key_at(&value, &p("obj")), None);
        assert_eq!(key_at(&value, &p("arr")), None);
        assert_eq!(key_at(&value, &p("nil")), None);
    }

    #[test]
    fn key_at_returns_none_for_unresolvable_paths() {
        let value = json!({ "after": { "id": "abc" } });
        assert_eq!(key_at(&value, &p("after.missing")), None);
        assert_eq!(key_at(&value, &p("a..b")), None);
    }

    #[test]
    fn validate_path_accepts_and_rejects() {
        assert!(validate_path(&p("after.data.detections[0]")).is_ok());
        assert!(validate_path(&p("after.id")).is_ok());
        assert!(validate_path(&p("")).is_err());
        assert!(validate_path(&p("a..b")).is_err());
        assert!(validate_path(&p("a[x]")).is_err());
    }
}
