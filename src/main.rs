mod config;
mod dbus;
mod emit;
mod image;
mod path;
mod render;

use clap::Parser;
use config::Cli;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use minijinja::{Environment, Value};
use reqwest::Client;
use reqwest::redirect::Policy;
use rumqttc::{AsyncClient, Event, EventLoop, MqttOptions, Packet, QoS};
use tracing::{debug, error, info, warn};
use zbus::Connection;

use crate::{
    config::{
        Config, ResolvedMqtt, ResolvedTls, Topic, load_config_files, resolve_config_paths,
        topic_matches, validate_tls,
    },
    dbus::{
        NotificationSpec, NotificationsProxy, action_invoked_listener, dispatch_notification,
        notification_closed_listener,
    },
    emit::{EmitDecision, EventStore},
    image::fetch_image_as_dbus_hint,
    path::key_at,
    render::ExecutableAction,
};

/// Maximum MQTT packet size in bytes (1 MB), applied to both incoming and
/// outgoing packets. Notification payloads are small JSON documents; anything
/// larger is rejected by rumqttc *before* it is buffered, bounding memory use
/// against a malicious or buggy publisher.
const MAX_MQTT_PACKET_SIZE: usize = 1024 * 1024;

/// A configured topic rule paired with its own runtime event store, built
/// once at startup from the loaded config (in `topics` order). The pairing
/// makes each rule's event store explicit instead of relying on index
/// alignment between parallel arrays.
struct TopicRuntime {
    rule: Topic,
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
    /// In contrast, `runtime.rule.pattern` could be a broad match pattern
    /// such as `frigate/#`.
    topic: &'a str,
    payload: &'a [u8],
    http: &'a Client,
    runtime: &'a mut TopicRuntime,
    env: &'a Environment<'a>,
    action_data_map: &'a Arc<Mutex<HashMap<u32, HashMap<String, ExecutableAction>>>>,
}

/// Output of the pure decision phase: everything needed to dispatch a
/// notification, minus the I/O (image fetch + D-Bus call).
struct PreparedNotification {
    /// Fully rendered spec. `image_data` is always `None` here — the I/O task
    /// fills it in after fetching.
    pub spec: NotificationSpec,
    /// Rendered image URL to fetch (if the topic rule has one).
    pub image_url: Option<String>,
    /// Action key → executable mapping for the ActionInvoked handler.
    pub actions_map: HashMap<String, ExecutableAction>,
}

/// Select the rule that handles a message on the given topic. The first
/// matching rule in config order wins.
fn select_rule<'a>(runtimes: &'a mut [TopicRuntime], topic: &str) -> Option<&'a mut TopicRuntime> {
    runtimes
        .iter_mut()
        .find(|rt| topic_matches(&rt.rule.pattern, topic))
}

