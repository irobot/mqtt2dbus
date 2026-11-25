# TODOs — mqtt2dbus

Maintainer todos for mqtt2dbus, moved here from `AGENTS.md` (which is
reserved for targeted work only).

## Quirks & Pitfalls

1. **Head-of-line blocking on images.** `handle_mqtt_payload` awaits the image
   fetch (5 s timeout) inline in the single event-loop task — a slow/dead image
   host stalls all subsequent notifications.
2. **`NotifyHints.image_data` is a self-admitted hack** — the inline comment on
   that field in `dbus.rs`: "not quite right for raw bytes". Works via
   `SerializeDict` → `(iiibiiay)` tuple, but treat as fragile if changing the
   hint.
3. **Subscriptions use `QoS::AtMostOnce`** (the `subscribe()` calls in
   `main()`, `src/main.rs`) — messages can be lost on reconnect; MQTT
   auto-reconnect is relied upon via `poll()` retry (see the comment in the
   event-loop task).
4. **Nightly-only toolchain.** Plain `cargo build` fails on stable; use
   `nix shell` or install nightly. OpenSSL is a hard build dependency
   (native-tls).
5. Minor: `Config::load(path: &PathBuf)` should be `&Path` (clippy would flag);
   `flake.nix` `checks` duplicates the whole build stanza instead of reusing
   `makeRustPackage`.

## Open Questions

- [ ] Should `config.toml` stay in the repo as an example (using `{{ env() }}`
      for secrets), move to an `example/` dir, or be gitignored?
