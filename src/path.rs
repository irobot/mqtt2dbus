//! Parsing and extraction of dotted JSON paths
//! (`after.data.detections[0]` style) used by config validation and payload
//! lookups.

use std::fmt;

use serde::Deserialize;
use serde_json::Value;
use tracing::warn;

/// Dotted JSON path from a topic rule's `event_key`/`renotify_on` fields
/// (`after.data.detections[0]` style). Never template-rendered: values of
/// this type reach [`key_at`]/[`value_at`] verbatim.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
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
pub fn key_at(value: &Value, path: &DottedPath) -> Option<EventKey> {
    match value_at(value, path) {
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

    fn p(s: &str) -> DottedPath {
        DottedPath(s.to_string())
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
