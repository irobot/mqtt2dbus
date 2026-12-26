//! MQTT-to-desktop-notification bridge.
//!
//! Each MQTT publish is matched against the configured topic rules; a
//! matching message is screened (JSON validation, deny-list, dedup),
//! rendered into a desktop notification, and dispatched over D-Bus with
//! an optional fetched image. Action clicks are rendered against the
//! retained payload at click time and open a URL, run a command, or
//! publish an MQTT message.

mod active;
mod config;
mod dbus;
mod emit;
mod image;
mod path;
mod render;
mod secrets;
mod template;
mod tls_features;
mod urlpolicy;

use clap::Parser;
use config::Cli;
use std::{collections::HashMap, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use minijinja::Value;
use reqwest::Client;
use reqwest::redirect::Policy;
use rumqttc::{AsyncClient, Event, EventLoop, MqttOptions, Packet, QoS};
use tracing::{debug, error, info, warn};
use tracing_subscriber::prelude::*;
use zbus::Connection;

use crate::{
    active::{ActiveEvent, ActiveEvents, RuleIndex},
    config::{
        Action, FinalizedConfig, FinalizedTopic, ResolvedMqtt, ResolvedTls, RetainStrategy, Topic,
        load_config_files, resolve_config_paths, validate_tls,
    },
    dbus::{
        NotificationsProxy, RenderedNotification, action_invoked_listener, dispatch_notification,
        notification_closed_listener,
    },
    emit::{EmitDecision, EventStore},
    image::fetch_image_as_dbus_hint,
    path::{EventKey, key_at, value_at},
    render::{MessageEnvironment, build_load_environment, build_message_environment},
    template::Rendered,
    urlpolicy::AllowedHosts,
};

/// Maximum MQTT packet size in bytes (1 MB), applied to both incoming and
/// outgoing packets. Notification payloads are small JSON documents; anything
/// larger is rejected by rumqttc *before* it is buffered, bounding memory use
/// against a malicious or buggy publisher.
const MAX_MQTT_PACKET_SIZE: usize = 1024 * 1024;

/// Capacity of the dedup-rollback channel (spawned dispatch task → event
/// loop). Bounded and best-effort: a full channel means a send warns and
/// drops the request.
const ROLLBACK_CHANNEL_CAPACITY: usize = 256;

/// Maximum number of concurrently in-flight dispatch tasks (D-Bus proxy
/// creation + image fetch + dispatch). A message that finds the limit
/// saturated is dropped before dedup state is committed, so no rollback
/// is needed for dropped notifications.
const MAX_CONCURRENT_DISPATCHES: usize = 8;

/// One dedup-state rollback request: the owning rule's [`RuleIndex`] in
/// the config-order `TopicRuntime` slice (the same stable namespace
/// [`ActiveEvents`] uses, and thus the same event store to roll back) and
/// the resolved event key.
#[derive(Debug)]
struct RollbackRequest {
    rule_idx: RuleIndex,
    event_key: EventKey,
}

/// A load-time-finalized topic definition paired with its own runtime
/// event store, built once at startup from the loaded config (in `topics`
/// order).
struct TopicRuntime {
    finalized: FinalizedTopic,
    store: EventStore,
}

/// Helper struct for [`dispatch_mqtt_payload`].
///
/// Bundles the shared dependencies (D-Bus connection, HTTP client, template
/// environment, the selected topic rule with its event store) with the
/// per-message data (topic, payload) needed to handle a single MQTT publish.
struct NotificationContext<'a> {
    /// D-Bus session connection, shared with the dispatch task.
    bus: &'a Arc<Connection>,
    /// The actual topic on which the message was published.
    /// In contrast, `runtime.finalized.rule.pattern` could be a broad match pattern
    /// such as `frigate/#`.
    topic: &'a str,
    /// Raw publish bytes.
    payload: &'a [u8],
    /// Client for image fetches.
    http: &'a Client,
    /// The selected rule, mutably borrowed (sole access while handling
    /// this message).
    runtime: &'a mut TopicRuntime,
    /// Position of the selected rule in the config-order `TopicRuntime`s
    /// slice; the namespace for [`ActiveEvents`] payload records and the
    /// `First` retention scan.
    rule_idx: RuleIndex,
    /// Template environment for this message (`env()` only, no `read()`).
    env: &'a MessageEnvironment,
    /// Click-time registry for dispatched notifications.
    active_events: &'a Arc<ActiveEvents>,
    /// Bounded rollback channel back to the event-loop task, which owns
    /// the per-rule event stores (confined to that task, accessed
    /// sequentially). The spawned dispatch task cannot touch those
    /// directly, so dispatch failures hand the resolved event key back
    /// through this channel.
    rollback_tx: &'a tokio::sync::mpsc::Sender<RollbackRequest>,
    /// Caps concurrent dispatch tasks (see MAX_CONCURRENT_DISPATCHES).
    dispatch_sem: &'a Arc<tokio::sync::Semaphore>,
    /// Config-level `allowed_hosts` for image fetches (empty = no
    /// restriction). Action URLs are checked against the same list at click
    /// time, inside the D-Bus listener.
    allowed_hosts: &'a Arc<AllowedHosts>,
}

/// Output of rendering one message: the rendered D-Bus notification, the
/// image URL to fetch, and the raw actions for click-time rendering.
/// `event_key` and `rollback` start as `None` and are filled in by the
/// caller from the resolved key; `retain` carries the rule's click-time
/// retention policy.
struct PreparedNotification {
    /// Fully rendered notification. `image_data` is always `None` here —
    /// the I/O task fills it in after fetching.
    pub(crate) notification: RenderedNotification,
    /// Rendered image URL to fetch (if the topic rule has one).
    pub(crate) image_url: Option<Rendered>,
    /// Raw (unrendered) actions keyed by D-Bus action key (`action_{i}`).
    /// Rendered and validated at click time.
    pub(crate) actions: HashMap<String, Action>,
    /// Resolved event key, filled in by the caller after key resolution.
    pub(crate) event_key: Option<EventKey>,
    /// Resolved event key for dedup-state rollback. On dispatch failure
    /// the spawned task sends this over the rollback channel so the
    /// event-loop task can apply [`EventStore::forget`].
    pub(crate) rollback: Option<EventKey>,
    /// The rule's click-time retention policy, copied into the registry
    /// entry when the notification is dispatched.
    pub(crate) retain: RetainStrategy,
}

/// Best-effort dedup-state rollback request: the event-loop task drains
/// these and applies [`EventStore::forget`]. `latest_payloads` is not
/// rolled back — an observed-but-not-dispatched payload still counts as an
/// observation and is refreshed by the next observation recorded for that
/// key.
fn request_rollback(
    tx: &tokio::sync::mpsc::Sender<RollbackRequest>,
    rule_idx: RuleIndex,
    event_key: Option<&EventKey>,
) {
    let Some(event_key) = event_key else {
        return;
    };
    if let Err(e) = tx.try_send(RollbackRequest {
        rule_idx,
        event_key: event_key.clone(),
    }) {
        warn!(
            error = %e,
            event_key = %event_key,
            rule_idx = %rule_idx,
            "dedup rollback send failed; event key will not be rolled back"
        );
    }
}

/// Drain pending rollback requests (non-blocking) and apply
/// [`EventStore::forget`] on the store of the rule identified by each
/// request's `rule_idx` (a [`RuleIndex`] into the runtimes slice).
/// Out-of-range indices warn and drop rather than panic, preserving the
/// best-effort property of the rollback channel. Called on every
/// event-loop iteration (after each `poll()` result), so a rollback may
/// wait until the next poll completes.
fn drain_rollbacks(
    rx: &mut tokio::sync::mpsc::Receiver<RollbackRequest>,
    runtimes: &mut [TopicRuntime],
) {
    while let Ok(RollbackRequest {
        rule_idx,
        event_key,
    }) = rx.try_recv()
    {
        match runtimes.get_mut(rule_idx.index()) {
            Some(rt) => {
                rt.store.forget(&event_key);
                debug!(
                    event_key = %event_key,
                    pattern = rt.finalized.rule.pattern.as_str(),
                    "rolled back dedup state"
                );
            }
            None => warn!(rule_idx = %rule_idx, "rollback for out-of-range rule index; dropped"),
        }
    }
}

