//! Dedup state for notification emission.
//!
//! [`EventStore`] decides whether a notification for an event key should be
//! emitted and tracks per-key dedup state (the values recorded at the last
//! emit commit). The decision phase ([`EventStore::decide`]) is read-only; the
//! caller applies the resulting state changes via [`EventStore::commit`]
//! ([`EventStore::forget`] supports rollback). Instances are not internally
//! synchronized; the caller confines each instance to the MQTT event-loop
//! task and processes payloads sequentially there.
//!
//! Payloads retained for click-time action rendering live in
//! [`crate::active::ActiveEvents`], not here.

use std::{collections::HashMap, time::Instant};

use serde_json::Value;
use tracing::debug;

use crate::path::{DottedPath, EventKey, value_at};

/// Maximum entries per `EventStore`. Only `EmitCommit::Insert` evicts: when
/// `len() >=` this cap, the entry with the oldest `last_observed_at` (the
/// time of its most recent observation) is removed before the new entry is
/// inserted.
const MAX_TRACKED_KEYS: usize = 4096;

/// Per-key dedup state: the renotify values at the last emit commit and
/// the time of the last observation.
struct EventEntry {
    /// Values extracted at the `renotify_on` paths from the payload at the
    /// last emit commit. Suppressions do not update this. A missing path and
    /// an explicit JSON null are both stored as `Value::Null` and are
    /// therefore indistinguishable when deciding.
    last_emit_values: HashMap<DottedPath, Value>,
    /// Time of the most recent observation (emit or suppression) for this key.
    /// Drives eviction ordering (oldest `last_observed_at` is evicted first).
    last_observed_at: Instant,
}

/// Why `decide` suppressed a payload. Only produced for a key already tracked
/// in the store; "last emit" below means the last emit commit, not the most
/// recent observation.
#[derive(Debug)]
pub(crate) enum SuppressReason {
    /// The key was already seen and the topic configures no `renotify_on`
    /// paths, so every repeat suppresses until eviction or `forget`.
    NoRenotifyPaths,
    /// Every `renotify_on` value equals its value at the last emit commit
    /// (compared per path, with missing paths counting as `Null`).
    ValuesUnchanged,
}

/// Instruction carried by `EmitDecision::Emit` for `EventStore::commit`.
/// `commit` trusts this instruction (no re-decision) and uses the
/// `renotify_on`/`payload` passed to it, so call it with the same values
/// used for `decide`, exactly once per decision.
#[derive(Debug)]
pub(crate) enum EmitCommit {
    /// First sighting of the key: insert a new entry (evicting the oldest
    /// entry when the tracking cap is reached).
    ///
    /// Key to insert.
    Insert { key: EventKey },
    /// Re-emit after a `renotify_on` value change: refresh `last_emit_values`
    /// and bump `last_observed_at` (no-op if the entry is gone).
    ///
    /// Key to refresh.
    Refresh { key: EventKey },
    /// The event key did not resolve: emit without dedup, no state change.
    /// `renotify_on` is ignored.
    NoOp,
}

/// Outcome of `EventStore::decide`: `Emit` carries the state change for
/// `commit`; `Suppress` carries the key and reason. `decide` alone changes
/// nothing — call `commit` to take effect.
#[derive(Debug)]
pub(crate) enum EmitDecision {
    Emit {
        /// State change for `commit`.
        commit: EmitCommit,
    },
    Suppress {
        /// Key that was suppressed; used by `commit` to bump
        /// `last_observed_at`.
        key: EventKey,
        /// Why it was suppressed.
        reason: SuppressReason,
    },
}

/// Dedup state for one topic rule.
///
/// One instance per rule; keys are scoped by instance, not globally.
/// `decide` is read-only; call `commit` once, immediately after, with the
/// decision and the same `renotify_on`/`payload`. If dispatch later fails,
/// call `forget` to roll the commit back. Not internally synchronized:
/// confine each instance to a single task.
#[derive(Default)]
pub(crate) struct EventStore {
    entries: HashMap<EventKey, EventEntry>,
}

