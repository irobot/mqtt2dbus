//! Parsing and extraction of dotted JSON paths
//! (`after.data.detections[0]` style) for config validation and payload
//! lookups. The grammar is defined by `parse_path`; `DottedPath`
//! construction does not validate it, so config validation must call
//! `validate_path`. Lookups take the JSON value by reference and hold no
//! shared state; `key_at` may log a `warn!` for unusable values.

use std::fmt;

use serde::Deserialize;
use serde_json::Value;
use tracing::warn;

/// Dotted JSON path from a topic rule's `event_key`, `renotify_on`, or
/// `ignore` fields (`after.data.detections[0]` style).
///
/// Never template-rendered, so payload data cannot influence the lookup
/// path; field names are matched verbatim and case-sensitively.
/// Construction (deserialization or `From`) does *not* validate the
/// syntax — call [`validate_path`] at config-load time. Unvalidated
/// paths simply return `None` from [`value_at`] and [`key_at`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(transparent)]
pub(crate) struct DottedPath(String);

impl DottedPath {
    /// The dotted path exactly as written in config.
    ///
    /// Returns the path text verbatim (`after.data.detections[0]` style),
    /// as supplied in the config file. Reading it does not validate the
    /// path syntax, so an unvalidated path may still fail to resolve;
    /// validate the path separately before relying on lookups.
    pub(crate) fn as_str(&self) -> &str {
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
/// at the topic rule's `event_key` path.
///
/// Identity is scoped per rule: dedup state lives in each rule's own
/// [`crate::emit::EventStore`], and retained-payload records in
/// [`crate::active::ActiveEvents`] are keyed by (`RuleIndex`, `EventKey`),
/// so the same key string under two rules never collides.
///
/// Production resolution goes through [`key_at`]; the `From` impls build
/// an unchecked key from an already-known string.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct EventKey(String);

impl EventKey {
    #[cfg(test)]
    /// The event key as a plain string.
    ///
    /// Returns the stringified form of the payload value this key was
    /// resolved from: the string itself for string values, or the display
    /// form of a number or boolean. Two keys are equal exactly when these
    /// strings match, which is how dedup distinguishes distinct events.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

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

/// One step of a dotted path after expansion: `Field` is an object-key
/// lookup and `Index` is an array-element lookup. A component such as
/// `detections[0]` expands to `Field("detections")` then `Index(0)`.
#[derive(Debug)]
enum PathSegment {
    Field(String),
    Index(usize),
}

/// Parse a dotted path (`after.data.detections[0]` style) into segments.
///
/// Splits on `.` into components. Each component is a field name,
/// optionally followed by exactly one trailing `[N]`; that component
/// expands to a `Field(name)` segment followed by an `Index(N)` segment.
/// `N` must be a non-empty unsigned decimal integer that fits in a
/// `usize`. Empty components, empty field names before `[` (including
/// bare `[N]`), a missing `]`, a second bracket, and non-numeric,
/// negative, or overflowing indices are rejected. A field name is any
/// non-empty text before the first `[` (the whole component when there
/// is none), matched verbatim.
fn parse_path(path: &str) -> Option<Vec<PathSegment>> {
    let mut segments = Vec::new();
    for part in path.split('.') {
        if let Some(bracket) = part.find('[') {
            let field = &part[..bracket];
            let index_suffix = &part[bracket + 1..];
            if field.is_empty() || !index_suffix.ends_with(']') {
                return None;
            }
            let index: usize = index_suffix[..index_suffix.len() - 1].parse().ok()?;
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

/// Validate that a dotted path is syntactically parseable, as checked at
/// config-load time.
///
/// Returns `Ok(())` if and only if `parse_path` accepts the path. The
/// `Err` value is generic (`invalid path: …`) and does not identify the
/// defect, so callers that report the failure should add their own
/// context. Syntax only: this does not check that the path resolves in
/// any particular payload.
pub(crate) fn validate_path(path: &DottedPath) -> Result<(), String> {
    parse_path(path.as_str())
        .map(|_| ())
        .ok_or_else(|| format!("invalid path: {path:?}"))
}

/// Return a reference to the value at a dotted path in a JSON payload,
/// borrowing from `root`.
///
/// A present `null` returns `Some(&Value::Null)`; only absent values
/// return `None`. `Field` steps apply only to objects and `Index` steps
/// only to arrays, in bounds. Missing intermediates or leaves, wrong-kind
/// steps, out-of-bounds indices, and malformed paths all return `None`.
/// This function does not log on failure.
pub(crate) fn value_at<'a>(root: &'a Value, path: &DottedPath) -> Option<&'a Value> {
    let segments = parse_path(path.as_str())?;
    let mut current = root;
    for segment in &segments {
        current = match segment {
            PathSegment::Field(field) => current.get(field)?,
            PathSegment::Index(index) => current.get(*index)?,
        };
    }
    Some(current)
}

/// Resolve a dotted path and coerce the value at it to an [`EventKey`].
///
/// Coercion rules:
/// - String values are used as-is (including the empty string).
/// - Numbers and booleans are stringified with `Display` (e.g. `42` →
///   `"42"`, `1792172900.5` → `"1792172900.5"`, `true` → `"true"`).
///   Coercion is type-erasing: the number `42` and the string `"42"`
///   produce the same `EventKey`.
/// - Objects, arrays, and `null` values return `None` and log a `warn!`.
///
/// A path that does not resolve (or is malformed) also returns `None` and
/// logs a `warn!`. All failure causes are indistinguishable in the
/// return value; only the log distinguishes them.
pub(crate) fn key_at(root: &Value, path: &DottedPath) -> Option<EventKey> {
    match value_at(root, path) {
        None => {
            warn!(
                path = ?path,
                reason = "did not resolve in payload",
                "event key path unusable"
            );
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
            warn!(
                path = ?path,
                value_kind = kind,
                reason = "resolved to a non-scalar JSON value; it cannot be used as a dedup key",
                "event key path unusable"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dotted(s: &str) -> DottedPath {
        DottedPath(s.to_string())
    }

    #[test]
    fn value_at_simple_path() {
        let value = json!({ "after": { "id": "1792172898.843291-4hxi8f" } });
        assert_eq!(
            value_at(&value, &dotted("after.id")),
            Some(&json!("1792172898.843291-4hxi8f"))
        );
    }

    #[test]
    fn value_at_nested_path() {
        let value = json!({ "after": { "data": { "objects": ["bird"] } } });
        assert_eq!(
            value_at(&value, &dotted("after.data.objects")),
            Some(&json!(["bird"]))
        );
    }

    #[test]
    fn value_at_array_index() {
        let value = json!({
            "after": {
                "data": {
                    "detections": ["1792172898.045754-qydnh4"],
                },
            },
        });
        assert_eq!(
            value_at(&value, &dotted("after.data.detections[0]")),
            Some(&json!("1792172898.045754-qydnh4"))
        );
    }

    #[test]
    fn value_at_missing_intermediate() {
        let value = json!({ "after": {} });
        assert_eq!(value_at(&value, &dotted("after.nope.id")), None);
    }

    #[test]
    fn value_at_missing_leaf() {
        let value = json!({ "after": { "id": "abc" } });
        assert_eq!(value_at(&value, &dotted("after.severity")), None);
    }

    #[test]
    fn value_at_non_object_or_array_step() {
        assert_eq!(value_at(&json!("plain string"), &dotted("a")), None);
        assert_eq!(value_at(&json!({ "a": {} }), &dotted("a[0]")), None);
        assert_eq!(value_at(&json!({ "a": [1] }), &dotted("a[0].b")), None);
    }

    #[test]
    fn value_at_rejects_malformed_paths() {
        let value = json!({ "a": { "b": [1, 2] } });
        assert_eq!(value_at(&value, &dotted("")), None);
        assert_eq!(value_at(&value, &dotted("a..b")), None);
        assert_eq!(value_at(&value, &dotted("a[b]")), None);
        assert_eq!(value_at(&value, &dotted("a[1")), None);
        assert_eq!(value_at(&value, &dotted("a[]")), None);
        assert_eq!(value_at(&value, &dotted("a[-1]")), None);
        assert_eq!(value_at(&value, &dotted("a[0][1]")), None);
        assert_eq!(value_at(&value, &dotted("[0]")), None);
    }

    #[test]
    fn event_key_as_str() {
        let key = key_at(&json!({ "id": 42 }), &dotted("id")).unwrap();
        assert_eq!(key.as_str(), "42");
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
        assert_eq!(key_at(&value, &dotted("s")), Some("abc".into()));
        assert_eq!(key_at(&value, &dotted("i")), Some("42".into()));
        assert_eq!(key_at(&value, &dotted("f")), Some("1792172900.5".into()));
        assert_eq!(key_at(&value, &dotted("t")), Some("true".into()));
        assert_eq!(key_at(&value, &dotted("falsy")), Some("false".into()));
    }

    #[test]
    fn key_at_rejects_composite_and_null_values() {
        let value = json!({
            "obj": { "id": "1" },
            "arr": [1, 2],
            "nil": null,
        });
        assert_eq!(key_at(&value, &dotted("obj")), None);
        assert_eq!(key_at(&value, &dotted("arr")), None);
        assert_eq!(key_at(&value, &dotted("nil")), None);
    }

    #[test]
    fn key_at_returns_none_for_unresolvable_paths() {
        let value = json!({ "after": { "id": "abc" } });
        assert_eq!(key_at(&value, &dotted("after.missing")), None);
        assert_eq!(key_at(&value, &dotted("a..b")), None);
    }

    #[test]
    fn validate_path_accepts_and_rejects() {
        assert!(validate_path(&dotted("after.data.detections[0]")).is_ok());
        assert!(validate_path(&dotted("after.id")).is_ok());
        assert!(validate_path(&dotted("")).is_err());
        assert!(validate_path(&dotted("a..b")).is_err());
        assert!(validate_path(&dotted("a[x]")).is_err());
    }
}
