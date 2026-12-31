use std::time::Duration;

use anyhow::{Context, Result};
use rumqttc::{AsyncClient, EventLoop, MqttOptions, QoS};
use tracing::info;

use crate::{
    config::{ResolvedMqtt, ResolvedTls},
    secrets::SecretString,
    template::Rendered,
};

/// Maximum MQTT packet size in bytes (1 MB), applied to both incoming and
/// outgoing packets. Notification payloads are small JSON documents; anything
/// larger is rejected by rumqttc *before* it is buffered, bounding memory use
/// against a malicious or buggy publisher.
const MAX_MQTT_PACKET_SIZE: usize = 1024 * 1024;

/// True when the backend's client-identity field is present
/// (`client_auth` under rustls, `pkcs12_identity` under native-tls).
pub(crate) fn tls_has_client_auth(tls: &ResolvedTls) -> bool {
    #[cfg(feature = "rustls")]
    {
        tls.client_auth.is_some()
    }
    #[cfg(feature = "native-tls")]
    {
        tls.pkcs12_identity.is_some()
    }
}

/// Build the rumqttc `Transport` for `tls`: `Transport::Tcp` when `None`;
/// otherwise read the CA file (and, per backend, the client certificate/key
/// or PKCS12 identity) via the bounded reader and construct a `Tls`
/// configuration. Any read failure is an `Err` naming the file; no partial
/// transport is returned.
async fn build_tls_transport(tls: &Option<ResolvedTls>) -> Result<rumqttc::Transport> {
    let Some(tls) = tls else {
        return Ok(rumqttc::Transport::Tcp);
    };

    let ca_bytes = crate::secrets::BytesReader::tls_material()
        .read_async(&tls.ca_cert)
        .await
        .with_context(|| {
            format!(
                "failed to read CA certificate file {}",
                tls.ca_cert.display()
            )
        })?;

    #[cfg(feature = "rustls")]
    {
        let client_auth = match &tls.client_auth {
            Some((cert, key)) => {
                let cert_pem = crate::secrets::BytesReader::tls_material()
                    .read_async(cert)
                    .await
                    .with_context(|| {
                        format!("failed to read client certificate file {}", cert.display())
                    })?;
                let key_pem = crate::secrets::BytesReader::tls_material()
                    .read_async(key)
                    .await
                    .with_context(|| format!("failed to read client key file {}", key.display()))?;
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
                let der = crate::secrets::BytesReader::tls_material()
                    .read_async(path)
                    .await
                    .with_context(|| {
                        format!("failed to read PKCS12 identity file {}", path.display())
                    })?;
                Some((der, password.as_str().to_owned()))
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

/// The error to report when exactly one MQTT credential is present.
///
/// Returns `Some` naming the missing half when exactly one of
/// `username` and `password` is present, and `None` when both are
/// present or both are absent. Presence is all that is inspected: an
/// empty string counts as present, so a lone empty value is still a
/// gap and a pair of empty values is not. The returned message never
/// contains either credential value.
fn credential_gap(
    username: Option<&Rendered>,
    password: Option<&SecretString>,
) -> Option<&'static str> {
    match (username.is_some(), password.is_some()) {
        (true, false) => Some(
            "mqtt username is set but no password was given; set a password or remove the username",
        ),
        (false, true) => Some(
            "mqtt password is set but no username was given; set a username or remove the password",
        ),
        _ => None,
    }
}

/// Subscribe to all `patterns` at QoS 0 (`AtMostOnce`), then perform an
/// initial `poll()` to establish the connection. QoS 0 is deliberate:
/// messages published during a disconnect are lost, but stale
/// notifications are worse than missed ones. A 60 s keep-alive and the
/// [`MAX_MQTT_PACKET_SIZE`] packet-size cap are configured on the MQTT
/// options. Credentials are set only when *both* username and password
/// are present (empty strings count as present); setting only one of
/// them fails startup before any connection attempt, naming the
/// missing half. When neither is present, credentials are omitted. Any
/// subscribe or initial-poll failure is an `Err`.
pub(crate) async fn setup_mqtt(
    mqtt: &ResolvedMqtt,
    patterns: impl IntoIterator<Item = &'_ str>,
) -> Result<(AsyncClient, EventLoop)> {
    let patterns: Vec<&str> = patterns.into_iter().collect();
    let client_id = format!("mqtt2dbus-{}", std::process::id());
    let mut mqtt_opts = MqttOptions::new(client_id, mqtt.host.as_str(), mqtt.port.as_u16());
    mqtt_opts.set_keep_alive(Duration::from_secs(60));
    mqtt_opts.set_max_packet_size(MAX_MQTT_PACKET_SIZE, MAX_MQTT_PACKET_SIZE);

    if let Some(gap) = credential_gap(mqtt.username.as_ref(), mqtt.password.as_ref()) {
        anyhow::bail!("{gap}");
    }
    if let (Some(user), Some(pass)) = (&mqtt.username, &mqtt.password) {
        mqtt_opts.set_credentials(user.as_str(), pass.as_str());
    }

    let transport = build_tls_transport(&mqtt.tls).await?;
    if matches!(transport, rumqttc::Transport::Tls(_)) {
        mqtt_opts.set_transport(transport);
    }

    let (client, mut event_loop) = AsyncClient::new(mqtt_opts, 1024);

    for pattern in &patterns {
        client.subscribe(*pattern, QoS::AtMostOnce).await?;
        info!(pattern = %pattern, "Subscribed");
    }

    let transport_str = if mqtt.tls.is_some() { "TLS" } else { "TCP" };
    let patterns_joined = patterns.join(",");
    info!(
        host = %mqtt.host,
        port = mqtt.port.as_u16(),
        transport = %transport_str,
        patterns = %patterns_joined,
        "Connecting to MQTT"
    );

    // Initial poll establishes the connection.
    event_loop
        .poll()
        .await
        .context("MQTT initial poll failed")?;

    info!("MQTT connection handshake initialized successfully.");

    Ok((client, event_loop))
}

#[cfg(test)]
#[path = "mqtt/tests.rs"]
mod tests;