impl EventStore {
    /// Decide whether a payload for `event_key` should be emitted. Pure with
    /// respect to the store: no entry is inserted or modified, and `last_observed_at`
    /// is not touched. The caller applies the state changes described by the
    /// returned [`EmitDecision`] via [`EventStore::commit`].
    ///
    /// Each topic rule gets its own `EventStore`, so keys are scoped per
    /// rule.
    ///
    /// `event_key` is the resolved event key, obtained by the caller via
    /// [`crate::path::key_at`].
    ///
    /// Semantics:
    /// - `event_key` is `None` (the key path was missing, or resolved to
    ///   null, an object, or an array): the message is emitted anyway (no
    ///   dedup, no entry created), so a misconfigured path cannot silently
    ///   swallow notifications.
    /// - First sighting of a key emits with [`EmitCommit::Insert`].
    /// - A known key emits only when some `renotify_on` path's extracted value
    ///   differs from the value recorded at the last emit commit; extracted
    ///   values are compared individually, never whole payloads. The emit
    ///   carries [`EmitCommit::Refresh`].
    /// - A known key with empty `renotify_on` suppresses with
    ///   [`SuppressReason::NoRenotifyPaths`].
    /// - A known key with non-empty `renotify_on` suppresses with
    ///   [`SuppressReason::ValuesUnchanged`] when every extracted value equals
    ///   its value at the last emit commit.
    /// - Eviction and `forget` remove the entry, so the next sighting counts
    ///   as a first sighting.
    pub(crate) fn decide(
        &self,
        event_key: Option<&EventKey>,
        renotify_on: &[DottedPath],
        payload: &Value,
    ) -> EmitDecision {
        let Some(key) = event_key else {
            return EmitDecision::Emit {
                commit: EmitCommit::NoOp,
            };
        };

        match self.entries.get(key) {
            None => EmitDecision::Emit {
                commit: EmitCommit::Insert { key: key.clone() },
            },
            Some(entry) => {
                if renotify_on.is_empty() {
                    debug!(key = %key, "suppressed duplicate notification");
                    return EmitDecision::Suppress {
                        key: key.clone(),
                        reason: SuppressReason::NoRenotifyPaths,
                    };
                }
                let changed = renotify_on.iter().any(|path| {
                    let current = value_at(payload, path).unwrap_or(&Value::Null);
                    let stored = entry.last_emit_values.get(path).unwrap_or(&Value::Null);
                    current != stored
                });
                if changed {
                    EmitDecision::Emit {
                        commit: EmitCommit::Refresh { key: key.clone() },
                    }
                } else {
                    debug!(
                        key = %key,
                        "suppressed duplicate notification (renotify values unchanged)"
                    );
                    EmitDecision::Suppress {
                        key: key.clone(),
                        reason: SuppressReason::ValuesUnchanged,
                    }
                }
            }
        }
    }

    /// Apply `decision` as returned by `decide`, using the same `renotify_on`
    /// and `payload`. Call once, immediately after `decide` and before
    /// dispatch; dispatch failure is handled by `forget`, not by delaying
    /// `commit`.
    ///
    /// - Insert: create the entry, capturing `last_emit_values` from `payload`.
    /// - Refresh: if the entry is still present, recapture `last_emit_values`
    ///   and bump `last_observed_at`.
    /// - Suppress: if the entry is still present, bump `last_observed_at` only.
    /// - NoOp: no state change.
    pub(crate) fn commit(
        &mut self,
        decision: &EmitDecision,
        renotify_on: &[DottedPath],
        payload: &Value,
    ) {
        match decision {
            EmitDecision::Emit {
                commit: EmitCommit::Insert { key },
            } => {
                self.insert_entry(key, renotify_on, payload);
            }
            EmitDecision::Emit {
                commit: EmitCommit::Refresh { key },
            } => {
                if let Some(entry) = self.entries.get_mut(key) {
                    entry.last_observed_at = Instant::now();
                    entry.last_emit_values = renotify_on
                        .iter()
                        .map(|path| {
                            (
                                path.clone(),
                                value_at(payload, path).cloned().unwrap_or(Value::Null),
                            )
                        })
                        .collect();
                }
            }
            EmitDecision::Emit {
                commit: EmitCommit::NoOp,
            } => {}
            EmitDecision::Suppress { key, .. } => {
                if let Some(entry) = self.entries.get_mut(key) {
                    entry.last_observed_at = Instant::now();
                }
            }
        }
    }

    /// Remove the entry for `event_key`, if present (unknown keys are a
    /// no-op). The next `decide` for the key is a first sighting.
    /// Unconditional by key: a stale rollback arriving after a newer commit
    /// for the same key removes the newer entry. Used to roll back a dedup
    /// commit when the dispatch it authorized later fails: the spawned
    /// dispatch task sends the resolved event key over the rollback channel
    /// and the event-loop task applies this.
    pub(crate) fn forget(&mut self, event_key: &EventKey) {
        self.entries.remove(event_key);
    }

