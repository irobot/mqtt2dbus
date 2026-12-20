// Needed for the zbus-generated proxy trait (macro expansion triggers it)
#![allow(clippy::too_many_arguments)]

//! D-Bus notification dispatch and signal listeners.
use std::process::Command;
use std::sync::Arc;

use anyhow::{Context, Result};
use futures_util::StreamExt;
use tracing::{debug, info, warn};
use zbus::{Connection, DeserializeDict, SerializeDict, Type};

use crate::active::ActiveEvents;
use crate::image::ImageData;
use crate::render::{ExecutableAction, MessageEnvironment, RenderedArg};
use crate::template::Rendered;
use crate::urlpolicy::AllowedHosts;

#[derive(Debug)]
pub struct RenderedNotification {
    pub app_name: Rendered,
    pub title: Rendered,
    pub body: Rendered,
    pub icon: Rendered,
    pub image_data: Option<ImageData>,
    /// Flat D-Bus wire array `[key, label, ...]`; mixes action keys and
    /// rendered labels, so it stays raw `String`.
    pub actions: Vec<String>,
}

pub async fn dispatch_notification(
    dbus: &NotificationsProxy<'_>,
    spec: RenderedNotification,
) -> Result<u32> {
    info!("Dispatching over D-Bus...");

    if spec.image_data.is_some() {
        info!("Image attached to notification");
    } else {
        debug!("No image for notification");
    }

    let replaces_id: u32 = 0;
    let timeout: i32 = -1;

    info!(actions = ?spec.actions, "dbus message actions");

    let result = dbus
        .notify(
            spec.app_name.as_str(),
            replaces_id,
            spec.icon.as_str(),
            spec.title.as_str(),
            spec.body.as_str(),
            spec.actions,
            NotifyHints {
                image_data: spec.image_data,
            },
            timeout,
        )
        .await?;

    Ok(result)
}

#[derive(SerializeDict, DeserializeDict, Type, Default)]
#[zvariant(signature = "dict")]
pub struct NotifyHints {
    #[zvariant(rename = "image-data")]
    image_data: Option<ImageData>,
}

// Exits permanently if the signal stream ends or errors; no reconnection is
// attempted. This is acceptable because the session bus is highly stable and
// the daemon runs as a user service that dies with the session.
//
// Action rendering and validation happen here, at click time: the entry is
// taken from the registry (payload resolved per its retention policy), the
// raw action template is rendered against that payload, and any failure
// (template, URL scheme, URL host allow-list, command validation) is logged
// and the action dropped. The allow-list is taken by value: this listener is
// spawned once and moved into its task.
pub async fn action_invoked_listener(
    bus: Arc<Connection>,
    active: Arc<ActiveEvents>,
    env: MessageEnvironment,
    allowlist: AllowedHosts,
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

        // Take removes the entry whether or not the action key resolves,
        // keeping the same remove-after-processing lifecycle as before.
        let Some(entry) = active.take(id) else {
            warn!(id = id, "no active event found for notification, ignoring");
            continue;
        };

        let Some(action) = entry.actions.get(&action_key) else {
            warn!(id = id, action_key = %action_key, "no action found for notification, ignoring");
            continue;
        };

        // Render and validate the action against the retained payload; the
        // command binary itself is never rendered (see Action::to_executable).
        let ctx = minijinja::Value::from(minijinja::value::Serde(&entry.payload));
        let executable = match action.to_executable(&env, &ctx, &allowlist) {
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
                open::that(url.as_str())
                    .inspect_err(|err| {
                        warn!(url = %url, error = ?err, "failed to open event url");
                    })
                    .ok();
            }
            ExecutableAction::Mqtt(action) => {
                warn!(
                    id = id,
                    action_key = %action_key,
                    topic = %action.topic,
                    payload_len = action.payload.as_str().len(),
                    "mqtt action not yet wired up"
                );
            }
            ExecutableAction::Command(cmd) => {
                debug!(command = %cmd.command, args = ?cmd.args, "spawning command");
                Command::new(&cmd.command)
                    .args(cmd.args.iter().map(RenderedArg::as_str))
                    .spawn()
                    .inspect_err(|err| {
                        warn!(
                            command = %cmd.command,
                            args = ?cmd.args,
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

// Exits permanently if the signal stream ends or errors; no reconnection is
// attempted. This is acceptable because the session bus is highly stable and
// the daemon runs as a user service that dies with the session.
pub async fn notification_closed_listener(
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
        // for the same notification id. The action_invoked_listener removes
        // its entry immediately after processing; this delayed cleanup is a
        // fallback for cases where no action was invoked.
        let active = Arc::clone(&active);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            if active.take(id).is_some() {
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
pub trait Notifications {
    #[zbus(signal)]
    fn notification_closed(&self, id: u32, reason: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: String);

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
