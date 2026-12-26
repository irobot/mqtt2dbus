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
#[path = "main/dispatch.rs"]
mod dispatch;
mod emit;
mod image;
#[path = "main/mqtt.rs"]
mod mqtt;
mod path;
mod render;
mod secrets;
mod template;
mod tls_features;
mod urlpolicy;

use clap::Parser;
use config::Cli;
use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result};
use minijinja::Value;
use reqwest::redirect::Policy;
use rumqttc::{AsyncClient, Event, Packet, QoS};
use tracing::{error, info, warn};
use tracing_subscriber::prelude::*;
use zbus::Connection;

use crate::{
    active::ActiveEvents,
    config::{FinalizedConfig, load_config_files, resolve_config_paths, validate_tls},
    dbus::{action_invoked_listener, notification_closed_listener},
    emit::EventStore,
    render::{build_load_environment, build_message_environment},
};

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
        let client_auth_desc = if crate::mqtt::tls_has_client_auth(tls) {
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

    let mut topic_runtimes: Vec<crate::dispatch::TopicRuntime> = topics
        .into_iter()
        .map(|finalized| crate::dispatch::TopicRuntime {
            finalized,
            store: EventStore::default(),
        })
        .collect();

    let (client, mut event_loop) = crate::mqtt::setup_mqtt(
        &mqtt,
        topic_runtimes
            .iter()
            .map(|rt| rt.finalized.rule.pattern.as_str()),
    )
    .await?;

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()
        .context("failed to build HTTP client")?;

    let active = Arc::new(ActiveEvents::default());
    let active_for_event_loop = Arc::clone(&active);
    let dispatch_sem = Arc::new(tokio::sync::Semaphore::new(
        crate::dispatch::MAX_CONCURRENT_DISPATCHES,
    ));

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
        let (rollback_tx, mut rollback_rx) =
            tokio::sync::mpsc::channel(crate::dispatch::ROLLBACK_CHANNEL_CAPACITY);
        let mut needs_resubscribe = false;
        loop {
            match event_loop.poll().await {
                Ok(event) => {
                    crate::dispatch::drain_rollbacks(&mut rollback_rx, &mut topic_runtimes);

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
                        crate::dispatch::select_rule(&mut topic_runtimes, &publish.topic)
                    else {
                        // No configured pattern matched; warn and skip
                        // (subscriptions are built from the same patterns,
                        // so this is defensive).
                        warn!(topic = %crate::dispatch::escape_for_log(&publish.topic), "No rule matched topic");
                        continue;
                    };

                    let ctx = crate::dispatch::NotificationContext {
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

                    if let Err(e) = crate::dispatch::dispatch_mqtt_payload(ctx).await {
                        error!(error = ?e, "mqtt payload error");
                    }
                }
                Err(e) => {
                    error!(error = %e, "MQTT error");
                    crate::dispatch::drain_rollbacks(&mut rollback_rx, &mut topic_runtimes);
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
