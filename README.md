# mqtt2dbus

A lightweight **MQTT → D-Bus notification bridge** for Linux desktops.
Subscribes to MQTT topics and turns incoming JSON messages into rich desktop
notifications (via `org.freedesktop.Notifications`) with optional thumbnails and
actionable buttons.

Works with any MQTT publisher that sends JSON payloads — examples below use
[Frigate](https://github.com/blakeblackshear/frigate) and Home Assistant, but
the bridge is source-agnostic.

## How it works

1. Connects to an MQTT broker and subscribes to configured topic patterns.
2. For each incoming message, matches it against your topic rules.
3. Renders the notification **title**, **body**, **image URL**, and **action
   labels** using
   [Jinja2-style templates](https://docs.rs/minijinja/latest/minijinja/) with
   the JSON payload as context. Action **URLs and command args** are kept as
   raw templates and rendered when the button is clicked.
4. Sends a desktop notification over the D-Bus session bus, optionally with a
   thumbnail and action buttons.

## Features

- **Template rendering** — Use `{{ variables }}` from the MQTT JSON payload in
  titles, bodies, image URLs, and actions.
- **Global settings** — Define key-value pairs in your config available as
  `{{ settings.key }}` in any template.
- **Topic wildcards** — Exact match or trailing `/#` (e.g. `frigate/events/#`).
- **Thumbnails** — Fetch an image URL and include it in the notification.
- **Actions** — Attach buttons that open a URL (`xdg-open`) or spawn a command
  (no shell).
- **Nix flake** — Reproducible builds, dev shell, and Home Manager module for a
  systemd user service.

## Configuration

The config file format is detected by extension (`.toml` or `.json`). Default
path: `~/.config/mqtt2dbus/config.toml` (override with one or more
`--config-file <path>` flags or the `MQTT2DBUS_CONFIG` environment variable).
Multiple `--config-file` flags are merged in order (later files win per-field).

### Frigate example

A common use case is relaying
[Frigate](https://github.com/blakeblackshear/frigate) detection events to your
desktop. Frigate publishes structured JSON to topics like `frigate/events`:

```json
{
    "after": {
        "id": 42,
        "camera": "front_door",
        "severity": "record",
        "data": { "objects": ["person", "car"] }
    }
}
```

Config:

```toml
[settings]
frigate_base_url = "https://frigate.example.com"

[[topics]]
match = "frigate/events"
title = "{{ after.severity | capitalize }} alert"
body  = "{{ after.data.objects | join(', ') }} detected on {{ after.camera }}"
image = "{{ settings.frigate_base_url }}/api/events/{{ after.id }}/thumbnail.jpg"

[[topics.actions]]
label = "View event"
navigate = "{{ settings.frigate_base_url }}/events/{{ after.id }}"

[[topics.actions]]
label = "Watch live"
exec = { command = "mpv", args = ["{{ settings.frigate_base_url }}/api/mastcam/stream.m3u8"] }
```

### Home Assistant example

Home Assistant can publish arbitrary JSON to any MQTT topic via automations or
the `mqtt.publish` service. For instance, an automation that fires when a door
sensor triggers:

**Topic:** `ha/notify/front_door` **Payload:**

```json
{
    "message": "Front door opened",
    "entity_id": "binary_sensor.front_door",
    "state": "on"
}
```

Config:

```toml
[settings]
# nothing needed here for this simple case, but you could put e.g. a base URL

[[topics]]
match = "ha/notify/#"
title = "Home Assistant"
body  = "{{ message }} ({{ entity_id }})"

[[topics.actions]]
label = "Open dashboard"
navigate = "http://homeassistant.local:8123"
```

### Reference

#### `allowed_hosts` (top level)

Optional list of exact hostnames that image fetches and click-time action
URLs may target:

```toml
allowed_hosts = ["frigate.example.com"]
```

- Entries are minijinja templates expanded at config load time through the
  load-time environment (the same one that renders setting values and MQTT
  connection fields, so `env()` and `read()` are available), and are checked
  post-render: each rendered value must be a bare hostname — no scheme, port,
  wildcard, or path (each is rejected at config load, aborting startup):

  ```toml
  allowed_hosts = ["{{ env('FRIGATE_ALLOWED_HOST') }}"]
  ```

  Note: minijinja has no URL-parsing builtin, so set the host variable
  separately from any full-URL variable (e.g. `frigate_base_url`) rather than
  trying to extract the host from a URL. Payload values never influence
  allow-list entries.
- Matching is exact and case-insensitive; subdomains of a listed host are
  **not** matched.
- Applies to image URLs (before any network I/O — a disallowed image drops the
  image only, the notification still dispatches) and action-button URLs
  (checked at click time; a disallowed URL logs a warning and the click is
  dropped).
- Absent or empty = no restriction. A disallowed URL never rolls back dedup
  state.

The same option is available in the Home Manager module as
`services.mqtt2dbus.allowedHosts`.

#### `[settings]`

Key-value pairs made available as `{{ settings.<key> }}` in all templates.
Useful for base URLs, paths, or other shared values.

Setting values are rendered as minijinja templates at config load time, so they
can use the `env()` function to pull from environment variables:

```toml
[settings]
base_url = "https://{{ env('DOMAIN') }}"   # rendered at startup
```

#### `[[topics]]`

The same fields are available in the Home Manager module as
`services.mqtt2dbus.topics` (camelCase names, e.g. `appName` for `app_name`),
where they are type-checked at eval time — see
[Defining topics in Nix](#defining-topics-in-nix).

| Field         | Required | Description                                                                                                                                                                                                        |
| ------------- | -------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `match`       | yes      | MQTT topic pattern (exact or trailing `/#`)                                                                                                                                                                        |
| `title`       | yes      | Notification title (Jinja2 template)                                                                                                                                                                               |
| `body`        | yes      | Notification body (Jinja2 template)                                                                                                                                                                                |
| `image`       | no       | Image URL to fetch as thumbnail (Jinja2 template). Omitted if it renders to an empty string.                                                                                                                       |
| `app_name`    | no       | App name shown in notification center (Jinja2 template). Defaults to `mqtt2dbus`.                                                                                                                                  |
| `icon`        | no       | Notification icon. Not a per-message template: resolved **once at config load** through the load-time environment (`env()` and `read()` available); payload variables do not apply (they render to empty and the daemon default applies). Accepts a freedesktop icon theme name (e.g. `dialog-information`) or a file URI (e.g. `file:///home/user/icons/my-icon.png`). Defaults to `""` (daemon default) when omitted. |
| `actions`     | no       | List of action buttons (see below)                                                                                                                                                                                 |
| `event_key`   | no       | Dotted JSON path identifying duplicate events (see Deduplication below). Requires valid path syntax.                                                                                                               |
| `renotify_on` | no       | List of dotted JSON paths; a suppressed message re-notifies when any of these changes value. Requires `event_key`.                                                                                                 |
| `retain`      | no       | `"first"` or `"last"` (default): which observed payload click-time action rendering uses for a live notification. Orthogonal to `renotify_on`. Requires `event_key`.                                                |
| `ignore`      | no       | Map of dotted JSON paths to string literals; a message whose string value at any listed path exactly matches one of its literals is dropped before dedup (see below). Missing or non-string values do not suppress. Does not require `event_key`. |

Every field of a topic rule reads from the message payload —
`title`/`body`/`image` templates, action URLs and args, and dedup keys alike —
so every message a `match` pattern receives must share one payload schema.
The one exception is `icon`, which is resolved at config load time so the
payload can never influence it (notification daemons interpret it as a theme
name or a file URI). `app_name` remains payload-rendered but is display-label
only — the daemon never interprets it as a path or URI. A
broad pattern like `frigate/#` spanning heterogeneous sub-topics (reviews,
events, status) delivers messages of different types: templates render empty or
undefined output and actions can end up wrong or broken. If you need several
payload types, declare multiple narrowly-targeted `[[topics]]` entries.

#### Deduplication and renotify

When `event_key` is set, the first message for a given key value emits a
notification; later messages with the same key value are suppressed. If
`renotify_on` is also set, a suppressed message re-notifies when any listed path
changes value since the last emitted notification — so `new`/`update` messages
differing only in timestamps stay silent, while a severity change notifies
again.

```toml
[[topics]]
match = "frigate/reviews"
title = "{{ after.severity | capitalize }}"
body  = "{{ after.camera }}"
event_key  = "after.id"
renotify_on = ["after.severity"]
retain      = "last"
```

These fields use dotted JSON path syntax against the raw payload (supporting
`[N]` array indices, e.g. `after.data.detections[0]`), **not** minijinja
templates; malformed paths are rejected at config load. If a configured path is
missing from a payload at runtime, the message is emitted anyway (fail-open) and
logged. `retain` is orthogonal to `renotify_on` and affects only click-time
action rendering, never when notifications appear: with `"last"` (default),
action URLs/args on a live notification render against the newest **observed**
payload for the key — including payloads whose own notification was
suppressed; with `"first"`, they render against the first-sighting payload,
which may differ from the on-screen notification. On topics without
`event_key`, retention is irrelevant: each notification renders against its
own dispatch payload. Dedup state is in-memory only: it is bounded (bounded
number of tracked keys) and cleared on daemon restart, which may re-notify
recent events.

`event_key` is a path into the payload, so on a topic that matches mixed
schemas, messages whose key does not resolve are still emitted (no dedup
applies) and extracted keys mix meaning (see the schema note under
`[[topics]]`).

#### Ignoring messages

`ignore` is a deny-list mapping dotted JSON paths to string literals:

```toml
ignore = { "after.data.person" = ["me", "alice"] }
```

A message whose string value at any listed path exactly (case-sensitively)
matches one of that path's literals is dropped before event-key resolution,
dedup, and observation recording — ignored messages never commit dedup state
or retained-payload observations. Only string values match; missing paths
and non-string values (numbers, booleans, arrays, objects, `null`) fail open
and the message proceeds normally. Paths are dotted JSON paths, not
templates, and literals are plain strings, not patterns. `ignore` does not
require `event_key`; malformed paths and empty literal lists are rejected at
config load.

#### `[[topics.actions]]`

Each action is a **`navigate`**, an **`exec`**, or a **`publish`**:

```toml
# Open a URL via xdg-open
[[topics.actions]]
label = "Open"
navigate = "https://example.com/{{ some_field }}"

# Spawn a command directly (no shell)
[[topics.actions]]
label = "Watch"
exec = { command = "mpv", args = ["{{ stream_url }}", "--no-video"] }

# Publish a payload to a topic on the same broker
[[topics.actions]]
label = "Unlock front door"
publish = { topic = "home/door/lock/set", payload = "{{ after.camera }}:unlock" }
```

- `label` — rendered as a template at dispatch time (shown on the button).
- `navigate` — rendered as a template **at click time**, against the payload
  selected by `retain` (see [Deduplication and renotify](#deduplication-and-renotify)),
  then validated to an `http`/`https` URL before `xdg-open` runs.
- `exec.command` — **static string, never rendered.** Must be the literal binary name
  (e.g. `mpv`, `ffplay`).
- `exec.args` — each entry rendered as a template **at click time** (same payload
  as `navigate`) and validated (no null bytes, max 4096 bytes) before spawning.
- `publish.topic` — **literal string, never rendered.** The MQTT topic to publish
  to; wildcards (`#`, `+`), whitespace, control characters, and template
  syntax (`{{`, `{%`, `{#`) are rejected at config load. Both `publish.topic` and
  `publish.payload` are required for an MQTT publish action.
- `publish.payload` — rendered as a template **at click time** (same payload as
  `navigate` and `exec.args`) and published to `publish.topic` with QoS 0 and no retain;
  rendered payloads must be at most 64 KiB and contain no null bytes.

Action URLs and args are validated at click time, not at dispatch: a template
that fails to render, a non-`http`/`https` URL, or an invalid command is
logged and the click dropped when the button is pressed. Because `env()` is
available in templates, the environment variables it reads are resolved at
click time and can differ from their values at dispatch.

#### `[mqtt]`

The same fields are available in the Home Manager module as
`services.mqtt2dbus.mqtt` (camelCase names for `[mqtt.tls]` fields, e.g.
`caCert` for `ca_cert`), plus a Nix-only `passwordFile` — see
[Defining topics in Nix](#defining-topics-in-nix).

| Field      | Required | Default                                                        | Description                     |
| ---------- | -------- | -------------------------------------------------------------- | ------------------------------- |
| `host`     | yes      | —                                                              | Host (must be non-empty)        |
| `port`     | no       | `1883` (or `8883` when TLS is active and no explicit port set) | Broker port                     |
| `username` | no       | —                                                              | Optional auth username          |
| `password` | no       | —                                                              | Optional auth password          |
| `tls`      | no       | —                                                              | TLS settings (see `[mqtt.tls]`) |

`host`, `username`, and `password` are rendered as minijinja templates at config
load time, so you can use `{{ env('MQTT_PASSWORD') }}` to pull secrets from the
environment.

#### `[mqtt.tls]`

| Field             | Required | Description                                                                                                                                |
| ----------------- | -------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `ca_cert`         | yes      | Path to CA certificate (PEM). Required when TLS is enabled.                                                                                |
| `cert`            | no       | Client certificate chain (PEM). **rustls build only.** Must pair with `key`.                                                               |
| `key`             | no       | Client private key (PEM). **rustls build only.** Must pair with `cert`.                                                                    |
| `pkcs12`          | no       | PKCS12 identity file (DER). **native-tls build only.**                                                                                     |
| `pkcs12_password` | no       | Password for the PKCS12 file. **native-tls build only.** Rendered as a minijinja template at load time, so it can use `env()` or `read()`. |

Setting any field under `[mqtt.tls]` activates TLS mode. For client-side
authentication (mTLS), provide either `cert`+`key` (rustls) or `pkcs12`+
`pkcs12_password` (native-tls).

### Template context

The JSON payload from the MQTT message is available as the top-level template
context. For example, given the Frigate payload above, you can reference
`{{ after.camera }}`, `{{ after.severity | capitalize }}`, etc. The special
`settings` global is also always available.

An `env()` function is available in all templates (and in setting values at
config load time) to read environment variables:

```jinja
{{ env('MY_VAR') }}
{{ env('OPTIONAL_VAR') | default('fallback') }}
```

If the variable is not set, `env()` returns undefined (renders as an empty
string), so the `default` filter works as expected.

A `read()` function is available to read file contents from disk (trailing
newline trimmed). Useful for referencing secrets exposed as files by sops,
agenix, or Docker secrets:

```jinja
{{ read('/run/secrets/mqtt_pass') }}
```

> **Scope:** `read()` is available **only in the config-load-time rendering
> context** — setting values, MQTT connection fields (`mqtt.username`,
> `mqtt.password`, `mqtt.tls.pkcs12_password`), and topic `icon` values.
> It is deliberately *not* available in per-message templates
> (title/body/image/app_name/action labels/args) or action templates at click
> time, because the MQTT payload is part of that template context and would
> let a publisher influence the file path. A template calling `read()`
> outside config load fails to render (and is logged/dropped like any other
> template error).

Paths are sanitized and the read is bounded: paths containing `..` components
are rejected, only regular files can be read, files larger than 1 MiB are
rejected before reading, and non-UTF-8 content is rejected. If the file is
unreadable for any of these reasons (or does not exist), `read()` logs a
warning and returns an empty string, so
`{{ read('/run/secrets/optional') | default('fallback') }}` keeps working.

### Security notes

Because the template context is the MQTT payload, payload-controlled URL
templates can point the daemon at `http://169.254.169.254/`, `localhost`, or
internal hosts: a payload-controlled `image` template is an SSRF vector (the
fetched bytes are decoded and embedded into the notification — an exfiltration
channel), and a payload-controlled action `navigate` lets a publisher pick an
arbitrary browser target at click time. The top-level
[`allowed_hosts`](#allowed_hosts-top-level) exists to constrain both to a set
of known hosts; templates that are fully payload-controlled (e.g. the example
config's `navigate` action) are the sharpest edge.

MQTT publish actions run with the daemon's MQTT credentials, so a click can
actuate privileged topics (locks, relays) — but only via a local click on a
notification the daemon itself dispatched; a remote publisher cannot trigger
the click, only influence template inputs. There is currently no outbound
analogue of `allowed_hosts` for publish topics, and payload templates may
embed sensitive event fields (event ids, camera names) on broker topics
visible to other subscribers, so keep publish payloads minimal.

### Topic matching

| Pattern          | Matches                                                                      |
| ---------------- | ---------------------------------------------------------------------------- |
| `frigate/events` | exactly `frigate/events`                                                     |
| `frigate/#`      | `frigate` and everything under it (e.g. `frigate/events`, `frigate/reviews`) |

## Building

### Nix

```sh
nix build                # → result/bin/mqtt2dbus (rustls TLS backend)
nix run                  # run directly
nix develop              # enter dev shell (rustls TLS backend)
```

All flake packages use the pure-Rust rustls TLS backend by default, with no
OpenSSL system dependency, and the default dev shell uses the default
(rustls) feature set too. For non-Nix Linux distributions (where the dynamic linker path differs),
the default package is patched to use a standard interpreter:

```sh
nix build .#genericLinux
```

An OpenSSL-based native-tls variant is available for setups that need one
(e.g. a PKCS12 identity file):

```sh
nix build .#nativeTls            # package
nix develop .#nativeTls          # dev shell
```

For mTLS, rustls is recommended because most Linux PKI tooling
(mosquitto, Let's Encrypt) produces separate PEM cert+key files natively. The
native-tls variant requires converting to a PKCS12 bundle
(`openssl pkcs12 -export ...`).

### Cargo

Prerequisites: Rust (see `rust-toolchain.toml`). The default TLS backend is
rustls, so no OpenSSL (or other system TLS library) is needed.

```sh
cargo build --release
```

To build the OpenSSL-based native-tls variant instead (e.g. for a PKCS12
identity file), opt out of the default features:

```sh
cargo build --release --no-default-features --features native-tls
```

## Running

```sh
mqtt2dbus                                     # uses default config path
mqtt2dbus --config-file /path/to/config.toml  # explicit path
mqtt2dbus --config-file base.toml --config-file overrides.json  # merge multiple
MQTT2DBUS_CONFIG=/path/to/config.toml mqtt2dbus
```

### CLI arguments

| Flag                          | Description                                                                                                 |
| ----------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `--config-file <path>`        | Path to a config file (TOML or JSON, detected by extension). Repeatable; later files override earlier ones. |
| `--mqtt-host <host>`          | MQTT broker host (overrides config file)                                                                    |
| `--mqtt-port <port>`          | MQTT broker port (overrides config file)                                                                    |
| `--mqtt-username <u>`         | MQTT username (overrides config file)                                                                       |
| `--mqtt-password <p>`         | MQTT password (overrides config file). **Discouraged** — visible in the process list; prefer `--mqtt-password-file`. |
| `--mqtt-password-file <path>` | Path to file containing MQTT password (mutually exclusive with `--mqtt-password`)                           |
| `--tls-ca-cert <path>`        | CA certificate PEM path; enables TLS when set (overrides config file)                                       |
| `--tls-cert <path>`           | Client certificate PEM path (**rustls build only**)                                                         |
| `--tls-key <path>`            | Client private key PEM path (**rustls build only**)                                                         |
| `--tls-pkcs12 <path>`         | PKCS12 identity file path (**native-tls build only**)                                                       |
| `--tls-pkcs12-password <pw>`  | Password for PKCS12 file (**native-tls build only**)                                                        |

The MQTT flags are useful when the broker details differ from what's in the
config file (e.g. overriding a remote broker for local testing).

> **Note:** command-line arguments are world-readable via the process list
> (`ps`, `/proc/<pid>/cmdline`). Don't pass the password with
> `--mqtt-password`; use `--mqtt-password-file` instead.

## Home Manager module

Enable the systemd user service via the bundled Home Manager module:

```nix
{ ... }:
{
  imports = [ inputs.mqtt2dbus.lib.homeManagerModules.mqtt2dbus ];

  services.mqtt2dbus = {
    enable = true;
    configFile = ./mqtt2dbus.toml;  # optional; path to a TOML config file
    mqtt = {
      host = "localhost";           # optional; overrides [mqtt].host in config
      port = 1883;                  # optional; overrides [mqtt].port in config
      # passwordFile = "/run/secrets/mqtt_pass";  # Nix-only; serialized as a read() template
      tls = {                       # optional; enables TLS when set
        caCert = "/etc/ssl/certs/ca.pem";
        cert   = "/etc/ssl/certs/client.pem";    # rustls build only
        key    = "/etc/ssl/private/client.key";  # rustls build only
        # pkcs12          = "/etc/ssl/certs/identity.p12";  # native-tls build only
        # pkcs12Password  = "secret";
      };
    };
  };
}
```

### TLS backend

The module selects the mqtt2dbus binary based on
`services.mqtt2dbus.tlsBackend`:

| Value                | Backend   | System dependency |
| -------------------- | --------- | ----------------- |
| `"rustls"` (default) | pure Rust | None              |
| `"native-tls"`       | OpenSSL   | Yes (libssl)      |

```nix
# Use the OpenSSL-based TLS variant (requires libssl system dependency)
services.mqtt2dbus.tlsBackend = "native-tls";
```

Choose **rustls** (the default) when you want to avoid the OpenSSL runtime
dependency, or when your mTLS certificates are already in PEM form (most Linux
PKI tooling produces cert+key pairs natively). Choose **native-tls** if your
broker requires a PKCS12 identity file.

To override with a fully custom package, set `services.mqtt2dbus.package`
directly — it takes precedence over `tlsBackend`.

### Defining topics in Nix

Instead of (or in addition to) a TOML config file, topic rules can be defined
directly in Nix. When `topics` is non-empty, the module serializes them to JSON
along with any `mqtt` and `settings` options into a single generated config
file, passed alongside `configFile` (if set) via repeatable `--config-file`
flags.

```nix
services.mqtt2dbus = {
  enable = true;
  mqtt.host = "localhost";
  topics = [
    {
      match = "frigate/events";
      title = "{{ after.severity | capitalize }} alert";
      body = "{{ after.data.objects | join(', ') }} detected on {{ after.camera }}";
      image = "https://frigate.example.com/api/events/{{ after.id }}/thumbnail.jpg";
      actions = [
        { label = "View event"; navigate = "https://frigate.example.com/events/{{ after.id }}"; }
        { label = "Watch live"; exec = { command = "mpv"; args = [ "http://localhost:8080/mastcam/stream.m3u8" ]; }; }
      ];
    }
  ];
};
```

Each topic supports the same fields as `[[topics]]` in TOML (field names use
camelCase in Nix, e.g. `appName` instead of `app_name`); the per-option
descriptions mirror the TOML field tables above. Topics and actions are typed
submodules: field types and defaults are checked at eval time and unknown
fields are rejected. Each action must have exactly one of `navigate`, `exec`, or `publish`
(the nested `exec` and `publish` submodules enforce their required fields),
and `renotifyOn`/`retain` require
`eventKey`. Topics also support `ignore` (same spelling), typed as
`attrsOf (listOf str)`; it is passed through to the generated config
unchanged when non-empty. As in TOML, `retain` governs which observed payload click-time
action rendering uses per live notification; it is orthogonal to
`renotifyOn`.

The `mqtt` option is likewise a typed submodule mirroring `[mqtt]` and
`[mqtt.tls]` (camelCase names), plus the Nix-only `passwordFile`, which is
serialized into the generated config as a `read()` template. `null` values are
omitted from the generated config, leaving the corresponding daemon defaults
in effect.

> **Note:** setting `mqtt.password` (or `mqtt.tls.pkcs12Password`) to a
> plaintext value bakes the secret into the generated config file in the Nix
> store, which is world-readable — any local user can read it. Evaluation
> emits a warning when this happens. Prefer `passwordFile` (an operator-managed
> file on the service host, read at connect time), or a template such as
> `{{ env('MQTT_PASS') }}` with the variable supplied out-of-band at runtime.

### Settings override

The `settings` option accepts a JSON-compatible attrset that is merged into the
template `settings` global at startup (keys in `settings` override keys in the
config file on collision):

```nix
services.mqtt2dbus.settings = { frigate_base_url = "https://frigate.example.com"; };
```

### URL allow-list

`services.mqtt2dbus.allowedHosts` (list of exact hostnames, no
scheme/port/wildcards) mirrors the top-level `allowed_hosts` config field: when
non-empty, image fetches and action URLs may only target those hosts. Entries
are plain strings here but are expanded as minijinja templates at daemon config
load (see the [`allowed_hosts`](#allowed_hosts-top-level) reference), so
`"{{ env('...') }}"` entries work. The list is omitted from the generated
config when empty (the daemon default of "no restriction" applies), and
evaluation emits a warning when it is empty:

```nix
services.mqtt2dbus.allowedHosts = ["frigate.example.com"];
```

> **Note:** an empty `allowedHosts` means image and action URLs may target any
> host, including localhost and cloud metadata endpoints — see
> [Security notes](#security-notes). Evaluation warns about this.

This installs a `systemd` user service (`mqtt2dbus.service`) that starts at
login.

## Development

```sh
nix develop              # dev shell with toolchain + dependencies (rustls)
nix develop .#nativeTls # dev shell using the native-tls (OpenSSL) backend
cargo test               # run unit tests
RUST_LOG=debug mqtt2dbus  # verbose logging
```

## License

MIT
