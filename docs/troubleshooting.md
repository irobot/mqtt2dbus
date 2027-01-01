# Troubleshooting

If something isn't working, start here. Each section begins with what you
see, then what to try, and only afterwards the technical detail behind it.
If you only have a minute, stop at the **Try this** steps — the detail is
there when you want to dig deeper.

## First: see what happened

**Try this, in order:**

First, work out which way it is running — the next steps differ.

1. **As a service:** stop it first so the log isn't flooded:
   `systemctl --user stop mqtt2dbus.service`, then read its log and
   status: `journalctl --user -u mqtt2dbus.service` and
   `systemctl --user status mqtt2dbus.service`.
2. **In the foreground:** run it directly so the first error is shown:
   `mqtt2dbus --config-file /path/to/config.toml` (use the same
   `--config-file` flags the service uses, if any).
3. **Either way, for anything silent:** re-run in the foreground with
   more detail: `RUST_LOG=debug mqtt2dbus --config-file /path/to/config.toml`
   (see [Development](../README.md#development) for the foreground
   example).

**In detail**

Verbosity is controlled by the `RUST_LOG` environment variable. When it is
unset or empty, logging defaults to `info`; an unparsable `RUST_LOG` value
(log level) prints

```text
invalid RUST_LOG, falling back to "info":
```

followed by the reason the value could not be parsed, to stderr, and also
falls back to `info`. The valid log levels are `off`, `error`, `warn`,
`info`, `debug`, and `trace` (case-insensitive); the default is `info`.

The Home Manager service restarts on failure (`Restart = "on-failure"`,
`RestartSec = "5s"`) and sets no `RUST_LOG`, so `RUST_LOG=debug` does not
affect a running service — foreground debug runs are the supported way to
get extra detail. A rate-limit layer also summarises repeated identical
error lines (summary interval 60 s), so the absence of a repeated line is
not proof that the error stopped.

## Which binary and config file is the service using?

You ran `mqtt2dbus` in the foreground and observed different
behaviour, or you need to determine which binary and config file the
service uses. The unit file, not the path entered in the terminal,
determines which binary and config file are used.

**Try this, in order:**

1. Extract the service's command line:

   ```sh
   systemctl --user show mqtt2dbus -p ExecStart --value \
     | sed -E 's/^.*argv\[\]=//; s/ ; ignore_errors.*//'
   ```

   This prints the `argv[]` field of the `ExecStart` property (the
   binary path and any `--config-file` arguments) without the
   surrounding serialization. If the line is too long to read,
   append `| fold -w 120` to wrap it at 120 columns.
2. Stop the service, then paste that line into a terminal to run the
   same command in the foreground (add `RUST_LOG=debug` in front for
   more detail, see [First: see what happened](#first-see-what-happened)).
3. If `--value` produces no output (for example, the unit is not
   loaded yet), read the unit file: `systemctl --user cat
   mqtt2dbus`. The `ExecStart` line appears in the `[Service]`
   section.

**In detail**

The Home Manager module builds `ExecStart` from the package's
executable (`lib.getExe`), then adds up to two `--config-file`
arguments — the flag is repeatable, and later files win per-field:

- First, only when `services.mqtt2dbus.configFile` is set: a Nix
  store copy of that file, preserving its `.toml`/`.json` extension.
- Second, only when the Nix `mqtt` / `topics` / `settings` /
  `allowedHosts` options produce a non-empty generated config: the
  generated TOML config at the stable path
  `${config.xdg.configHome}/mqtt2dbus/generated-config.toml`, a
  Home Manager-managed read-only symlink into the Nix store.

The line may contain two `--config-file` flags, one, or none.
Re-extract it after a rebuild if `configFile` is set, as that store
path changes; the generated-config path is stable. Copy the resulting
line without retyping the paths. If no `--config-file` flag is
present, the daemon falls back to `MQTT2DBUS_CONFIG` or the default
config path.

## It won't start

The daemon exits before it can listen for messages. The first error shown
is the one to fix — later errors, if any, are usually consequences of it.

**Try this, in order:**

1. Stop the restarting service, then run the binary in the foreground and
   read only the *first* error (see [First: see what happened](#first-see-what-happened)).
2. Check the config file exists, has a `.toml` or `.json` extension, and
   is readable by your user.
3. Find the line named by that first error in the table below and fix it.
4. Re-run in the foreground. Fix one thing at a time so you can see which
   change cleared the error.

**In detail**

Startup runs in this order, and a failure stops the process before the
next step:

1. Resolve and load config files (templates and icons are rendered here).
2. Apply CLI overrides.
3. Validate `[mqtt.tls]` structure.
4. Resolve MQTT settings and check the host is non-empty.
5. Check there is at least one topic rule.
6. Connect to the D-Bus session bus.
7. Connect to MQTT: credential check, then TLS file reads, then
   subscriptions, then an initial poll.
8. Build the HTTP client used for image fetches.

The table is ordered the same way — the first matching row is the one to
act on:

| First error you see | Config line to check |
| --- | --- |
| `no config files specified` | A config path is expected; give `--config-file` or set `MQTT2DBUS_CONFIG`. |
| `config file '/home/you/.config/mqtt2dbus/config.toml' has no file extension; expected .toml or .json` | Rename the file to end in `.toml` or `.json`. |
| `failed to read config file: /home/you/.config/mqtt2dbus/config.toml` | The file is missing, unreadable, or too large. Underlying reasons include `not a regular file: '/home/you/.config/mqtt2dbus/config.toml'`, `file is 2097152 bytes, exceeds max 1048576`, `content is not valid UTF-8: ...`, and `could not open: ...` — config files are capped at 1 MiB. |
| `failed to parse TOML config '/home/you/.config/mqtt2dbus/config.toml': ` / `failed to parse JSON config '/home/you/.config/mqtt2dbus/config.json': ` | Syntax error in that file — fix the line the parser names. |
| `unsupported config file extension '.yaml' for '/home/you/.config/mqtt2dbus/config.yaml'; expected .toml or .json` | Use `.toml` or `.json` only. |
| `failed to finalize config '/home/you/.config/mqtt2dbus/config.toml'` | A template or rule inside the file failed. Look at the inner message: `failed to render setting 'frigate_password'`, `failed to finalize allowed_hosts`, `topic 'frigate/#': icon`, `failed to render icon template 'video-camera'`, `failed to render mqtt host` / `failed to render mqtt username` / `failed to render mqtt password`, or `failed to render mqtt.tls.pkcs12_password`. |
| `Failed to read password file '/run/secrets/mqtt-password'` | The `--mqtt-password-file` path is wrong or unreadable. |
| `no config directory could be determined and no explicit config file was given; set --config-file or MQTT2DBUS_CONFIG` | Give an explicit `--config-file` or `MQTT2DBUS_CONFIG`. |
| `[mqtt.tls] requires 'ca_cert' (path to a CA certificate PEM file)` | Add `ca_cert` under `[mqtt.tls]`. |
| `[mqtt.tls] 'cert' and 'key' must both be set or both absent` | Rustls builds only: set both `cert` and `key`, or neither. |
| `[mqtt.tls] 'pkcs12_password' is required when 'pkcs12' is set (path: /home/you/.config/mqtt2dbus/identity.p12)` | Native-tls builds only: add `pkcs12_password` alongside `pkcs12`. |
| `mqtt host must not be empty` | Set `mqtt.host` (or `--mqtt-host`) to a non-empty value. |
| `config contains no topic rules; add at least one [[topics]] entry` | Add at least one `[[topics]]` rule. |
| `mqtt username is set but no password was given; set a password or remove the username` (or the mirrored password variant) | Set both `mqtt.username` and `mqtt.password`, or remove the one that is set. Empty strings count as present, so a lone empty value still fails. This check runs before any TLS or subscription attempt. |
| `failed to read CA certificate file /home/you/.config/mqtt2dbus/ca.pem` / `failed to read client certificate file /home/you/.config/mqtt2dbus/client.pem` / `failed to read client key file /home/you/.config/mqtt2dbus/client.key` (rustls) / `failed to read PKCS12 identity file /home/you/.config/mqtt2dbus/identity.p12` (native-tls) | Check the TLS file paths under `[mqtt.tls]` — the files must exist and be readable. |
| `failed to build HTTP client` | This runs only after MQTT has connected, so the cause is not your config. Check the build/runtime environment instead. |

Notes on the details:

- TLS fields are backend-specific. `cert`/`key` exist only in rustls
  builds and `pkcs12`/`pkcs12_password` only in native-tls builds, so a
  field meant for the other backend is not part of that build's schema and
  surfaces as a parse (unknown-field) error.
- Only the TLS *file reads* have fixed error strings above. Malformed
  certificate material is not caught at startup; it surfaces later as an
  initial-poll or runtime MQTT failure (see
  [It was working, then went quiet](#it-was-working-then-went-quiet)).
- Startup errors are returned from `main()` and exit with a non-zero
  status; the quoted strings above are the error contexts printed for
  them.

## It was working, then went quiet

Messages stop arriving even though the daemon appears to be running — or
it never got going at all. The fix depends on whether it reached
`Bridge is running.` in the log.

**Try this, in order:**

1. Confirm the daemon is still running and that the broker is reachable
   from this machine.
2. Check the broker host, port (the TLS default is 8883), and credentials
   in the config.
3. If TLS is used, check the CA and client certificate file paths.
4. Wait through one reconnect cycle (about 5 seconds) and watch the log.
5. If it never got going at all, use [It won't start](#it-wont-start)
   instead.

**In detail**

*Broker.* At startup the daemon logs `Connecting to MQTT` and then, if the
first poll fails, `MQTT initial poll failed` and exits before reaching
`Bridge is running.` — the event loop never starts. Subscription failures
during setup propagate as bare errors with no extra context wrapper.

Once running, every failed poll logs an error with the message
`MQTT error`, the daemon waits 5 seconds, and retries. After the next
successful poll it tries to re-subscribe to every pattern, logging
`Re-subscribed` or `Failed to re-subscribe` per pattern. Messages are
received with QoS 0, which is deliberate: messages published while the
broker is unreachable are lost and are not replayed when the connection
recovers, so a recovered broker does not catch up missed events.

*D-Bus and dispatch.* D-Bus connects before MQTT, so a D-Bus failure
masks any broker problem — check the session bus first, by running
inside a graphical session or with `DBUS_SESSION_BUS_ADDRESS` set. Over
SSH, set it to the D-Bus session bus address of the desktop session on
the target machine. At
startup it logs `Connecting to D-Bus session bus...` and then exits with
the context `Failed to connect to D-Bus session bus` (only that context
is a fixed string; the underlying cause varies).

At runtime, a failed proxy creation logs `failed to create D-Bus proxy`
and a failed send logs `notification dispatch failed`; each is followed
by a dedup rollback so the event can notify again. Successful sends log
`dbus notification sent`. If the click or close listeners themselves
fail to set up, the log shows `failed to create D-Bus Notifications
proxy` or `failed to subscribe to ActionInvoked signal stream`, followed
by `action_invoked_listener exited` or
`notification_closed_listener exited` — those listener tasks are not
restarted. Image-fetch and click-time allow-list failures are separate
cases: see [The picture is missing](#the-picture-is-missing) and
[A button does nothing](#a-button-does-nothing).

### TLS / mTLS

The broker is reachable and your credentials look right, but the
connection or the initial poll still fails. This is worth checking
separately when the broker may require a client certificate.

**Try this, in order:**

1. Ask whether the broker requires a client certificate (mTLS), not just
   a username and password.
2. If it does, set `[mqtt.tls]` with `ca_cert`, plus `cert` and `key` on
   rustls builds or `pkcs12` (with `pkcs12_password`) on native-tls
   builds, and use port `8883`.
3. Note that certificate authentication may replace password
   authentication — but if you still set a username, the daemon requires
   a password too, so drop the username or set a password accordingly
   (see [It won't start](#it-wont-start)).
4. Re-run in the foreground and check whether the failure is a TLS
   file-read error or an initial-poll failure (see detail).

**In detail**

The diagnostic split is the TLS *file reads* versus the initial poll.
Missing or unreadable certificate files fail at startup with the fixed
`failed to read ...` strings in [It won't start](#it-wont-start).
Malformed certificate material, or a certificate the broker rejects, is
not caught at startup: it surfaces as `MQTT initial poll failed` and
the daemon exits before `Bridge is running.` For the full `[mqtt.tls]`
field reference, see [`[mqtt.tls]`](../README.md#mqtttls) — this guide
does not duplicate it.

## Nothing appears for a message

A message arrives on a topic a rule matches, but no notification pops up
— and nothing obvious is wrong.

**Try this, in order:**

1. Confirm the message was actually published on a topic a rule matches.
2. Re-run in the foreground with `RUST_LOG=debug` — several causes only
   appear at debug level.
3. Check the rule's `match` pattern against the actual topic.
4. Check `event_key` and `renotify_on`: a repeat of the same event is
   expected to stay quiet. Then check `ignore`.
5. Check the payload shape: it must be a JSON object with the fields the
   templates use.

**In detail**

In `screen_payload` / `dispatch_mqtt_payload` (via `src/main.rs`), a
message can be dropped at these points:

- Malformed JSON: error `mqtt payload error`, with inner context
  `failed to parse JSON on topic ... json (truncated): ...`.
- Not a JSON object: `Skipping non-object JSON payload; expected a JSON
  object for template context` (warning).
- Deny-list match (`ignore`): `ignoring message matching deny-list`
  (debug only). The message is dropped before dedup.
- Duplicate event (same `event_key`, `renotify_on` unchanged):
  `suppressed duplicate notification` (debug only). The message still
  records a click-time observation, so a later click can use it.
- Unusable `event_key` (missing, or resolving to a non-scalar value):
  `event key path unusable` (warning). The message is still emitted —
  this fails open, with no dedup state created for it.
- No matching rule: `No rule matched topic` (warning).
- Too many notifications in flight: `dispatch concurrency limit reached
  (8 in flight); dropped notification` (warning). The message is dropped
  before any dedup state is committed.

## The picture is missing

The notification appears, but without its picture. The notification
itself is fine — only the image is dropped.

**Try this, in order:**

1. Check the image URL uses `http` or `https`.
2. If you've set `allowed_hosts`, check the host is listed in it —
   exact hostname only, no subdomains and no port.
3. Check the host actually serves the image and responds successfully.
4. Only then look at the log for the specific reason.

**In detail**

The spawned dispatch task logs a single umbrella warning,
`image fetch failed`, and then dispatches the notification without the
image. The inner causes, in the order they are checked, include:

```text
invalid image URL 'htp://example.com/snapshot.jpg'
refusing non-http(s) image URL: ftp://example.com/snapshot.jpg
host 'camera.example.com' is not in allowed_hosts
failed to fetch image from https://camera.example.com/snapshot.jpg
HTTP 404 fetching image from https://camera.example.com/snapshot.jpg
image response too large (25000000 bytes, max 20971520): https://camera.example.com/snapshot.jpg
failed to decode image from https://camera.example.com/snapshot.jpg
image dimensions too large (8000x7000, max 50000000 pixels)
```

The host check runs before any network I/O, and an empty or absent
`allowed_hosts` means no restriction — in that case startup logs

```text
no allowed_hosts configured: image fetches and action URLs may target any host, including localhost and cloud metadata endpoints
```

Setting `allowed_hosts` is a security control, not a fix for a broken
image: for hardening guidance, see
[Security notes](../README.md#security-notes) and
[`allowed_hosts`](../README.md#allowed_hosts-top-level).

## A button does nothing

The notification appears, but pressing a button has no visible effect.

**Try this, in order:**

1. Don't expect a second press on the same notification to retry — wait
   for a fresh notification and try again (see detail).
2. Check the action's URL, command, or publish target. If you've set
   `allowed_hosts`, check the host is in it (exact host, `http`/`https`
   only).
3. Check any `env('...')` variable the action uses is set now — it is
   re-read at click time, not at dispatch.
4. If the button spawns a command, check the binary exists and that each
   argument is written so a payload value cannot add a leading `-`.
5. Look at the log for the reason (see detail).

**In detail**

A click first logs `Action invoked`, then renders and validates the
action against the payload chosen by the rule's `retain` policy. A
render or validation failure logs `action failed to render/validate,
skipping` with an inner context such as:

```text
failed to render action URL template 'https://example.com/evt/{{ after.id }}'
rendered action URL is not a valid URL: 'not a url'
action URL scheme 'ftp' is not allowed (only http/https permitted): 'ftp://example.com/evt/123'
host 'example.com' is not in allowed_hosts
failed to render command arg template '{{ after.id }}'
rendered argument starts with '-' but the template does not: ...
an argument is 5000 bytes (max 4096)
command action validation failed
mqtt action validation failed
mqtt action payload is 70000 bytes (max 65536)
```

Failures after successful rendering are distinct:

```text
failed to open event url
failed to publish mqtt action
failed to execute command
spawned command exited with non-zero status
```

One behaviour to expect: the registry entry is removed *before* the
action is rendered, so a failed click cannot be retried on the same
notification. A second click logs `no active event found for
notification, ignoring`; a new attempt needs a new notification.

`read()` is not available in click-time (or per-message) templates, so
a template calling it fails to render and the click is dropped like any
other render failure. A `read()` failure at config load time only warns
`read() refused` and renders empty, which can cascade into an empty
host or other value — see
[Template context](../README.md#template-context).

## A notification never appears because of a template

The message matches, but no notification appears because a title, body,
image, or button label template fails to render for that payload.

**Try this, in order:**

1. Check the title, body, image, and action-label templates against a
   real payload sample.
2. Fix the template, or send a payload in the shape the templates expect.
3. Send the message again — a failed render does not permanently block
   the event.

**In detail**

Dispatch-time render failures surface as `mqtt payload error` (error)
in the event loop, with inner contexts such as
`failed to render title for topic frigate/#`,
`failed to render body for topic frigate/#`,
`failed to render image template: ... for topic: ...`,
`failed to render action label 'Open {{ after.camera }}'`, or
`failed to render app_name for topic frigate/#`. No notification is
sent, and the dedup commit is rolled back
(`rolled back dedup state`, debug only), so a corrected payload for the
same event can re-notify. This is distinct from click-time failures in
[A button does nothing](#a-button-does-nothing), where the notification
already appeared and only the button's own template fails.

## What this guide doesn't cover

This guide covers runtime failures of a running or starting daemon. It
deliberately does not cover:

- Generic Nix or Cargo build failures, `nix develop` / `cargo install`
  errors, Nix evaluation errors, or `cargo clippy` / `cargo fmt`.
- Security hardening, SSRF, publish-topic allow-listing, and
  DNS/port caveats — see
  [Security notes](../README.md#security-notes).
- Template-language tutorials, the config reference, or dedup semantics
  — see [Configuration](../README.md#configuration) and
  [Deduplication and renotify](../README.md#deduplication-and-renotify).
- Shutdown and service `Restart=` behaviour beyond the restart note in
  [First: see what happened](#first-see-what-happened).
- TLS certificate *parse* errors, D-Bus/zbus underlying error texts, or
  rumqttc internals — no fixed strings exist for these in the code; see
  the relevant sections above for what *is* reported.
