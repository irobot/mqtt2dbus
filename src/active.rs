//! Registry of dispatched (live) notifications.
//!
//! [`ActiveEvents`] holds one [`ActiveEvent`] per live D-Bus notification
//! id (raw, unrendered actions plus a dispatch-time payload snapshot) and,
//! separately, the newest observed payload per `(rule, resolved event key)`
//! pair for click-time rendering under [`RetainStrategy::Last`].
//!
//! Retention is namespaced by rule: two rules resolving to the same key
//! string never share payloads. `Last` substitution happens in `take()`;
//! `First` normalization happens in `insert()` and only lasts while a live
//! entry for the pair remains. The newest-payload store is capped at
//! [`MAX_LATEST_PAYLOADS`] records and [`MAX_LATEST_PAYLOAD_BYTES`] of raw
//! payload bytes; oldest observations are evicted first.

use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use serde_json::Value;
use tracing::warn;

use crate::{
    config::{Action, RetainStrategy},
    path::EventKey,
};

/// Identifies a topic rule by its position in the config-order
/// `TopicRuntime` slice. The slice is built once from config order and
/// never reordered or resized after startup, so the position is a stable
/// namespace key. The newtype keeps the index from being confused with
/// any other `usize` as it crosses subsystem boundaries (dedup rollback,
/// active-event registry).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RuleIndex(usize);

impl RuleIndex {
    /// Position this rule occupies in the config-order runtimes slice.
    /// Use it to index that slice; distinct rules always have distinct
    /// indices.
    pub(crate) fn index(self) -> usize {
        self.0
    }
}

impl From<usize> for RuleIndex {
    fn from(idx: usize) -> Self {
        RuleIndex(idx)
    }
}

impl std::fmt::Display for RuleIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Maximum number of `latest_payloads` records. Inserting a *new* pair past
/// this cap evicts the record with the lowest sequence number (FIFO by
/// observation order). Refreshing an existing pair does not change the
/// record count and does not evict by this cap.
const MAX_LATEST_PAYLOADS: usize = 4096;

/// Maximum cumulative `latest_payloads` byte budget. Each record counts by
/// its raw payload slice length (MQTT message bytes), not parsed-`Value`
/// heap usage. `record_observation()` evicts oldest records until within
/// budget; a record no larger than the budget always survives its own
/// insertion.
const MAX_LATEST_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

/// One newest-payload record, keyed in `LatestPayloadStore` by
/// `(RuleIndex, EventKey)`.
///
/// `seq` is observation order (lowest = oldest; used for FIFO eviction);
/// `payload_len` is the raw MQTT byte length, not parsed-`Value` heap
/// usage; `payload` is the cloned JSON of the observation.
#[derive(Debug)]
struct PayloadRecord {
    seq: u64,
    payload_len: usize,
    payload: Value,
}

/// Newest observed payload per `(RuleIndex, EventKey)`, with a running
/// total of the records' raw byte lengths.
///
/// Invariant: `total_bytes` equals the sum of `payload_len` over all
/// records in `map`. Guarded as a whole by `ActiveEvents::latest_payloads`.
#[derive(Debug, Default)]
struct LatestPayloadStore {
    map: HashMap<(RuleIndex, EventKey), PayloadRecord>,
    total_bytes: usize,
}

/// One live, dispatched notification with actions, stored in
/// [`ActiveEvents`] under its D-Bus notification id.
///
/// `payload` is the dispatch-time snapshot, but `insert()` may replace it
/// under `First` and `take()` may replace it under `Last`; `actions` stay
/// raw (unrendered) until click time.
pub(crate) struct ActiveEvent {
    /// Index of the topic rule (position in the config-order runtimes
    /// slice) that dispatched this notification; the namespace for
    /// `latest_payloads` records and the `First` retention scan.
    pub(crate) rule_idx: RuleIndex,
    /// Resolved event key at dispatch time. `None` when the key path did
    /// not resolve or the rule configures no `event_key`.
    pub(crate) event_key: Option<EventKey>,
    /// Dispatch-time payload snapshot. `insert()` may replace it under
    /// `First`; `take()` may replace it under `Last` with the newest observed
    /// payload for the pair. Otherwise this is what click-time rendering uses.
    pub(crate) payload: Value,
    /// Raw (unrendered) config actions keyed by D-Bus action key
    /// (`action_{i}`). Rendering and validation are deferred to click time.
    pub(crate) actions: HashMap<String, Action>,
    /// Click-time retention policy for this entry's payload.
    ///
    /// `First`: keep the dispatch-time snapshot, normalized at `insert()` to
    /// a live entry's snapshot for the same `(rule_idx, event_key)` pair.
    /// `Last`: `take()` replaces the snapshot with the newest observed payload
    /// for the same pair, if one is still retained.
    pub(crate) retain: RetainStrategy,
}

