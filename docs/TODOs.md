# TODOs — mqtt2dbus

Maintainer todos for mqtt2dbus, moved here from `AGENTS.md` (which is
reserved for targeted work only).

## Quirks & Pitfalls

1. **README claims `command` is "static string, never rendered" — the code
   renders it.** `Action::render()` in `src/config.rs` runs
   `env.render_str(command, ctx)`. README even has a TODO to enforce
   non-rendering. Docs and code disagree; decide which is intended before
   touching either.
2. **D-Bus action keys are the rendered labels** (`handle_mqtt_payload()` in
   `src/main.rs`: `flat_map(|la| [la.label.clone(), la.label.clone()])`). Keys
   must equal map keys in `ActionData.actions` (also keyed by label) or clicks
   silently no-op. Two actions with identical labels collide in the HashMap —
   only one survives.
3. **One bad MQTT message kills the pipeline.** In the MQTT event-loop task
   (first `tokio::spawn` in `main()` of `src/main.rs`), any `Err` from
   `handle_mqtt_payload` (e.g. non-JSON payload on a matched topic) does
   `break`, ending the event-loop task permanently. The process stays alive but
   never processes again.
4. **`action_data_map` grows unbounded.** Entries are inserted per notification
   and never removed — the `notification_closed` signal is declared in the proxy
   trait (`Notifications` in `dbus.rs`) but never received/handled. Slow
   leak; stale actions stay clickable.
5. **Head-of-line blocking on images.** `handle_mqtt_payload` awaits the image
   fetch (5 s timeout) inline in the single event-loop task — a slow/dead image
   host stalls all subsequent notifications.
6. **Log noise:** `dispatch_notification` warns "No image data available" for
   _every_ notification without an image, even when no image was configured.
7. **`NotifyHints.image_data` is a self-admitted hack** — the inline comment on
   that field in `dbus.rs`: "not quite right for raw bytes". Works via
   `SerializeDict` → `(iiibiiay)` tuple, but treat as fragile if changing the
   hint.
8. **Subscriptions use `QoS::AtMostOnce`** (the `subscribe()` calls in
   `main()`, `src/main.rs`) — messages can be lost on reconnect; MQTT
   auto-reconnect is relied upon via `poll()` retry (see the comment in the
   event-loop task).
9. **Tests mutate process-global env vars** (`unsafe { std::env::set_var }`)
   guarded by a static `ENV_MUTEX` (in the `#[cfg(test)]` module of
   `config.rs`). Any new test touching env vars must take the same guard or it
   will race under parallel test threads.
10. **Nightly-only toolchain.** Plain `cargo build` fails on stable; use
    `nix shell` or install nightly. OpenSSL is a hard build dependency
    (native-tls).
11. Minor: `Config::load(path: &PathBuf)` should be `&Path` (clippy would flag);
    `flake.nix` `checks` duplicates the whole build stanza instead of reusing
    `makeRustPackage`.

## Open Questions

- [ ] Is `command` supposed to be template-rendered or static? (README and
      `Action::render()` in `config.rs` disagree — pitfall #1.)
- [ ] Should a malformed payload on one topic kill the whole bridge (pitfall
      #3), or just log and continue?
- [ ] Is the unbounded `action_data_map` acceptable, or should entries be pruned
      on `notification_closed` (signal already declared but unused)? (pitfall
      #4)
- [ ] Should `config.toml` stay in the repo as an example (with a fake
      password), move to an `example/` dir, or be gitignored? (pitfall #5)
