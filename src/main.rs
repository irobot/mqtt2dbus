mod config;
mod dbus;

use clap::Parser;
use config::Cli;
use std::{
    collections::HashMap,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use minijinja::{Environment, Value};
use reqwest::Client;
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use tracing::{debug, error, info, warn};
use zbus::Connection;

use crate::{
    config::{Action, CommandAction, Config, Topic, UrlAction, resolve_config_path, topic_matches},
    dbus::{
        ActionInvokedArgs, ImageData, NotificationClosedArgs, NotificationsProxy,
        dispatch_notification,
    },
};

/// Fetches an image from a URL, converts to RGBA, and returns the data
/// in the format expected by the `image-data` D-Bus hint:
/// (width, height, rowstride, has_alpha, bits_per_sample, channels, raw_bytes)
async fn fetch_image_as_dbus_hint(http: &Client, url: &str) -> Option<ImageData> {
    info!("Fetching notification image from network: {url}");

    let response = match http
        .get(url)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!("Failed to fetch image from {url}: {e}");
            return None;
        }
    };

    let status = response.status();
    if !status.is_success() {
        warn!("HTTP {status} fetching image from {url}");
        return None;
    }

    let image_bytes = match response.bytes().await {
        Ok(b) => b,
        Err(e) => {
            warn!("Failed to read image body from {url}: {e}");
            return None;
        }
    };

    // Decode and convert to RGBA
    let img = match image::load_from_memory(&image_bytes) {
        Ok(i) => i,
        Err(e) => {
            warn!("Failed to decode image from {url}: {e}");
            return None;
        }
    };

    let rgba: image::RgbaImage = img.to_rgba8();
    let (width, height) = rgba.dimensions();

    let channels: i32 = 4;
    let rowstride = (width as i32) * channels;

    Some(ImageData {
        width: width as i32,
        height: height as i32,
        rowstride,
        has_alpha: true,
        bits_per_sample: 8,
        channels: 4,
        data: rgba.into_raw(),
    })
}

async fn send_notification(
    dbus: &NotificationsProxy<'_>,
    title: &str,
    body: &str,
    image_url: Option<&str>,
    actions: Vec<String>,
    http: &Client,
) -> Result<u32> {
    // Fetch and attach image if a URL was provided
    let image_data = if let Some(url) = image_url {
        fetch_image_as_dbus_hint(http, url).await
    } else {
        None
    };

    dispatch_notification(dbus, title, body, image_data, actions).await
}

#[derive(Clone, Debug)]
struct ActionData {
    pub id: u32,
    pub actions: HashMap<String, Action>,
}

