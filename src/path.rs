//! Parsing and extraction of dotted JSON paths
//! (`after.data.detections[0]` style) used by config validation and payload
//! lookups.

use serde_json::Value;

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
pub fn validate_path(path: &str) -> Result<(), String> {
    parse_path(path)
        .map(|_| ())
        .ok_or_else(|| format!("invalid path: {path:?}"))
}

/// Extract the value at a dotted path from a JSON payload.
///
/// Returns `None` for malformed paths, missing intermediates, missing leaves,
/// and non-object/non-array steps.
pub fn extract_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let segments = parse_path(path)?;
    let mut current = value;
    for segment in &segments {
        current = match segment {
            PathSegment::Field(field) => current.get(field)?,
            PathSegment::Index(index) => current.get(*index)?,
        };
    }
    Some(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extract_simple_path() {
        let value = json!({ "after": { "id": "1792172898.843291-4hxi8f" } });
        assert_eq!(
            extract_path(&value, "after.id"),
            Some(&json!("1792172898.843291-4hxi8f"))
        );
    }

    #[test]
    fn extract_nested_path() {
        let value = json!({ "after": { "data": { "objects": ["bird"] } } });
        assert_eq!(
            extract_path(&value, "after.data.objects"),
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
            extract_path(&value, "after.data.detections[0]"),
            Some(&json!("1792172898.045754-qydnh4"))
        );
    }

    #[test]
    fn extract_missing_intermediate() {
        let value = json!({ "after": {} });
        assert_eq!(extract_path(&value, "after.nope.id"), None);
    }

    #[test]
    fn extract_missing_leaf() {
        let value = json!({ "after": { "id": "abc" } });
        assert_eq!(extract_path(&value, "after.severity"), None);
    }

    #[test]
    fn extract_non_object_or_array_step() {
        assert_eq!(extract_path(&json!("plain string"), "a"), None);
        assert_eq!(extract_path(&json!({ "a": {} }), "a[0]"), None);
        assert_eq!(extract_path(&json!({ "a": [1] }), "a[0].b"), None);
    }

    #[test]
    fn extract_rejects_malformed_paths() {
        let value = json!({ "a": { "b": [1, 2] } });
        assert_eq!(extract_path(&value, ""), None);
        assert_eq!(extract_path(&value, "a..b"), None);
        assert_eq!(extract_path(&value, "a[b]"), None);
        assert_eq!(extract_path(&value, "a[1"), None);
        assert_eq!(extract_path(&value, "a[]"), None);
        assert_eq!(extract_path(&value, "a[-1]"), None);
        assert_eq!(extract_path(&value, "a[0][1]"), None);
        assert_eq!(extract_path(&value, "[0]"), None);
    }

    #[test]
    fn validate_path_accepts_and_rejects() {
        assert!(validate_path("after.data.detections[0]").is_ok());
        assert!(validate_path("after.id").is_ok());
        assert!(validate_path("").is_err());
        assert!(validate_path("a..b").is_err());
        assert!(validate_path("a[x]").is_err());
    }
}
