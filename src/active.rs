//! Registry of dispatched (live) notifications.
//!
//! Holds the data needed to render and execute action buttons at click
//! time: one [`ActiveEvent`] per live D-Bus notification id, plus the
//! newest observed payload per `(rule index, resolved event key)` pair
//! (`latest_payloads`), which [`RetainStrategy::Last`] clicks resolve
//! against. Payload records and the `First` retention scan are scoped by
//! [`RuleIndex`] (the rule's position in the config-order runtimes
//! slice) so rules resolving to the same key string cannot
//! cross-contaminate, mirroring the per-rule dedup stores.
//!
//! The mutexes are owned internally (one lock site per map, brief guards,
//! no lock held across `.await`); poisoning is recovered from with a
//! `warn!` rather than propagated to callers.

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
pub struct RuleIndex(usize);

impl RuleIndex {
    /// The underlying slice position, for indexing into the runtimes
    /// slice.
    pub fn index(self) -> usize {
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

/// Maximum number of `latest_payloads` records. Insertions past this cap
/// evict the record with the oldest sequence stamp (FIFO by record order),
/// mirroring `MAX_TRACKED_KEYS` in `crate::emit`.
const MAX_LATEST_PAYLOADS: usize = 4096;

/// Maximum cumulative `latest_payloads` byte budget. Each record's size is
/// its raw payload slice length (MQTT message bytes), not the parsed-`Value`
/// heap usage. Bounds worst-case retention to 64 MiB instead of the ~4 GiB
/// the 4096-record cap alone would allow (4096 × 1 MiB, where 1 MiB is the
/// per-message ceiling enforced by `MAX_MQTT_PACKET_SIZE` upstream); since
/// every individual record is ≤ 1 MiB, a single record can never exceed the
/// budget, so byte-budget eviction always terminates with a non-empty map.
const MAX_LATEST_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

/// One `latest_payloads` record: sequence stamp, recorded raw payload byte
/// length, and the payload itself.
#[derive(Debug)]
struct PayloadRecord {
    seq: u64,
    bytes: usize,
    value: Value,
}

/// The `latest_payloads` map bundled with its cumulative byte counter. Both
/// live behind one mutex so counter updates and map mutation stay atomic and
/// the poison-recovery path stays a single site.
#[derive(Debug, Default)]
struct LatestPayloadStore {
    map: HashMap<(RuleIndex, EventKey), PayloadRecord>,
    total_bytes: usize,
}

/// Per-notification data required to render and execute its action buttons
/// at click time.
pub struct ActiveEvent {
    /// Index of the topic rule (position in the config-order runtimes
    /// slice) that dispatched this notification; the namespace for
    /// `latest_payloads` records and the `First` retention scan.
    pub rule_idx: RuleIndex,
    /// Resolved event key at dispatch time. `None` when the key path did
    /// not resolve or the rule configures no `event_key`.
    pub event_key: Option<EventKey>,
    /// Dispatch-time payload snapshot; the render source under `First`
    /// retention and whenever `latest_payloads` has no record for the key.
    pub payload: Value,
    /// Raw (unrendered) config actions keyed by D-Bus action key
    /// (`action_{i}`).
    pub actions: HashMap<String, Action>,
    /// Retention policy; read by [`ActiveEvents::take`] to select the
    /// payload the actions render against.
    pub retain: RetainStrategy,
}

/// Registry of live notifications and observed payloads.
pub struct ActiveEvents {
    /// Keyed by D-Bus notification id.
    entries: Mutex<HashMap<u32, ActiveEvent>>,
    /// Newest observed payload per `(rule index, resolved event key)`
    /// pair, stamped with a monotonic sequence for FIFO eviction and
    /// accounted for in the cumulative byte budget.
    latest_payloads: Mutex<LatestPayloadStore>,
    /// Monotonic counter stamping each `latest_payloads` record with its
    /// observation order. Used for FIFO eviction (lowest stamp = oldest
    /// observation); a refreshed key carries a higher stamp, so refreshes
    /// reset its age. Taken atomically before acquiring the `latest_payloads`
    /// lock.
    next_seq: AtomicU64,
    /// Cumulative byte budget for `latest_payloads`; defaults to
    /// [`MAX_LATEST_PAYLOAD_BYTES`]. Private so unit tests can inject a
    /// smaller budget without allocating tens of MiB.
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
    /// Called by the event-loop task for every observed message with a
    /// resolved key on a rule that has actions, before the dedup decision. Under
    /// [`RetainStrategy::Last`] this is what makes clicks render against
    /// the newest observed payload — including payloads whose own
    /// notification was suppressed. Records are namespaced by
    /// `rule_idx` so two rules resolving to the same key string stay
    /// separate.
    ///
    /// Two caps apply, whichever binds first: the record cap
    /// ([`MAX_LATEST_PAYLOADS`], one eviction per call suffices) and the
    /// cumulative byte budget (evicts oldest-stamped records until the
    /// budget is met).
    pub fn record_observation(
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
                bytes: payload_len,
                value: payload.clone(),
            },
        ) {
            store.total_bytes -= old.bytes;
        }
        store.total_bytes += payload_len;
        // One insert per call: a single oldest-record eviction restores the cap.
        if store.map.len() > MAX_LATEST_PAYLOADS
            && let Some(oldest) = oldest_stamped_key(&store)
            && let Some(evicted) = store.map.remove(&oldest)
        {
            store.total_bytes -= evicted.bytes;
        }
        // Byte budget: each record is ≤ 1 MiB (MAX_MQTT_PACKET_SIZE), well
        // under the 64 MiB budget, so evicting the oldest record eventually
        // brings total_bytes under the budget; total_bytes is the sum of all
        // records' bytes, so the subtraction cannot underflow.
        while store.total_bytes > self.budget_bytes && !store.map.is_empty() {
            let Some(oldest) = oldest_stamped_key(&store) else {
                break;
            };
            if let Some(evicted) = store.map.remove(&oldest) {
                store.total_bytes -= evicted.bytes;
            }
        }
    }

