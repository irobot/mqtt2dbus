//! D-Bus boundary for `org.freedesktop.Notifications`: dispatching
//! rendered notifications and consuming `ActionInvoked` /
//! `NotificationClosed` signals against the shared `ActiveEvents`
//! registry.

// The zbus-generated `notify()` method (below) exceeds clippy's
// argument limit.
#![allow(clippy::too_many_arguments)]
use std::sync::Arc;

use anyhow::{Context, Result};
use futures_util::StreamExt;
use tracing::{debug, info, warn};
use zbus::{Connection, DeserializeDict, SerializeDict, Type};

use rumqttc::{AsyncClient, QoS};

use crate::active::ActiveEvents;
use crate::image::ImageData;
use crate::render::{
    ExecutableAction, ExecutableCommandAction, ExecutableMqttAction, MessageEnvironment,
};
use crate::template::Rendered;
use crate::urlpolicy::AllowedHosts;

/// Fully rendered notification ready for D-Bus dispatch. All text fields
/// are final rendered values, not templates; no rendering or validation
/// happens at dispatch time.
#[derive(Debug)]
pub(crate) struct RenderedNotification {
    pub(crate) app_name: Rendered,
    pub(crate) title: Rendered,
    pub(crate) body: Rendered,
    /// `None` selects the notification daemon's default icon.
    pub(crate) icon: Option<Rendered>,
    /// `None` sends no image hint. The caller fills this after fetching
    /// the image; dispatch does not fetch.
    pub(crate) image_data: Option<ImageData>,
    /// Flat D-Bus wire array `[key, label, ...]`, in config order. Must be
    /// supplied as key/label pairs; dispatch passes it through unchecked.
    pub(crate) actions: Vec<String>,
}

/// Send one notification over D-Bus and return its new notification id.
///
/// Always creates a new notification (`replaces_id` 0) and leaves expiry
/// to the daemon (`expire_timeout` -1). Inputs are assumed fully rendered
/// and validated upstream: this function performs no template rendering,
/// URL/host checking, or action validation. Propagates D-Bus errors.
pub(crate) async fn dispatch_notification(
    dbus: &NotificationsProxy<'_>,
    notification: RenderedNotification,
) -> Result<u32> {
    debug!(
        has_image = notification.image_data.is_some(),
        actions_len = notification.actions.len(),
        "Dispatching over D-Bus"
    );

    // Always a new notification (0); expiry is chosen by the daemon (-1).
    let replaces_id: u32 = 0;
    let expire_timeout: i32 = -1;

    let result = dbus
        .notify(
            notification.app_name.as_str(),
            replaces_id,
            notification.icon.as_ref().map_or("", |icon| icon.as_str()),
            notification.title.as_str(),
            notification.body.as_str(),
            notification.actions,
            NotifyHints {
                image_data: notification.image_data,
            },
            expire_timeout,
        )
        .await?;

    Ok(result)
}

/// Hints sent with `Notify`. Only `image-data` is populated by this
/// crate; other hint keys are not sent.
#[derive(SerializeDict, DeserializeDict, Type, Default)]
#[zvariant(signature = "dict")]
pub(crate) struct NotifyHints {
    #[zvariant(rename = "image-data")]
    image_data: Option<ImageData>,
}

/// Publishes a message to the broker through an implementation-supplied
/// transport. The production implementation is `rumqttc::AsyncClient`
/// itself (QoS 0, unretained, enqueue-only; see the `impl` below); tests
/// substitute a recording fake. Errors from the underlying publish call
/// propagate to the caller.
pub(crate) trait MqttPublisher {
    async fn publish(&self, topic: &str, payload: &[u8]) -> Result<()>;
}

impl MqttPublisher for AsyncClient {
    async fn publish(&self, topic: &str, payload: &[u8]) -> Result<()> {
        // Enqueue-only: `AsyncClient::publish` returns once the request is
        // queued for the event-loop task, not on broker acknowledgement.
        // Published QoS 0, unretained.
        AsyncClient::publish(self, topic, QoS::AtMostOnce, false, payload.to_vec())
            .await
            .context("failed to publish mqtt action")
    }
}

/// Publish an already-validated action through `publisher`, forwarding
/// its topic and payload bytes unchanged. Publisher errors propagate;
/// no re-validation or retry happens here.
async fn publish_mqtt_action<P: MqttPublisher>(
    publisher: &P,
    action: &ExecutableMqttAction,
) -> Result<()> {
    publisher
        .publish(&action.topic, action.payload.as_str().as_bytes())
        .await
}

