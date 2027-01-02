# mqtt2dbus

![CI](https://github.com/irobot/mqtt2dbus/actions/workflows/ci.yml/badge.svg)

A lightweight MQTT to D-Bus notification bridge for Linux desktops. It
subscribes to MQTT topics and turns incoming JSON messages into desktop
notifications (via `org.freedesktop.Notifications`), with optional
thumbnails and action buttons.

## Quick Start

### Prerequisites

- An MQTT broker already running and reachable from your desktop (host
  and port; the default port is 1883).
- A logged-in graphical desktop session, with its notification daemon
  (most desktops include one). Run it from that session.
- A checkout of this repository and Rust via rustup (stable).

### Install

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
cargo install --path . --locked
```

The binary lands in `$CARGO_HOME/bin` (`~/.cargo/bin` by default). This
runs in the terminal for now; see [Installation](#installation) for
running it automatically at login (Home Manager) and other paths.

### Configure

Write a config at the default path `~/.config/mqtt2dbus/config.toml`
(create the directory first), or keep a local `config.toml` for testing
and pass `--config-file=config.toml` when running it, with this complete
minimal config:

```toml
[mqtt]
host = "localhost"

[[topics]]
match = "mqtt2dbus/test"
title = "mqtt2dbus test"
body = "{{ message }}"
```

`host` is the only required field (replace `localhost` with your broker),
`match`/`title`/`body` are the only required rule fields, and
`{{ message }}` reads the top-level JSON field. You can instead point at
another file with `mqtt2dbus --config-file /path/to/config.toml`.

### Run

Run `mqtt2dbus` in the foreground and keep the terminal open:

```sh
mqtt2dbus
```

### Verify it worked

Expect `Connecting to MQTT` and then `Bridge is running.` Then publish
the JSON object `{"message": "Hello from mqtt2dbus"}` to topic
`mqtt2dbus/test` using whatever MQTT client you already control. For
example, if you have mosquitto-clients installed:

```sh
mosquitto_pub -t mqtt2dbus/test -m '{"message": "Hello from mqtt2dbus"}'
```

Expect a notification titled `mqtt2dbus test`. If nothing appears,
stop, rerun in the foreground as `RUST_LOG=debug mqtt2dbus`, then
follow [Troubleshooting](#troubleshooting).

Optional, after success: prove buttons work by adding one action to the
rule above:

```toml
[[topics.actions]]
label = "Open example"
navigate = "http://example.com"
```

### Next steps

- [Examples](#examples)
- [Installation](#installation) — autostart via Home Manager
- [Configuration](#configuration)
- [Troubleshooting](docs/troubleshooting.md)
- [CHANGELOG.md](CHANGELOG.md) — release history.

## How it works

1. Connects to an MQTT broker and subscribes to configured topic patterns.
2. For each incoming message, matches it against your topic rules.
3. Renders the notification **title**, **body**, **image** URL, and **action
   labels** using
   [Jinja2-style templates](https://docs.rs/minijinja/latest/minijinja/) with
   the JSON payload as context. Action URLs, command args, and publish
   payloads are kept as raw templates and rendered when the button is clicked.
4. Sends a desktop notification over the D-Bus session bus, optionally with a
   thumbnail and action buttons.

Timing terms used below: **load time** = when the config is read; **dispatch**
= when a notification is sent; **click time** = when a button is pressed. An
*observed* payload is any matching message, including ones suppressed by dedup.

## Features

- **Template rendering** — Use `{{ variables }}` from the MQTT JSON payload in
  titles, bodies, image URLs, and actions.
- **Global settings** — Define key-value pairs in your config available as
  `{{ settings.key }}` in any template.
- **Topic wildcards** — Exact match or trailing `/#` (e.g. `frigate/events/#`).
- **Thumbnails** — Fetch an image URL and include it in the notification.
- **Actions** — Attach buttons that open a URL (`xdg-open`), spawn a command
  (no shell), or publish a payload to another MQTT topic.
- **Nix flake** — Reproducible builds, dev shell, and Home Manager module for a
  systemd user service.

## Examples

These are `[[topics]]` fragments: add `[mqtt]` (see
[Quick Start](#quick-start)) to make them runnable. For a complete
annotated file, see [`config.example.toml`](config.example.toml).

### Home Assistant example

Home Assistant can publish arbitrary JSON to any MQTT topic via automations or
the `mqtt.publish` service. For instance, an automation that fires when a door
sensor triggers:

**Topic:** `ha/notify/front_door`

**Payload:**

```json
{
    "message": "Front door opened",
    "entity_id": "binary_sensor.front_door",
    "state": "on"
}
```

Config:

```toml
[[topics]]
match = "ha/notify/#"
title = "Home Assistant"
body  = "{{ message }} ({{ entity_id }})"

[[topics.actions]]
label = "Open dashboard"
navigate = "http://homeassistant.local:8123"
```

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

The "Watch live" action requires `mpv` (it is the `exec` command).

## Installation

Quick Start used Cargo for a foreground trial; if you want autostart, start with Home Manager below.

The default TLS backend is rustls (no OpenSSL); the `nativeTls` / `native-tls`
variant needs OpenSSL and uses a PKCS12 identity file for mTLS. See
[Building](#building) for the full TLS-backend details. The Nix paths below
build for `x86_64-linux` and `aarch64-linux`; `x86_64-linux` is the
tested system and the `aarch64-linux` wiring is untested. The Nix paths
require [Nix flakes](https://nixos.org/manual/nix/stable/command-ref/new-cli/nix3-flake.html)
to be enabled.

### Home Manager

Recommended if you want the daemon to start automatically: this is the only
install path that installs the `systemd` user service (`mqtt2dbus.service`).
Just trying it out and don't need autostart? Skip to [Nix one-offs](#nix-one-offs).

```nix
{ ... }:
{
  imports = [ inputs.mqtt2dbus.lib.homeManagerModules.mqtt2dbus ];

  services.mqtt2dbus = {
    enable = true;
    mqtt.host = "localhost";
  };
}
```

Apply your Home Manager configuration, and see
[Home Manager module](#home-manager-module) for `topics`, `settings`,
`allowedHosts`, and `tlsBackend` detail. `tlsBackend` defaults to `"rustls"`
(`"native-tls"` for OpenSSL/PKCS12); `package` overrides that selection, and
the `backendPackages` default is supplied by the flake's
`homeManagerModules` wrapper — do not import `modules/home.nix` directly.

### Nix one-offs

Run the built binary without installing anything — ephemeral, foreground, and
no service:

```sh
nix run . -- --config-file /path/to/config.toml   # default (rustls), foreground
nix run .#nativeTls -- --config-file /path/to/config.toml
nix shell .           # mqtt2dbus on PATH; then run `mqtt2dbus ...`
nix shell .#nativeTls
```

The `--` separates Nix arguments from `mqtt2dbus` arguments. `nix shell`
gives you the *built* binary on `PATH`; `nix develop` instead enters a
development shell with the Rust toolchain for building from source (and sets
`RUST_LOG=debug`). `.#default` and `.#rustls` are aliases of the default
package; only `.` and `.#nativeTls` are documented here.

### Nix profile install

Adds the binary to your user profile, on `PATH` persistently. No service is
installed and no configuration is managed; start it manually (see
[Running](#running)):

```sh
nix profile install .#default
nix profile install .#nativeTls
nix profile remove mqtt2dbus
```

### Cargo

From a checkout of this repository (stable toolchain via `rust-toolchain.toml`,
using rustup):

```sh
cargo install --path . --locked
cargo install --path . --locked --no-default-features --features native-tls  # needs OpenSSL dev libraries + pkg-config
```

The default is rustls, so no OpenSSL is needed. The binary lands in
`$CARGO_HOME/bin` (`~/.cargo/bin` by default). Binary only — no service.

### Non-Nix Linux: `nix build .#genericLinux`

Use this when the target machine runs Linux without Nix but you have a Nix
machine available to build on (a workstation, VM, or CI). Build there, copy
`result/bin/mqtt2dbus` to the target, and run it directly:

```sh
nix build .#genericLinux
# copy result/bin/mqtt2dbus to the target and run it there
```

Rustls only: there is no native-tls `genericLinux` variant; for PKCS12 on a
non-Nix target, use [Cargo](#cargo) with the native-tls flags.

## Configuration

For a first working file, see [Quick Start](#quick-start).

The config file format is detected by extension (`.toml` or `.json`). Default
path: `~/.config/mqtt2dbus/config.toml`. `--config-file` takes precedence
over the `MQTT2DBUS_CONFIG` environment variable. When multiple
`--config-file` flags are given, they merge in order, with later files
overriding earlier ones field by field (nested tables such as `[mqtt]` merge
rather than being replaced; `[[topics]]` entries are appended).

### Reference

#### `allowed_hosts` (top level)

Optional list of exact hostnames that image fetches and click-time action
URLs may target:

```toml
allowed_hosts = ["frigate.example.com"]
```

- Entries are templates, expanded once at config load. `env()` and `read()`
  work here, as they do for setting values and MQTT connection fields.

  ```toml
  allowed_hosts = ["{{ env('FRIGATE_ALLOWED_HOST') }}"]
  ```
- After expansion, each entry must be a bare hostname: no scheme, port,
  wildcard, or path. Anything else aborts startup.
- Because minijinja cannot parse URLs, keep the host in its own variable (e.g.
  `FRIGATE_ALLOWED_HOST`) instead of extracting it from `frigate_base_url`.
  Payload values never influence these entries.
- Checking is name-only: the hostname string only, matched exactly and
  case-insensitively against the URL's host. Subdomains of a listed host
  are **not** matched, and no IP addresses are resolved or checked.
  Ports are not restricted — any port on an allowed host is accepted (the
  entries themselves still must be bare hostnames, so a `host:port` entry
  aborts startup).
- Userinfo is rejected: a URL carrying a username and/or password
  (e.g. `http://user:pass@host/`) fails before the host check, even when
  the host itself is allowed — and even when the list is empty.
- Applies to image URLs (before any network I/O — a disallowed image drops the
  image only, the notification still dispatches) and action-button URLs
  (checked at click time; a disallowed URL logs a warning and the click is
  dropped).
- Absent or empty = no restriction (other than the userinfo rejection).
  A disallowed URL never rolls back dedup state.

#### `[settings]`

Key-value pairs made available as `{{ settings.<key> }}` in all templates.
Useful for base URLs, paths, or other shared values.

Setting values are rendered as minijinja templates at config load time (see
[Template context](#template-context)), so they can use the `env()` function to
pull from environment variables:

```toml
[settings]
base_url = "https://{{ env('DOMAIN') }}"   # rendered at startup
```

#### `[[topics]]` (Nix: `services.mqtt2dbus.topics`)

| Field         | Required | Description                                                                             |
| ------------- | -------- | --------------------------------------------------------------------------------------- |
| `match`       | yes      | MQTT topic pattern (exact or trailing `/#`)                                             |
| `title`       | yes      | Notification title (minijinja template)                                                 |
| `body`        | yes      | Notification body (minijinja template)                                                  |
| `image`       | no       | Image URL to fetch as thumbnail (minijinja template). Omitted if it renders to an empty string. |
| `app_name`    | no       | App name shown in notification center (minijinja template). Defaults to `mqtt2dbus`.    |
| `icon`        | no       | Icon name or file URI, resolved once at config load (not per message). Defaults to the daemon default. |
| `actions`     | no       | List of action buttons (see below)                                                      |
| `event_key`   | no       | Dotted JSON path identifying duplicate events (see Deduplication below). Requires valid path syntax. |
| `renotify_on` | no       | List of dotted JSON paths; a suppressed message re-notifies when any of these changes value. Requires `event_key`. |
| `retain`      | no       | `"first"` or `"last"` (default): which payload click-time action rendering uses. Requires `event_key`. |
| `ignore`      | no       | Map of dotted JSON paths to string literals; a matching message is dropped before dedup (see below). Does not require `event_key`. |

`icon` accepts a freedesktop icon theme name (e.g. `dialog-information`) or a
file URI (e.g. `file:///home/user/icons/my-icon.png`). It is resolved once at
config load through the load-time environment (`env()` and `read()` are
available), with no payload in scope: a bare payload variable renders to empty
and the daemon default applies, while accessing a property of a payload value
(e.g. `{{ after.camera }}`) fails config load.

Except for `icon`, every field is resolved against the message payload —
templates are rendered with it and dotted paths are looked up in it — so all
messages a `match` pattern receives must share one payload schema. `icon` is
resolved once at config load and never sees a payload. `app_name` is
payload-rendered but is only a display label, never interpreted as a path or
URI. If one pattern can match several payload shapes, declare several narrow
`[[topics]]` entries instead of one broad one.

**Topic matching:**

| Pattern          | Matches                                                                      |
| ---------------- | ---------------------------------------------------------------------------- |
| `frigate/events` | exactly `frigate/events`                                                     |
| `frigate/#`      | `frigate` and everything under it (e.g. `frigate/events`, `frigate/reviews`) |

#### Deduplication and renotify

When `event_key` is set, the first message for a given key value emits a
notification; later messages with the same key value are suppressed. If
`renotify_on` is also set, a suppressed message re-notifies when any listed path
changes value since the last emitted notification — so messages differing only
in a `timestamp` field stay silent, while a change to `severity` re-notifies.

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
templates; malformed paths are rejected at config load. If the `event_key`
path is missing from a payload at runtime, or resolves to a non-scalar value,
the message is emitted anyway (fail-open: treated as a new key, with no dedup
state created) and logged.

| `retain` | Click-time action rendering uses… |
|---|---|
| `"last"` (default) | the newest payload seen for this key, even if its own notification was suppressed |
| `"first"` | the first payload seen for this key |

`retain` only affects click-time rendering, never whether a notification
appears. `renotify_on` controls *when* a notification appears; `retain`
controls *which payload* click-time action rendering uses. Without
`event_key`, there is no retained history: each notification renders against
its own payload. Dedup state is in-memory and capped; it is cleared on
restart, so recent events may notify again.

On a topic that matches mixed schemas, see the schema note under `[[topics]]`.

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

All three action kinds render at click time against the payload chosen by
`retain` (see [Deduplication and renotify](#deduplication-and-renotify)).

- `label` — rendered as a template at dispatch time (shown on the button).
- `navigate` — rendered as a template **at click time**, then validated to an
  `http`/`https` URL before `xdg-open` runs.
- `exec.command` — **static string, never rendered.** Must be the literal binary name
  (e.g. `mpv`, `ffplay`).
- `exec.args` — each entry rendered as a template **at click time** and
  validated (no null bytes, max 4096 bytes) before spawning.
- `publish.topic` — **literal string, never rendered.** The MQTT topic to publish
  to; wildcards (`#`, `+`), whitespace, control characters, and template
  syntax (`{{`, `{%`, `{#`) are rejected at config load. Both `publish.topic` and
  `publish.payload` are required for an MQTT publish action.
- `publish.payload` — rendered as a template **at click time** and published to
  `publish.topic` with QoS 0 and no retain; rendered payloads must be at most
  64 KiB and contain no null bytes.

Action URLs and args are validated at click time, not at dispatch: a template
that fails to render, a non-`http`/`https` URL, or an invalid command is
logged and the click dropped when the button is pressed. Because `env()` is
available in templates, the environment variables it reads are resolved at
click time and can differ from their values at dispatch.

#### `[mqtt]` (Nix: `services.mqtt2dbus.mqtt`)

| Field      | Required | Default                                                        | Description                     |
| ---------- | -------- | -------------------------------------------------------------- | ------------------------------- |
| `host`     | yes      | —                                                              | Host (must be non-empty)        |
| `port`     | no       | `1883` (or `8883` when TLS is active and no explicit port set) | Broker port                     |
| `username` | no       | —                                                              | Optional auth username          |
| `password` | no       | —                                                              | Optional auth password          |
| `tls`      | no       | —                                                              | TLS settings (see `[mqtt.tls]`) |

`host`, `username`, and `password` are rendered as minijinja templates at
config load time (see [Template context](#template-context)), so you can use
`{{ env('MQTT_PASSWORD') }}` to pull secrets from the environment.

#### `[mqtt.tls]`

| Field             | Required | Description                                                                                                                                |
| ----------------- | -------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `ca_cert`         | yes      | Path to CA certificate (PEM). Required when TLS is enabled.                                                                                |
| `cert`            | no       | Client certificate chain (PEM). **rustls build only.** Must pair with `key`.                                                               |
| `key`             | no       | Client private key (PEM). **rustls build only.** Must pair with `cert`.                                                                    |
| `pkcs12`          | no       | PKCS12 identity file (DER). **native-tls build only.**                                                                                     |
| `pkcs12_password` | no       | Password for the PKCS12 file. **native-tls build only.** Rendered as a minijinja template at load time (see [Template context](#template-context)), so it can use `env()` or `read()`. |

Setting any field under `[mqtt.tls]` activates TLS mode. For client-side
authentication (mTLS), provide either `cert`+`key` (rustls) or `pkcs12`+
`pkcs12_password` (native-tls) — see the TLS backends note in
[Building](#building).

#### Template context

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

A `read()` function reads file contents from disk (trailing newline trimmed),
but only in config-load-time rendering: setting values, MQTT connection
fields, `icon` values, and `allowed_hosts` entries. It is not available in
per-message or click-time templates (see warning below). Useful for
referencing secrets exposed as files by sops, agenix, or Docker secrets:

```jinja
{{ read('/run/secrets/mqtt_pass') }}
```

> [!WARNING]
> `read()` is available **only in the config-load-time rendering
> context** — setting values, MQTT connection fields (`mqtt.username`,
> `mqtt.password`, `mqtt.tls.pkcs12_password`), topic `icon` values, and
> `allowed_hosts` entries.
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
warning and returns undefined (which renders as an empty string), so
`{{ read('/run/secrets/optional') | default('fallback') }}` keeps working.

#### Security notes

Because the template context is the MQTT payload, payload-controlled URL
templates can point the daemon at `http://169.254.169.254/`, `localhost`, or
internal hosts: a payload-controlled `image` template is an SSRF vector (the
fetched bytes are decoded and embedded into the notification — an exfiltration
channel), and a payload-controlled action `navigate` lets a publisher pick an
arbitrary browser target at click time. Set `allowed_hosts` to restrict both
to known hosts (see [`allowed_hosts`](#allowed_hosts-top-level)); payload-controlled
templates are the highest-risk case.

- **The `allowed_hosts` posture is name-only.** Checking compares the
  hostname string exactly (no subdomain matching); ports are not
  restricted; userinfo is rejected (see
  [`allowed_hosts`](#allowed_hosts-top-level)). Treat an allowed hostname
  as trusted as a name, not as a guarantee about where it resolves.
- **File-path guards are lexical only, not a sandbox.** `read()` (and the
  bounded reads for secret/TLS material) reject `..` components by
  inspecting path components, require a regular file, and cap file size
  — but paths are not canonicalized and symlinks are followed, so a
  symlink pointing elsewhere is not prevented.
- **Publish actions** run with the daemon's MQTT credentials. A click can
  actuate privileged topics, but only via a local click on a notification the
  daemon itself dispatched — a remote publisher can influence inputs, not
  trigger the click.
- **No allow-list exists for publish topics, by design.** Publish topics
  are operator-authored literals in the config, never rendered from a
  payload, so a remote publisher cannot choose the destination; only the
  payload is template-rendered. Keep publish payloads minimal; they may
  embed event ids or camera names visible to other subscribers.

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
| `--mqtt-password <p>`         | MQTT password (overrides config file). Visible in the process list; prefer `--mqtt-password-file`. |
| `--mqtt-password-file <path>` | Path to file containing MQTT password (mutually exclusive with `--mqtt-password`)                           |
| `--tls-ca-cert <path>`        | CA certificate PEM path; enables TLS when set (overrides config file)                                       |
| `--tls-cert <path>`           | Client certificate PEM path (**rustls build only**)                                                         |
| `--tls-key <path>`            | Client private key PEM path (**rustls build only**)                                                         |
| `--tls-pkcs12 <path>`         | PKCS12 identity file path (**native-tls build only**)                                                       |
| `--tls-pkcs12-password <pw>`  | Password for PKCS12 file (**native-tls build only**)                                                        |

The MQTT flags are useful when the broker details differ from what's in the
config file (e.g. overriding a remote broker for local testing).

> [!CAUTION]
> Command-line arguments are world-readable via the process list
> (`ps`, `/proc/<pid>/cmdline`). Don't pass the password with
> `--mqtt-password`; use `--mqtt-password-file` instead.

## Home Manager module

This installs a `systemd` user service (`mqtt2dbus.service`) that starts at
login. Config fields defined in TOML are also available as Nix options:
`services.mqtt2dbus.topics` (`[[topics]]`), `services.mqtt2dbus.mqtt`
(`[mqtt]`/`[mqtt.tls]`), `services.mqtt2dbus.settings` (`[settings]`), and
`services.mqtt2dbus.allowedHosts` (top-level `allowed_hosts`).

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

The backends differ in dependencies and mTLS identity format; see the TLS
backends note in [Building](#building).

To override with a fully custom package, set `services.mqtt2dbus.package`
directly — it takes precedence over `tlsBackend`.

### Defining topics in Nix

Topic rules can be defined directly in Nix instead of (or in addition to) a
TOML config file. When `topics` is non-empty, the module serializes them to
TOML along with any `mqtt` and `settings` options into a single generated
config file at the stable path
`${config.xdg.configHome}/mqtt2dbus/generated-config.toml`, installed as a
read-only symlink into the Nix store via `xdg.configFile`. Because it is
passed as the second `--config-file` flag, after `configFile` (if set), it
is merged over `configFile`: `settings` keys and MQTT fields override
per key or field, `allowed_hosts` replaces the earlier one only when set,
and topics are appended after the earlier ones, so earlier topics still
win on first match.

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

- Same fields as `[[topics]]`, with camelCase names in Nix (`appName` for
  `app_name`).
- Field types, defaults, and unknown-field rejection are checked at eval time.
- Each action has exactly one of `navigate`, `exec`, or `publish`.
- `renotifyOn` and `retain` require `eventKey`; `ignore` does not.
- `ignore` is passed through to the generated config unchanged when non-empty.

The `mqtt` option is likewise a typed submodule mirroring `[mqtt]` and
`[mqtt.tls]` (camelCase names), plus the Nix-only `passwordFile`, which is
serialized into the generated config as a `read()` template. `null` values are
omitted from the generated config, leaving the corresponding daemon defaults
in effect.

> [!CAUTION]
> Setting `mqtt.password` (or `mqtt.tls.pkcs12Password`) to a
> plaintext value bakes the secret into the generated TOML config file in the
> Nix store, which is world-readable — any local user can read it through
> the stable `mqtt2dbus/generated-config.toml` symlink or the ExecStart
> `--config-file` argument. Evaluation emits a warning when this happens.
> Prefer `passwordFile` (an operator-managed file on the service host, read at
> connect time), or a template such as `{{ env('MQTT_PASS') }}` with the
> variable supplied out-of-band at runtime.

### Settings override

The `settings` option accepts an attrset that is merged into the template
`settings` global at startup (keys in `settings` override keys in the config
file on collision). `settings` values must be TOML-representable; `null` is
not supported (TOML has no null) and fails when the generated config is built:

```nix
services.mqtt2dbus.settings = { frigate_base_url = "https://frigate.example.com"; };
```

### URL allow-list

`services.mqtt2dbus.allowedHosts` is the Nix form of the top-level
`allowed_hosts` config field (see
[`allowed_hosts`](#allowed_hosts-top-level)). Entries are plain strings here
but are expanded as minijinja templates at daemon config load, so
`"{{ env('...') }}"` entries work. The list is omitted from the generated
config when empty, and evaluation emits a warning when it is empty:

```nix
services.mqtt2dbus.allowedHosts = ["frigate.example.com"];
```

> [!CAUTION]
> An empty `allowedHosts` means image and action URLs may target any
> host, including localhost and cloud metadata endpoints — see
> [Security notes](#security-notes). Evaluation warns about this.

## Building

**TLS backends.** The default backend is rustls (pure Rust, no OpenSSL system
dependency), using separate PEM `cert`/`key` files for mTLS. The native-tls
variant uses OpenSSL and a PKCS12 identity file (`pkcs12` /
`pkcs12_password`) instead. See `[mqtt.tls]` for the corresponding fields.

For install paths (Home Manager, `nix run`, `nix profile install`, Cargo,
non-Nix Linux), see [Installation](#installation).

### Nix

The flake builds for `x86_64-linux` and `aarch64-linux`. `x86_64-linux` is
the tested/verified system; the `aarch64-linux` wiring is present but
untested.

```sh
nix build                # → result/bin/mqtt2dbus (rustls TLS backend)
nix develop              # enter dev shell (rustls TLS backend)
```

The `genericLinux` package is the same rustls package with its dynamic
linker rewritten via `patchelf`: normal Nix builds embed a `/nix/store`
dynamic-linker path that does not exist on non-Nix systems, whereas
`genericLinux` uses the system-standard path instead
(`/lib64/ld-linux-x86-64.so.2` on `x86_64-linux`,
`/lib/ld-linux-aarch64.so.1` on `aarch64-linux`).

All flake packages use the rustls backend by default (see the TLS backends
note above). An OpenSSL-based native-tls variant is available for setups that need one
(e.g. a PKCS12 identity file):

```sh
nix build .#nativeTls            # package
nix develop .#nativeTls          # dev shell
```

For mTLS, see the TLS backends note above: rustls uses the separate PEM
cert+key files that most Linux PKI tooling produces natively, while the
native-tls variant requires converting to a PKCS12 bundle
(`openssl pkcs12 -export ...`).

### Cargo

Prerequisites: Rust (see `rust-toolchain.toml`). The default build uses the
rustls backend (see the TLS backends note above), so no OpenSSL (or other
system TLS library) is needed.

```sh
cargo build --release
```

To build the OpenSSL-based native-tls variant instead (e.g. for a PKCS12
identity file — see the TLS backends note above), opt out of the default
features:

```sh
cargo build --release --no-default-features --features native-tls
```

## Troubleshooting

If something isn't working — it won't start, nothing pops up, a button
does nothing — see the full guide: [docs/troubleshooting.md](docs/troubleshooting.md).
It covers [seeing what happened](docs/troubleshooting.md#first-see-what-happened),
[it won't start](docs/troubleshooting.md#it-wont-start),
[it was working, then went quiet](docs/troubleshooting.md#it-was-working-then-went-quiet),
[nothing appears for a message](docs/troubleshooting.md#nothing-appears-for-a-message),
[the picture is missing](docs/troubleshooting.md#the-picture-is-missing),
[a button does nothing](docs/troubleshooting.md#a-button-does-nothing), and
[template failures](docs/troubleshooting.md#a-notification-never-appears-because-of-a-template).

## Development

```sh
cargo test               # run unit tests
RUST_LOG=debug mqtt2dbus  # verbose logging
```

See [Building](#building) for the `nix develop` dev shells.

## License

MIT