    /// Insert a new entry, evicting the oldest `last_observed_at` entry first
    /// when at the cap. Only called for first sightings.
    fn insert_entry(&mut self, key: &EventKey, renotify_on: &[DottedPath], payload: &Value) {
        if self.entries.len() >= MAX_TRACKED_KEYS {
            let oldest_key = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_observed_at)
                .map(|(key, _)| key.clone());
            if let Some(oldest_key) = oldest_key {
                self.entries.remove(&oldest_key);
            }
        }
        let last_emit_values = renotify_on
            .iter()
            .map(|path| {
                (
                    path.clone(),
                    value_at(payload, path).cloned().unwrap_or(Value::Null),
                )
            })
            .collect();
        self.entries.insert(
            key.clone(),
            EventEntry {
                last_emit_values,
                last_observed_at: Instant::now(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::{DottedPath, EventKey, key_at};
    use serde_json::json;

    fn p(s: &str) -> DottedPath {
        s.into()
    }

    fn k(s: &str) -> EventKey {
        s.into()
    }

    fn paths(list: &[&str]) -> Vec<DottedPath> {
        list.iter().map(|s| p(s)).collect()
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
    /// commit the decision's state changes. An unresolvable key string
    /// resolves to `None` and exercises the `NoOp` path.
    fn decide_and_commit(
        store: &mut EventStore,
        event_key: &str,
        renotify: &[DottedPath],
        payload: &Value,
    ) -> EmitDecision {
        let key = key_at(payload, &p(event_key));
        let decision = store.decide(key.as_ref(), renotify, payload);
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
        let renotify: Vec<DottedPath> = Vec::new();

        assert!(is_emit(&decide_and_commit(
            &mut store, "after.id", &renotify, &payload
        )));
        assert!(matches!(
            reason_of(&decide_and_commit(
                &mut store, "after.id", &renotify, &payload
            )),
            Some(SuppressReason::NoRenotifyPaths)
        ));

        let other = frigate_event("event-b", "new", "detection", json!(null));
        assert!(is_emit(&decide_and_commit(
            &mut store, "after.id", &renotify, &other
        )));
        assert_eq!(store.entries.len(), 2);
    }

    #[test]
    fn renotify_on_severity_change() {
        let mut store = EventStore::default();
        let renotify = paths(&["after.severity"]);
        let new_event = frigate_event("event-a", "new", "detection", json!(null));
        assert!(is_emit(&decide_and_commit(
            &mut store, "after.id", &renotify, &new_event
        )));

        // start_time differs but is not a renotify_on path: suppress.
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
                &update_same_severity
            )),
            Some(SuppressReason::ValuesUnchanged)
        ));

        let escalated = frigate_event("event-a", "update", "alert", json!(null));
        assert!(is_emit(&decide_and_commit(
            &mut store, "after.id", &renotify, &escalated
        )));
        assert_eq!(
            store.entries[&k("event-a")].last_emit_values[&p("after.severity")],
            json!("alert")
        );
    }

    #[test]
    fn renotify_on_null_to_value_transitions() {
        let mut store = EventStore::default();
        let renotify = paths(&["after.end_time"]);

        // end_time is explicit null at first sighting: stored as Null.
        let new_event = frigate_event("event-a", "new", "detection", json!(null));
        assert!(is_emit(&decide_and_commit(
            &mut store, "after.id", &renotify, &new_event
        )));

        // end_time now a number: differs from stored Null: emit.
        let with_end = frigate_event("event-a", "update", "detection", json!(1792172909.0));
        assert!(is_emit(&decide_and_commit(
            &mut store, "after.id", &renotify, &with_end
        )));

        // end_time back to explicit null: differs from stored number: emit.
        let end_removed = frigate_event("event-a", "update", "detection", json!(null));
        assert!(is_emit(&decide_and_commit(
            &mut store,
            "after.id",
            &renotify,
            &end_removed
        )));

        // Repeating explicit null: suppress.
        assert!(matches!(
            reason_of(&decide_and_commit(
                &mut store,
                "after.id",
                &renotify,
                &end_removed
            )),
            Some(SuppressReason::ValuesUnchanged)
        ));
    }

    #[test]
    fn suppressed_message_does_not_touch_last_emit_values() {
        let mut store = EventStore::default();
        let renotify = paths(&["after.severity"]);
        let first = frigate_event("event-a", "new", "detection", json!(null));
        decide_and_commit(&mut store, "after.id", &renotify, &first);
        // Same severity, but end_time changed (null -> number): suppressed, so
        // last_emit_values still describe the last emit.
        let suppressed = frigate_event("event-a", "update", "detection", json!(1792172909.0));
        assert!(
            reason_of(&decide_and_commit(
                &mut store,
                "after.id",
                &renotify,
                &suppressed
            ))
            .is_some()
        );
        assert_eq!(
            store.entries[&k("event-a")].last_emit_values[&p("after.severity")],
            json!("detection")
        );
    }