/// Select the rule that handles a message on the given topic, returning its
/// [`RuleIndex`] in `runtimes` alongside a mutable reference. The first
/// matching rule in config order wins. The index is a stable namespace key
/// for [`ActiveEvents`]: it is built once from config order and never
/// reordered or resized.
fn select_rule<'a>(
    runtimes: &'a mut [TopicRuntime],
    topic: &str,
) -> Option<(RuleIndex, &'a mut TopicRuntime)> {
    runtimes
        .iter_mut()
        .enumerate()
        .find(|(_, rt)| rt.finalized.rule.pattern.matches(topic))
        .map(|(idx, rt)| (RuleIndex::from(idx), rt))
}

/// Escape a string so it cannot inject control characters or terminal
/// escapes into log output.
fn escape_for_log(s: &str) -> String {
    s.escape_default().to_string()
}

/// First 256 characters of `payload` if it is valid UTF-8, escaped via
/// `escape_for_log`; `"<invalid utf-8>"` otherwise.
fn payload_preview(payload: &[u8]) -> String {
    match std::str::from_utf8(payload) {
        Ok(s) => escape_for_log(&s.chars().take(256).collect::<String>()),
        Err(_) => "<invalid utf-8>".to_string(),
    }
}

/// Whether `rule`'s `ignore` deny-list matches `payload`: true when the
/// string value at any configured path is exactly one of that path's
/// literals. Missing paths and non-string values fail open (no match).
fn is_ignored(rule: &Topic, payload: &serde_json::Value) -> bool {
    if rule.ignore.is_empty() {
        return false;
    }
    for (path, literals) in &rule.ignore {
        match value_at(payload, path) {
            Some(serde_json::Value::String(s)) if literals.contains(s) => {
                debug!(
                    topic = %rule.pattern,
                    path = ?path,
                    value = %s,
                    "ignoring message matching deny-list"
                );
                return true;
            }
            Some(_) => {}
            None => debug!(
                topic = %rule.pattern,
                path = ?path,
                "ignore path did not resolve; not ignoring"
            ),
        }
    }
    false
}

/// Parse, validate, and screen one message for an already-selected rule.
/// Side effects: records a click-time observation (before dedup, only when
/// the rule has actions and the key resolves) and, when `event_key` is
/// configured, commits dedup state immediately — even if later rendering or
/// dispatch fails, so callers must request rollback on those failures.
/// Returns `Ok(None)` to silently skip (non-object JSON, deny-list match,
/// or dedup suppression); `Ok(Some((payload, resolved_key)))` to proceed to
/// rendering; `Err` only for malformed JSON.
fn screen_payload(
    runtime: &mut TopicRuntime,
    rule_idx: RuleIndex,
    active_events: &ActiveEvents,
    topic: &str,
    payload: &[u8],
) -> Result<Option<(serde_json::Value, Option<EventKey>)>> {
    let TopicRuntime { finalized, store } = runtime;
    let rule = &finalized.rule;

    let json_value: serde_json::Value = serde_json::from_slice(payload).with_context(|| {
        format!(
            "failed to parse JSON on topic {}. json (truncated): {}",
            escape_for_log(topic),
            payload_preview(payload)
        )
    })?;

    if !json_value.is_object() {
        let kind = match &json_value {
            serde_json::Value::Array(_) => "array",
            serde_json::Value::String(_) => "string",
            serde_json::Value::Number(_) => "number",
            serde_json::Value::Bool(_) => "boolean",
            serde_json::Value::Null => "null",
            serde_json::Value::Object(_) => "object", // unreachable
        };
        warn!(
            topic = %escape_for_log(topic),
            kind = %kind,
            "Skipping non-object JSON payload; expected a JSON object for template context"
        );
        return Ok(None);
    }

    if is_ignored(rule, &json_value) {
        return Ok(None);
    }

    let resolved_key = rule
        .event_key
        .as_ref()
        .and_then(|path| key_at(&json_value, path));

    // Record the observation for click-time rendering (`Last` retention
    // resolves clicks against the newest observed payload). Runs for every
    // observed payload — emits and suppressions alike; suppression affects
    // notification policy only, not retention. Skipped for rules without
    // actions: nothing can ever read the recorded payload.
    if !rule.actions.is_empty()
        && let Some(key) = &resolved_key
    {
        active_events.record_observation(rule_idx, key, &json_value, payload.len());
    }

    // Dedup check: runs on the single event-loop task before any spawn,
    // so check-then-act on the store is race-free. A suppressed message skips
    // rendering, image fetch, and D-Bus dispatch entirely.
    if rule.event_key.is_some() {
        let decision = store.decide(resolved_key.as_ref(), &rule.renotify_on, &json_value);
        // Commit at decision time; not gated on dispatch success.
        store.commit(&decision, &rule.renotify_on, &json_value);
        if let EmitDecision::Suppress { reason, .. } = &decision {
            debug!(
                topic = %escape_for_log(topic),
                event_key_path = ?rule.event_key,
                reason = ?reason,
                "suppressed duplicate notification"
            );
            return Ok(None);
        }
    }

    Ok(Some((json_value, resolved_key)))
}

/// Render title/body/image and action *labels* for an already-validated
/// JSON object, and build the D-Bus notification plus the raw action map.
/// Action payload templates are not evaluated (click-time only); the
/// load-time-resolved `icon` is passed through unrendered. The returned
/// `PreparedNotification` has `event_key`/`rollback` set to `None` for the
/// caller to fill.
fn render_notification(
    rule: &Topic,
    icon: Option<&Rendered>,
    env: &MessageEnvironment,
    payload: &serde_json::Value,
) -> Result<PreparedNotification> {
    let template_ctx = minijinja::Value::from(minijinja::value::Serde(payload));

    let rendered = rule.render(env, &template_ctx)?;
    tracing::debug!(rendered = ?rendered, "rendered topic");

    let mut dbus_actions: Vec<String> = Vec::with_capacity(rendered.actions.len() * 2);
    let mut actions: HashMap<String, Action> = HashMap::with_capacity(rendered.actions.len());

    for (i, ra) in rendered.actions.iter().enumerate() {
        let key = format!("action_{i}");
        dbus_actions.extend([key.clone(), ra.label.as_str().to_string()]);
        actions.insert(key, ra.action.clone());
    }

    let notification = RenderedNotification {
        app_name: rendered.app_name,
        title: rendered.title,
        body: rendered.body,
        icon: icon.cloned(),
        image_data: None,
        actions: dbus_actions,
    };

    Ok(PreparedNotification {
        notification,
        image_url: rendered.image,
        actions,
        // event_key/rollback are set by dispatch_mqtt_payload from the
        // resolved key returned by screen_payload.
        event_key: None,
        rollback: None,
        retain: rule.retain_strategy(),
    })
}

/// Render templates for an already-committed payload. If rendering fails
/// after [`screen_payload`] committed the dedup state, request
/// rollback so the commit does not permanently suppress a key that never
/// produced a notification (same mechanism as dispatch failure).
fn render_or_rollback(
    rule: &Topic,
    icon: Option<&Rendered>,
    env: &MessageEnvironment,
    payload: &serde_json::Value,
    rule_idx: RuleIndex,
    resolved_key: Option<&EventKey>,
    rollback_tx: &tokio::sync::mpsc::Sender<RollbackRequest>,
) -> Result<PreparedNotification> {
    render_notification(rule, icon, env, payload).inspect_err(|_| {
        // No notification will be dispatched for this key; roll the
        // committed dedup state back. No-op when the key did not resolve
        // (an unresolved key commits no dedup state).
        request_rollback(rollback_tx, rule_idx, resolved_key);
    })
}

