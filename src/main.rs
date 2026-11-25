mod config;
mod dbus;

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
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use tracing::{debug, error, info, warn};
use url::Url;
use zbus::Connection;

use crate::{
    config::{Config, ExecutableAction, Topic, resolve_config_path, topic_matches},
    dbus::{
        ActionData, ImageData, NotificationsProxy, action_invoked_listener, dispatch_notification,
        notification_closed_listener,
    },
};

/// Maximum response body size in bytes (20 MB).
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum total pixel count (width × height) to prevent decompression bombs.
const MAX_PIXELS: u64 = 50_000_000; // ~50 MP
/// Maximum longest-side dimension (in pixels) for notification images.
/// Images larger than this are downscaled to fit, preserving aspect ratio.
const MAX_IMAGE_DIMENSION: u32 = 256;
/// Maximum MQTT packet size in bytes (1 MB), applied to both incoming and
/// outgoing packets. Notification payloads are small JSON documents; anything
/// larger is rejected by rumqttc *before* it is buffered, bounding memory use
/// against a malicious or buggy publisher.
const MAX_MQTT_PACKET_SIZE: usize = 1024 * 1024;

/// Fetches an image from a URL, converts to RGBA, and returns the data
/// in the format expected by the `image-data` D-Bus hint:
/// (width, height, rowstride, has_alpha, bits_per_sample, channels, raw_bytes)
async fn fetch_image_as_dbus_hint(http: &Client, url_str: &str) -> Result<ImageData> {
    // Validate URL scheme — only allow http/https
    let parsed_url =
        Url::parse(url_str).with_context(|| format!("invalid image URL '{url_str}'"))?;

    if !matches!(parsed_url.scheme(), "http" | "https") {
        anyhow::bail!("refusing non-http(s) image URL: {url_str}");
    }

    let mut response = http
        .get(parsed_url.as_str())
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .with_context(|| format!("failed to fetch image from {url_str}"))?;

    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("HTTP {status} fetching image from {url_str}");
    }

    // Check Content-Length header as an early rejection (best-effort)
    if let Some(len) = response.content_length()
        && len > MAX_IMAGE_BYTES
    {
        anyhow::bail!("image response too large ({len} bytes, max {MAX_IMAGE_BYTES}): {url_str}");
    }

    // Stream body with a hard cap (handles missing/lying Content-Length)
    let mut body: Vec<u8> = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() as u64 + chunk.len() as u64 > MAX_IMAGE_BYTES {
                    anyhow::bail!(
                        "image response exceeded size cap ({MAX_IMAGE_BYTES} bytes): {url_str}"
                    );
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => {
                anyhow::bail!("failed to read image body from {url_str}: {e}");
            }
        }
    }

    // Decode and convert to RGBA
    let img = image::load_from_memory(&body)
        .with_context(|| format!("failed to decode image from {url_str}"))?;

    // Guard against decompression bomb before allocating RGBA buffer
    let (w, h) = (img.width(), img.height());
    if (w as u64) * (h as u64) > MAX_PIXELS {
        anyhow::bail!("image dimensions too large ({w}x{h}, max {MAX_PIXELS} pixels): {url_str}");
    }

    // Downscale if the longest side exceeds MAX_IMAGE_DIMENSION
    let rgba: image::RgbaImage =
        if img.width() > MAX_IMAGE_DIMENSION || img.height() > MAX_IMAGE_DIMENSION {
            let scale = MAX_IMAGE_DIMENSION as f64 / img.width().max(img.height()) as f64;
            let [new_w, new_h] =
                [img.width(), img.height()].map(|d| (d as f64 * scale).round().max(1.0) as u32);
            info!(
                "Downscaling image from {}x{} to {}x{}",
                img.width(),
                img.height(),
                new_w,
                new_h
            );
            // resize() on a DynamicImage returns its default container (RgbaImage)
            image::imageops::resize(&img, new_w, new_h, image::imageops::FilterType::Lanczos3)
        } else {
            img.to_rgba8()
        };

    let (width, height) = rgba.dimensions();

    let channels: i32 = 4;
    let rowstride = (width as i32) * channels;

    Ok(ImageData {
        width: width as i32,
        height: height as i32,
        rowstride,
        has_alpha: true,
        bits_per_sample: 8,
        channels: 4,
        data: rgba.into_raw(),
    })
}

#[allow(clippy::too_many_arguments)]
async fn send_notification(
    dbus: &NotificationsProxy<'_>,
    app_name: &str,
    title: &str,
    body: &str,
    icon: &str,
    image_url: Option<&str>,
    actions: Vec<String>,
    http: &Client,
) -> Result<u32> {
    // Fetch and attach image if a URL was provided
    let image_data = if let Some(url) = image_url {
        fetch_image_as_dbus_hint(http, url)
            .await
            .inspect_err(|e| {
                warn!("image fetch failed: {e:#}");
            })
            .ok()
    } else {
        None
    };

    dispatch_notification(dbus, app_name, title, body, icon, image_data, actions).await
}

