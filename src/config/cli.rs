use anyhow::{Context, Result};
use clap::Parser;
use std::path::PathBuf;

use crate::secrets::SecretString;
use crate::template::Rendered;

use super::mqtt::{RenderedMqtt, RenderedTls};
use super::topic::Port;

#[derive(Parser, Default)]
#[command(name = "mqtt2dbus", about = "MQTT → D-Bus notification bridge")]
pub(crate) struct Cli {
    /// Path(s) to config file(s). Repeatable; later files override earlier ones.
    #[arg(short, long = "config-file", num_args = 1)]
    pub(crate) config_files: Vec<PathBuf>,

    /// MQTT broker host (overrides config)
    #[arg(long = "mqtt-host")]
    pub(crate) host: Option<String>,

    /// MQTT broker port (overrides config)
    #[arg(long = "mqtt-port")]
    pub(crate) port: Option<Port>,

    /// MQTT username (overrides config)
    #[arg(long = "mqtt-username")]
    pub(crate) username: Option<String>,

    /// MQTT password (overrides config; mutually exclusive with --mqtt-password-file)
    ///
    /// Discouraged: command-line arguments are visible to other local users
    /// via the process list (e.g. `ps`, `/proc/<pid>/cmdline`). Prefer
    /// --mqtt-password-file.
    #[arg(long = "mqtt-password", conflicts_with = "password_file")]
    pub(crate) password: Option<String>,

    /// Path to a file containing the MQTT password (mutually exclusive with --mqtt-password)
    #[arg(long = "mqtt-password-file", conflicts_with = "password")]
    pub(crate) password_file: Option<PathBuf>,

    /// Path to CA certificate file for TLS (PEM). Any TLS flag enables TLS when set.
    #[arg(long = "tls-ca-cert")]
    pub(crate) tls_ca_cert: Option<PathBuf>,

    /// Path to client certificate file (PEM, rustls build only)
    #[cfg(feature = "rustls")]
    #[arg(long = "tls-cert")]
    pub(crate) tls_cert: Option<PathBuf>,

    /// Path to client private key file (PEM, rustls build only)
    #[cfg(feature = "rustls")]
    #[arg(long = "tls-key")]
    pub(crate) tls_key: Option<PathBuf>,

    /// Path to PKCS12 identity file (native-tls build only)
    #[cfg(feature = "native-tls")]
    #[arg(long = "tls-pkcs12")]
    pub(crate) tls_pkcs12: Option<PathBuf>,

    /// Password for the PKCS12 file (native-tls build only)
    #[cfg(feature = "native-tls")]
    #[arg(long = "tls-pkcs12-password")]
    pub(crate) tls_pkcs12_password: Option<String>,
}

impl Cli {
    /// Cli-provided values override config file values. CLI values are
    /// deliberate literals (`Rendered::literal`): overrides apply after
    /// per-file finalization and are never rendered through minijinja.
    /// `--mqtt-password-file` is read asynchronously through the bounded
    /// file reader and its trailing `\n` stripped; a read failure
    /// aborts. Any TLS flag creates a `RenderedTls` section if absent
    /// and merges per field; other fields are replaced wholesale when
    /// present.
    pub(crate) async fn apply_overrides(&self, mqtt: &mut RenderedMqtt) -> Result<()> {
        if let Some(host) = &self.host {
            mqtt.host = Some(Rendered::literal(host.clone()));
        }
        if let Some(port) = self.port {
            mqtt.port = Some(port);
        }
        if let Some(username) = &self.username {
            mqtt.username = Some(Rendered::literal(username.clone()));
        }
        if let Some(password) = &self.password {
            mqtt.password = Some(SecretString::new(Rendered::literal(password.clone())));
        }
        if let Some(path) = &self.password_file {
            let content = crate::secrets::TextReader::secret_file()
                .read_async(path)
                .await
                .with_context(|| format!("Failed to read password file '{}'", path.display()))?;
            mqtt.password = Some(SecretString::new(Rendered::literal(
                content.trim_end_matches('\n'),
            )));
        }

        // TLS overrides: if any TLS flag is set, ensure a RenderedTls exists and
        // merge CLI values into it per field (CLI wins over the config file).
        let tls_enabled = {
            #[cfg(feature = "rustls")]
            {
                self.tls_ca_cert.is_some() || self.tls_cert.is_some() || self.tls_key.is_some()
            }
            #[cfg(feature = "native-tls")]
            {
                self.tls_ca_cert.is_some()
                    || self.tls_pkcs12.is_some()
                    || self.tls_pkcs12_password.is_some()
            }
        };

        if tls_enabled {
            let tls = mqtt.tls.get_or_insert_with(RenderedTls::default);
            if let Some(p) = &self.tls_ca_cert {
                tls.ca_cert = Some(p.clone());
            }
            #[cfg(feature = "rustls")]
            {
                if let Some(p) = &self.tls_cert {
                    tls.cert = Some(p.clone());
                }
                if let Some(p) = &self.tls_key {
                    tls.key = Some(p.clone());
                }
            }
            #[cfg(feature = "native-tls")]
            {
                if let Some(p) = &self.tls_pkcs12 {
                    tls.pkcs12 = Some(p.clone());
                }
                if let Some(pw) = &self.tls_pkcs12_password {
                    tls.pkcs12_password = Some(SecretString::new(Rendered::literal(pw.clone())));
                }
            }
        }

        Ok(())
    }
}
