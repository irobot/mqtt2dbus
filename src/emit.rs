//! Dedup and per-key state for notification emission.
//!
//! [`EventStore`] decides whether a notification for an event key should be
//! emitted and retains per-key state (last notified values plus a retained
//! payload). The decision phase ([`EventStore::decide`]) is read-only; the
//! caller applies the resulting state changes via [`EventStore::commit`]
//! ([`EventStore::forget`] supports rollback). Instances live on the MQTT
//! event-loop task only; payloads are processed sequentially there, so no
//! locking is required.
//!
//! The retained payload is not yet consumed by any reader; it is exposed in
//! a `debug!` log on suppression and is the intended input for click-time
//! action rendering in a later increment.

use std::{collections::HashMap, time::Instant};

use serde_json::Value;
use tracing::debug;

pub use crate::config::RetainStrategy;
use crate::path::value_at;

/// Maximum number of event keys tracked simultaneously. Insertions past this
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

/// State change a [`EmitDecision::Emit`] carries for [`EventStore::commit`].
#[derive(Debug)]
pub enum EmitCommit {
    /// First sighting of the key: insert a new entry (evicting the oldest
    /// entry when the tracking cap is reached).
    Insert { key: String },
    /// Re-emit after a `renotify_on` value change: refresh `last_values`
    /// and, only under [`RetainStrategy::Last`], the retained payload.
    Refresh { key: String, refresh_payload: bool },
    /// The event key did not resolve: emit without dedup, no state change.
    Unresolved,
}

/// Outcome of [`EventStore::decide`].
#[derive(Debug)]
pub enum EmitDecision {
    Emit { commit: EmitCommit },
    Suppress { key: String, reason: SuppressReason },
}

#[derive(Default)]
pub struct EventStore {
    entries: HashMap<String, EventEntry>,
}

impl EventStore {
    /// Decide whether a payload for `event_key` should be emitted. Pure with
    /// respect to the store: no entry is inserted or modified, and `seen_at`
    /// is not touched. The caller applies the state changes described by the
    /// returned [`EmitDecision`] via [`EventStore::commit`].
    ///
    /// Each configured topic gets its own `EventStore`, so keys are scoped
    /// per topic rule by construction.
    ///
    /// `event_key` is the resolved event key, obtained by the caller via
    /// [`crate::path::key_at`].
    ///
    /// Semantics:
    /// - `event_key` is `None` (the key path did not resolve, or resolved to
    ///   a non-scalar value): the message is emitted anyway (no dedup, no
    ///   entry created), so a misconfigured path cannot silently swallow
    ///   notifications.
    /// - First sighting of a key emits with [`EmitCommit::Insert`].
    /// - A known key emits only when some `renotify_on` path's extracted value
    ///   differs from the value recorded at the last emit; extracted values
    ///   are compared individually, never whole payloads. The emit carries
    ///   [`EmitCommit::Refresh`], whose `refresh_payload` flag reflects
    ///   `retain`.
    pub fn decide(
        &self,
        event_key: Option<&str>,
        renotify_on: &[String],
        retain: RetainStrategy,
        payload: &Value,
    ) -> EmitDecision {
        let Some(key) = event_key else {
            return EmitDecision::Emit {
                commit: EmitCommit::Unresolved,
            };
        };

        match self.entries.get(key) {
            None => EmitDecision::Emit {
                commit: EmitCommit::Insert {
                    key: key.to_string(),
                },
            },
            Some(entry) => {
                if renotify_on.is_empty() {
                    debug!(
                        key = %key,
                        retained_payload = ?entry.payload,
                        "suppressed duplicate notification"
                    );
                    return EmitDecision::Suppress {
                        key: key.to_string(),
                        reason: SuppressReason::NoRenotifyPaths,
                    };
                }
                let changed = renotify_on.iter().any(|path| {
                    let current = value_at(payload, path).unwrap_or(&Value::Null);
                    let stored = entry.last_values.get(path).unwrap_or(&Value::Null);
                    current != stored
                });
                if changed {
                    EmitDecision::Emit {
                        commit: EmitCommit::Refresh {
                            key: key.to_string(),
                            refresh_payload: retain == RetainStrategy::Last,
                        },
                    }
                } else {
                    debug!(
                        key = %key,
                        retained_payload = ?entry.payload,
                        "suppressed duplicate notification (renotify values unchanged)"
                    );
                    EmitDecision::Suppress {
                        key: key.to_string(),
                        reason: SuppressReason::ValuesUnchanged,
                    }
                }
            }
        }
    }

