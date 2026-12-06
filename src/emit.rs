//! Dedup and per-key state for notification emission.
//!
//! [`EventStore`] decides whether a notification for a dedup key should be
//! emitted and retains per-key state (last notified values plus a retained
//! payload). Instances live on the MQTT event-loop task only; payloads are
//! processed sequentially there, so no locking is required.
//!
//! The retained payload is not yet consumed by any reader; it is exposed in
//! a `debug!` log on suppression and is the intended input for click-time
//! action rendering in a later increment.

use std::{collections::HashMap, time::Instant};

use serde_json::Value;
use tracing::{debug, warn};

pub use crate::config::RetainStrategy;
use crate::path::extract_path;

/// Maximum number of dedup keys tracked simultaneously. Insertions past this
/// cap evict the entry with the oldest `seen_at`.
const MAX_TRACKED_KEYS: usize = 4096;

/// Per-key state maintained by the event store.
struct EventEntry {
    /// Values extracted at the `renotify_on` paths at the time of the last
    /// emit. A path missing from the payload is stored as `Value::Null`.
    last_values: HashMap<String, Value>,
    /// The full payload retained per [`RetainStrategy`].
    payload: Value,
    /// Time of the most recent observation (emit or suppression) for this key.
    seen_at: Instant,
}

/// Why a notification was suppressed.
#[derive(Debug)]
pub enum SuppressReason {
    /// The key was already seen and the topic configures no `renotify_on`
    /// paths.
    NoRenotifyPaths,
    /// Every `renotify_on` value equals its value at the last emit.
    ValuesUnchanged,
}

/// Outcome of [`EventStore::decide`].
#[derive(Debug)]
pub enum EmitDecision {
    Emit,
    Suppress { reason: SuppressReason },
}

#[derive(Default)]
pub struct EventStore {
    entries: HashMap<String, EventEntry>,
}

impl EventStore {
    /// Decide whether a payload for `dedup_key` should be emitted.
    ///
    /// Semantics:
    /// - Key extraction failure fails open: emits and does not create an
    ///   entry, so a misconfigured path cannot silently swallow notifications.
    /// - First sighting of a key emits and creates an entry.
    /// - A known key emits only when some `renotify_on` path's extracted value
    ///   differs from the value recorded at the last emit; extracted values
    ///   are compared individually, never whole payloads.
    /// - On emit, `last_values` and `payload` are refreshed (per `retain`)
    ///   and `seen_at` is updated. On suppression, only `seen_at` is updated.
    pub fn decide(
        &mut self,
        topic_pattern: &str,
        dedup_key: &str,
        renotify_on: &[String],
        retain: RetainStrategy,
        payload: &Value,
    ) -> EmitDecision {
        let key = match extract_path(payload, dedup_key) {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => {
                warn!(
                    "dedup key path {dedup_key:?} did not resolve in payload \
                     (topic {topic_pattern:?}); emitting without dedup"
                );
                return EmitDecision::Emit;
            }
        };

        match self.entries.get_mut(&key) {
            None => {
                self.insert_entry(&key, renotify_on, payload);
                EmitDecision::Emit
            }
            Some(entry) => {
                if renotify_on.is_empty() {
                    entry.seen_at = Instant::now();
                    debug!(
                        key = %key,
                        retained_payload = ?entry.payload,
                        "suppressed duplicate notification"
                    );
                    return EmitDecision::Suppress {
                        reason: SuppressReason::NoRenotifyPaths,
                    };
                }
                let changed = renotify_on.iter().any(|path| {
                    let current = extract_path(payload, path).unwrap_or(&Value::Null);
                    let stored = entry.last_values.get(path).unwrap_or(&Value::Null);
                    current != stored
                });
                entry.seen_at = Instant::now();
                if changed {
                    entry.last_values = renotify_on
                        .iter()
                        .map(|path| {
                            (
                                path.clone(),
                                extract_path(payload, path).cloned().unwrap_or(Value::Null),
                            )
                        })
                        .collect();
                    match retain {
                        // The entry already carries the payload from the first
                        // sighting; nothing to update.
                        RetainStrategy::First => {}
                        RetainStrategy::Last => entry.payload = payload.clone(),
                    }
                    EmitDecision::Emit
                } else {
                    debug!(
                        key = %key,
                        retained_payload = ?entry.payload,
                        "suppressed duplicate notification (renotify values unchanged)"
                    );
                    EmitDecision::Suppress {
                        reason: SuppressReason::ValuesUnchanged,
                    }
                }
            }
        }
    }