/// Handle one MQTT publish for its selected rule. Acquires a dispatch
/// permit *before* input handling, so a saturated semaphore drops the
/// message with `Ok(())` and no dedup commit. Returns `Err` only for
/// malformed JSON or render failure; suppressed/ignored messages return
/// `Ok(())`. On success it spawns the image-fetch + D-Bus dispatch task
/// (holding the permit for the task's lifetime) and returns immediately.
async fn dispatch_mqtt_payload(ctx: NotificationContext<'_>) -> Result<()> {
    // Acquiring the dispatch permit before input handling means a rejected
    // message neither commits dedup state nor records an observation, so no
    // rollback request is needed (unlike render/dispatch failures, which
    // roll back after the commit).
    let Ok(dispatch_permit) = ctx.dispatch_sem.clone().try_acquire_owned() else {
        warn!(
            topic = %escape_for_log(ctx.topic),
            "dispatch concurrency limit reached ({MAX_CONCURRENT_DISPATCHES} in flight); dropped notification"
        );
        return Ok(());
    };

    let Some((json_value, resolved_key)) = screen_payload(
        ctx.runtime,
        ctx.rule_idx,
        ctx.active_events,
        ctx.topic,
        ctx.payload,
    )?
    else {
        return Ok(());
    };

    let mut prepared = render_or_rollback(
        &ctx.runtime.finalized.rule,
        ctx.runtime.finalized.resolved.icon.as_ref(),
        ctx.env,
        &json_value,
        ctx.rule_idx,
        resolved_key.as_ref(),
        ctx.rollback_tx,
    )?;
    prepared.event_key = resolved_key.clone();
    prepared.rollback = resolved_key;

    let bus = Arc::clone(ctx.bus);
    let http = (*ctx.http).clone();
    let active = Arc::clone(ctx.active_events);
    let rollback_tx = ctx.rollback_tx.clone();
    let rule_idx = ctx.rule_idx;
    let allowed_hosts = Arc::clone(ctx.allowed_hosts);
    tokio::spawn(async move {
        let _dispatch_permit = dispatch_permit;
        let Ok(proxy) = NotificationsProxy::new(&bus).await.inspect_err(|e| {
            error!(error = %e, "failed to create D-Bus proxy");
            // The dedup commit stands for a notification that was never
            // dispatched; roll it back like a dispatch failure.
            request_rollback(&rollback_tx, rule_idx, prepared.rollback.as_ref());
        }) else {
            return;
        };

        let image_data = if let Some(url) = &prepared.image_url {
            fetch_image_as_dbus_hint(&http, url.as_str(), &allowed_hosts)
                .await
                .inspect_err(|e| warn!(error = ?e, "image fetch failed"))
                .ok()
        } else {
            None
        };

        let mut notification = prepared.notification;
        notification.image_data = image_data;

        let Ok(id) = dispatch_notification(&proxy, notification)
            .await
            .inspect_err(|e| {
                error!(error = %e, "notification dispatch failed");
                request_rollback(&rollback_tx, rule_idx, prepared.rollback.as_ref());
            })
        else {
            return;
        };
        info!(id = id, "dbus notification sent");
        // Register actions only for notifications that have them; topics
        // without actions drop the payload snapshot here. The dispatch
        // payload is moved, never cloned, into the registry.
        if !prepared.actions.is_empty() {
            active.insert(
                id,
                ActiveEvent {
                    rule_idx,
                    event_key: prepared.event_key,
                    payload: json_value,
                    actions: prepared.actions,
                    retain: prepared.retain,
                },
            );
        }
    });

    Ok(())
}

/// True when the backend's client-identity field is present
/// (`client_auth` under rustls, `pkcs12_identity` under native-tls).
fn tls_has_client_auth(tls: &ResolvedTls) -> bool {
    #[cfg(feature = "rustls")]
    {
        tls.client_auth.is_some()
    }
    #[cfg(feature = "native-tls")]
    {
        tls.pkcs12_identity.is_some()
    }
}

/// Build the rumqttc `Transport` for `tls`: `Transport::Tcp` when `None`;
/// otherwise read the CA file (and, per backend, the client certificate/key
/// or PKCS12 identity) via the bounded reader and construct a `Tls`
/// configuration. Any read failure is an `Err` naming the file; no partial
/// transport is returned.
async fn build_tls_transport(tls: &Option<ResolvedTls>) -> Result<rumqttc::Transport> {
    let Some(tls) = tls else {
        return Ok(rumqttc::Transport::Tcp);
    };

    let ca_bytes = crate::secrets::BytesReader::tls_material()
        .read_async(&tls.ca_cert)
        .await
        .with_context(|| {
            format!(
                "failed to read CA certificate file {}",
                tls.ca_cert.display()
            )
        })?;

    #[cfg(feature = "rustls")]
    {
        let client_auth = match &tls.client_auth {
            Some((cert, key)) => {
                let cert_pem = crate::secrets::BytesReader::tls_material()
                    .read_async(cert)
                    .await
                    .with_context(|| {
                        format!("failed to read client certificate file {}", cert.display())
                    })?;
                let key_pem = crate::secrets::BytesReader::tls_material()
                    .read_async(key)
                    .await
                    .with_context(|| format!("failed to read client key file {}", key.display()))?;
                Some((cert_pem, key_pem))
            }
            None => None,
        };

        Ok(rumqttc::Transport::Tls(rumqttc::TlsConfiguration::Simple {
            ca: ca_bytes,
            alpn: None,
            client_auth,
        }))
    }

    #[cfg(feature = "native-tls")]
    {
        let client_auth = match &tls.pkcs12_identity {
            Some((path, password)) => {
                let der = crate::secrets::BytesReader::tls_material()
                    .read_async(path)
                    .await
                    .with_context(|| {
                        format!("failed to read PKCS12 identity file {}", path.display())
                    })?;
                Some((der, password.to_string()))
            }
            None => None,
        };

        Ok(rumqttc::Transport::Tls(
            rumqttc::TlsConfiguration::SimpleNative {
                ca: ca_bytes,
                client_auth,
            },
        ))
    }
}

/// The error to report when exactly one MQTT credential is present.
///
/// Returns `Some` naming the missing half when exactly one of
/// `username` and `password` is present, and `None` when both are
/// present or both are absent. Presence is all that is inspected: an
/// empty string counts as present, so a lone empty value is still a
/// gap and a pair of empty values is not. The returned message never
/// contains either credential value.
fn credential_gap(
    username: Option<&Rendered>,
    password: Option<&Rendered>,
) -> Option<&'static str> {
    match (username.is_some(), password.is_some()) {
        (true, false) => Some(
            "mqtt username is set but no password was given; set a password or remove the username",
        ),
        (false, true) => Some(
            "mqtt password is set but no username was given; set a username or remove the password",
        ),
        _ => None,
    }
}

/// Subscribe to all `patterns` at QoS 0 (`AtMostOnce`), then perform an
/// initial `poll()` to establish the connection. QoS 0 is deliberate:
/// messages published during a disconnect are lost, but stale
/// notifications are worse than missed ones. A 60 s keep-alive and the
/// [`MAX_MQTT_PACKET_SIZE`] packet-size cap are configured on the MQTT
/// options. Credentials are set only when *both* username and password
/// are present (empty strings count as present); setting only one of
/// them fails startup before any connection attempt, naming the
/// missing half. When neither is present, credentials are omitted. Any
/// subscribe or initial-poll failure is an `Err`.
async fn setup_mqtt(
    mqtt: &ResolvedMqtt,
    patterns: impl IntoIterator<Item = &'_ str>,
) -> Result<(AsyncClient, EventLoop)> {
    let patterns: Vec<&str> = patterns.into_iter().collect();
    let client_id = format!("mqtt2dbus-{}", std::process::id());
    let mut mqtt_opts = MqttOptions::new(client_id, mqtt.host.as_str(), mqtt.port.as_u16());
    mqtt_opts.set_keep_alive(Duration::from_secs(60));
    mqtt_opts.set_max_packet_size(MAX_MQTT_PACKET_SIZE, MAX_MQTT_PACKET_SIZE);

    if let Some(gap) = credential_gap(mqtt.username.as_ref(), mqtt.password.as_ref()) {
        anyhow::bail!("{gap}");
    }
    if let (Some(user), Some(pass)) = (&mqtt.username, &mqtt.password) {
        mqtt_opts.set_credentials(user.as_str(), pass.as_str());
    }

    let transport = build_tls_transport(&mqtt.tls).await?;
    if matches!(transport, rumqttc::Transport::Tls(_)) {
        mqtt_opts.set_transport(transport);
    }

    let (client, mut event_loop) = AsyncClient::new(mqtt_opts, 1024);

    for pattern in &patterns {
        client.subscribe(*pattern, QoS::AtMostOnce).await?;
        info!(pattern = %pattern, "Subscribed");
    }

    let transport_str = if mqtt.tls.is_some() { "TLS" } else { "TCP" };
    let patterns_joined = patterns.join(",");
    info!(
        host = %mqtt.host,
        port = mqtt.port.as_u16(),
        transport = %transport_str,
        patterns = %patterns_joined,
        "Connecting to MQTT"
    );

    // Initial poll establishes the connection.
    event_loop
        .poll()
        .await
        .context("MQTT initial poll failed")?;

    info!("MQTT connection handshake initialized successfully.");

    Ok((client, event_loop))
}