    /// Apply the state changes described by `decision`: insert an entry on
    /// first sighting, refresh `last_values`/`payload` on a re-emit, and
    /// update `seen_at` on both emits and suppressions (the suppression
    /// `seen_at` update keeps eviction ordering aligned with observation
    /// order).
    ///
    /// Called by the caller at decision time; not gated on dispatch success.
    pub fn commit(&mut self, decision: &EmitDecision, renotify_on: &[String], payload: &Value) {
        match decision {
            EmitDecision::Emit {
                commit: EmitCommit::Insert { key },
            } => {
                self.insert_entry(key, renotify_on, payload);
            }
            EmitDecision::Emit {
                commit:
                    EmitCommit::Refresh {
                        key,
                        refresh_payload,
                    },
            } => {
                if let Some(entry) = self.entries.get_mut(key) {
                    entry.seen_at = Instant::now();
                    entry.last_values = renotify_on
                        .iter()
                        .map(|path| {
                            (
                                path.clone(),
                                value_at(payload, path).cloned().unwrap_or(Value::Null),
                            )
                        })
                        .collect();
                    if *refresh_payload {
                        entry.payload = payload.clone();
                    }
                }
            }
            EmitDecision::Emit {
                commit: EmitCommit::Unresolved,
            } => {}
            EmitDecision::Suppress { key, .. } => {
                if let Some(entry) = self.entries.get_mut(key) {
                    entry.seen_at = Instant::now();
                }
            }
        }
    }