    /// Register a dispatched notification under its D-Bus id.
    ///
    /// Under [`RetainStrategy::First`] with a resolved event key, the
    /// snapshot is replaced with a clone of an earlier live entry's payload
    /// for the same `(rule_idx, event key)` pair, so every live
    /// notification for that key renders against the first-sighting
    /// payload. "First" is scoped per live entry: once all entries for a
    /// key are taken, a new sighting starts a fresh first sighting. The
    /// scan over live entries is O(n); the entry count is bounded by live
    /// notifications, which is acceptable.
    pub fn insert(&self, id: u32, mut event: ActiveEvent) {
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

    /// Remove and return the entry for `id`.
    ///
    /// Under [`RetainStrategy::Last`] with a resolved event key, the newest
    /// observed payload from `latest_payloads` for the entry's
    /// `(rule_idx, event key)` pair is substituted into the returned
    /// event when a record exists, so callers render clicks against the
    /// newest observed payload without knowing the retention policy.
    /// Entries with no event key, `First` entries, and `Last` entries whose
    /// pair was evicted from `latest_payloads` keep their own
    /// dispatch-time snapshot.
    pub fn take(&self, id: u32) -> Option<ActiveEvent> {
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
                entry.payload = record.value.clone();
            }
        }
        Some(entry)
    }
}

/// Key of the record with the lowest sequence stamp.
fn oldest_stamped_key(store: &LatestPayloadStore) -> Option<(RuleIndex, EventKey)> {
    store
        .map
        .iter()
        .min_by_key(|(_, record)| record.seq)
        .map(|(key, _)| key.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::UrlAction;
    use serde_json::json;

    fn actions() -> HashMap<String, Action> {
        let mut map = HashMap::new();
        map.insert(
            "action_0".to_string(),
            Action::Url(UrlAction {
                url: "https://example.com".into(),
            }),
        );
        map
    }

    fn ek(s: &str) -> EventKey {
        EventKey::from(s)
    }

    /// Raw payload slice length, mirroring what the event loop passes in
    /// `handle_payload_input()`.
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

    /// Same as [`event`] but under a specific rule index.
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
            // The dispatch that produced the entry...
            active.insert(
                1,
                event(Some("k"), json!({"v": "dispatch"}), RetainStrategy::Last),
            );
            // ...followed by an emit refresh and a suppressed repeat; both are
            // recorded as observations, so the click renders against the newest.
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
                store.map[&(RuleIndex(0), EventKey::from("k00001"))].value,
                json!({"i": 1})
            );
            assert_eq!(store.map.len(), MAX_LATEST_PAYLOADS);
            // Default budget (64 MiB) is far above the sum, so the record cap is
            // the only binding constraint and accounting stays exact.
            let expected: usize = store.map.values().map(|r| r.bytes).sum();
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
            let expected: usize = store.map.values().map(|r| r.bytes).sum();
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
            let expected: usize = store.map.values().map(|r| r.bytes).sum();
            assert_eq!(store.total_bytes, expected);
            // Second wave: another large record forces out the oldest small one
            // plus itself is kept only if within budget; verify exact accounting.
            drop(store);
            active.record_observation(RuleIndex(0), &ek("big2"), &json!({"v": 1}), 90);
            let store = active.latest_payloads.lock().unwrap();
            // 30 (s0..s2 = 10 each) + 90 = 120 > 100: oldest (s0, seq 1) evicted,
            // still 100, budget met without touching big2.
            assert!(store.map.contains_key(&(RuleIndex(0), ek("big2"))));
            assert!(!store.map.contains_key(&(RuleIndex(0), ek("s0"))));
            assert!(store.total_bytes <= 100);
            let expected: usize = store.map.values().map(|r| r.bytes).sum();
            assert_eq!(store.total_bytes, expected);
        }

        #[test]
        fn budget_and_record_cap_both_apply() {
            // (a) Tiny budget: evictions happen well before the record cap.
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
            let expected: usize = store.map.values().map(|r| r.bytes).sum();
            assert_eq!(store.total_bytes, expected);
            // (b) Default budget: record_observation_fifo_evicts_at_cap covers
            // the case where the 4096-record cap binds first.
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
            assert_eq!(store.map[&(RuleIndex(0), ek("k"))].value, small);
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