/// Registry of live notifications and their newest observed payloads.
///
/// Entries are keyed by D-Bus notification id and removed by `take()` /
/// `remove()`; newest-payload records are keyed by `(RuleIndex, EventKey)`
/// and capped/evicted as described in `record_observation()`. All methods
/// take `&self` and may be called from multiple tasks; a poisoned lock is
/// recovered (with a `warn!`) rather than propagating an error. `Default`
/// yields an empty registry using the production byte budget.
pub(crate) struct ActiveEvents {
    /// Live entries only, keyed by D-Bus notification id. An entry is present
    /// only until `take()` or `remove()`; `insert()` overwrites any existing
    /// entry under the same id and does not cap the count.
    entries: Mutex<HashMap<u32, ActiveEvent>>,
    /// Newest observed payload per `(rule index, resolved event key)` pair.
    ///
    /// Refreshed by `record_observation()` (a refresh resets the record's age);
    /// oldest records are evicted when the record or byte cap is crossed.
    /// `take()` consults only this, and only for `Last` entries.
    latest_payloads: Mutex<LatestPayloadStore>,
    /// Next sequence number for `latest_payloads` records.
    ///
    /// Strictly increasing per `record_observation()` call; the lowest number
    /// is the oldest observation and is evicted first. Refreshing a pair
    /// assigns a fresh number, resetting its age.
    next_seq: AtomicU64,
    /// Cumulative raw-byte budget for `latest_payloads`.
    ///
    /// `record_observation()` evicts oldest records until the total is within
    /// this budget (or the store is empty, if a single record exceeds it).
    /// Set from [`MAX_LATEST_PAYLOAD_BYTES`] by `Default`.
    budget_bytes: usize,
}

impl Default for ActiveEvents {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            latest_payloads: Mutex::new(LatestPayloadStore::default()),
            next_seq: AtomicU64::new(0),
            budget_bytes: MAX_LATEST_PAYLOAD_BYTES,
        }
    }
}