    #[test]
    fn decide_does_not_mutate_store() {
        let mut store = EventStore::default();
        let renotify = paths(&["after.severity"]);
        let payload = frigate_event("event-a", "new", "detection", json!(null));
        let key = key_at(&payload, &p("after.id"));

        let decision = store.decide(key.as_ref(), &renotify, &payload);
        assert!(is_emit(&decision));
        assert!(store.entries.is_empty());

        store.commit(&decision, &renotify, &payload);

        let escalated = frigate_event("event-a", "update", "alert", json!(null));
        let key = key_at(&escalated, &p("after.id"));
        let decision = store.decide(key.as_ref(), &renotify, &escalated);
        assert!(is_emit(&decision));
        assert_eq!(
            store.entries[&k("event-a")].last_emit_values[&p("after.severity")],
            json!("detection")
        );

        store.commit(&decision, &renotify, &escalated);
        assert_eq!(
            store.entries[&k("event-a")].last_emit_values[&p("after.severity")],
            json!("alert")
        );
    }

    #[test]
    fn commit_on_unresolved_key_changes_nothing() {
        let mut store = EventStore::default();
        let payload = frigate_event("event-a", "new", "detection", json!(null));
        let decision = store.decide(None, &paths(&[]), &payload);
        assert!(matches!(
            &decision,
            EmitDecision::Emit {
                commit: EmitCommit::NoOp
            }
        ));
        store.commit(&decision, &paths(&[]), &payload);
        assert!(store.entries.is_empty());
    }

    #[test]
    fn forget_removes_entry() {
        let mut store = EventStore::default();
        let renotify: Vec<DottedPath> = Vec::new();
        let payload = frigate_event("event-a", "new", "detection", json!(null));
        decide_and_commit(&mut store, "after.id", &renotify, &payload);
        assert!(store.entries.contains_key(&k("event-a")));

        store.forget(&k("event-a"));
        assert!(!store.entries.contains_key(&k("event-a")));

        store.forget(&k("does-not-exist"));

        let decision = store.decide(Some(&k("event-a")), &renotify, &payload);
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
        let key = key_at(&payload, &p("after.nonexistent"));
        assert!(key.is_none());
        let decision = store.decide(key.as_ref(), &paths(&[]), &payload);
        assert!(is_emit(&decision));
        store.commit(&decision, &paths(&[]), &payload);
        assert!(store.entries.is_empty());
    }

    #[test]
    fn eviction_removes_oldest_last_observed_at() {
        let mut store = EventStore::default();
        let renotify: Vec<DottedPath> = Vec::new();
        for i in 0..MAX_TRACKED_KEYS {
            let payload = frigate_event(&format!("event-{i:05}"), "new", "detection", json!(null));
            decide_and_commit(&mut store, "after.id", &renotify, &payload);
        }
        assert_eq!(store.entries.len(), MAX_TRACKED_KEYS);
        assert!(store.entries.contains_key(&k("event-00000")));

        let overflow = frigate_event("event-overflow", "new", "detection", json!(null));
        decide_and_commit(&mut store, "after.id", &renotify, &overflow);
        assert_eq!(store.entries.len(), MAX_TRACKED_KEYS);
        assert!(!store.entries.contains_key(&k("event-00000")));
        assert!(store.entries.contains_key(&k("event-overflow")));
    }

    #[test]
    fn new_update_end_sequence_with_second_id() {
        let mut store = EventStore::default();
        let renotify = paths(&["after.severity"]);
        let key = "after.id";

        let events = [
            frigate_event("event-a", "new", "detection", json!(null)),
            frigate_event("event-a", "update", "detection", json!(1792172900.0)),
            frigate_event("event-a", "end", "alert", json!(1792172909.0)),
            frigate_event("event-a", "end", "alert", json!(1792172909.0)),
            frigate_event("event-b", "new", "alert", json!(null)),
        ];
        let outcomes: Vec<EmitDecision> = events
            .iter()
            .map(|payload| decide_and_commit(&mut store, key, &renotify, payload))
            .collect();
        let emitted: Vec<bool> = outcomes.iter().map(is_emit).collect();
        assert_eq!(emitted, vec![true, false, true, false, true]);

        assert_eq!(store.entries.len(), 2);
        assert_eq!(
            store.entries[&k("event-a")].last_emit_values[&p("after.severity")],
            json!("alert")
        );
        assert_eq!(
            store.entries[&k("event-b")].last_emit_values[&p("after.severity")],
            json!("alert")
        );
    }
}