/// Spawn a validated command and arrange for its child to be reaped.
///
/// Returns synchronously with the spawn result: an error means the
/// command was not started. Once spawned, the child runs detached and
/// its exit is awaited by a separate task, so it does not linger as an
/// unreaped child after exiting; a non-zero exit status or a failure to
/// wait for it is logged, a successful exit is silent.
fn spawn_and_reap(action: ExecutableCommandAction) -> std::io::Result<()> {
    let args: Vec<String> = action
        .args
        .iter()
        .map(|arg| arg.as_str().to_owned())
        .collect();
    let arg_count = args.len();
    let mut child = tokio::process::Command::new(&action.command)
        .args(args)
        .spawn()?;
    let command = action.command;
    tokio::spawn(async move {
        match child.wait().await {
            Ok(status) if status.success() => {}
            Ok(status) => {
                warn!(
                    command = %command,
                    arg_count = arg_count,
                    status = %status,
                    "spawned command exited with non-zero status"
                );
            }
            Err(err) => {
                warn!(
                    command = %command,
                    arg_count = arg_count,
                    error = ?err,
                    "failed to wait for spawned command"
                );
            }
        }
    });
    Ok(())
}

/// Consume `ActionInvoked` signals and execute the matching action at
/// click time: take the registry entry (once, before rendering), render
/// and validate the raw action against the payload substituted by
/// `take()` under the entry's retention policy, then open a URL, spawn a
/// command, or publish an MQTT message. Any render, validation, or effect
/// failure is logged and the click dropped; a consumed entry is not
/// restored, so a second click finds no entry. Returns `Ok(())` when the
/// signal stream ends and `Err` if proxy/subscription setup fails; the
/// caller does not restart it. `env`, `allowed_hosts`, and `publisher` are
/// taken by value because the listener is spawned once and moved into its
/// task.
pub(crate) async fn action_invoked_listener<P: MqttPublisher>(
    bus: Arc<Connection>,
    active: Arc<ActiveEvents>,
    env: MessageEnvironment,
    allowed_hosts: AllowedHosts,
    publisher: P,
) -> Result<()> {
    let proxy = NotificationsProxy::new(&bus)
        .await
        .context("failed to create D-Bus Notifications proxy")?;
    let mut stream = proxy
        .receive_action_invoked()
        .await
        .context("failed to subscribe to ActionInvoked signal stream")?;
    while let Some(signal) = stream.next().await {
        let Ok(ActionInvokedArgs { id, action_key, .. }) = signal.args() else {
            warn!("failed to parse ActionInvoked signal args");
            continue;
        };
        info!(id = id, action_key = %action_key, "Action invoked");

        // `take()` removes the entry now, before key lookup, rendering, and
        // effect execution, so an unknown key or failed render still consumes it.
        let Some(entry) = active.take(id) else {
            warn!(id = id, "no active event found for notification, ignoring");
            continue;
        };

        let Some(action) = entry.actions.get(&action_key) else {
            warn!(id = id, action_key = %action_key, "no action found for notification, ignoring");
            continue;
        };

        // Render and validate against `entry.payload`, already substituted by
        // `take()` under the entry's retention policy. The command binary is a
        // literal config value; only its arguments are rendered.
        let ctx = minijinja::Value::from(minijinja::value::Serde(&entry.payload));
        let executable = match action.to_executable(&env, &ctx, &allowed_hosts) {
            Ok(executable) => executable,
            Err(e) => {
                warn!(
                    id = id,
                    action_key = %action_key,
                    error = ?e,
                    "action failed to render/validate, skipping"
                );
                continue;
            }
        };

        match executable {
            ExecutableAction::Url(url) => {
                let url_string = url.as_str().to_owned();
                let result = tokio::task::spawn_blocking(move || open::that(url_string)).await;
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        warn!(url = %url, error = ?err, "failed to open event url");
                    }
                    Err(err) => {
                        warn!(url = %url, error = ?err, "open blocking task failed");
                    }
                }
            }
            ExecutableAction::Mqtt(mqtt_action) => {
                publish_mqtt_action(&publisher, &mqtt_action)
                    .await
                    .inspect_err(|err| {
                        warn!(
                            id = id,
                            action_key = %action_key,
                            topic = %mqtt_action.topic,
                            payload_len = mqtt_action.payload.as_str().len(),
                            error = ?err,
                            "failed to publish mqtt action"
                        );
                    })
                    .ok();
            }
            ExecutableAction::Command(cmd) => {
                let command = cmd.command.clone();
                let arg_count = cmd.args.len();
                debug!(command = %command, arg_count = arg_count, "spawning command");
                spawn_and_reap(cmd)
                    .inspect_err(|err| {
                        warn!(
                            command = %command,
                            arg_count = arg_count,
                            error = ?err,
                            "failed to execute command"
                        );
                    })
                    .ok();
            }
        }
    }

    Ok(())
}