impl ActiveEvents {
    /// Record an observation (emit or suppression) of `payload` for
    /// resolved event key `key` under rule index `rule_idx`. `payload_len`
    /// is the raw payload slice length in bytes, captured by the caller from
    /// the MQTT message bytes; it is stored per record and summed into the
    /// cumulative byte counter that bounds `latest_payloads` memory
    /// (see [`MAX_LATEST_PAYLOAD_BYTES`]).
    ///
    /// Called by the event-loop task for every message that reaches key
    /// resolution (after parse, object, and ignore checks) on a rule with
    /// actions, before the dedup decision. Under [`RetainStrategy::Last`],
    /// clicks render against the newest observed payload, including
    /// payloads whose own notification was suppressed. Two caps apply —
    /// see [`MAX_LATEST_PAYLOADS`] and [`MAX_LATEST_PAYLOAD_BYTES`].
    pub(crate) fn record_observation(
        &self,
        rule_idx: RuleIndex,
        key: &EventKey,
        payload: &Value,
        payload_len: usize,
    ) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let mut store = self.latest_payloads.lock().unwrap_or_else(|e| {
            warn!(error = %e, "latest_payloads lock is poisoned; recovering");
            e.into_inner()
        });
        // A refresh replaces the record for the pair: drop the old record's
        // byte accounting before adding the new one so refreshes neither leak
        // nor double-count.
        if let Some(old) = store.map.insert(
            (rule_idx, key.clone()),
            PayloadRecord {
                seq,
                payload_len,
                payload: payload.clone(),
            },
        ) {
            store.total_bytes -= old.payload_len;
        }
        store.total_bytes += payload_len;
        if store.map.len() > MAX_LATEST_PAYLOADS
            && let Some(oldest) = oldest_seq_key(&store)
            && let Some(evicted) = store.map.remove(&oldest)
        {
            store.total_bytes -= evicted.payload_len;
        }
        // Evict oldest until within budget.
        while store.total_bytes > self.budget_bytes && !store.map.is_empty() {
            let Some(oldest) = oldest_seq_key(&store) else {
                break;
            };
            if let Some(evicted) = store.map.remove(&oldest) {
                store.total_bytes -= evicted.payload_len;
            }
        }
    }

    /// Register a dispatched notification under its D-Bus id, replacing any
    /// existing entry under the same id.
    ///
    /// Under [`RetainStrategy::First`] with a resolved event key, copies the
    /// payload of a live entry for the same `(rule_idx, event_key)` pair if one
    /// exists — all such entries already carry the first sighting's payload,
    /// so the choice among them does not matter. If none remain, keeps its own
    /// payload. Does not touch `latest_payloads`: `Last` substitution is
    /// deferred to `take()`. There is no cap on live entries.
    pub(crate) fn insert(&self, id: u32, mut event: ActiveEvent) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| {
            warn!(error = %e, "active event entries lock is poisoned; recovering");
            e.into_inner()
        });
        if event.retain == RetainStrategy::First
            && let Some(key) = event.event_key.as_ref()
            && let Some(existing) = entries
                .values()
                .find(|e| e.rule_idx == event.rule_idx && e.event_key.as_ref() == Some(key))
        {
            event.payload = existing.payload.clone();
        }
        entries.insert(id, event);
    }

    /// Remove and return the entry for `id`, or `None` if absent. Removal is
    /// one-shot: a second `take()` for the same id returns `None`.
    ///
    /// Under [`RetainStrategy::Last`] with a resolved event key, the newest
    /// observed payload from `latest_payloads` for the entry's
    /// `(rule_idx, event key)` pair is substituted into the returned
    /// event when a record exists, so callers render clicks against the
    /// newest observed payload without knowing the retention policy.
    /// Entries with no event key, `First` entries, and `Last` entries whose
    /// pair was evicted from `latest_payloads` keep their own
    /// dispatch-time snapshot. Removal for closed notifications goes
    /// through `remove()`, which discards the returned entry.
    pub(crate) fn take(&self, id: u32) -> Option<ActiveEvent> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| {
            warn!(error = %e, "active event entries lock is poisoned; recovering");
            e.into_inner()
        });
        let mut entry = entries.remove(&id)?;
        if entry.retain == RetainStrategy::Last
            && let Some(key) = entry.event_key.as_ref()
        {
            let latest = self.latest_payloads.lock().unwrap_or_else(|e| {
                warn!(error = %e, "latest_payloads lock is poisoned; recovering");
                e.into_inner()
            });
            if let Some(record) = latest.map.get(&(entry.rule_idx, key.clone())) {
                entry.payload = record.payload.clone();
            }
        }
        Some(entry)
    }

    /// Remove the entry for `id` without returning it. Used for closed
    /// notifications, where the `Last` substitution performed by `take()`
    /// is discarded. Returns whether an entry was present.
    pub(crate) fn remove(&self, id: u32) -> bool {
        self.take(id).is_some()
    }
}