#[cfg(unix)]
async fn wait_for_shutdown() -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigint =
        signal(SignalKind::interrupt()).with_context(|| "failed to register SIGINT handler")?;
    let mut sigterm =
        signal(SignalKind::terminate()).with_context(|| "failed to register SIGTERM handler")?;
    tokio::select! {
        _ = sigint.recv() => {}
        _ = sigterm.recv() => {}
    }
    Ok(())
}

#[cfg(not(unix))]
async fn wait_for_shutdown() -> Result<()> {
    tokio::signal::ctrl_c().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    // Log rate limiting (token bucket). High-cardinality fields a publisher
    // can vary (topic, event_key, key, error, rendered snapshot) are
    // excluded from signatures so they cannot mint unbounded signature
    // churn.
    let rate_limit = tracing_throttle::TracingRateLimitLayer::builder()
        .with_policy(
            tracing_throttle::Policy::token_bucket(10.0, 1.0)
                .expect("token bucket with positive capacity and refill rate is always valid"),
        )
        .with_active_emission(true)
        .with_summary_interval(std::time::Duration::from_secs(60))
        .with_excluded_fields(vec![
            "topic".to_string(),
            "event_key".to_string(),
            "key".to_string(),
            "error".to_string(),
            "rendered".to_string(),
        ])
        .with_max_signatures(10_000)
        .build()
        .expect("throttle layer configuration is valid");
    // `RUST_LOG` selects the verbosity; an unset or empty value defaults
    // to `info`, and an unparsable value is reported and falls back to
    // `info`. As a registry-level filter it composes (AND) with the
    // throttle filter on the fmt layer below, rather than replacing it.
    let env_filter = tracing_subscriber::filter::EnvFilter::builder()
        .with_default_directive(tracing_subscriber::filter::LevelFilter::INFO.into())
        .from_env()
        .unwrap_or_else(|err| {
            eprintln!("invalid RUST_LOG, falling back to \"info\": {err}");
            tracing_subscriber::filter::EnvFilter::new("info")
        });
    tracing_subscriber::registry()
        .with(env_filter)
        .with(tracing_subscriber::fmt::layer().with_filter(rate_limit))
        .init();

    let cli = Cli::parse();
    let config_paths = resolve_config_paths(&cli, std::env::var("MQTT2DBUS_CONFIG").ok())?;
    let paths_joined = config_paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    info!(
        count = config_paths.len(),
        paths = %paths_joined,
        "Loading config"
    );

    // Config-load-time environment: `env()` + `read()`. Dropped after
    // config loading; the event loop and click-time listener use separate
    // message environments without `read()`.
    let load_env = build_load_environment();

    let mut config = load_config_files(&config_paths, &load_env)?;
    cli.apply_overrides(&mut config.mqtt).await?;

    // Structural TLS validation must run post-merge: fields may be split
    // across multiple config files (e.g. cert in file 1, key in file 2).
    if let Some(ref tls) = config.mqtt.tls {
        validate_tls(tls)?;
    }

    let port_was_unspecified = config.mqtt.port.is_none();
    let tls_active = config.mqtt.tls.is_some();
    let mqtt = config.mqtt.resolve()?;

    if mqtt.host.as_str().trim().is_empty() {
        anyhow::bail!("mqtt host must not be empty");
    }

    if tls_active && port_was_unspecified {
        info!("port not set in config and TLS enabled; using default 8883");
    }

    info!(
        host = %mqtt.host,
        port = mqtt.port.as_u16(),
        username = ?mqtt.username,
        password = %crate::secrets::redacted_or_none(&mqtt.password),
        "mqtt config"
    );
    if let Some(tls) = &mqtt.tls {
        let client_auth_desc = if tls_has_client_auth(tls) {
            "configured (mTLS)"
        } else {
            "not configured (one-way TLS)"
        };
        info!(
            ca_cert = %tls.ca_cert.display(),
            client_auth = %client_auth_desc,
            "TLS enabled"
        );
    }

    let FinalizedConfig {
        topics,
        settings,
        allowed_hosts,
        ..
    } = config;

    // Effective `allowed_hosts` for image fetches (and, at click time,
    // action URLs). Absent or empty means no restriction. The `Arc` is
    // bound separately from the destructured `Option<AllowedHosts>`
    // above so the two values stay distinguishable.
    let allowed_hosts_arc = Arc::new(allowed_hosts.unwrap_or_default());
    if allowed_hosts_arc.is_empty() {
        warn!(
            "no allowed_hosts configured: image fetches and action URLs may target any host, including localhost and cloud metadata endpoints"
        );
    }

    if topics.is_empty() {
        anyhow::bail!("config contains no topic rules; add at least one [[topics]] entry");
    }

    // Message environment: `env()` only (no `read()` — the MQTT payload
    // is part of the template context here).
    let mut env = build_message_environment();
    let settings_value = Value::from(minijinja::value::Serde(settings.clone()));
    env.add_global("settings", settings_value.clone());

    info!("Connecting to D-Bus session bus...");
    let bus = Arc::new(
        Connection::session()
            .await
            .context("Failed to connect to D-Bus session bus")?,
    );

    let mut topic_runtimes: Vec<TopicRuntime> = topics
        .into_iter()
        .map(|finalized| TopicRuntime {
            finalized,
            store: EventStore::default(),
        })
        .collect();

    let (client, mut event_loop) = setup_mqtt(
        &mqtt,
        topic_runtimes
            .iter()
            .map(|rt| rt.finalized.rule.pattern.as_str()),
    )
    .await?;

    let http = Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()
        .context("failed to build HTTP client")?;

    let active = Arc::new(ActiveEvents::default());
    let active_for_event_loop = Arc::clone(&active);
    let dispatch_sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DISPATCHES));

    // Clone the client for resubscribing on reconnect.
    let resubscribe_client = client.clone();

    // Clone bus for the event loop (original is used by D-Bus signal listeners)
    let bus_for_event_loop = bus.clone();
    // Clone `allowed_hosts` for the click-time listener (the event-loop
    // task takes the original).
    let allowed_hosts_for_click = Arc::clone(&allowed_hosts_arc);

    // Spawn the MQTT event loop in a background task
    tokio::spawn(async move {
        let active = active_for_event_loop;

        // Dedup state is confined to this task: payloads are processed
        // sequentially here, so no Arc/Mutex is needed. State is lost on
        // restart. Each topic rule carries its own event store, keeping
        // event keys scoped per rule.
        let (rollback_tx, mut rollback_rx) = tokio::sync::mpsc::channel(ROLLBACK_CHANNEL_CAPACITY);
        let mut needs_resubscribe = false;
        loop {
            match event_loop.poll().await {
                Ok(event) => {
                    drain_rollbacks(&mut rollback_rx, &mut topic_runtimes);

                    // Resubscribe after reconnect.
                    // Default MqttOptions::clean_session = true
                    // which drops subscriptions on reconnect
                    if needs_resubscribe {
                        let mut all_ok = true;
                        for rt in &topic_runtimes {
                            // QoS 0, as in setup_mqtt.
                            match resubscribe_client
                                .subscribe(
                                    rt.finalized.rule.pattern.as_str().to_string(),
                                    QoS::AtMostOnce,
                                )
                                .await
                            {
                                Err(e) => {
                                    error!(
                                        pattern = rt.finalized.rule.pattern.as_str(),
                                        error = %e,
                                        "Failed to re-subscribe"
                                    );
                                    all_ok = false;
                                }
                                Ok(_) => {
                                    info!(
                                        pattern = rt.finalized.rule.pattern.as_str(),
                                        "Re-subscribed"
                                    )
                                }
                            }
                        }
                        needs_resubscribe = !all_ok;
                    }

                    let Event::Incoming(Packet::Publish(publish)) = event else {
                        continue;
                    };

                    let Some((rule_idx, runtime)) =
                        select_rule(&mut topic_runtimes, &publish.topic)
                    else {
                        // No configured pattern matched; warn and skip
                        // (subscriptions are built from the same patterns,
                        // so this is defensive).
                        warn!(topic = %escape_for_log(&publish.topic), "No rule matched topic");
                        continue;
                    };

                    let ctx = NotificationContext {
                        bus: &bus_for_event_loop,
                        topic: &publish.topic,
                        payload: &publish.payload,
                        http: &http,
                        runtime,
                        rule_idx,
                        env: &env,
                        active_events: &active,
                        rollback_tx: &rollback_tx,
                        dispatch_sem: &dispatch_sem,
                        allowed_hosts: &allowed_hosts_arc,
                    };

                    if let Err(e) = dispatch_mqtt_payload(ctx).await {
                        error!(error = ?e, "mqtt payload error");
                    }
                }
                Err(e) => {
                    error!(error = %e, "MQTT error");
                    drain_rollbacks(&mut rollback_rx, &mut topic_runtimes);
                    needs_resubscribe = true;
                    // Back off 5 s before retrying.
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    });

    // Click-time rendering gets its own message environment (same factory as
    // the event loop: `env()` only, no `read()`); `env()` results can differ
    // between dispatch and click by design.
    let click_env = {
        let mut click_env = build_message_environment();
        click_env.add_global("settings", settings_value);
        click_env
    };

    // Spawn D-Bus signal listener tasks. The MQTT client is cloneable:
    // a third clone serves the click-time publish path (the others are
    // the resubscribe handle and the handle disconnected at shutdown).
    {
        let bus = bus.clone();
        let active = Arc::clone(&active);
        let mqtt_for_click: AsyncClient = client.clone();
        tokio::spawn(async move {
            match action_invoked_listener(
                bus,
                active,
                click_env,
                (*allowed_hosts_for_click).clone(),
                mqtt_for_click,
            )
            .await
            {
                Ok(()) => info!("action_invoked_listener exited (stream ended)"),
                Err(e) => error!(error = ?e, "action_invoked_listener exited"),
            }
        });
    }
    tokio::spawn(async move {
        match notification_closed_listener(bus, active).await {
            Ok(()) => info!("notification_closed_listener exited (stream ended)"),
            Err(e) => error!(error = ?e, "notification_closed_listener exited"),
        }
    });

    info!("Bridge is running.");
    wait_for_shutdown().await?;
    info!("Shutting down...");

    client.disconnect().await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Resolved;
    use serde_json::json;

    #[test]
    fn escape_for_log_leaves_plain_strings_unchanged() {
        assert_eq!(escape_for_log("camera-1/front_door"), "camera-1/front_door");
    }

    #[test]
    fn payload_preview_escapes_control_characters() {
        let out = payload_preview(b"line1\nline2\t\x1b[31m\x00");
        assert!(
            !out.chars().any(|c| c.is_control()),
            "escaped preview must contain no control chars: {out:?}"
        );
        assert!(!out.contains('\n'), "escaped preview must be single-line");
        assert!(out.contains("line1\\nline2\\t\\u{1b}[31m\\u{0}"));
    }

    #[test]
    fn payload_preview_escapes_non_ascii() {
        assert_eq!(payload_preview("caf\u{e9}".as_bytes()), "caf\\u{e9}");
    }

    #[test]
    fn payload_preview_truncates_to_256_chars() {
        let out = payload_preview("a".repeat(300).as_bytes());
        assert_eq!(out.len(), 256);
        assert_eq!(out, "a".repeat(256));
    }

    #[test]
    fn payload_preview_handles_invalid_utf8() {
        assert_eq!(payload_preview(&[0xff, 0xfe]), "<invalid utf-8>");
    }

    fn test_env() -> MessageEnvironment {
        let mut env = build_message_environment();
        env.add_global(
            "settings",
            minijinja::Value::from_pairs([("host", "10.0.0.1")]),
        );
        env
    }

    fn to_bytes(value: &serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(value).expect("value should serialize")
    }

    fn runtime(rule: Topic) -> TopicRuntime {
        TopicRuntime {
            finalized: FinalizedTopic {
                rule,
                resolved: Resolved { icon: None },
            },
            store: EventStore::default(),
        }
    }

    mod selection {
        use super::*;

        #[test]
        fn select_rule_returns_none_when_no_rule_matches() {
            let mut runtimes: Vec<TopicRuntime> = vec![];
            assert!(select_rule(&mut runtimes, "some/topic").is_none());
        }

        #[test]
        fn select_rule_picks_first_match_in_config_order() {
            let make_topic = |pattern: &str| Topic {
                pattern: pattern.into(),
                title: "T".into(),
                body: "B".into(),
                image: None,
                actions: vec![],
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            };
            let mut runtimes: Vec<TopicRuntime> = vec![
                runtime(make_topic("cam/#")),
                runtime(make_topic("cam/1")),
                runtime(make_topic("other/#")),
            ];
            // Both "cam/#" and "cam/1" match "cam/1"; the first in config order
            // wins, and the returned index identifies the rule.
            let (idx, selected) = select_rule(&mut runtimes, "cam/1").expect("should match");
            assert_eq!(idx, RuleIndex::from(0));
            assert_eq!(selected.finalized.rule.pattern.as_str(), "cam/#");
        }
    }

    mod input {
        use super::*;

        #[test]
        fn non_object_payload_returns_none() {
            let mut rt = runtime(Topic {
                pattern: "cam/#".into(),
                title: "T".into(),
                body: "B".into(),
                image: None,
                actions: vec![],
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            });
            let active = ActiveEvents::default();
            let result = screen_payload(&mut rt, RuleIndex::from(0), &active, "cam/1", b"[1,2,3]");
            assert!(result.unwrap().is_none());
        }

        #[test]
        fn invalid_json_returns_err() {
            let mut rt = runtime(Topic {
                pattern: "t".into(),
                title: "T".into(),
                body: "B".into(),
                image: None,
                actions: vec![],
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            });
            let active = ActiveEvents::default();
            let result = screen_payload(&mut rt, RuleIndex::from(0), &active, "t", b"not json");
            assert!(result.is_err());
        }

        fn ignore_topic(event_key: Option<&str>) -> Topic {
            Topic {
                pattern: "t".into(),
                title: "T".into(),
                body: "B".into(),
                image: None,
                actions: vec![config::LabeledAction {
                    label: "Open".into(),
                    action: Action::Url(crate::render::UrlTemplate::new(
                        "https://example.com".into(),
                    )),
                }],
                app_name: None,
                icon: None,
                event_key: event_key.map(Into::into),
                renotify_on: Vec::new(),
                retain: None,
                ignore: std::collections::BTreeMap::from([(
                    "after.data.person".into(),
                    vec!["me".to_string(), "alice".to_string()],
                )]),
            }
        }

        fn ignore_topic_two_paths() -> Topic {
            let mut topic = ignore_topic(None);
            topic
                .ignore
                .insert("after.data.camera".into(), vec!["porch".to_string()]);
            topic
        }

        #[test]
        fn ignore_suppresses_exact_match_without_committing_dedup() {
            let mut rt = runtime(ignore_topic(Some("after.id")));
            let active = ActiveEvents::default();

            let ignored = json!({"after": {"id": "abc", "data": {"person": "me"}}});
            assert!(
                screen_payload(
                    &mut rt,
                    RuleIndex::from(0),
                    &active,
                    "t",
                    &to_bytes(&ignored)
                )
                .unwrap()
                .is_none(),
                "deny-list match should be dropped"
            );

            // Same key, non-matching value: proceeds, proving the ignored
            // message did not commit dedup state.
            let other = json!({"after": {"id": "abc", "data": {"person": "bob"}}});
            assert!(
                screen_payload(&mut rt, RuleIndex::from(0), &active, "t", &to_bytes(&other))
                    .unwrap()
                    .is_some(),
                "non-matching message with the same key should proceed"
            );

            // Repeating the non-matching payload is now dedup-suppressed.
            assert!(
                screen_payload(&mut rt, RuleIndex::from(0), &active, "t", &to_bytes(&other))
                    .unwrap()
                    .is_none(),
                "repeat should be suppressed by dedup"
            );
        }

        #[test]
        fn ignore_records_no_observation() {
            let mut rt = runtime(ignore_topic(Some("after.id")));
            let active = ActiveEvents::default();
            let ignored = json!({"after": {"id": "abc", "data": {"person": "me"}}});
            assert!(
                screen_payload(
                    &mut rt,
                    RuleIndex::from(0),
                    &active,
                    "t",
                    &to_bytes(&ignored)
                )
                .unwrap()
                .is_none()
            );

            active.insert(
                1,
                ActiveEvent {
                    rule_idx: RuleIndex::from(0),
                    event_key: Some(EventKey::from("abc")),
                    payload: json!({"stale": true}),
                    actions: HashMap::new(),
                    retain: RetainStrategy::Last,
                },
            );
            let taken = active.take(1).expect("entry should be present");
            assert_eq!(
                taken.payload,
                json!({"stale": true}),
                "ignored message must not record an observation"
            );
        }

        #[test]
        fn ignore_case_sensitive() {
            let mut rt = runtime(ignore_topic(None));
            let active = ActiveEvents::default();
            let payload = json!({"after": {"data": {"person": "Me"}}});
            assert!(
                screen_payload(
                    &mut rt,
                    RuleIndex::from(0),
                    &active,
                    "t",
                    &to_bytes(&payload)
                )
                .unwrap()
                .is_some()
            );
        }

        #[test]
        fn ignore_matches_second_literal() {
            let mut rt = runtime(ignore_topic(None));
            let active = ActiveEvents::default();
            let payload = json!({"after": {"data": {"person": "alice"}}});
            assert!(
                screen_payload(
                    &mut rt,
                    RuleIndex::from(0),
                    &active,
                    "t",
                    &to_bytes(&payload)
                )
                .unwrap()
                .is_none()
            );
        }

        #[test]
        fn ignore_matches_second_path() {
            let mut rt = runtime(ignore_topic_two_paths());
            let active = ActiveEvents::default();
            let payload = json!({"after": {"data": {"person": "bob", "camera": "porch"}}});
            assert!(
                screen_payload(
                    &mut rt,
                    RuleIndex::from(0),
                    &active,
                    "t",
                    &to_bytes(&payload)
                )
                .unwrap()
                .is_none()
            );
        }

        #[test]
        fn ignore_missing_path_fails_open() {
            let mut rt = runtime(ignore_topic(None));
            let active = ActiveEvents::default();
            let payload = json!({"after": {}});
            assert!(
                screen_payload(
                    &mut rt,
                    RuleIndex::from(0),
                    &active,
                    "t",
                    &to_bytes(&payload)
                )
                .unwrap()
                .is_some()
            );
        }

        #[test]
        fn ignore_non_scalar_fails_open() {
            for value in [json!(["me"]), json!({"name": "me"}), json!(null), json!(42)] {
                let mut rt = runtime(ignore_topic(None));
                let active = ActiveEvents::default();
                let payload = json!({"after": {"data": {"person": value}}});
                assert!(
                    screen_payload(
                        &mut rt,
                        RuleIndex::from(0),
                        &active,
                        "t",
                        &to_bytes(&payload)
                    )
                    .unwrap()
                    .is_some(),
                    "non-string value {value} must fail open"
                );
            }
            // Literal "42" must not match numeric 42: strings only.
            let mut rt = runtime(Topic {
                ignore: std::collections::BTreeMap::from([(
                    "after.data.count".into(),
                    vec!["42".to_string()],
                )]),
                ..ignore_topic(None)
            });
            let active = ActiveEvents::default();
            let payload = json!({"after": {"data": {"count": 42}}});
            assert!(
                screen_payload(
                    &mut rt,
                    RuleIndex::from(0),
                    &active,
                    "t",
                    &to_bytes(&payload)
                )
                .unwrap()
                .is_some()
            );
        }

        #[test]
        fn ignore_without_event_key_suppresses() {
            let mut rt = runtime(ignore_topic(None));
            let active = ActiveEvents::default();
            let payload = json!({"after": {"data": {"person": "me"}}});
            assert!(
                screen_payload(
                    &mut rt,
                    RuleIndex::from(0),
                    &active,
                    "t",
                    &to_bytes(&payload)
                )
                .unwrap()
                .is_none()
            );
        }

        #[test]
        fn event_key_resolved_and_observation_recorded() {
            let mut rt = runtime(Topic {
                pattern: "t".into(),
                title: "T".into(),
                body: "B".into(),
                image: None,
                actions: vec![config::LabeledAction {
                    label: "Open".into(),
                    action: Action::Url(crate::render::UrlTemplate::new(
                        "https://example.com".into(),
                    )),
                }],
                app_name: None,
                icon: None,
                event_key: Some("after.id".into()),
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            });
            let active = ActiveEvents::default();
            let payload = json!({"after": {"id": "abc", "severity": "alert"}});

            // The observation is recorded before dedup decides, so the
            // key resolves and the observation lands in the registry.
            let (_, resolved_key) = screen_payload(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "t",
                &to_bytes(&payload),
            )
            .unwrap()
            .expect("first sighting should proceed");
            assert_eq!(resolved_key, Some(EventKey::from("abc")));

            // A Last-retention entry with a stale snapshot resolves to the
            // recorded observation at take() time.
            active.insert(
                1,
                ActiveEvent {
                    rule_idx: RuleIndex::from(0),
                    event_key: Some(EventKey::from("abc")),
                    payload: json!({"stale": true}),
                    actions: HashMap::new(),
                    retain: RetainStrategy::Last,
                },
            );
            let taken = active.take(1).expect("entry should exist");
            assert_eq!(taken.payload, payload);
        }

        #[test]
        fn dedup_suppresses_repeat_payload() {
            let mut rt = runtime(Topic {
                pattern: "frigate/events".into(),
                title: "{{ after.camera }}".into(),
                body: "{{ after.severity }}".into(),
                image: None,
                actions: vec![],
                app_name: None,
                icon: None,
                event_key: Some("after.id".into()),
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            });
            let payload =
                to_bytes(&json!({"after":{"id":"abc","camera":"Backyard","severity":"alert"}}));
            let active = ActiveEvents::default();

            // First sighting emits.
            let first = screen_payload(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "frigate/events",
                &payload,
            );
            assert!(first.unwrap().is_some());

            // Identical repeat is suppressed before rendering.
            let repeat = screen_payload(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "frigate/events",
                &payload,
            );
            assert!(repeat.unwrap().is_none());
        }

        #[test]
        fn suppressed_observation_is_still_recorded() {
            let mut rt = runtime(Topic {
                pattern: "frigate/events".into(),
                title: "{{ after.camera }}".into(),
                body: "{{ after.severity }}".into(),
                image: None,
                actions: vec![config::LabeledAction {
                    label: "Open".into(),
                    action: Action::Url(crate::render::UrlTemplate::new(
                        "https://example.com".into(),
                    )),
                }],
                app_name: None,
                icon: None,
                event_key: Some("after.id".into()),
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            });
            let active = ActiveEvents::default();

            // First sighting emits; the payload differs in a non-key field so
            // the suppressed repeat below is distinguishable in the registry.
            let first = to_bytes(&json!({"after":{"id":"abc","severity":"alert"}}));
            assert!(
                screen_payload(
                    &mut rt,
                    RuleIndex::from(0),
                    &active,
                    "frigate/events",
                    &first
                )
                .unwrap()
                .is_some()
            );

            // Same event key: suppressed (no notification), but the observation
            // is still recorded so `Last` retention clicks render against it.
            let repeat = json!({"after":{"id":"abc","severity":"info"}});
            let repeat_bytes = to_bytes(&repeat);
            assert!(
                screen_payload(
                    &mut rt,
                    RuleIndex::from(0),
                    &active,
                    "frigate/events",
                    &repeat_bytes
                )
                .unwrap()
                .is_none(),
                "repeat with unchanged renotify paths should be suppressed"
            );

            active.insert(
                1,
                ActiveEvent {
                    rule_idx: RuleIndex::from(0),
                    event_key: Some(EventKey::from("abc")),
                    payload: json!({"stale": true}),
                    actions: HashMap::new(),
                    retain: RetainStrategy::Last,
                },
            );
            let taken = active.take(1).expect("entry should exist");
            assert_eq!(
                taken.payload, repeat,
                "suppressed observation should refresh latest_payloads"
            );
        }

        #[test]
        fn event_stores_are_per_topic_rule() {
            let make_topic = |pattern: &str| Topic {
                pattern: pattern.into(),
                title: "T".into(),
                body: "B".into(),
                image: None,
                actions: vec![],
                app_name: None,
                icon: None,
                event_key: Some("after.id".into()),
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            };
            let mut runtimes: Vec<TopicRuntime> =
                vec![runtime(make_topic("cam/a")), runtime(make_topic("cam/b"))];
            // Same event key value under both rules; each rule's store must
            // decide independently.
            let payload = to_bytes(&json!({"after":{"id":"shared-id","camera":"Backyard"}}));
            let active = ActiveEvents::default();

            // First sighting under rule A emits.
            let (idx_a, rt) = select_rule(&mut runtimes, "cam/a").expect("cam/a matches");
            let first = screen_payload(rt, idx_a, &active, "cam/a", &payload);
            assert!(first.unwrap().is_some());

            // Repeat under rule A is suppressed by rule A's store.
            let (idx_a, rt) = select_rule(&mut runtimes, "cam/a").expect("cam/a matches");
            let repeat_a = screen_payload(rt, idx_a, &active, "cam/a", &payload);
            assert!(repeat_a.unwrap().is_none());

            // Same key value under rule B emits: rule B's store has not seen it.
            let (idx_b, rt) = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
            let first_b = screen_payload(rt, idx_b, &active, "cam/b", &payload);
            assert!(first_b.unwrap().is_some());

            // Repeat under rule B is suppressed by rule B's store.
            let (idx_b, rt) = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
            let repeat_b = screen_payload(rt, idx_b, &active, "cam/b", &payload);
            assert!(repeat_b.unwrap().is_none());
        }

        #[test]
        fn observations_are_namespaced_by_rule_index() {
            // Two rules whose event keys resolve to the same string: an
            // observation recorded through rule A must not substitute into
            // rule B's entry at take() time.
            let make_topic = |pattern: &str| Topic {
                pattern: pattern.into(),
                title: "T".into(),
                body: "B".into(),
                image: None,
                actions: vec![config::LabeledAction {
                    label: "Open".into(),
                    action: Action::Url(crate::render::UrlTemplate::new(
                        "https://example.com".into(),
                    )),
                }],
                app_name: None,
                icon: None,
                event_key: Some("after.id".into()),
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            };
            let mut runtimes = vec![runtime(make_topic("cam/a")), runtime(make_topic("cam/b"))];
            let payload = to_bytes(&json!({"after":{"id":"shared"}}));
            let active = ActiveEvents::default();

            // Rule A observes and commits the key.
            let (idx_a, rt) = select_rule(&mut runtimes, "cam/a").expect("cam/a matches");
            assert!(
                screen_payload(rt, idx_a, &active, "cam/a", &payload)
                    .unwrap()
                    .is_some()
            );

            // Rule B's entry (different rule index, same key string) keeps its
            // own snapshot: rule A's observation record is not consulted.
            active.insert(
                1,
                ActiveEvent {
                    rule_idx: RuleIndex::from(1),
                    event_key: Some(EventKey::from("shared")),
                    payload: json!({"stale": true}),
                    actions: HashMap::new(),
                    retain: RetainStrategy::Last,
                },
            );
            let taken = active.take(1).expect("entry should exist");
            assert_eq!(
                taken.payload,
                json!({"stale": true}),
                "rule B's take() must not substitute rule A's observation"
            );
        }
    }

    mod rendering {
        use super::*;

        #[test]
        fn valid_payload_produces_prepared() {
            let rt = runtime(Topic {
                pattern: "cam/#".into(),
                title: "{{ name }}".into(),
                body: "detected {{ count }}".into(),
                image: None,
                actions: vec![],
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            });
            let payload = json!({"name": "front", "count": 3});
            let prepared = render_notification(
                &rt.finalized.rule,
                rt.finalized.resolved.icon.as_ref(),
                &test_env(),
                &payload,
            )
            .unwrap();
            assert_eq!(prepared.notification.title.as_str(), "front");
            assert_eq!(prepared.notification.body.as_str(), "detected 3");
            assert!(prepared.image_url.is_none());
        }

        #[test]
        fn icon_is_passed_through_verbatim() {
            // The notification icon comes from the runtime's
            // load-time-resolved icon,
            // copied verbatim — it is not rendered against the payload.
            let mut rt = runtime(Topic {
                pattern: "cam/#".into(),
                title: "{{ name }}".into(),
                body: "B".into(),
                image: None,
                actions: vec![],
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            });
            rt.finalized.resolved.icon = Some(Rendered::literal("video-camera"));
            let payload = json!({"name": "front"});
            let prepared = render_notification(
                &rt.finalized.rule,
                rt.finalized.resolved.icon.as_ref(),
                &test_env(),
                &payload,
            )
            .unwrap();
            assert_eq!(
                prepared.notification.icon.as_ref().map(Rendered::as_str),
                Some("video-camera")
            );
        }

        #[test]
        fn read_function_unavailable_in_message_environment() {
            // `read()` is scoped to the config-load environment; per-message
            // rendering with the message environment must not read the file
            // (calling an unregistered template function is a render error).
            let mut file = tempfile::NamedTempFile::new().expect("failed to create temp file");
            use std::io::Write;
            file.write_all(b"secret-from-file\n")
                .expect("failed to write temp file");

            let rt = runtime(Topic {
                pattern: "t".into(),
                title: format!("{{{{ read('{}') }}}}", file.path().display()).into(),
                body: "B".into(),
                image: None,
                actions: vec![],
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            });
            let payload = json!({});
            let result = render_notification(
                &rt.finalized.rule,
                rt.finalized.resolved.icon.as_ref(),
                &test_env(),
                &payload,
            );
            assert!(
                result.is_err(),
                "read() must not be callable in the message environment"
            );
        }

        #[test]
        fn actions_are_mapped_correctly() {
            let rt = runtime(Topic {
                pattern: "t".into(),
                title: "T".into(),
                body: "B".into(),
                image: None,
                actions: vec![config::LabeledAction {
                    label: "Open".into(),
                    action: Action::Url(crate::render::UrlTemplate::new(
                        "https://example.com/{{ id }}".into(),
                    )),
                }],
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            });
            let payload = json!({"id": "42"});
            let prepared = render_notification(
                &rt.finalized.rule,
                rt.finalized.resolved.icon.as_ref(),
                &test_env(),
                &payload,
            )
            .unwrap();
            assert_eq!(
                prepared.notification.actions,
                vec!["action_0".to_string(), "Open".to_string()]
            );
            // The raw template is retained for click-time rendering.
            match &prepared.actions["action_0"] {
                Action::Url(url_action) => {
                    assert_eq!(
                        url_action,
                        &crate::render::UrlTemplate::new("https://example.com/{{ id }}".into())
                    )
                }
                other => panic!("expected Action::Url, got: {other:?}"),
            }
            assert!(prepared.event_key.is_none());
            assert_eq!(prepared.retain, RetainStrategy::Last);
        }

        #[test]
        fn broken_action_template_still_produces_prepared() {
            // Action payload templates are not evaluated at dispatch time; a
            // broken template only surfaces at click time.
            let rt = runtime(Topic {
                pattern: "t".into(),
                title: "T".into(),
                body: "B".into(),
                image: None,
                actions: vec![config::LabeledAction {
                    label: "Open".into(),
                    action: Action::Url(crate::render::UrlTemplate::new(
                        "https://example.com/{{ unclosed".into(),
                    )),
                }],
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            });
            let payload = json!({});
            let prepared = render_notification(
                &rt.finalized.rule,
                rt.finalized.resolved.icon.as_ref(),
                &test_env(),
                &payload,
            )
            .expect("dispatch-time rendering should not fail on action templates");
            assert!(prepared.actions.contains_key("action_0"));
        }
    }

    mod rollback {
        use super::*;

        #[test]
        fn rollback_drain_forgets_key_on_the_arriving_rules_store() {
            let make_topic = |pattern: &str| Topic {
                pattern: pattern.into(),
                title: "T".into(),
                body: "B".into(),
                image: None,
                actions: vec![],
                app_name: None,
                icon: None,
                event_key: Some("after.id".into()),
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            };
            let mut runtimes = vec![runtime(make_topic("cam/a")), runtime(make_topic("cam/b"))];
            let payload = to_bytes(&json!({"after":{"id":"shared-id"}}));
            let active = ActiveEvents::default();

            // Both rules commit the same event key value; each store sees it.
            let (idx_a, rt) = select_rule(&mut runtimes, "cam/a").expect("cam/a matches");
            assert!(
                screen_payload(rt, idx_a, &active, "cam/a", &payload)
                    .unwrap()
                    .is_some()
            );
            let (idx_b, rt) = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
            assert!(
                screen_payload(rt, idx_b, &active, "cam/b", &payload)
                    .unwrap()
                    .is_some()
            );

            // A failed dispatch on cam/a rolls back only cam/a's store, even
            // though rule B holds an entry for the same event key value.
            let (tx, mut rx) = tokio::sync::mpsc::channel(ROLLBACK_CHANNEL_CAPACITY);
            request_rollback(&tx, idx_a, Some(&EventKey::from("shared-id")));
            drop(tx);
            drain_rollbacks(&mut rx, &mut runtimes);

            let (idx_a, rt) = select_rule(&mut runtimes, "cam/a").expect("cam/a matches");
            assert!(
                screen_payload(rt, idx_a, &active, "cam/a", &payload)
                    .unwrap()
                    .is_some(),
                "cam/a should re-emit after rollback"
            );
            let (idx_b, rt) = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
            assert!(
                screen_payload(rt, idx_b, &active, "cam/b", &payload)
                    .unwrap()
                    .is_none(),
                "cam/b should stay suppressed"
            );
        }

        #[test]
        fn rollback_drain_drops_requests_for_out_of_range_indices() {
            let mut runtimes: Vec<TopicRuntime> = vec![runtime(Topic {
                pattern: "cam/a".into(),
                title: "T".into(),
                body: "B".into(),
                image: None,
                actions: vec![],
                app_name: None,
                icon: None,
                event_key: Some("after.id".into()),
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            })];
            let (tx, mut rx) = tokio::sync::mpsc::channel(ROLLBACK_CHANNEL_CAPACITY);
            request_rollback(
                &tx,
                RuleIndex::from(usize::MAX),
                Some(&EventKey::from("shared-id")),
            );
            drop(tx);
            // Out-of-range index: warn + drop, no panic, store untouched.
            drain_rollbacks(&mut rx, &mut runtimes);
        }

        #[test]
        fn request_rollback_is_best_effort_when_channel_is_full() {
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            tx.try_send(RollbackRequest {
                rule_idx: RuleIndex::from(0),
                event_key: "other".into(),
            })
            .expect("first send should fit");
            // Channel full: warn + drop, no panic.
            request_rollback(&tx, RuleIndex::from(0), Some(&EventKey::from("shared-id")));
            // No resolved key (rule without event_key): no-op.
            request_rollback(&tx, RuleIndex::from(0), None);
        }

        #[test]
        fn render_failure_after_commit_rolls_back_dedup_state() {
            // Broken title template: dedup commits, then rendering fails, so no
            // notification is ever dispatched for the key.
            let mut rt = runtime(Topic {
                pattern: "cam/a".into(),
                title: "{{ unclosed".into(),
                body: "B".into(),
                image: None,
                actions: vec![config::LabeledAction {
                    label: "Open".into(),
                    action: Action::Url(crate::render::UrlTemplate::new(
                        "https://example.com".into(),
                    )),
                }],
                app_name: None,
                icon: None,
                event_key: Some("after.id".into()),
                renotify_on: Vec::new(),
                retain: None,
                ignore: Default::default(),
            });
            let payload = to_bytes(&json!({"after":{"id":"abc"}}));
            let json_value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            let active = ActiveEvents::default();

            // The dedup commit happens before rendering.
            assert!(
                screen_payload(&mut rt, RuleIndex::from(0), &active, "cam/a", &payload)
                    .unwrap()
                    .is_some()
            );

            // Render failure requests rollback for the committed key.
            let (tx, mut rx) = tokio::sync::mpsc::channel(ROLLBACK_CHANNEL_CAPACITY);
            let result = render_or_rollback(
                &rt.finalized.rule,
                rt.finalized.resolved.icon.as_ref(),
                &test_env(),
                &json_value,
                RuleIndex::from(0),
                Some(&EventKey::from("abc")),
                &tx,
            );
            assert!(result.is_err(), "broken template should fail rendering");
            drop(tx);
            let mut runtimes = vec![rt];
            drain_rollbacks(&mut rx, &mut runtimes);
            let mut rt = runtimes.swap_remove(0);

            // The key re-emits after rollback instead of staying suppressed
            // forever.
            assert!(
                screen_payload(&mut rt, RuleIndex::from(0), &active, "cam/a", &payload)
                    .unwrap()
                    .is_some(),
                "key should re-emit after render-failure rollback"
            );
        }
    }

    mod credentials {
        use super::*;

        fn rendered(s: &str) -> Rendered {
            Rendered::literal(s)
        }

        #[test]
        fn credential_gap_both_present_is_none() {
            let user = rendered("alice");
            let pass = rendered("s3cret");
            // `None` lets `setup_mqtt` call `set_credentials` verbatim.
            assert_eq!(credential_gap(Some(&user), Some(&pass)), None);
        }

        #[test]
        fn credential_gap_neither_present_is_none() {
            // `None` lets `setup_mqtt` proceed without credentials.
            assert_eq!(credential_gap(None, None), None);
        }

        #[test]
        fn credential_gap_username_only_names_missing_password() {
            let user = rendered("alice");
            let gap = credential_gap(Some(&user), None).expect("lone username is a gap");
            assert_eq!(
                gap,
                "mqtt username is set but no password was given; set a password or remove the username"
            );
            assert!(!gap.contains("alice"), "error must not leak the username");
        }

        #[test]
        fn credential_gap_password_only_names_missing_username() {
            let pass = rendered("s3cret");
            let gap = credential_gap(None, Some(&pass)).expect("lone password is a gap");
            assert_eq!(
                gap,
                "mqtt password is set but no username was given; set a username or remove the password"
            );
            assert!(!gap.contains("s3cret"), "error must not leak the password");
        }

        #[test]
        fn credential_gap_both_present_with_empty_username_is_none() {
            let user = Rendered::EMPTY;
            let pass = rendered("s3cret");
            // Empty strings count as present: `set_credentials` is taken.
            assert_eq!(credential_gap(Some(&user), Some(&pass)), None);
        }

        #[test]
        fn credential_gap_both_present_with_empty_password_is_none() {
            let user = rendered("alice");
            let pass = Rendered::EMPTY;
            // Empty strings count as present: `set_credentials` is taken.
            assert_eq!(credential_gap(Some(&user), Some(&pass)), None);
        }

        #[test]
        fn credential_gap_both_present_with_both_empty_is_none() {
            // Empty strings count as present: `set_credentials` is taken.
            assert_eq!(
                credential_gap(Some(&Rendered::EMPTY), Some(&Rendered::EMPTY)),
                None
            );
        }

        #[test]
        fn credential_gap_lone_empty_username_is_still_a_gap() {
            assert!(credential_gap(Some(&Rendered::EMPTY), None).is_some());
        }

        #[test]
        fn credential_gap_lone_empty_password_is_still_a_gap() {
            assert!(credential_gap(None, Some(&Rendered::EMPTY)).is_some());
        }
    }
}