    /// Remove the entry for `event_key`, if present. Intended for rollback
    /// when a dispatch that was already committed later fails. Currently
    /// unwired: dispatch failures surface on a spawned task that has no
    /// channel back to the event-loop task owning the store.
    #[allow(dead_code)]
    pub fn forget(&mut self, event_key: &str) {
        self.entries.remove(event_key);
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
                    value_at(payload, path).cloned().unwrap_or(Value::Null),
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
    use crate::path::key_at;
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

    /// The full caller sequence: resolve the key via `key_at`, decide, then
    /// commit the decision's state changes.
    fn decide_and_commit(
        store: &mut EventStore,
        event_key: &str,
        renotify: &[String],
        retain: RetainStrategy,
        payload: &Value,
    ) -> EmitDecision {
        let key = key_at(payload, event_key);
        let decision = store.decide(key.as_deref(), renotify, retain, payload);
        store.commit(&decision, renotify, payload);
        decision
    }

    fn is_emit(decision: &EmitDecision) -> bool {
        matches!(decision, EmitDecision::Emit { .. })
    }

    fn reason_of(decision: &EmitDecision) -> Option<SuppressReason> {
        match decision {
            EmitDecision::Emit { .. } => None,
            EmitDecision::Suppress { reason, .. } => Some(match reason {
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

        assert!(is_emit(&decide_and_commit(
            &mut store,
            "after.id",
            &renotify,
            RetainStrategy::default(),
            &payload
        )));
        assert!(matches!(
            reason_of(&decide_and_commit(
                &mut store,
                "after.id",
                &renotify,
                RetainStrategy::default(),
                &payload
            )),
            Some(SuppressReason::NoRenotifyPaths)
        ));

        let other = frigate_event("event-b", "new", "detection", json!(null));
        assert!(is_emit(&decide_and_commit(
            &mut store,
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
        assert!(is_emit(&decide_and_commit(
            &mut store,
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
            reason_of(&decide_and_commit(
                &mut store,
                "after.id",
                &renotify,
                RetainStrategy::default(),
                &update_same_severity
            )),
            Some(SuppressReason::ValuesUnchanged)
        ));

        // Escalated severity: emit.
        let escalated = frigate_event("event-a", "update", "alert", json!(null));
        assert!(is_emit(&decide_and_commit(
            &mut store,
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
        assert!(is_emit(&decide_and_commit(
            &mut store,
            "after.id",
            &renotify,
            RetainStrategy::default(),
            &new_event
        )));

        // end_time now present: value -> differs from Null -> emit.
        let with_end = frigate_event("event-a", "update", "detection", json!(1792172909.0));
        assert!(is_emit(&decide_and_commit(
            &mut store,
            "after.id",
            &renotify,
            RetainStrategy::default(),
            &with_end
        )));

        // end_time back to missing: value -> missing -> emit.
        let end_removed = frigate_event("event-a", "update", "detection", json!(null));
        assert!(is_emit(&decide_and_commit(
            &mut store,
            "after.id",
            &renotify,
            RetainStrategy::default(),
            &end_removed
        )));

        // Repeating the missing state: suppress.
        assert!(matches!(
            reason_of(&decide_and_commit(
                &mut store,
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
        decide_and_commit(
            &mut store,
            "after.id",
            &renotify,
            RetainStrategy::First,
            &first,
        );
        let second = frigate_event("event-a", "update", "alert", json!(null));
        assert!(is_emit(&decide_and_commit(
            &mut store,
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
        decide_and_commit(
            &mut store,
            "after.id",
            &renotify,
            RetainStrategy::Last,
            &first,
        );
        let second = frigate_event("event-a", "update", "alert", json!(null));
        decide_and_commit(
            &mut store,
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
        decide_and_commit(
            &mut store,
            "after.id",
            &renotify,
            RetainStrategy::Last,
            &first,
        );
        // Same severity, different camera field: suppressed; last_values must
        // still describe the last *notified* state.
        let suppressed = frigate_event("event-a", "update", "detection", json!(1792172909.0));
        assert!(
            reason_of(&decide_and_commit(
                &mut store,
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
    fn decide_does_not_mutate_store() {
        let mut store = EventStore::default();
        let renotify = paths(&["after.severity"]);
        let payload = frigate_event("event-a", "new", "detection", json!(null));
        let key = key_at(&payload, "after.id");

        // decide on an empty store changes nothing.
        let decision = store.decide(key.as_deref(), &renotify, RetainStrategy::Last, &payload);
        assert!(is_emit(&decision));
        assert!(store.entries.is_empty());

        store.commit(&decision, &renotify, &payload);

        // A re-emit decision (severity changed) must not refresh stored state
        // until commit runs.
        let escalated = frigate_event("event-a", "update", "alert", json!(null));
        let key = key_at(&escalated, "after.id");
        let decision = store.decide(key.as_deref(), &renotify, RetainStrategy::Last, &escalated);
        assert!(is_emit(&decision));
        assert_eq!(
            store.entries["event-a"].last_values["after.severity"],
            json!("detection")
        );
        assert_eq!(
            store.entries["event-a"].payload["after"]["severity"],
            json!("detection")
        );

        store.commit(&decision, &renotify, &escalated);
        assert_eq!(
            store.entries["event-a"].last_values["after.severity"],
            json!("alert")
        );
        assert_eq!(
            store.entries["event-a"].payload["after"]["severity"],
            json!("alert")
        );
    }

    #[test]
    fn commit_on_unresolved_key_changes_nothing() {
        let mut store = EventStore::default();
        let payload = frigate_event("event-a", "new", "detection", json!(null));
        let decision = store.decide(None, &paths(&[]), RetainStrategy::Last, &payload);
        assert!(matches!(
            &decision,
            EmitDecision::Emit {
                commit: EmitCommit::Unresolved
            }
        ));
        store.commit(&decision, &paths(&[]), &payload);
        assert!(store.entries.is_empty());
    }

    #[test]
    fn forget_removes_entry() {
        let mut store = EventStore::default();
        let renotify: Vec<String> = Vec::new();
        let payload = frigate_event("event-a", "new", "detection", json!(null));
        decide_and_commit(
            &mut store,
            "after.id",
            &renotify,
            RetainStrategy::Last,
            &payload,
        );
        assert!(store.entries.contains_key("event-a"));

        store.forget("event-a");
        assert!(!store.entries.contains_key("event-a"));

        // Unknown keys are a no-op.
        store.forget("does-not-exist");

        // After forgetting, the next sighting counts as a first sighting.
        let decision = store.decide(Some("event-a"), &renotify, RetainStrategy::Last, &payload);
        assert!(matches!(
            &decision,
            EmitDecision::Emit {
                commit: EmitCommit::Insert { .. }
            }
        ));
    }

    #[test]
    fn missing_event_key_path_fails_open_without_entry() {
        let mut store = EventStore::default();
        let payload = frigate_event("event-a", "new", "detection", json!(null));
        let key = key_at(&payload, "after.nonexistent");
        assert!(key.is_none());
        let decision = store.decide(
            key.as_deref(),
            &paths(&[]),
            RetainStrategy::default(),
            &payload,
        );
        assert!(is_emit(&decision));
        store.commit(&decision, &paths(&[]), &payload);
        assert!(store.entries.is_empty());
    }

    #[test]
    fn eviction_removes_oldest_seen_at() {
        let mut store = EventStore::default();
        let renotify: Vec<String> = Vec::new();
        for i in 0..MAX_TRACKED_KEYS {
            let payload = frigate_event(&format!("event-{i:05}"), "new", "detection", json!(null));
            decide_and_commit(
                &mut store,
                "after.id",
                &renotify,
                RetainStrategy::default(),
                &payload,
            );
        }
        assert_eq!(store.entries.len(), MAX_TRACKED_KEYS);
        assert!(store.entries.contains_key("event-00000"));

        let overflow = frigate_event("event-overflow", "new", "detection", json!(null));
        decide_and_commit(
            &mut store,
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
            .map(|payload| decide_and_commit(&mut store, key, &renotify, retain, payload))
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