/// Key of the record with the lowest sequence number (oldest observation),
/// or `None` if the store is empty. Sequence numbers are unique, so the
/// result is deterministic.
fn oldest_seq_key(store: &LatestPayloadStore) -> Option<(RuleIndex, EventKey)> {
    store
        .map
        .iter()
        .min_by_key(|(_, record)| record.seq)
        .map(|(key, _)| key.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::UrlTemplate;
    use serde_json::json;

    fn actions() -> HashMap<String, Action> {
        let mut map = HashMap::new();
        map.insert(
            "action_0".to_string(),
            Action::Url(UrlTemplate::new("https://example.com".into())),
        );
        map
    }

    fn ek(s: &str) -> EventKey {
        EventKey::from(s)
    }

    /// Stand-in for the raw payload length passed by the event loop; uses
    /// the serialized form so tests need no raw bytes.
    fn len(payload: &Value) -> usize {
        payload.to_string().len()
    }

    fn event(key: Option<&str>, payload: Value, retain: RetainStrategy) -> ActiveEvent {
        ActiveEvent {
            rule_idx: RuleIndex(0),
            event_key: key.map(EventKey::from),
            payload,
            actions: actions(),
            retain,
        }
    }

    /// Build an `ActiveEvent` for `rule_idx` with `Some(key)`, the given
    /// payload, `Last` retention, and the fixture actions.
    fn event_for(rule_idx: RuleIndex, key: &str, payload: Value) -> ActiveEvent {
        ActiveEvent {
            rule_idx,
            event_key: Some(EventKey::from(key)),
            payload,
            actions: actions(),
            retain: RetainStrategy::Last,
        }
    }

    #[test]
    fn insert_take_roundtrip() {
        let active = ActiveEvents::default();
        active.insert(7, event(Some("k"), json!({"v": 1}), RetainStrategy::Last));
        let taken = active.take(7).expect("entry should exist");
        assert_eq!(taken.event_key, Some(ek("k")));
        assert_eq!(taken.payload, json!({"v": 1}));
        assert!(taken.actions.contains_key("action_0"));
    }

    #[test]
    fn take_removes_entry() {
        let active = ActiveEvents::default();
        active.insert(1, event(Some("k"), json!({}), RetainStrategy::Last));
        assert!(active.take(1).is_some());
        assert!(active.take(1).is_none());
        // Unknown ids are a no-op.
        assert!(active.take(99).is_none());
    }

    mod retention {
        use super::*;

        #[test]
        fn first_copies_earlier_entry_snapshot() {
            let active = ActiveEvents::default();
            active.insert(
                1,
                event(Some("k"), json!({"v": "first"}), RetainStrategy::First),
            );
            active.insert(
                2,
                event(Some("k"), json!({"v": "second"}), RetainStrategy::First),
            );
            assert_eq!(active.take(1).unwrap().payload, json!({"v": "first"}));
            assert_eq!(active.take(2).unwrap().payload, json!({"v": "first"}));
        }

        #[test]
        fn last_resolves_to_newest_observation() {
            let active = ActiveEvents::default();
            active.insert(
                1,
                event(Some("k"), json!({"v": "dispatch"}), RetainStrategy::Last),
            );
            // Two later observations; the click should use the newest.
            active.record_observation(
                RuleIndex(0),
                &ek("k"),
                &json!({"v": "refresh"}),
                len(&json!({"v": "refresh"})),
            );
            active.record_observation(
                RuleIndex(0),
                &ek("k"),
                &json!({"v": "suppressed"}),
                len(&json!({"v": "suppressed"})),
            );
            assert_eq!(active.take(1).unwrap().payload, json!({"v": "suppressed"}));
        }

        #[test]
        fn first_ignores_latest_payloads() {
            let active = ActiveEvents::default();
            active.insert(
                1,
                event(Some("k"), json!({"v": "first"}), RetainStrategy::First),
            );
            active.record_observation(
                RuleIndex(0),
                &ek("k"),
                &json!({"v": "newest"}),
                len(&json!({"v": "newest"})),
            );
            assert_eq!(active.take(1).unwrap().payload, json!({"v": "first"}));
        }

        #[test]
        fn unresolved_key_ignores_latest_payloads() {
            let active = ActiveEvents::default();
            // No event key: the entry's payload is simply its dispatch snapshot,
            // and no observation record for it is ever consulted.
            active.insert(
                1,
                event(None, json!({"v": "dispatch"}), RetainStrategy::Last),
            );
            active.record_observation(
                RuleIndex(0),
                &ek("k"),
                &json!({"v": "newest"}),
                len(&json!({"v": "newest"})),
            );
            assert_eq!(active.take(1).unwrap().payload, json!({"v": "dispatch"}));
        }

        #[test]
        fn last_falls_back_to_snapshot_when_key_absent() {
            let active = ActiveEvents::default();
            active.insert(
                1,
                event(
                    Some("evicted"),
                    json!({"v": "dispatch"}),
                    RetainStrategy::Last,
                ),
            );
            // No record for "evicted" in latest_payloads: snapshot stands.
            assert_eq!(active.take(1).unwrap().payload, json!({"v": "dispatch"}));
        }

        #[test]
        fn first_retention_scan_ignores_other_keys() {
            let active = ActiveEvents::default();
            active.insert(
                1,
                event(Some("a"), json!({"v": "a-first"}), RetainStrategy::First),
            );
            active.insert(
                2,
                event(Some("b"), json!({"v": "b-own"}), RetainStrategy::First),
            );
            assert_eq!(active.take(2).unwrap().payload, json!({"v": "b-own"}));
        }
    }

    mod eviction {
        use super::*;

        #[test]
        fn record_observation_fifo_evicts_at_cap() {
            let active = ActiveEvents::default();
            for i in 0..=MAX_LATEST_PAYLOADS {
                let payload = json!({"i": i});
                active.record_observation(
                    RuleIndex(0),
                    &EventKey::from(format!("k{i:05}")),
                    &payload,
                    len(&payload),
                );
            }
            let store = active.latest_payloads.lock().unwrap();
            assert!(
                !store
                    .map
                    .contains_key(&(RuleIndex(0), EventKey::from("k00000")))
            );
            assert!(store.map.contains_key(&(
                RuleIndex(0),
                EventKey::from(format!("k{:05}", MAX_LATEST_PAYLOADS))
            )));
            assert_eq!(
                store.map[&(RuleIndex(0), EventKey::from("k00001"))].payload,
                json!({"i": 1})
            );
            assert_eq!(store.map.len(), MAX_LATEST_PAYLOADS);
            // Default budget (64 MiB) is far above the sum, so the record cap is
            // the only binding constraint and accounting stays exact.
            let expected: usize = store.map.values().map(|r| r.payload_len).sum();
            assert_eq!(store.total_bytes, expected);
        }

        #[test]
        fn budget_eviction_evicts_oldest_over_threshold() {
            let active = ActiveEvents {
                budget_bytes: 100,
                ..Default::default()
            };
            // Five records of 30 bytes each: 150 > 100, so the oldest records
            // must be evicted until the budget is met.
            for i in 0..5 {
                active.record_observation(
                    RuleIndex(0),
                    &ek(&format!("k{i}")),
                    &json!({"i": i}),
                    30,
                );
            }
            let store = active.latest_payloads.lock().unwrap();
            assert!(!store.map.contains_key(&(RuleIndex(0), ek("k0"))));
            assert!(!store.map.contains_key(&(RuleIndex(0), ek("k1"))));
            assert!(store.map.contains_key(&(RuleIndex(0), ek("k4"))));
            assert!(store.total_bytes <= 100);
            let expected: usize = store.map.values().map(|r| r.payload_len).sum();
            assert_eq!(store.total_bytes, expected);
        }

        #[test]
        fn budget_eviction_handles_mixed_sizes() {
            let active = ActiveEvents {
                budget_bytes: 100,
                ..Default::default()
            };
            // Large record first (90 bytes); small records push the total over,
            // and evicting the single large record restores the budget in one step.
            active.record_observation(RuleIndex(0), &ek("big"), &json!({"v": 0}), 90);
            for i in 0..3 {
                active.record_observation(
                    RuleIndex(0),
                    &ek(&format!("s{i}")),
                    &json!({"i": i}),
                    10,
                );
            }
            let store = active.latest_payloads.lock().unwrap();
            assert!(!store.map.contains_key(&(RuleIndex(0), ek("big"))));
            assert!(store.total_bytes <= 100);
            let expected: usize = store.map.values().map(|r| r.payload_len).sum();
            assert_eq!(store.total_bytes, expected);
            drop(store);
            active.record_observation(RuleIndex(0), &ek("big2"), &json!({"v": 1}), 90);
            let store = active.latest_payloads.lock().unwrap();
            // 30 (s0..s2 = 10 each) + 90 = 120 > 100: oldest (s0, seq 1) evicted,
            // still 100, budget met without touching big2.
            assert!(store.map.contains_key(&(RuleIndex(0), ek("big2"))));
            assert!(!store.map.contains_key(&(RuleIndex(0), ek("s0"))));
            assert!(store.total_bytes <= 100);
            let expected: usize = store.map.values().map(|r| r.payload_len).sum();
            assert_eq!(store.total_bytes, expected);
        }

        #[test]
        fn budget_eviction_below_record_cap() {
            // Tiny budget: evictions happen well before the record cap.
            let active = ActiveEvents {
                budget_bytes: 25,
                ..Default::default()
            };
            for i in 0..100 {
                active.record_observation(
                    RuleIndex(0),
                    &EventKey::from(format!("k{i}")),
                    &json!({"i": i}),
                    10,
                );
            }
            let store = active.latest_payloads.lock().unwrap();
            assert!(store.map.len() < MAX_LATEST_PAYLOADS);
            assert!(store.total_bytes <= 25);
            let expected: usize = store.map.values().map(|r| r.payload_len).sum();
            assert_eq!(store.total_bytes, expected);
        }

        #[test]
        fn refresh_same_key_replaces_size_accounting() {
            let active = ActiveEvents::default();
            let large = json!({"blob": "x".repeat(100)});
            let small = json!({"v": 1});
            active.record_observation(RuleIndex(0), &ek("k"), &large, len(&large));
            active.record_observation(RuleIndex(0), &ek("k"), &small, len(&small));
            let store = active.latest_payloads.lock().unwrap();
            assert_eq!(store.map.len(), 1);
            assert_eq!(store.total_bytes, len(&small));
            assert_eq!(store.map[&(RuleIndex(0), ek("k"))].payload, small);
        }

        #[test]
        fn take_falls_back_to_snapshot_after_budget_eviction() {
            let active = ActiveEvents {
                budget_bytes: 50,
                ..Default::default()
            };
            active.insert(
                1,
                event(Some("k"), json!({"v": "dispatch"}), RetainStrategy::Last),
            );
            // A newer observation for the pair, then enough other keys to evict it.
            active.record_observation(RuleIndex(0), &ek("k"), &json!({"v": "newest"}), 30);
            for i in 0..3 {
                active.record_observation(RuleIndex(0), &ek(&format!("x{i}")), &json!({}), 30);
            }
            // Click after eviction: the pair is gone, so the dispatch snapshot stands.
            assert_eq!(active.take(1).unwrap().payload, json!({"v": "dispatch"}));
        }
    }

    mod namespacing {
        use super::*;

        #[test]
        fn latest_payloads_are_namespaced_by_topic_rule() {
            let active = ActiveEvents::default();
            // Two rules whose event keys resolve to the same string stay
            // separate: rule 1's observation must not substitute into rule 0's
            // entry at take() time.
            active.insert(1, event_for(RuleIndex(0), "k", json!({"v": "dispatch-a"})));
            active.insert(2, event_for(RuleIndex(1), "k", json!({"v": "dispatch-b"})));
            active.record_observation(
                RuleIndex(0),
                &ek("k"),
                &json!({"v": "rule-a-newest"}),
                len(&json!({"v": "rule-a-newest"})),
            );
            active.record_observation(
                RuleIndex(1),
                &ek("k"),
                &json!({"v": "rule-b-newest"}),
                len(&json!({"v": "rule-b-newest"})),
            );
            assert_eq!(
                active.take(1).unwrap().payload,
                json!({"v": "rule-a-newest"})
            );
            assert_eq!(
                active.take(2).unwrap().payload,
                json!({"v": "rule-b-newest"})
            );
        }

        #[test]
        fn first_retention_scan_ignores_other_topic_rules() {
            let active = ActiveEvents::default();
            active.insert(
                1,
                ActiveEvent {
                    rule_idx: RuleIndex(0),
                    event_key: Some(EventKey::from("k")),
                    payload: json!({"v": "rule-a-first"}),
                    actions: actions(),
                    retain: RetainStrategy::First,
                },
            );
            // Rule 1 resolves the same key string but is a different rule: it
            // keeps its own snapshot instead of copying rule 0's.
            active.insert(
                2,
                ActiveEvent {
                    rule_idx: RuleIndex(1),
                    event_key: Some(EventKey::from("k")),
                    payload: json!({"v": "rule-b-own"}),
                    actions: actions(),
                    retain: RetainStrategy::First,
                },
            );
            assert_eq!(
                active.take(1).unwrap().payload,
                json!({"v": "rule-a-first"})
            );
            assert_eq!(active.take(2).unwrap().payload, json!({"v": "rule-b-own"}));
        }
    }
}
