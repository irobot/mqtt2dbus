// Needed for the zbus-generated proxy trait (macro expansion triggers it)
#![allow(clippy::too_many_arguments)]

///
/// D-Bus Notification Dispatch
///
use std::collections::HashMap;
use std::process::Command;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use zbus::{
    Connection,
    zvariant::{DeserializeDict, SerializeDict, Type},
};
use zvariant::OwnedValue;

use crate::config::ExecutableAction;

#[derive(Debug, Clone, OwnedValue, Type, Serialize, Deserialize)]
pub struct ImageData {
    pub width: i32,
    pub height: i32,
    pub rowstride: i32,
    pub has_alpha: bool,
    pub bits_per_sample: i32,
    pub channels: i32,
    pub data: Vec<u8>,
}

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

    // Build the body tuple matching signature: susssasa{sv}i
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
            // Build the (iiibiiay) tuple as an OwnedValue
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
    // Add fields for the hints you actually use.
    // For example, to pass an image as a notification icon:
    #[zvariant(rename = "image-data")]
    image_data: Option<ImageData>,
}

#[derive(Clone, Debug)]
pub struct ActionData {
    pub id: u32,
    pub actions: HashMap<String, ExecutableAction>,
}

pub async fn action_invoked_listener(
    bus: Arc<Connection>,
    action_data_map: Arc<Mutex<HashMap<u32, ActionData>>>,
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
            .and_then(|data| data.actions.get(&action_key))
            .cloned();

        let Some(action) = action else {
            warn!("no action '{action_key}' found for notification {id}, ignoring");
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
    }

    Ok(())
}

pub async fn notification_closed_listener(
    bus: Arc<Connection>,
    action_data_map: Arc<Mutex<HashMap<u32, ActionData>>>,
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
        let mut guard = action_data_map
            .lock()
            .map_err(|e| anyhow::anyhow!("action data map poisoned: {e}"))?;
        if guard.remove(&id).is_some() {
            debug!("Removed action data for notification {id}");
        }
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
