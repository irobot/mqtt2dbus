# Message Flow

Diagrams of the mqtt2dbus data flow, based on the current code (click-time
action rendering, per-topic `EventStore`, dedup rollback channel).

## Main Pipeline (MQTT publish → desktop notification)

```mermaid
flowchart TD
    broker["MQTT broker publish"] --> poll["event_loop.poll()<br/>(MQTT event-loop task)"]
    poll -->|"Ok(event)"| drain["drain_rollbacks()<br/>(non-blocking)"]
    drain --> resub{"needs_resubscribe?<br/>(after reconnect)"}
    resub -->|"yes"| resub_ok["Re-subscribe all<br/>topic patterns (QoS 0)"]
    resub -->|"no"| select
    resub_ok --> select["select_rule(topic)<br/>first match in config order<br/>→ (rule_idx, TopicRuntime)"]
    select -->|"no match"| drop_msg["warn + drop message"]
    select -->|"rule_idx + TopicRuntime (rule + EventStore)"| input["screen_payload()"]

    input --> parse{"Parse JSON +<br/>object check"}
    parse -->|"invalid JSON"| err["Err → error!-logged"]
    parse -->|"non-object"| skip["Ok(None) → skip"]
    parse -->|"object"| haskey{"rule has event_key?"}
    haskey -->|"no"| rec_check{"resolved_key is Some<br/>AND rule has actions?"}
    haskey -->|"yes"| key["key_at(payload, event_key path)<br/>→ resolved_key"]
    key --> rec_check
    rec_check -->|"yes"| observe["active.record_observation(rule_idx, key, payload, payload_len)<br/>(every observed payload —<br/>emits and suppressions alike)"]
    observe --> decide
    rec_check -->|"no"| decide
    decide --> suppressed{"EmitDecision::Suppress?"}
    suppressed -->|"yes"| skip
    suppressed -->|"no"| render

    render["render_or_rollback()<br/>render_notification(): Topic::render()<br/>— title, body, image URL, action labels<br/>(action payloads stay raw)"] -->|"error"| rb
    render -->|"ok"| spawn["tokio::spawn — I/O task"]

    spawn --> proxy{"NotificationsProxy::new()"}
    proxy -->|"error"| rb["request_rollback(rule_idx, key)<br/>→ rollback channel"]
    proxy -->|"ok"| img{"image_url set?"}
    img -->|"yes"| fetch["fetch_image_as_dbus_hint()<br/>(fetch → decode → resize → RGBA)"]
    img -->|"no"| dispatch
    fetch --> dispatch["dispatch_notification()"]
    dispatch -->|"error"| rb
    dispatch -->|"ok (id)"| insert["ActiveEvents::insert(id, ActiveEvent)<br/>(rules with actions only):<br/>entries[id] = rule_idx + payload snapshot<br/>+ raw actions + retain"]
    rb -.->|"bounded channel (256)"| drain
```

## Registry Insert Semantics

`ActiveEvents` (in `src/active.rs`) holds two maps, both mutex-protected:

- `entries`: keyed by **D-Bus notification id** (`u32`). Each `ActiveEvent`
  carries the dispatch-time payload snapshot, the raw (unrendered) actions
  keyed `action_{i}`, the topic's retain strategy, and the rule's
  **`rule_idx`** (its position in the config-order `TopicRuntime` slice). Under
  `First` retention with a resolved event key, `insert()` replaces the
  snapshot with a clone of an earlier live entry's payload for the same
  `(rule_idx, event_key)` pair.
- `latest_payloads`: keyed by **`(rule_idx, resolved event key)`** (rule
  index + key string), holding the newest observed payload with a
  monotonic sequence stamp. Two caps apply, and `record_observation()`
  refreshes the sequence stamp on re-observation:
  - `MAX_LATEST_PAYLOADS` = 4096 records (`src/active.rs:65`): inserting a
    *new* `(rule_idx, key)` pair past the cap evicts the lowest-sequence
    (oldest) record; refreshing an existing pair does not change the record
    count and does not evict by this cap.
  - `MAX_LATEST_PAYLOAD_BYTES` = `64 * 1024 * 1024` (64 MiB) cumulative
    (`src/active.rs:72`): each record counts by its raw MQTT byte length
    (`payload_len`, not parsed-`Value` heap usage); after insertion, oldest
    records are evicted until the total is within budget (a record no larger
    than the budget always survives its own insertion).
  Written by `record_observation()` for every observation (emits *and*
  suppressions). The `(rule_idx, key)` namespacing mirrors the per-rule
  `EventStore`: two rules whose keys resolve to the same string do not share
  records.

