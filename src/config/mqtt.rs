use anyhow::{Context, Result, bail};
use minijinja::Value;
use serde::Deserialize;
use std::{fmt, path::PathBuf};

use crate::render::LoadEnvironment;
use crate::template::{Rendered, Template};

use super::topic::{DEFAULT_PLAIN_PORT, DEFAULT_TLS_PORT, Port};

/// Raw MQTT settings from a config file, before load-time finalization.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct MqttSettings {
    pub(crate) host: Option<Template>,
    pub(crate) port: Option<Port>,
    pub(crate) username: Option<Template>,
    pub(crate) password: Option<Template>,
    #[serde(default)]
    pub(crate) tls: Option<TlsSettings>,
}

/// Raw TLS settings from a config file, before load-time finalization.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct TlsSettings {
    /// CA certificate file (PEM). Required when TLS is enabled.
    pub(crate) ca_cert: Option<PathBuf>,
    /// Client certificate chain (PEM). rustls backend only.
    #[cfg(feature = "rustls")]
    pub(crate) cert: Option<PathBuf>,
    /// Client private key (PEM). rustls backend only; must pair with `cert`.
    #[cfg(feature = "rustls")]
    pub(crate) key: Option<PathBuf>,
    /// PKCS12 identity file (DER). native-tls backend only.
    #[cfg(feature = "native-tls")]
    pub(crate) pkcs12: Option<PathBuf>,
    /// Password for the PKCS12 file (rendered through minijinja at load time).
    #[cfg(feature = "native-tls")]
    pub(crate) pkcs12_password: Option<Template>,
}

impl TlsSettings {
    /// Consume into the finalized shape; `pkcs12_password` is rendered
    /// through minijinja. File paths pass through unchanged. Rendered
    /// with an undefined context (no payload or settings); any render
    /// failure aborts.
    fn finalize(self, env: &LoadEnvironment) -> Result<RenderedTls> {
        #[cfg(feature = "native-tls")]
        let pkcs12_password = match self.pkcs12_password {
            Some(pw) => Some(
                env.render(&pw, &Value::UNDEFINED)
                    .with_context(|| "failed to render mqtt.tls.pkcs12_password")?,
            ),
            None => None,
        };
        #[cfg(feature = "rustls")]
        let _ = env; // rustls has no rendered secrets to resolve
        Ok(RenderedTls {
            ca_cert: self.ca_cert,
            #[cfg(feature = "rustls")]
            cert: self.cert,
            #[cfg(feature = "rustls")]
            key: self.key,
            #[cfg(feature = "native-tls")]
            pkcs12: self.pkcs12,
            #[cfg(feature = "native-tls")]
            pkcs12_password,
        })
    }
}

impl MqttSettings {
    /// Consume into the finalized shape; connection string fields
    /// (`host`, `username`, `password`) are rendered through minijinja.
    /// Rendered with an undefined context (no payload or settings); any
    /// render failure aborts with a `failed to render mqtt ...` context.
    pub(crate) fn finalize(self, env: &LoadEnvironment) -> Result<RenderedMqtt> {
        let host = self
            .host
            .map(|h| {
                env.render(&h, &Value::UNDEFINED)
                    .with_context(|| "failed to render mqtt host")
            })
            .transpose()?;
        let username = self
            .username
            .map(|u| {
                env.render(&u, &Value::UNDEFINED)
                    .with_context(|| "failed to render mqtt username")
            })
            .transpose()?;
        let password = self
            .password
            .map(|p| {
                env.render(&p, &Value::UNDEFINED)
                    .with_context(|| "failed to render mqtt password")
            })
            .transpose()?;
        let tls = match self.tls {
            Some(t) => Some(t.finalize(env)?),
            None => None,
        };
        Ok(RenderedMqtt {
            host,
            port: self.port,
            username,
            password,
            tls,
        })
    }
}

