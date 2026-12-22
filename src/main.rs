mod active;
mod config;
mod dbus;
mod emit;
mod image;
mod path;
mod render;
mod secrets;
mod template;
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
/// loop). Bounded and best-effort: dispatch failures arrive sparsely, so
/// a full channel means something is already wrong; the send then warns
/// and drops.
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

/// Helper struct for [`handle_mqtt_payload`].
///
/// Bundles the shared dependencies (D-Bus connection, HTTP client, template
/// environment, the selected topic rule with its event store) with the
/// per-message data (topic, payload) needed to handle a single MQTT publish.
struct NotificationContext<'a> {
    bus: &'a Arc<Connection>,
    /// The actual topic on which the message was published.
    /// In contrast, `runtime.finalized.rule.pattern` could be a broad match pattern
    /// such as `frigate/#`.
    topic: &'a str,
    payload: &'a [u8],
    http: &'a Client,
    runtime: &'a mut TopicRuntime,
    /// Position of the selected rule in the config-order `TopicRuntime`s
    /// slice; the namespace for [`ActiveEvents`] payload records and the
    /// `First` retention scan.
    rule_idx: RuleIndex,
    env: &'a MessageEnvironment,
    active_events: &'a Arc<ActiveEvents>,
    /// Bounded rollback channel back to the event-loop task, which owns
    /// the task-local lock-free per-rule event stores. The spawned dispatch
    /// task cannot touch those directly, so dispatch failures hand the
    /// resolved event key back through this channel.
    rollback_tx: &'a tokio::sync::mpsc::Sender<RollbackRequest>,
    /// Caps concurrent dispatch tasks (see MAX_CONCURRENT_DISPATCHES).
    dispatch_sem: &'a Arc<tokio::sync::Semaphore>,
    /// Config-level host allow-list for image fetches (empty = no
    /// restriction). Action URLs are checked against the same list at click
    /// time, inside the D-Bus listener.
    allowlist: &'a Arc<AllowedHosts>,
}

/// Output of the pure decision phase: everything needed to dispatch a
/// notification, minus the I/O (image fetch + D-Bus call).
struct PreparedNotification {
    /// Fully rendered spec. `image_data` is always `None` here — the I/O task
    /// fills it in after fetching.
    pub spec: RenderedNotification,
    /// Rendered image URL to fetch (if the topic rule has one).
    pub image_url: Option<Rendered>,
    /// Raw (unrendered) actions keyed by D-Bus action key (`action_{i}`).
    /// Rendered and validated at click time.
    pub actions: HashMap<String, Action>,
    /// Resolved event key, filled in by the caller after key resolution.
    pub event_key: Option<EventKey>,
    /// Resolved event key for dedup-state rollback. On dispatch failure
    /// the spawned task sends this over the rollback channel so the
    /// event-loop task can apply [`EventStore::forget`].
    pub rollback: Option<EventKey>,
    pub retain: RetainStrategy,
}

/// Best-effort dedup-state rollback request: the event-loop task drains
/// these and applies [`EventStore::forget`]. `latest_payloads` is not
/// rolled back — an observed-but-not-dispatched payload still counts as an
/// observation, and the next observation refreshes it. Acceptable under
/// QoS 0.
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
/// Out-of-range indices (only reachable via direct
/// construction, e.g. in tests) warn and drop rather than panic, preserving
/// the best-effort property of the rollback channel. Called on every
/// event-loop iteration; a rollback therefore applies on the next MQTT
/// event — prompt application would require restructuring the poll loop
/// with `tokio::select!`, not worth it under QoS 0.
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
/// for [`ActiveEvents`] as long as `topic_runtimes` is never reordered or
/// resized after startup (it is not: it is built once from config order).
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

/// Bounded, escaped preview of raw MQTT payload bytes for log messages.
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