## Click Path (ActionInvoked / NotificationClosed)

```mermaid
flowchart TD
    clicked["D-Bus ActionInvoked signal<br/>(id, action_key)"] --> take["ActiveEvents::take(id)"]
    take --> entry["Retain-aware payload resolution:<br/>Last → newest observed payload from<br/>latest_payloads (snapshot fallback)<br/>First → first-sighting snapshot"]
    entry -->|"no entry"| warn_drop["warn + ignore"]
    entry --> lookup{"action_key in<br/>entry.actions?"}
    lookup -->|"missing"| warn_drop
    lookup -->|"found"| render_click["to_executable(): render raw action<br/>template against payload<br/>(click-time env; command binary<br/>is never rendered)"]
    render_click --> validate["Validate:<br/>URL — http/https scheme only<br/>Command — no null bytes, ≤ 4096 bytes"]
    validate -->|"error"| warn_drop
    validate --> url{"Action kind"}
    url -->|"Url"| open["xdg-open (open crate)"]
    url -->|"Command"| spawn_proc["std::process::Command::spawn()<br/>(no shell)"]

    closed["D-Bus NotificationClosed signal<br/>(id)"] --> delay["spawn: sleep 2 s"]
    delay --> take2["ActiveEvents::take(id)<br/>fallback cleanup if no action fired"]
```

## Dedup Rollback (Render or Dispatch Failure)

```mermaid
flowchart LR
    fail["Render, proxy-creation,<br/>or dispatch failure"] --> send["request_rollback()<br/>try_send(rule_idx, event_key)"]
    send -->|"channel full / no key"| best["warn + drop<br/>(best-effort)"]
    send -->|"ok"| rx["rollback channel<br/>(bounded, capacity 256)"]
    rx -->|"drained on next event-loop iteration"| forget["EventStore::forget(key)<br/>on the arriving rule's store<br/>→ key may re-emit"]
```

## Legend & Notes

- **EventStore vs ActiveEvents**: each `TopicRuntime` (rule) owns one
  `EventStore`, living exclusively on the MQTT event-loop task (no locking;
  sequential processing). The store tracks dedup state only — per-key values
  recorded at the last emit. Payloads retained for click-time rendering live
  in `ActiveEvents`, which is shared across tasks via `Arc` and internally
  mutex-guarded. Spawned dispatch tasks reach the task-local stores only
  through the rollback channel.
- **decide/commit split**: `decide()` is read-only; `commit()` is called
  immediately after, *not* gated on dispatch success — render or dispatch
  failure is undone later via the rollback channel (`forget`).
- **retain semantics** (`retain` in the topic config) control *which payload
  a click renders against*: `last` (default) resolves against the newest
  observed payload for the rule's `(rule_idx, event key)` pair, including
  payloads whose own notification was suppressed; `first` renders against the
  first-sighting snapshot, shared across live entries for the same pair.
- **renotify vs retain are orthogonal**: `renotify_on` (with the event store)
  controls *whether* a repeated event key emits a new notification at all
  (emit only when a renotify path value changes); `retain` controls *what
  data* a click on the resulting notification sees. A topic can suppress all
  repeats yet still use `last` retention, or emit freely with `first`
  retention.
- **Unresolved event key** (`None` from `key_at`): the message always emits
  (no dedup), no observation is recorded, and the entry keeps its
  dispatch-time snapshot.
- **Best-effort latency**: rollbacks apply on the next MQTT event;
  `latest_payloads` is never rolled back (an observed-but-not-dispatched
  payload still counts as an observation). Both are acceptable under QoS 0.