/// MQTT settings after per-file template rendering, before merging
/// across files, CLI overrides, [`validate_tls`], and [`Self::resolve`]
/// defaulting.
#[derive(Default)]
pub(crate) struct RenderedMqtt {
    pub(crate) host: Option<Rendered>,
    pub(crate) port: Option<Port>,
    pub(crate) username: Option<Rendered>,
    pub(crate) password: Option<Rendered>,
    pub(crate) tls: Option<RenderedTls>,
}

impl fmt::Debug for RenderedMqtt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderedMqtt")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field(
                "password",
                &self
                    .password
                    .as_ref()
                    .map(|_| crate::secrets::REDACTED_PLACEHOLDER),
            )
            .field("tls", &self.tls)
            .finish()
    }
}

impl RenderedMqtt {
    /// Merge `other` (consumed) into self. Fields present in `other`
    /// override self. When both sides carry a TLS section, it is merged
    /// per field via [`RenderedTls::merge_from`] rather than replaced.
    pub(crate) fn merge_from(&mut self, other: Self) {
        self.host = other.host.or_else(|| self.host.take());
        self.port = other.port.or(self.port);
        self.username = other.username.or_else(|| self.username.take());
        self.password = other.password.or_else(|| self.password.take());
        match (&mut self.tls, other.tls) {
            (Some(base), Some(over)) => base.merge_from(over),
            (None, Some(t)) => self.tls = Some(t),
            _ => {}
        }
    }

    /// Resolve to concrete connection parameters, consuming `self`.
    /// Defaults: unset `host` becomes `Rendered::EMPTY` (callers must
    /// reject empty hosts), unset `port` becomes 8883 when TLS is
    /// present, else 1883. Returns `Err` only when TLS is present but
    /// `ca_cert` is unset. An unpaired `cert`/`key` or
    /// `pkcs12`/`pkcs12_password` half is silently dropped here --
    /// pairing is enforced separately by [`validate_tls`].
    pub(crate) fn resolve(self) -> Result<ResolvedMqtt> {
        let tls = match self.tls {
            Some(t) => {
                let ca_cert = t.ca_cert.ok_or_else(|| {
                    anyhow::anyhow!(
                        "[mqtt.tls] requires 'ca_cert' (path to a CA certificate PEM file)"
                    )
                })?;
                Some(ResolvedTls {
                    ca_cert,
                    #[cfg(feature = "rustls")]
                    client_auth: match (t.cert, t.key) {
                        (Some(c), Some(k)) => Some((c, k)),
                        _ => None,
                    },
                    #[cfg(feature = "native-tls")]
                    pkcs12_identity: match (t.pkcs12, t.pkcs12_password) {
                        (Some(f), Some(pw)) => Some((f, pw)),
                        _ => None,
                    },
                })
            }
            None => None,
        };

        let default_port = if tls.is_some() {
            DEFAULT_TLS_PORT
        } else {
            DEFAULT_PLAIN_PORT
        };

        Ok(ResolvedMqtt {
            host: self.host.unwrap_or(Rendered::EMPTY),
            port: self.port.unwrap_or(default_port),
            username: self.username,
            password: self.password,
            tls,
        })
    }
}

/// Finalized TLS settings (`pkcs12_password` rendered at load time);
/// structural validation runs on this shape.
#[derive(Default)]
pub(crate) struct RenderedTls {
    /// As in `TlsSettings::ca_cert`; the path passes through unchanged.
    pub(crate) ca_cert: Option<PathBuf>,
    /// As in `TlsSettings::cert`; the path passes through unchanged.
    #[cfg(feature = "rustls")]
    pub(crate) cert: Option<PathBuf>,
    /// As in `TlsSettings::key`; the path passes through unchanged.
    #[cfg(feature = "rustls")]
    pub(crate) key: Option<PathBuf>,
    /// As in `TlsSettings::pkcs12`; the path passes through unchanged.
    #[cfg(feature = "native-tls")]
    pub(crate) pkcs12: Option<PathBuf>,
    /// As in `TlsSettings::pkcs12_password`, after load-time rendering.
    #[cfg(feature = "native-tls")]
    pub(crate) pkcs12_password: Option<Rendered>,
}