/// Helper struct for [`handle_mqtt_payload`].
///
/// Bundles the shared dependencies (D-Bus proxy, HTTP client, template
/// environment, topic rules) with the per-message data (topic, payload)
/// needed to handle a single MQTT publish.
struct NotificationContext<'a> {
    dbus: &'a NotificationsProxy<'a>,
    topic: &'a str,
    payload: &'a [u8],
    http: &'a Client,
    topics: &'a [Topic],
    env: &'a Environment<'a>,
}

/// MQTT Message Handling
async fn handle_mqtt_payload(ctx: &NotificationContext<'_>) -> Result<Option<ActionData>> {
    let NotificationContext {
        dbus,
        topic,
        payload,
        http,
        topics,
        env,
    } = ctx;

    // Find matching topic rule
    let Some(topic_rule) = topics.iter().find(|t| topic_matches(&t.pattern, topic)) else {
        // debug! (not warn!): unmatched messages are expected whenever the
        // broker delivers more traffic than the rules cover (broad
        // subscriptions, redeliveries during reconnect windows). Warning on
        // every one of them spammed the logs; the info remains available
        // under RUST_LOG=debug.
        debug!("No rule matched topic: {}", topic);
        return Ok(None);
    };

    // Build template context: spread payload fields at top level + settings.
    // First validate the payload is a JSON object — non-object payloads (arrays,
    // strings, numbers) would render to empty/garbage templates.
    let json_value: serde_json::Value = serde_json::from_slice(payload).with_context(|| {
        let preview: String = std::str::from_utf8(payload)
            .unwrap_or("<invalid utf-8>")
            .chars()
            .take(256)
            .collect();
        format!(
            "failed to parse JSON on topic {}. json (truncated): {}",
            topic_rule.pattern, preview
        )
    })?;
    if !json_value.is_object() {
        let kind = match &json_value {
            serde_json::Value::Array(_) => "array",
            serde_json::Value::String(_) => "string",
            serde_json::Value::Number(_) => "number",
            serde_json::Value::Bool(_) => "boolean",
            serde_json::Value::Null => "null",
            // Unreachable: we only reach here when !json_value.is_object()
            serde_json::Value::Object(_) => "object",
        };
        warn!(
            "Skipping non-object JSON payload on topic '{topic}' (got {kind}); expected a JSON object for template context"
        );
        return Ok(None);
    }

    // Safe: payload was already validated as a valid JSON object above.
    let ctx: minijinja::Value =
        serde_json::from_slice(payload).expect("payload already validated as valid JSON object");

    // Render templates and validate actions — single config→runtime boundary
    let rendered = topic_rule.render(env, &ctx)?;

    tracing::debug!("rendered topic: {:#?}", rendered);

    // Build D-Bus flat action array: [key, label, key, label, ...]
    // Keys are index-based (action_0, action_1, ...) to avoid collisions
    // when two actions share the same display label.
    let dbus_actions: Vec<String> = rendered
        .actions
        .iter()
        .enumerate()
        .flat_map(|(i, ra)| [format!("action_{i}"), ra.label.clone()])
        .collect();

    // Build the action data map using keys from dbus_actions (single source of truth)
    let actions_map: HashMap<String, ExecutableAction> = rendered
        .actions
        .into_iter()
        .zip(dbus_actions.iter().step_by(2))
        .map(|(ra, key)| (key.clone(), ra.executable))
        .collect();

    // Send notification (image fetch happens inside send_notification)
    let id = send_notification(
        dbus,
        &rendered.app_name,
        &rendered.title,
        &rendered.body,
        &rendered.icon,
        rendered.image.as_deref(),
        dbus_actions,
        http,
    )
    .await
    .inspect_err(|e| error!("notification dispatch failed: {e}"))?;

    info!("dbus notification sent, id={id}");

    Ok(Some(ActionData {
        id,
        actions: actions_map,
    }))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let cli = Cli::parse();
    let config_path = resolve_config_path(&cli, std::env::var("MQTT2DBUS_CONFIG").ok());
    info!("Loading config from {}", config_path.display());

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
    // the project's trust model is "trust your broker" (same as W3/W4 in the
    // code review). The intended pattern is static literal paths.
    env.add_function("read", |path: String| -> Value {
        std::fs::read_to_string(&path)
            .map(|s| Value::from(s.trim_end_matches('\n')))
            .unwrap_or(Value::UNDEFINED)
    });

    let Config {
        topics,
        settings,
        mut mqtt,
    } = Config::load(&config_path, &env)?;

    // Apply CLI overrides for MQTT settings
    if let Some(host) = cli.host {
        mqtt.broker = host;
    }
    if let Some(port) = cli.port {
        mqtt.port = port;
    }
    if let Some(username) = cli.username {
        mqtt.username = Some(username);
    }
    if let Some(password) = cli.password {
        mqtt.password = Some(password);
    }
    if let Some(path) = &cli.password_file {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read password file: {}", path.display()))?;
        mqtt.password = Some(content.trim_end_matches('\n').to_string());
    }

    if mqtt.broker.trim().is_empty() {
        anyhow::bail!("mqtt broker must not be empty");
    }

    if topics.is_empty() {
        anyhow::bail!(
            "config contains no topic rules; add at least one [topic] to the config file"
        );
    }

    env.add_global("settings", Value::from_pairs(settings.iter()));

    // Connect to the D-Bus session bus
    info!("Connecting to D-Bus session bus...");
    let bus = Arc::new(
        Connection::session()
            .await
            .context("Failed to connect to D-Bus session bus")?,
    );

    // Set up MQTT
    let client_id = format!("mqtt2dbus-{}", std::process::id());
    let mut mqtt_opts = MqttOptions::new(client_id, mqtt.broker.clone(), mqtt.port);
    mqtt_opts.set_keep_alive(std::time::Duration::from_secs(60));
    // Cap packet size explicitly instead of relying on rumqttc's
    // implementation-defined default: oversized incoming packets are rejected
    // before they can be buffered (see MAX_MQTT_PACKET_SIZE).
    mqtt_opts.set_max_packet_size(MAX_MQTT_PACKET_SIZE, MAX_MQTT_PACKET_SIZE);

    let pass_display = mqtt
        .password
        .as_ref()
        .map(|_| "**********")
        .unwrap_or("(none)");
    info!(
        "mqtt config: broker={}, port={}, username={:?}, password={}",
        mqtt.broker, mqtt.port, mqtt.username, pass_display
    );
    if let (Some(user), Some(pass)) = (mqtt.username, mqtt.password) {
        mqtt_opts.set_credentials(user, pass);
    }

    let (client, mut event_loop) = AsyncClient::new(mqtt_opts, 1024);

    for topic in &topics {
        // QoS 0 (AtMostOnce): messages published during a disconnect are lost.
        // This is deliberate — for a notification bridge, stale notifications
        // are worse than no notification at all.
        client.subscribe(&topic.pattern, QoS::AtMostOnce).await?;
        info!("Subscribed to: {}", topic.pattern);
    }

    info!(
        "Connecting to MQTT at {}:{} targeting '{}'...",
        mqtt.broker,
        mqtt.port,
        topics
            .iter()
            .map(|t| t.pattern.clone())
            .collect::<Vec<_>>()
            .join(",")
    );

    // Connect and subscribe
    event_loop
        .poll()
        .await
        .context("MQTT initial poll failed")?;

    info!("MQTT connection handshake initialized successfully.");

    // Create an HTTP client for fetching images
    let http = Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()?;

    let proxy = NotificationsProxy::new(&bus).await?;

    let action_data_map = Arc::new(Mutex::new(HashMap::<u32, ActionData>::new()));
    let action_data_map_clone = action_data_map.clone();

    // Clone client to be able to resubscribe on reconnect.
    let mqtt_client = client.clone();

    // Spawn the MQTT event loop in a background task
    tokio::spawn(async move {
        let action_data_map = action_data_map_clone;

        let mut needs_resubscribe = false;
        loop {
            match event_loop.poll().await {
                Ok(event) => {
                    // Resubscribe after reconnect.
                    // Default MqttOptions::clean_session = true
                    // which drops subscriptions on reconnect
                    if needs_resubscribe {
                        let mut all_ok = true;
                        for topic in &topics {
                            // QoS 0 (AtMostOnce): deliberate — stale notifications
                            // are worse than no notification after a reconnect.
                            match mqtt_client.subscribe(&topic.pattern, QoS::AtMostOnce).await {
                                Err(e) => {
                                    error!(
                                        "Failed to re-subscribe to topic {}: {e}",
                                        topic.pattern
                                    );
                                    all_ok = false;
                                }
                                Ok(_) => {
                                    info!("Re-subscribed to {}", topic.pattern)
                                }
                            }
                        }
                        needs_resubscribe = !all_ok;
                    }

                    let Event::Incoming(Packet::Publish(publish)) = event else {
                        continue;
                    };

                    let ctx = NotificationContext {
                        dbus: &proxy,
                        topic: &publish.topic,
                        payload: &publish.payload,
                        http: &http,
                        topics: &topics,
                        env: &env,
                    };

                    match handle_mqtt_payload(&ctx).await.inspect_err(|e| {
                        error!("mqtt payload error: {:?}", e);
                    }) {
                        Err(_) => {
                            continue;
                        }
                        Ok(Some(action_data)) => {
                            if action_data_map
                                .lock()
                                .map(|mut guard| {
                                    guard.insert(action_data.id, action_data);
                                })
                                .inspect_err(|err| error!("action data map write: {err}"))
                                .is_err()
                            {
                                break;
                            }
                        }
                        _ => (),
                    };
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
            if let Err(e) = action_invoked_listener(bus, action_data_map).await {
                error!("action_invoked_listener exited: {e:#}");
            }
        });
    }
    tokio::spawn(async move {
        if let Err(e) = notification_closed_listener(bus, action_data_map).await {
            error!("notification_closed_listener exited: {e:#}");
        }
    });

    // Keep the process alive
    info!("Bridge is running. Press Ctrl+C to stop.");
    tokio::signal::ctrl_c().await?;
    info!("Shutting down...");

    client.disconnect().await?;

    Ok(())
}