/// MQTT Message Handling
async fn handle_mqtt_payload(
    dbus: &NotificationsProxy<'_>,
    topic: &str,
    payload: &[u8],
    http: &Client,
    topics: &[Topic],
    env: &Environment<'_>,
) -> Result<Option<ActionData>> {
    // Find matching topic rule
    let Some(topic) = topics.iter().find(|t| topic_matches(&t.pattern, topic)) else {
        warn!("No rule matched topic: {}", topic);
        return Ok(None);
    };

    // Build template context: spread payload fields at top level + settings
    let ctx: minijinja::Value = serde_json::from_slice(payload).with_context(|| {
        format!(
            "failed to parse JSON on topic {}. json: {}",
            topic.pattern,
            String::from_utf8_lossy(payload)
        )
    })?;

    // Render templates
    let topic = topic.render(env, &ctx)?;

    tracing::debug!("rendered topic: {:#?}", topic);

    // Send notification with rendered values

    let id = send_notification(
        dbus,
        &topic.title,
        &topic.body,
        topic.image.as_deref(),
        topic
            .actions
            .iter()
            .flat_map(|la| [la.label.clone(), la.label.clone()])
            .collect(),
        http,
    )
    .await
    .inspect_err(|e| error!("D-Bus signature: {e}"))?;

    info!("dbus notifies: {}", id.to_string());

    Ok(Some(ActionData {
        id,
        actions: topic
            .actions
            .iter()
            .map(|la| (la.label.clone(), la.config.clone()))
            .collect(),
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

    env.add_global("settings", Value::from_pairs(settings.iter()));

    // Connect to the D-Bus session bus
    info!("Connecting to D-Bus session bus...");
    let bus = Connection::session()
        .await
        .context("Failed to connect to D-Bus session bus")?;

    // Set up MQTT
    let mut mqtt_opts = MqttOptions::new("mqtt2dbus", mqtt.broker.clone(), mqtt.port);
    mqtt_opts.set_keep_alive(std::time::Duration::from_secs(60));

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
    let http = Arc::new(
        Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()?,
    );

    // Spawn a long-lived task that listens for ActionInvoked signals

    let proxy = NotificationsProxy::new(&bus).await?;
    let proxy = Arc::new(proxy);
    let proxy_clone = proxy.clone();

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
                            info!("Subscribed to: {}", topic.pattern);
                        }
                        needs_resubscribe = !all_ok;
                    }

                    let Event::Incoming(Packet::Publish(publish)) = event else {
                        continue;
                    };

                    match handle_mqtt_payload(
                        &proxy_clone.clone(),
                        &publish.topic,
                        &publish.payload,
                        &http,
                        &topics,
                        &env,
                    )
                    .await
                    .inspect_err(|e| {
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
                    // poll() will automatically attempt to reconnect on next iteration
                    // but we need to re-subscribe to the topics.
                    needs_resubscribe = true;
                    // Wait a few seconds before retrying to avoid flooding the logs with errors
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    });

    // Clone for the NotificationClosed handler (must be before ActionInvoked moves them)
    let proxy_closed = proxy.clone();
    let action_data_map_closed = action_data_map.clone();

    tokio::spawn(async move {
        let Ok(mut stream) = proxy.receive_action_invoked().await.inspect_err(|e| {
            error!("dbus proxy close error: {:?}", e);
        }) else {
            return;
        };
        while let Some(signal) = stream.next().await {
            let Ok(ActionInvokedArgs { id, action_key, .. }) = signal.args() else {
                continue;
            };
            info!("Action invoked {id}: key = {action_key}");
            let action_data = match action_data_map.lock().map(|guard| guard.get(&id).cloned()) {
                Ok(Some(action_data)) => action_data,
                Err(_) => {
                    break;
                }
                // Trying to get the data for an event that occured before the app was started
                _ => {
                    warn!("event id={id} occured before the service was started. ignoring.");
                    continue;
                }
            };
            info!("got action data: {action_data:?}");
            let Some(action) = action_data.actions.get(&action_key) else {
                continue;
            };

            match action {
                Action::Url(UrlAction { url }) => {
                    open::that(url)
                        .inspect_err(|err| {
                            warn!("failed to open event url {}: {err:?}", url);
                        })
                        .ok();
                }
                Action::Command(CommandAction { command, args }) => {
                    debug!("spawning command: {command} {args:#?}");
                    Command::new(command)
                        .args(args)
                        .spawn()
                        .inspect_err(|err| {
                            warn!(
                                "failed to execute command {} with args: {:#?}: {err:?}",
                                command, args
                            );
                        })
                        .ok();
                }
            }
        }
    });

    // Spawn a task that listens for NotificationClosed signals and removes
    // stale entries from action_data_map to prevent unbounded growth.
    tokio::spawn(async move {
        let Ok(mut stream) = proxy_closed
            .receive_notification_closed()
            .await
            .inspect_err(|e| {
                error!("dbus notification_closed stream error: {e:?}");
            })
        else {
            return;
        };
        while let Some(signal) = stream.next().await {
            let Ok(NotificationClosedArgs { id, reason, .. }) = signal.args() else {
                continue;
            };
            debug!("Notification closed: id={id}, reason={reason}");
            match action_data_map_closed.lock() {
                Ok(mut guard) => {
                    if guard.remove(&id).is_some() {
                        debug!("Removed action data for notification {id}");
                    }
                }
                Err(e) => {
                    error!("action data map poisoned during cleanup: {e}");
                    break;
                }
            }
        }
    });

    // Keep the process alive
    info!("Bridge is running. Press Ctrl+C to stop.");
    tokio::signal::ctrl_c().await?;
    info!("Shutting down...");

    client.disconnect().await?;

    Ok(())
}
