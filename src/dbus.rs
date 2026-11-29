// Needed for the zbus-generated proxy trait (macro expansion triggers it)
#![allow(clippy::too_many_arguments)]

//! D-Bus notification dispatch and signal listeners.
use std::collections::HashMap;
use std::process::Command;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use tracing::{debug, info, warn};
use zbus::{Connection, DeserializeDict, SerializeDict, Type};

use crate::image::ImageData;
use crate::render::ExecutableAction;

#[derive(Debug)]
pub struct NotificationSpec {
    pub app_name: String,
    pub title: String,
    pub body: String,
    pub icon: String,
    pub image_data: Option<ImageData>,
    pub actions: Vec<String>,
}

pub async fn dispatch_notification(
    dbus: &NotificationsProxy<'_>,
    spec: NotificationSpec,
) -> Result<u32> {
    info!("Dispatching over D-Bus...");

    if spec.image_data.is_some() {
        info!("Image attached to notification");
    } else {
        debug!("No image for notification");
    }

    let replaces_id: u32 = 0;
    let timeout: i32 = -1;

    info!("dbus message actions: {:?}", spec.actions);

    let result = dbus
        .notify(
            &spec.app_name,
            replaces_id,
            &spec.icon,
            &spec.title,
            &spec.body,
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
pub async fn action_invoked_listener(
    bus: Arc<Connection>,
    action_data_map: Arc<Mutex<HashMap<u32, HashMap<String, ExecutableAction>>>>,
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
        info!("Action invoked {id}: key = {action_key}");
        let action = action_data_map
            .lock()
            .map_err(|e| anyhow::anyhow!("action data map poisoned: {e}"))?
            .get(&id)
            .and_then(|actions| actions.get(&action_key))
            .cloned();

        let Some(action) = action else {
            warn!("no action '{action_key}' found for notification {id}, ignoring");
            // Still remove the entry so it doesn't linger in the map.
            action_data_map
                .lock()
                .map_err(|e| anyhow::anyhow!("action data map poisoned: {e}"))?
                .remove(&id);
            continue;
        };

        match action {
            ExecutableAction::Url(url) => {
                open::that(&url)
                    .inspect_err(|err| {
                        warn!("failed to open event url {}: {err:?}", url);
                    })
                    .ok();
            }
            ExecutableAction::Command(cmd) => {
                debug!("spawning command: {} {:#?}", cmd.command, cmd.args);
                Command::new(&cmd.command)
                    .args(&cmd.args)
                    .spawn()
                    .inspect_err(|err| {
                        warn!(
                            "failed to execute command {} with args: {:#?}: {err:?}",
                            cmd.command, cmd.args
                        );
                    })
                    .ok();
            }
        }

        // Remove the entry immediately after processing. If the closed listener
        // has already scheduled a delayed removal, that will be a no-op.
        action_data_map
            .lock()
            .map_err(|e| anyhow::anyhow!("action data map poisoned: {e}"))?
            .remove(&id);
    }

    Ok(())
}

// Exits permanently if the signal stream ends or errors; no reconnection is
// attempted. This is acceptable because the session bus is highly stable and
// the daemon runs as a user service that dies with the session.
pub async fn notification_closed_listener(
    bus: Arc<Connection>,
    action_data_map: Arc<Mutex<HashMap<u32, HashMap<String, ExecutableAction>>>>,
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
        debug!("Notification closed: id={id}, reason={reason}");
        // Defer removal to avoid racing with a concurrent ActionInvoked signal
        // for the same notification id. The action_invoked_listener removes
        // its entry immediately after processing; this delayed cleanup is a
        // fallback for cases where no action was invoked.
        let map = Arc::clone(&action_data_map);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            if map.lock().ok().and_then(|mut g| g.remove(&id)).is_some() {
                debug!("Removed action data for notification {id} (delayed)");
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