/// Caller-side input handling for a single, already-selected rule: parse,
/// object check, deny-list check, event-key resolution, dedup, and the
/// observation record for click-time rendering.
///
/// Returns:
/// - `Ok(None)` when the message should be silently skipped (non-object JSON,
///   matched by the deny-list, or suppressed by the event store).
/// - `Ok(Some((payload, resolved_key)))` to proceed to rendering.
/// - `Err` for malformed JSON.
fn handle_payload_input(
    runtime: &mut TopicRuntime,
    rule_idx: RuleIndex,
    active_events: &ActiveEvents,
    topic: &str,
    payload: &[u8],
) -> Result<Option<(serde_json::Value, Option<EventKey>)>> {
    let TopicRuntime { finalized, store } = runtime;
    let rule = &finalized.rule;

    // Parse and validate JSON payload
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
    // popup policy only, not retention. Skipped for rules without actions:
    // nothing can ever read the recorded payload.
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

/// Render templates for an already-validated JSON object and build the
/// D-Bus spec plus the raw action map. Input handling (parsing, object
/// check, dedup, key resolution) happens in [`handle_payload_input`].
fn render_notification(
    rule: &Topic,
    icon: Option<&Rendered>,
    env: &MessageEnvironment,
    payload: &serde_json::Value,
) -> Result<PreparedNotification> {
    // Build minijinja context (single parse, no double-decode)
    let template_ctx = minijinja::Value::from(minijinja::value::Serde(payload));

    // Render templates; action payloads stay raw for click time
    let rendered = rule.render(env, &template_ctx)?;
    tracing::debug!(rendered = ?rendered, "rendered topic");

    // Build D-Bus flat action array + raw action map simultaneously
    let mut dbus_actions: Vec<String> = Vec::with_capacity(rendered.actions.len() * 2);
    let mut actions: HashMap<String, Action> = HashMap::with_capacity(rendered.actions.len());

    for (i, ra) in rendered.actions.iter().enumerate() {
        let key = format!("action_{i}");
        dbus_actions.extend([key.clone(), ra.label.as_str().to_string()]);
        actions.insert(key, ra.action.clone());
    }

    // Build the spec (image_data filled later by I/O task)
    let spec = RenderedNotification {
        app_name: rendered.app_name,
        title: rendered.title,
        body: rendered.body,
        icon: icon.cloned(),
        image_data: None,
        actions: dbus_actions,
    };

    Ok(PreparedNotification {
        spec,
        image_url: rendered.image,
        actions,
        // event_key/rollback are resolved by the caller (handle_payload_input).
        event_key: None,
        rollback: None,
        retain: rule.retain_strategy(),
    })
}

/// Render templates for an already-committed payload. If rendering fails
/// after [`handle_payload_input`] committed the dedup state, request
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
        // (rules without a resolved key never committed).
        request_rollback(rollback_tx, rule_idx, resolved_key);
    })
}