/// Consume `NotificationClosed` signals, removing each registry entry
/// 2 seconds after its signal arrives (see the delay rationale inline).
/// Returns `Ok(())` when the signal stream ends and `Err` if
/// proxy/subscription setup fails; the caller does not restart it.
pub(crate) async fn notification_closed_listener(
    bus: Arc<Connection>,
    active: Arc<ActiveEvents>,
) -> Result<()> {
    let proxy = NotificationsProxy::new(&bus)
        .await
        .context("failed to create D-Bus Notifications proxy")?;
    let mut stream = proxy
        .receive_notification_closed()
        .await
        .context("failed to subscribe to NotificationClosed signal stream")?;
    while let Some(signal) = stream.next().await {
        let Ok(NotificationClosedArgs { id, reason, .. }) = signal.args() else {
            warn!("failed to parse NotificationClosed signal args");
            continue;
        };
        debug!(id = id, reason = %reason, "Notification closed");
        // Defer removal to avoid racing with a concurrent ActionInvoked signal
        // for the same notification id. `action_invoked_listener` consumes the
        // entry via `take()` before rendering or executing, so this delayed
        // `remove()` only does anything when no action was invoked.
        let active = Arc::clone(&active);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            if active.remove(id) {
                debug!(id = id, "Removed action data for notification (delayed)");
            }
        });
    }

    Ok(())
}

#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
pub(crate) trait Notifications {
    #[zbus(signal)]
    fn notification_closed(&self, id: u32, reason: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: String);

    /// Send a notification. `summary` is the D-Bus name for the rendered
    /// notification's title; returns the new notification id.
    async fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        icon: &str,
        summary: &str,
        body: &str,
        actions: Vec<String>,
        hints: NotifyHints,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakePublisher {
        calls: Mutex<Vec<(String, Vec<u8>)>>,
        fail: bool,
    }

    impl FakePublisher {
        fn recording() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                fail: false,
            }
        }

        fn failing() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                fail: true,
            }
        }
    }

    impl MqttPublisher for FakePublisher {
        async fn publish(&self, topic: &str, payload: &[u8]) -> Result<()> {
            if self.fail {
                anyhow::bail!("fake publish failure");
            }
            self.calls
                .lock()
                .expect("fake publisher lock poisoned")
                .push((topic.to_string(), payload.to_vec()));
            Ok(())
        }
    }

    fn mqtt_action(topic: &str, payload: &str) -> ExecutableMqttAction {
        ExecutableMqttAction::new(topic.to_string(), Rendered::literal(payload)).unwrap()
    }

    #[tokio::test]
    async fn test_publish_mqtt_action_records_topic_and_bytes() {
        let fake = FakePublisher::recording();
        publish_mqtt_action(
            &fake,
            &mqtt_action("home/door/lock/set", "front_door:unlock"),
        )
        .await
        .unwrap();
        assert_eq!(
            *fake.calls.lock().unwrap(),
            vec![(
                "home/door/lock/set".to_string(),
                b"front_door:unlock".to_vec()
            )]
        );
    }

    #[tokio::test]
    async fn test_publish_mqtt_action_empty_payload() {
        let fake = FakePublisher::recording();
        publish_mqtt_action(&fake, &mqtt_action("home/door/lock/set", ""))
            .await
            .unwrap();
        assert_eq!(
            *fake.calls.lock().unwrap(),
            vec![("home/door/lock/set".to_string(), Vec::new())]
        );
    }

    #[tokio::test]
    async fn test_publish_mqtt_action_error_propagates() {
        let fake = FakePublisher::failing();
        let err = publish_mqtt_action(&fake, &mqtt_action("home/door/lock/set", "unlock"))
            .await
            .expect_err("publisher error should propagate");
        assert!(err.to_string().contains("fake publish failure"));
        assert!(fake.calls.lock().unwrap().is_empty());
    }
}
