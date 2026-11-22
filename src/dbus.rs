// Needed for the Notifications proxy macro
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

use crate::config::{Action, CommandAction, UrlAction};

#[derive(Clone, OwnedValue, Type, Serialize, Deserialize)]
pub struct ImageData {
    pub width: i32,
    pub height: i32,
    pub rowstride: i32,
    pub has_alpha: bool,
    pub bits_per_sample: i32,
    pub channels: i32,
    pub data: Vec<u8>,
}

pub async fn dispatch_notification(
    dbus: &NotificationsProxy<'_>,
    title: &str,
    body: &str,
    image_data: Option<ImageData>,
    actions: Vec<String>,
) -> Result<u32> {
    info!("Dispatching over D-Bus...");

    if image_data.is_some() {
        info!("Image attached to notification");
    } else {
        warn!("No image data available for notification");
    }

    // Build the body tuple matching signature: susssasa{sv}i
    let app_name = "Home-Assistant-Bridge";
    let replaces_id: u32 = 0;
    let app_icon = "home-assistant";
    let timeout: i32 = -1;

    let result = dbus
        .notify(
            app_name,
            replaces_id,
            app_icon,
            title,
            body,
            actions.clone(),
            // Build the (iiibiiay) tuple as an OwnedValue
            NotifyHints { image_data },
            timeout,
        )
        .await?;

    info!("dbus message actions: {:?}", actions);

    Ok(result)
}

#[derive(SerializeDict, DeserializeDict, Type, Default)]
#[zvariant(signature = "dict")]
pub struct NotifyHints {
    // Add fields for the hints you actually use.
    // For example, to pass an image as a notification icon:
    #[zvariant(rename = "image-data")]
    image_data: Option<ImageData>, // not quite right for raw bytes
}

#[derive(Clone, Debug)]
pub struct ActionData {
    pub id: u32,
    pub actions: HashMap<String, Action>,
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
        let guard = action_data_map
            .lock()
            .map_err(|e| anyhow::anyhow!("action data map poisoned: {e}"))?;
        // Trying to get the data for an event that occured before the app was started
        let Some(action_data) = guard.get(&id).cloned() else {
            warn!("event id={id} occured before the service was started. ignoring.");
            continue;
        };
        info!("got action data: {action_data:?}");
        let Some(action) = action_data.actions.get(&action_key) else {
            warn!("no action '{action_key}' found for notification {id}, ignoring");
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