impl fmt::Debug for RenderedTls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("RenderedTls");
        debug.field("ca_cert", &self.ca_cert);
        #[cfg(feature = "rustls")]
        {
            debug.field("cert", &self.cert).field("key", &self.key);
        }
        #[cfg(feature = "native-tls")]
        {
            debug.field("pkcs12", &self.pkcs12).field(
                "pkcs12_password",
                &self
                    .pkcs12_password
                    .as_ref()
                    .map(|_| crate::secrets::REDACTED_PLACEHOLDER),
            );
        }
        debug.finish()
    }
}

impl RenderedTls {
    /// Merge `other` (consumed) into self. Fields present in `other` override self.
    pub(crate) fn merge_from(&mut self, other: Self) {
        self.ca_cert = other.ca_cert.or_else(|| self.ca_cert.take());
        #[cfg(feature = "rustls")]
        {
            self.cert = other.cert.or_else(|| self.cert.take());
            self.key = other.key.or_else(|| self.key.take());
        }
        #[cfg(feature = "native-tls")]
        {
            self.pkcs12 = other.pkcs12.or_else(|| self.pkcs12.take());
            self.pkcs12_password = other
                .pkcs12_password
                .or_else(|| self.pkcs12_password.take());
        }
    }
}

/// Resolved MQTT connection parameters after merging, CLI overrides, and defaulting.
pub(crate) struct ResolvedMqtt {
    pub(crate) host: Rendered,
    pub(crate) port: Port,
    pub(crate) username: Option<Rendered>,
    pub(crate) password: Option<Rendered>,
    pub(crate) tls: Option<ResolvedTls>,
}

impl fmt::Debug for ResolvedMqtt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedMqtt")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field(
                "password",
                &self
                    .password
                    .as_ref()
                    .map(|_| crate::secrets::REDACTED_PLACEHOLDER),
            )
            .field("tls", &self.tls)
            .finish()
    }
}

/// TLS configuration after resolution. File paths are carried as-is;
/// file contents are read at connect time in `setup_mqtt()`.
pub(crate) struct ResolvedTls {
    pub(crate) ca_cert: PathBuf,
    /// `(certificate path, private-key path)` -- order is significant.
    #[cfg(feature = "rustls")]
    pub(crate) client_auth: Option<(PathBuf, PathBuf)>,
    /// `(PKCS12 file path, rendered password)` -- order is significant.
    #[cfg(feature = "native-tls")]
    pub(crate) pkcs12_identity: Option<(PathBuf, Rendered)>,
}

impl fmt::Debug for ResolvedTls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("ResolvedTls");
        debug.field("ca_cert", &self.ca_cert);
        #[cfg(feature = "rustls")]
        {
            debug.field("client_auth", &self.client_auth);
        }
        #[cfg(feature = "native-tls")]
        {
            debug.field(
                "pkcs12_identity",
                &self
                    .pkcs12_identity
                    .as_ref()
                    .map(|(p, _)| (p, crate::secrets::REDACTED_PLACEHOLDER)),
            );
        }
        debug.finish()
    }
}

/// Validate structural constraints on TLS settings.
/// Called after merging all config files and applying CLI overrides.
pub(crate) fn validate_tls(tls: &RenderedTls) -> Result<()> {
    if tls.ca_cert.is_none() {
        bail!("[mqtt.tls] requires 'ca_cert' (path to a CA certificate PEM file)");
    }
    #[cfg(feature = "rustls")]
    {
        let has_cert = tls.cert.is_some();
        let has_key = tls.key.is_some();
        if has_cert != has_key {
            bail!("[mqtt.tls] 'cert' and 'key' must both be set or both absent");
        }
    }
    #[cfg(feature = "native-tls")]
    {
        if let Some(pkcs12) = &tls.pkcs12
            && tls.pkcs12_password.is_none()
        {
            bail!(
                "[mqtt.tls] 'pkcs12_password' is required when 'pkcs12' is set (path: {})",
                pkcs12.display()
            );
        }
    }
    Ok(())
}
