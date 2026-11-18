// Needed for the Notifications proxy macro
#![allow(clippy::too_many_arguments)]

///
/// D-Bus Notification Dispatch
///
use anyhow::Result;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use zbus::zvariant::{DeserializeDict, SerializeDict, Type};
use zvariant::OwnedValue;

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