    fn insert_entry(&mut self, key: &str, renotify_on: &[String], payload: &Value) {
        if self.entries.len() >= MAX_TRACKED_KEYS {
            let oldest_key = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.seen_at)
                .map(|(key, _)| key.clone());
            if let Some(oldest_key) = oldest_key {
                self.entries.remove(&oldest_key);
            }
        }
        let last_values = renotify_on
            .iter()
            .map(|path| {
                (
                    path.clone(),
                    extract_path(payload, path).cloned().unwrap_or(Value::Null),
                )
            })
            .collect();
        self.entries.insert(
            key.to_string(),
            EventEntry {
                last_values,
                payload: payload.clone(),
                seen_at: Instant::now(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn frigate_event(id: &str, event_type: &str, severity: &str, end_time: Value) -> Value {
        json!({
            "type": event_type,
            "after": {
                "id": id,
                "camera": "BackyardCam",
                "severity": severity,
                "end_time": end_time,
                "data": {
                    "detections": ["1792172898.045754-qydnh4"],
                    "objects": ["bird"],
                },
            },
        })
    }

    fn is_emit(decision: &EmitDecision) -> bool {
        matches!(decision, EmitDecision::Emit)
    }

    fn reason_of(decision: &EmitDecision) -> Option<SuppressReason> {
        match decision {
            EmitDecision::Emit => None,
            EmitDecision::Suppress { reason } => Some(match reason {
                SuppressReason::NoRenotifyPaths => SuppressReason::NoRenotifyPaths,
                SuppressReason::ValuesUnchanged => SuppressReason::ValuesUnchanged,
            }),
        }
    }

    #[test]
    fn first_sighting_emits_identical_repeat_suppresses() {
        let mut store = EventStore::default();
        let payload = frigate_event("event-a", "new", "detection", json!(null));
        let renotify: Vec<String> = Vec::new();

        assert!(is_emit(&store.decide(
            "frigate/events",
            "after.id",
            &renotify,
            RetainStrategy::default(),
            &payload
        )));
        assert!(matches!(
            reason_of(&store.decide(
                "frigate/events",
                "after.id",
                &renotify,
                RetainStrategy::default(),
                &payload
            )),
            Some(SuppressReason::NoRenotifyPaths)
        ));

        let other = frigate_event("event-b", "new", "detection", json!(null));
        assert!(is_emit(&store.decide(
            "frigate/events",
            "after.id",
            &renotify,
            RetainStrategy::default(),
            &other
        )));
        assert_eq!(store.entries.len(), 2);
    }

    #[test]
    fn renotify_on_severity_change() {
        let mut store = EventStore::default();
        let renotify = paths(&["after.severity"]);
        let new_event = frigate_event("event-a", "new", "detection", json!(null));
        assert!(is_emit(&store.decide(
            "frigate/events",
            "after.id",
            &renotify,
            RetainStrategy::default(),
            &new_event
        )));

        // Same severity, changed timestamp field: suppress (core regression case).
        let update_same_severity = json!({
            "type": "update",
            "after": {
                "id": "event-a",
                "camera": "BackyardCam",
                "severity": "detection",
                "end_time": null,
                "start_time": 1792172900.5,
            },
        });
        assert!(matches!(
            reason_of(&store.decide(
                "frigate/events",
                "after.id",
                &renotify,
                RetainStrategy::default(),
                &update_same_severity
            )),
            Some(SuppressReason::ValuesUnchanged)
        ));

        // Escalated severity: emit.
        let escalated = frigate_event("event-a", "update", "alert", json!(null));
        assert!(is_emit(&store.decide(
            "frigate/events",
            "after.id",
            &renotify,
            RetainStrategy::default(),
            &escalated
        )));
        assert_eq!(
            store.entries["event-a"].last_values["after.severity"],
            json!("alert")
        );
    }

    #[test]
    fn renotify_on_missing_to_value_transitions() {
        let mut store = EventStore::default();
        let renotify = paths(&["after.end_time"]);

        // end_time missing at first sighting: stored as Null.
        let new_event = frigate_event("event-a", "new", "detection", json!(null));
        assert!(is_emit(&store.decide(
            "frigate/events",
            "after.id",
            &renotify,
            RetainStrategy::default(),
            &new_event
        )));

        // end_time now present: value -> differs from Null -> emit.
        let with_end = frigate_event("event-a", "update", "detection", json!(1792172909.0));
        assert!(is_emit(&store.decide(
            "frigate/events",
            "after.id",
            &renotify,
            RetainStrategy::default(),
            &with_end
        )));

        // end_time back to missing: value -> missing -> emit.
        let end_removed = frigate_event("event-a", "update", "detection", json!(null));
        assert!(is_emit(&store.decide(
            "frigate/events",
            "after.id",
            &renotify,
            RetainStrategy::default(),
            &end_removed
        )));

        // Repeating the missing state: suppress.
        assert!(matches!(
            reason_of(&store.decide(
                "frigate/events",
                "after.id",
                &renotify,
                RetainStrategy::default(),
                &end_removed
            )),
            Some(SuppressReason::ValuesUnchanged)
        ));
    }

    #[test]
    fn retain_first_keeps_original_payload() {
        let mut store = EventStore::default();
        let renotify = paths(&["after.severity"]);
        let first = frigate_event("event-a", "new", "detection", json!(null));
        store.decide(
            "frigate/events",
            "after.id",
            &renotify,
            RetainStrategy::First,
            &first,
        );
        let second = frigate_event("event-a", "update", "alert", json!(null));
        assert!(is_emit(&store.decide(
            "frigate/events",
            "after.id",
            &renotify,
            RetainStrategy::First,
            &second
        )));
        assert_eq!(
            store.entries["event-a"].payload["after"]["severity"],
            json!("detection")
        );
    }

    #[test]
    fn retain_last_overwrites_payload() {
        let mut store = EventStore::default();
        let renotify = paths(&["after.severity"]);
        let first = frigate_event("event-a", "new", "detection", json!(null));
        store.decide(
            "frigate/events",
            "after.id",
            &renotify,
            RetainStrategy::Last,
            &first,
        );
        let second = frigate_event("event-a", "update", "alert", json!(null));
        store.decide(
            "frigate/events",
            "after.id",
            &renotify,
            RetainStrategy::Last,
            &second,
        );
        assert_eq!(
            store.entries["event-a"].payload["after"]["severity"],
            json!("alert")
        );
    }

    #[test]
    fn suppressed_message_does_not_touch_last_values_or_payload() {
        let mut store = EventStore::default();
        let renotify = paths(&["after.severity"]);
        let first = frigate_event("event-a", "new", "detection", json!(null));
        store.decide(
            "frigate/events",
            "after.id",
            &renotify,
            RetainStrategy::Last,
            &first,
        );
        // Same severity, different camera field: suppressed; last_values must
        // still describe the last *notified* state.
        let suppressed = frigate_event("event-a", "update", "detection", json!(1792172909.0));
        assert!(
            reason_of(&store.decide(
                "frigate/events",
                "after.id",
                &renotify,
                RetainStrategy::Last,
                &suppressed
            ))
            .is_some()
        );
        assert_eq!(
            store.entries["event-a"].payload["after"]["severity"],
            json!("detection")
        );
    }

    #[test]
    fn missing_dedup_key_path_fails_open_without_entry() {
        let mut store = EventStore::default();
        let payload = frigate_event("event-a", "new", "detection", json!(null));
        let decision = store.decide(
            "frigate/events",
            "after.nonexistent",
            &paths(&[]),
            RetainStrategy::default(),
            &payload,
        );
        assert!(is_emit(&decision));
        assert!(store.entries.is_empty());
    }

    #[test]
    fn eviction_removes_oldest_seen_at() {
        let mut store = EventStore::default();
        let renotify: Vec<String> = Vec::new();
        for i in 0..MAX_TRACKED_KEYS {
            let payload = frigate_event(&format!("event-{i:05}"), "new", "detection", json!(null));
            store.decide(
                "frigate/events",
                "after.id",
                &renotify,
                RetainStrategy::default(),
                &payload,
            );
        }
        assert_eq!(store.entries.len(), MAX_TRACKED_KEYS);
        assert!(store.entries.contains_key("event-00000"));

        let overflow = frigate_event("event-overflow", "new", "detection", json!(null));
        store.decide(
            "frigate/events",
            "after.id",
            &renotify,
            RetainStrategy::default(),
            &overflow,
        );
        assert_eq!(store.entries.len(), MAX_TRACKED_KEYS);
        assert!(!store.entries.contains_key("event-00000"));
        assert!(store.entries.contains_key("event-overflow"));
    }

    #[test]
    fn new_update_end_sequence_with_second_id() {
        let mut store = EventStore::default();
        let renotify = paths(&["after.severity"]);
        let key = "after.id";
        let pattern = "frigate/events";
        let retain = RetainStrategy::Last;

        let events = [
            frigate_event("event-a", "new", "detection", json!(null)),
            frigate_event("event-a", "update", "detection", json!(1792172900.0)),
            frigate_event("event-a", "end", "alert", json!(1792172909.0)),
            frigate_event("event-a", "end", "alert", json!(1792172909.0)),
            frigate_event("event-b", "new", "alert", json!(null)),
        ];
        let outcomes: Vec<EmitDecision> = events
            .iter()
            .map(|payload| store.decide(pattern, key, &renotify, retain, payload))
            .collect();
        let emitted: Vec<bool> = outcomes.iter().map(is_emit).collect();
        assert_eq!(emitted, vec![true, false, true, false, true]);

        assert_eq!(store.entries.len(), 2);
        assert_eq!(
            store.entries["event-a"].last_values["after.severity"],
            json!("alert")
        );
        assert_eq!(store.entries["event-a"].payload["type"], json!("end"));
        assert_eq!(
            store.entries["event-b"].last_values["after.severity"],
            json!("alert")
        );
    }
}