/// MQTT Message Handling
async fn handle_mqtt_payload(ctx: NotificationContext<'_>) -> Result<()> {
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

    let Some((json_value, resolved_key)) = handle_payload_input(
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

    // fetch image + dispatch D-Bus notification
    let bus = Arc::clone(ctx.bus);
    let http = (*ctx.http).clone();
    let active = Arc::clone(ctx.active_events);
    let rollback_tx = ctx.rollback_tx.clone();
    let rule_idx = ctx.rule_idx;
    let allowlist = Arc::clone(ctx.allowlist);
    tokio::spawn(async move {
        // Held for the lifetime of the task; released when it completes.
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
            fetch_image_as_dbus_hint(&http, url.as_str(), &allowlist)
                .await
                .inspect_err(|e| warn!(error = ?e, "image fetch failed"))
                .ok()
        } else {
            None
        };

        // fixme(rename): Is `RenderedNotification` <=> dbus notification payload?
        let mut spec = prepared.spec;
        spec.image_data = image_data;

        let Ok(id) = dispatch_notification(&proxy, spec).await.inspect_err(|e| {
            error!(error = %e, "notification dispatch failed");
            request_rollback(&rollback_tx, rule_idx, prepared.rollback.as_ref());
        }) else {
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

/// Whether the resolved TLS config includes client credentials (mTLS).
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

/// Read TLS files from disk and construct a rumqttc `Transport`.
/// Returns `Ok(Transport::Tcp)` if no TLS config is present.
fn build_tls_transport(tls: &Option<ResolvedTls>) -> Result<rumqttc::Transport> {
    let Some(tls) = tls else {
        return Ok(rumqttc::Transport::Tcp);
    };

    let ca_bytes = crate::secrets::read_bytes_bounded(&tls.ca_cert).map_err(|e| {
        anyhow::anyhow!(
            "failed to read CA certificate file {}: {e}",
            tls.ca_cert.display()
        )
    })?;

    #[cfg(feature = "rustls")]
    {
        let client_auth = match &tls.client_auth {
            Some((cert, key)) => {
                let cert_pem = crate::secrets::read_bytes_bounded(cert).map_err(|e| {
                    anyhow::anyhow!(
                        "failed to read client certificate file {}: {e}",
                        cert.display()
                    )
                })?;
                let key_pem = crate::secrets::read_bytes_bounded(key).map_err(|e| {
                    anyhow::anyhow!("failed to read client key file {}: {e}", key.display())
                })?;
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
                let der = crate::secrets::read_bytes_bounded(path).map_err(|e| {
                    anyhow::anyhow!(
                        "failed to read PKCS12 identity file {}: {e}",
                        path.display()
                    )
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

/// Connect to the MQTT broker and subscribe to all configured topics.
///
/// Subscribes with QoS 0 (AtMostOnce): messages published during a disconnect
/// are lost. This is deliberate — for a notification bridge, stale
/// notifications are worse than no notification at all.
async fn setup_mqtt(
    mqtt: &ResolvedMqtt,
    patterns: impl IntoIterator<Item = &'_ str>,
) -> Result<(AsyncClient, EventLoop)> {
    let patterns: Vec<&str> = patterns.into_iter().collect();
    let client_id = format!("mqtt2dbus-{}", std::process::id());
    let mut mqtt_opts = MqttOptions::new(client_id, mqtt.host.as_str(), mqtt.port.as_u16());
    mqtt_opts.set_keep_alive(Duration::from_secs(60));
    // Cap packet size explicitly instead of relying on rumqttc's
    // implementation-defined default: oversized incoming packets are rejected
    // before they can be buffered (see MAX_MQTT_PACKET_SIZE).
    mqtt_opts.set_max_packet_size(MAX_MQTT_PACKET_SIZE, MAX_MQTT_PACKET_SIZE);

    if let (Some(user), Some(pass)) = (&mqtt.username, &mqtt.password) {
        mqtt_opts.set_credentials(user.as_str(), pass.as_str());
    }

    let transport = build_tls_transport(&mqtt.tls)?;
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

    // Connect and subscribe
    event_loop
        .poll()
        .await
        .context("MQTT initial poll failed")?;

    info!("MQTT connection handshake initialized successfully.");

    Ok((client, event_loop))
}

#[tokio::main]
async fn main() -> Result<()> {
    // Subscriber-layer log rate limiter. The throttle is a tracing filter
    // (not a layer), attached to the fmt layer so suppressed events never
    // reach the formatter. High-cardinality fields (raw MQTT topic,
    // payload-resolved event keys, payload-derived error chains, and the
    // payload-rendered topic snapshot) are excluded from signatures so a
    // hostile publisher cannot mint unbounded signature churn; the
    // signature space is otherwise a small fixed set (level x message
    // template x target x stable fields), capped by LRU eviction.
    //
    // The explicit LevelFilter::INFO preserves the default max level of
    // tracing_subscriber::fmt::init(), which a bare Registry does not impose.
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
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_filter(tracing_subscriber::filter::LevelFilter::INFO)
                .with_filter(rate_limit),
        )
        .init();

    let cli = Cli::parse();
    let config_paths = resolve_config_paths(&cli, std::env::var("MQTT2DBUS_CONFIG").ok());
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
    cli.apply_overrides(&mut config.mqtt)?;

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

    // Effective URL host allow-list for image fetches (and, at click time,
    // action URLs). Absent or empty means no restriction.
    let allowlist = Arc::new(allowed_hosts.unwrap_or_default());
    if allowlist.is_empty() {
        warn!(
            "no allowed_hosts configured: image fetches and action URLs may target any host, including localhost and cloud metadata endpoints"
        );
    }

    if topics.is_empty() {
        anyhow::bail!("config contains no topic rules; add at least one [[topics]] entry");
    }

    // Per-message environment: `env()` only (no `read()` — the MQTT payload
    // is part of the template context here).
    let mut env = build_message_environment();
    let settings_value = Value::from(minijinja::value::Serde(settings.clone()));
    env.add_global("settings", settings_value.clone());

    // Connect to the D-Bus session bus
    info!("Connecting to D-Bus session bus...");
    let bus = Arc::new(
        Connection::session()
            .await
            .context("Failed to connect to D-Bus session bus")?,
    );

    // Build one runtime per finalized topic, in config order.
    let mut topic_runtimes: Vec<TopicRuntime> = topics
        .into_iter()
        .map(|finalized| TopicRuntime {
            finalized,
            store: EventStore::default(),
        })
        .collect();

    // Set up MQTT
    let (client, mut event_loop) = setup_mqtt(
        &mqtt,
        topic_runtimes
            .iter()
            .map(|rt| rt.finalized.rule.pattern.as_str()),
    )
    .await?;

    // Create an HTTP client for fetching images
    let http = Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()?;

    let active = Arc::new(ActiveEvents::default());
    let active_for_event_loop = Arc::clone(&active);
    let dispatch_sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DISPATCHES));

    // Clone client to be able to resubscribe on reconnect.
    let mqtt_client = client.clone();

    // Clone bus for the event loop (original is used by D-Bus signal listeners)
    let bus_for_event_loop = bus.clone();
    // Clone allow-list for the click-time listener (the event-loop task
    // takes the original).
    let allowlist_for_click = Arc::clone(&allowlist);

    // Spawn the MQTT event loop in a background task
    tokio::spawn(async move {
        let active = active_for_event_loop;

        // Dedup state is confined to this task: payloads are processed
        // sequentially here, so no Arc/Mutex is needed. State is lost on
        // restart; persistence is future work. Each topic rule carries its
        // own event store, keeping event keys scoped per rule.
        //
        // Rollback channel: spawned dispatch tasks report failed dispatches
        // here (they cannot touch the task-local stores directly); drained
        // non-blocking on every iteration, so a rollback applies on the
        // next MQTT event.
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
                            // QoS 0 (AtMostOnce): deliberate — stale notifications
                            // are worse than no notification after a reconnect.
                            match mqtt_client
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

                    // First matching rule in config order handles the
                    // message; when none matches there is nothing to render,
                    // so skip it entirely.
                    let Some((rule_idx, runtime)) =
                        select_rule(&mut topic_runtimes, &publish.topic)
                    else {
                        // To receive a message, it must have been published on a topic that we
                        // have subscribed to - one of the topic_runtimes' topics.
                        // Why are we receiving a message for a topic we're not subscribed to?!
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
                        allowlist: &allowlist,
                    };

                    if let Err(e) = handle_mqtt_payload(ctx).await {
                        error!(error = ?e, "mqtt payload error");
                    }
                }
                Err(e) => {
                    error!(error = %e, "MQTT error");
                    drain_rollbacks(&mut rollback_rx, &mut topic_runtimes);
                    // Auto-reconnect relies on poll() retrying on the next
                    // iteration; it re-establishes the connection itself.
                    // Re-subscription is manual (clean_session = true drops
                    // subscriptions), and messages published during the
                    // disconnect window are lost — QoS 0 is deliberate, see
                    // the subscribe() comments above.
                    needs_resubscribe = true;
                    // Wait a few seconds before retrying to avoid flooding the logs with errors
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
    // a third clone serves the click-time publish path (the other two
    // drive the event loop and reconnect resubscribes).
    {
        let bus = bus.clone();
        let active = Arc::clone(&active);
        let mqtt_for_click: AsyncClient = client.clone();
        tokio::spawn(async move {
            match action_invoked_listener(
                bus,
                active,
                click_env,
                (*allowlist_for_click).clone(),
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

    // Keep the process alive
    info!("Bridge is running. Press Ctrl+C to stop.");
    tokio::signal::ctrl_c().await?;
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
            let result =
                handle_payload_input(&mut rt, RuleIndex::from(0), &active, "cam/1", b"[1,2,3]");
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
            let result =
                handle_payload_input(&mut rt, RuleIndex::from(0), &active, "t", b"not json");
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
                handle_payload_input(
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
                handle_payload_input(&mut rt, RuleIndex::from(0), &active, "t", &to_bytes(&other))
                    .unwrap()
                    .is_some(),
                "non-matching message with the same key should proceed"
            );

            // Repeating the non-matching payload is now dedup-suppressed.
            assert!(
                handle_payload_input(&mut rt, RuleIndex::from(0), &active, "t", &to_bytes(&other))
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
                handle_payload_input(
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
                handle_payload_input(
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
                handle_payload_input(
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
                handle_payload_input(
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
                handle_payload_input(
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
                    handle_payload_input(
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
                handle_payload_input(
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
                handle_payload_input(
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

            // decide → commit → record sequence: the key resolves and the
            // observation lands in the registry.
            let (_, resolved_key) = handle_payload_input(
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
            let first = handle_payload_input(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "frigate/events",
                &payload,
            );
            assert!(first.unwrap().is_some());

            // Identical repeat is suppressed before rendering.
            let repeat = handle_payload_input(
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
                handle_payload_input(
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
                handle_payload_input(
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
            let first = handle_payload_input(rt, idx_a, &active, "cam/a", &payload);
            assert!(first.unwrap().is_some());

            // Repeat under rule A is suppressed by rule A's store.
            let (idx_a, rt) = select_rule(&mut runtimes, "cam/a").expect("cam/a matches");
            let repeat_a = handle_payload_input(rt, idx_a, &active, "cam/a", &payload);
            assert!(repeat_a.unwrap().is_none());

            // Same key value under rule B emits: rule B's store has not seen it.
            let (idx_b, rt) = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
            let first_b = handle_payload_input(rt, idx_b, &active, "cam/b", &payload);
            assert!(first_b.unwrap().is_some());

            // Repeat under rule B is suppressed by rule B's store.
            let (idx_b, rt) = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
            let repeat_b = handle_payload_input(rt, idx_b, &active, "cam/b", &payload);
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
                handle_payload_input(rt, idx_a, &active, "cam/a", &payload)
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
            assert_eq!(prepared.spec.title.as_str(), "front");
            assert_eq!(prepared.spec.body.as_str(), "detected 3");
            assert!(prepared.image_url.is_none());
        }

        #[test]
        fn icon_is_passed_through_verbatim() {
            // The spec icon comes from the runtime's load-time-resolved icon,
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
                prepared.spec.icon.as_ref().map(Rendered::as_str),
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
                prepared.spec.actions,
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
                handle_payload_input(rt, idx_a, &active, "cam/a", &payload)
                    .unwrap()
                    .is_some()
            );
            let (idx_b, rt) = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
            assert!(
                handle_payload_input(rt, idx_b, &active, "cam/b", &payload)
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
                handle_payload_input(rt, idx_a, &active, "cam/a", &payload)
                    .unwrap()
                    .is_some(),
                "cam/a should re-emit after rollback"
            );
            let (idx_b, rt) = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
            assert!(
                handle_payload_input(rt, idx_b, &active, "cam/b", &payload)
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
                handle_payload_input(&mut rt, RuleIndex::from(0), &active, "cam/a", &payload)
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
                handle_payload_input(&mut rt, RuleIndex::from(0), &active, "cam/a", &payload)
                    .unwrap()
                    .is_some(),
                "key should re-emit after render-failure rollback"
            );
        }
    }
}