/// Validate JSON → dedup → render templates → build action structures for a
/// single, already-selected rule.
///
/// Returns:
/// - `Ok(None)` when the message should be silently skipped (non-object JSON,
///   or suppressed by the event store).
/// - `Err` for hard failures (malformed JSON, template rendering errors).
fn render_notification(
    runtime: &mut TopicRuntime,
    env: &Environment<'_>,
    topic: &str,
    payload: &[u8],
) -> Result<Option<PreparedNotification>> {
    let TopicRuntime {
        rule: topic_rule,
        store,
    } = runtime;

    // Parse and validate JSON payload
    let json_value: serde_json::Value = serde_json::from_slice(payload).with_context(|| {
        let preview: String = std::str::from_utf8(payload)
            .unwrap_or("<invalid utf-8>")
            .chars()
            .take(256)
            .collect();
        format!(
            "failed to parse JSON on topic {}. json (truncated): {}",
            topic, preview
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
            "Skipping non-object JSON payload on topic '{topic}' (got {kind}); expected a JSON object for template context"
        );
        return Ok(None);
    }

    // Dedup check: runs on the single event-loop task before any spawn,
    // so check-then-act on the store is race-free. A suppressed message skips
    // rendering, image fetch, and D-Bus dispatch entirely.
    if let Some(event_key) = &topic_rule.event_key {
        let resolved_key = key_at(&json_value, event_key);
        let decision = store.decide(
            resolved_key.as_deref(),
            &topic_rule.renotify_on,
            topic_rule.retain_strategy(),
            &json_value,
        );
        // Commit at decision time; not gated on dispatch success.
        store.commit(&decision, &topic_rule.renotify_on, &json_value);
        if let EmitDecision::Suppress { reason, .. } = &decision {
            debug!(
                "suppressed duplicate notification on topic '{topic}' \
                 (event key path {event_key:?}): {reason:?}"
            );
            return Ok(None);
        }
    }

    // Build minijinja context (single parse, no double-decode)
    let template_ctx = minijinja::Value::from(minijinja::value::Serde(json_value));

    // Render templates and validate actions
    let rendered = topic_rule.render(env, &template_ctx)?;
    tracing::debug!("rendered topic: {:#?}", rendered);

    // Build D-Bus flat action array + action data map simultaneously
    let mut dbus_actions: Vec<String> = Vec::with_capacity(rendered.actions.len() * 2);
    let mut actions_map: HashMap<String, ExecutableAction> =
        HashMap::with_capacity(rendered.actions.len());

    for (i, ra) in rendered.actions.iter().enumerate() {
        let key = format!("action_{i}");
        dbus_actions.extend([key.clone(), ra.label.clone()]);
        actions_map.insert(key, ra.executable.clone());
    }

    // Build the spec (image_data filled later by I/O task)
    let spec = NotificationSpec {
        app_name: rendered.app_name,
        title: rendered.title,
        body: rendered.body,
        icon: rendered.icon,
        image_data: None,
        actions: dbus_actions,
    };

    Ok(Some(PreparedNotification {
        spec,
        image_url: rendered.image,
        actions_map,
    }))
}

/// MQTT Message Handling
async fn handle_mqtt_payload(ctx: NotificationContext<'_>) -> Result<()> {
    let Some(prepared) = render_notification(ctx.runtime, ctx.env, ctx.topic, ctx.payload)? else {
        return Ok(());
    };

    // fetch image + dispatch D-Bus notification
    let bus = Arc::clone(ctx.bus);
    let http = (*ctx.http).clone();
    let action_data_map = Arc::clone(ctx.action_data_map);
    tokio::spawn(async move {
        let Ok(proxy) = NotificationsProxy::new(&bus).await else {
            error!("failed to create D-Bus proxy");
            return;
        };

        let image_data = if let Some(url) = &prepared.image_url {
            fetch_image_as_dbus_hint(&http, url)
                .await
                .inspect_err(|e| warn!("image fetch failed: {e:#}"))
                .ok()
        } else {
            None
        };

        // fixme(rename): Is `NotificationSpec` <=> dbus notification payload?
        let mut spec = prepared.spec;
        spec.image_data = image_data;

        let Ok(id) = dispatch_notification(&proxy, spec)
            .await
            .inspect_err(|e| error!("notification dispatch failed: {e}"))
        else {
            return;
        };
        info!("dbus notification sent, id={id}");
        action_data_map
            .lock()
            .map(|mut guard| guard.insert(id, prepared.actions_map))
            .inspect_err(|e| {
                warn!(
                    "action data map is poisoned; dropping action registration for notification id={id}: {e}"
                );
            })
            .ok();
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

    let ca_bytes = std::fs::read(&tls.ca_cert).with_context(|| {
        format!(
            "failed to read CA certificate file: {}",
            tls.ca_cert.display()
        )
    })?;

    #[cfg(feature = "rustls")]
    {
        let client_auth = match &tls.client_auth {
            Some((cert, key)) => {
                let cert_pem = std::fs::read(cert).with_context(|| {
                    format!("failed to read client certificate file: {}", cert.display())
                })?;
                let key_pem = std::fs::read(key).with_context(|| {
                    format!("failed to read client key file: {}", key.display())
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
                let der = std::fs::read(path).with_context(|| {
                    format!("failed to read PKCS12 identity file: {}", path.display())
                })?;
                Some((der, password.clone()))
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
    let mut mqtt_opts = MqttOptions::new(client_id, mqtt.host.clone(), mqtt.port);
    mqtt_opts.set_keep_alive(Duration::from_secs(60));
    // Cap packet size explicitly instead of relying on rumqttc's
    // implementation-defined default: oversized incoming packets are rejected
    // before they can be buffered (see MAX_MQTT_PACKET_SIZE).
    mqtt_opts.set_max_packet_size(MAX_MQTT_PACKET_SIZE, MAX_MQTT_PACKET_SIZE);

    if let (Some(user), Some(pass)) = (&mqtt.username, &mqtt.password) {
        mqtt_opts.set_credentials(user.clone(), pass.clone());
    }

    let transport = build_tls_transport(&mqtt.tls)?;
    if matches!(transport, rumqttc::Transport::Tls(_)) {
        mqtt_opts.set_transport(transport);
    }

    let (client, mut event_loop) = AsyncClient::new(mqtt_opts, 1024);

    for pattern in &patterns {
        client.subscribe(*pattern, QoS::AtMostOnce).await?;
        info!("Subscribed to: {}", pattern);
    }

    let transport_str = if mqtt.tls.is_some() { "TLS" } else { "TCP" };
    info!(
        "Connecting to MQTT at {}:{} ({}) targeting '{}'...",
        mqtt.host,
        mqtt.port,
        transport_str,
        patterns.join(",")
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
    tracing_subscriber::fmt::init();

    let cli = Cli::parse();
    let config_paths = resolve_config_paths(&cli, std::env::var("MQTT2DBUS_CONFIG").ok());
    info!(
        "Loading config from {} file(s): {}",
        config_paths.len(),
        config_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );

    let mut env = Environment::new();

    // Register `env()` as a render-time function. Templates can call
    // {{ env('VAR_NAME') }} to read any environment variable directly.
    // Returns undefined (renders as empty string) if the var is not set,
    // so `{{ env('VAR') | default('fallback') }}` works naturally.
    env.add_function("env", |name: String| -> Value {
        std::env::var(&name)
            .map(Value::from)
            .unwrap_or(Value::UNDEFINED)
    });

    // Register `read()` as a render-time function. Templates can call
    // {{ read('/path/to/file') }} to read a file's contents (e.g. secrets files).
    // Returns undefined (renders as empty string) if the file cannot be read.
    //
    // Note: this function is available in ALL rendering contexts — both
    // config-load-time (settings, credentials) and per-message (title, body,
    // image, actions). In per-message templates the MQTT payload is spread into
    // the context, so a user could write e.g. `read('/base/' + after.camera)`
    // which makes the path payload-influenced. This is accepted by design:
    // the project's trust model is "trust your broker". The intended pattern
    // is static literal paths.
    env.add_function("read", |path: String| -> Value {
        std::fs::read_to_string(&path)
            .map(|s| Value::from(s.trim_end_matches('\n')))
            .unwrap_or(Value::UNDEFINED)
    });

    let mut config = load_config_files(&config_paths, &env)?;
    cli.apply_overrides(&mut config.mqtt)?;

    // Structural TLS validation must run post-merge: fields may be split
    // across multiple config files (e.g. cert in file 1, key in file 2).
    if let Some(ref tls) = config.mqtt.tls {
        validate_tls(tls)?;
    }

    let port_was_unspecified = config.mqtt.port.is_none();
    let tls_active = config.mqtt.tls.is_some();
    let mqtt = config.mqtt.resolve()?;

    if mqtt.host.trim().is_empty() {
        anyhow::bail!("mqtt host must not be empty");
    }

    if tls_active && port_was_unspecified {
        info!("port not set in config and TLS enabled; using default 8883");
    }

    let pass_display = mqtt
        .password
        .as_ref()
        .map(|_| "**********")
        .unwrap_or("(none)");
    info!(
        "mqtt config: host={}, port={}, username={:?}, password={}",
        mqtt.host, mqtt.port, mqtt.username, pass_display
    );
    if let Some(tls) = &mqtt.tls {
        let client_auth_desc = if tls_has_client_auth(tls) {
            "configured (mTLS)"
        } else {
            "not configured (one-way TLS)"
        };
        info!(
            "TLS enabled: ca_cert={}, client_auth={}",
            tls.ca_cert.display(),
            client_auth_desc
        );
    }

    let Config {
        topics, settings, ..
    } = config;

    if topics.is_empty() {
        anyhow::bail!("config contains no topic rules; add at least one [[topics]] entry");
    }

    env.add_global("settings", Value::from(minijinja::value::Serde(settings)));

    // Connect to the D-Bus session bus
    info!("Connecting to D-Bus session bus...");
    let bus = Arc::new(
        Connection::session()
            .await
            .context("Failed to connect to D-Bus session bus")?,
    );

    // Pair each topic rule with its own event store, in config order.
    let mut topic_runtimes: Vec<TopicRuntime> = topics
        .into_iter()
        .map(|rule| TopicRuntime {
            rule,
            store: EventStore::default(),
        })
        .collect();

    // Set up MQTT
    let (client, mut event_loop) = setup_mqtt(
        &mqtt,
        topic_runtimes.iter().map(|rt| rt.rule.pattern.as_str()),
    )
    .await?;

    // Create an HTTP client for fetching images
    let http = Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()?;

    let action_data_map = Arc::new(Mutex::new(
        HashMap::<u32, HashMap<String, ExecutableAction>>::new(),
    ));
    let action_data_map_clone = action_data_map.clone();

    // Clone client to be able to resubscribe on reconnect.
    let mqtt_client = client.clone();

    // Clone bus for the event loop (original is used by D-Bus signal listeners)
    let bus_for_event_loop = bus.clone();

    // Spawn the MQTT event loop in a background task
    tokio::spawn(async move {
        let action_data_map = action_data_map_clone;

        // Dedup state is confined to this task: payloads are processed
        // sequentially here, so no Arc/Mutex is needed. State is lost on
        // restart; persistence is future work. Each topic rule carries its
        // own event store, keeping event keys scoped per rule.
        let mut needs_resubscribe = false;
        loop {
            match event_loop.poll().await {
                Ok(event) => {
                    // Resubscribe after reconnect.
                    // Default MqttOptions::clean_session = true
                    // which drops subscriptions on reconnect
                    if needs_resubscribe {
                        let mut all_ok = true;
                        for rt in &topic_runtimes {
                            // QoS 0 (AtMostOnce): deliberate — stale notifications
                            // are worse than no notification after a reconnect.
                            match mqtt_client
                                .subscribe(&rt.rule.pattern, QoS::AtMostOnce)
                                .await
                            {
                                Err(e) => {
                                    error!(
                                        "Failed to re-subscribe to topic {}: {e}",
                                        rt.rule.pattern
                                    );
                                    all_ok = false;
                                }
                                Ok(_) => {
                                    info!("Re-subscribed to {}", rt.rule.pattern)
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
                    let Some(runtime) = select_rule(&mut topic_runtimes, &publish.topic) else {
                        // To receive a message, it must have been published on a topic that we
                        // have subscribed to - one of the topic_runtimes' topics.
                        // Why are we receiving a message for a topic we're not subscribed to?!
                        warn!("No rule matched topic: {}", publish.topic);
                        continue;
                    };

                    let ctx = NotificationContext {
                        bus: &bus_for_event_loop,
                        topic: &publish.topic,
                        payload: &publish.payload,
                        http: &http,
                        runtime,
                        env: &env,
                        action_data_map: &action_data_map,
                    };

                    if let Err(e) = handle_mqtt_payload(ctx).await {
                        error!("mqtt payload error: {:?}", e);
                    }
                }
                Err(e) => {
                    error!("MQTT error: {e}");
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

    // Spawn D-Bus signal listener tasks
    {
        let bus = bus.clone();
        let action_data_map = action_data_map.clone();
        tokio::spawn(async move {
            match action_invoked_listener(bus, action_data_map).await {
                Ok(()) => info!("action_invoked_listener exited (stream ended)"),
                Err(e) => error!("action_invoked_listener exited: {e:#}"),
            }
        });
    }
    tokio::spawn(async move {
        match notification_closed_listener(bus, action_data_map).await {
            Ok(()) => info!("notification_closed_listener exited (stream ended)"),
            Err(e) => error!("notification_closed_listener exited: {e:#}"),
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
    use minijinja::Environment;

    fn test_env() -> Environment<'static> {
        let mut env = Environment::new();
        env.add_global(
            "settings",
            minijinja::Value::from_pairs([("host", "10.0.0.1")]),
        );
        env
    }

    fn runtime(rule: Topic) -> TopicRuntime {
        TopicRuntime {
            rule,
            store: EventStore::default(),
        }
    }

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
        };
        let mut runtimes: Vec<TopicRuntime> = vec![
            runtime(make_topic("cam/#")),
            runtime(make_topic("cam/1")),
            runtime(make_topic("other/#")),
        ];
        // Both "cam/#" and "cam/1" match "cam/1"; the first in config order
        // wins.
        let selected = select_rule(&mut runtimes, "cam/1").expect("should match");
        assert_eq!(selected.rule.pattern, "cam/#");
    }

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
        });
        let result = render_notification(&mut rt, &test_env(), "cam/1", b"[1,2,3]");
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn valid_payload_produces_prepared() {
        let mut rt = runtime(Topic {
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
        });
        let result = render_notification(
            &mut rt,
            &test_env(),
            "cam/1",
            br#"{"name":"front","count":3}"#,
        )
        .unwrap()
        .expect("should be Some");
        assert_eq!(result.spec.title, "front");
        assert_eq!(result.spec.body, "detected 3");
        assert!(result.image_url.is_none());
    }

    #[test]
    fn actions_are_mapped_correctly() {
        let mut rt = runtime(Topic {
            pattern: "t".into(),
            title: "T".into(),
            body: "B".into(),
            image: None,
            actions: vec![config::LabeledAction {
                label: "Open".into(),
                config: config::Action::Url(config::UrlAction {
                    url: "https://example.com/{{ id }}".into(),
                }),
            }],
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
        });
        let result = render_notification(&mut rt, &test_env(), "t", br#"{"id":"42"}"#)
            .unwrap()
            .expect("should be Some");
        assert_eq!(
            result.spec.actions,
            vec!["action_0".to_string(), "Open".to_string()]
        );
        assert!(result.actions_map.contains_key("action_0"));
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
        });
        let result = render_notification(&mut rt, &test_env(), "t", b"not json");
        assert!(result.is_err());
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
        });
        let payload = br#"{"after":{"id":"abc","camera":"Backyard","severity":"alert"}}"#;

        // First sighting emits.
        let first = render_notification(&mut rt, &test_env(), "frigate/events", payload);
        assert!(first.unwrap().is_some());

        // Identical repeat is suppressed before rendering.
        let repeat = render_notification(&mut rt, &test_env(), "frigate/events", payload);
        assert!(repeat.unwrap().is_none());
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
        };
        let mut runtimes: Vec<TopicRuntime> =
            vec![runtime(make_topic("cam/a")), runtime(make_topic("cam/b"))];
        // Same event key value under both rules; each rule's store must
        // decide independently.
        let payload = br#"{"after":{"id":"shared-id","camera":"Backyard"}}"#;

        // First sighting under rule A emits.
        let rt = select_rule(&mut runtimes, "cam/a").expect("cam/a matches");
        let first = render_notification(rt, &test_env(), "cam/a", payload);
        assert!(first.unwrap().is_some());

        // Repeat under rule A is suppressed by rule A's store.
        let rt = select_rule(&mut runtimes, "cam/a").expect("cam/a matches");
        let repeat_a = render_notification(rt, &test_env(), "cam/a", payload);
        assert!(repeat_a.unwrap().is_none());

        // Same key value under rule B emits: rule B's store has not seen it.
        let rt = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
        let first_b = render_notification(rt, &test_env(), "cam/b", payload);
        assert!(first_b.unwrap().is_some());

        // Repeat under rule B is suppressed by rule B's store.
        let rt = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
        let repeat_b = render_notification(rt, &test_env(), "cam/b", payload);
        assert!(repeat_b.unwrap().is_none());
    }
}
