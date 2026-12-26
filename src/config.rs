//! Configuration loading for mqtt2dbus.
//!
//! Pipeline: raw `Config` -> per-file `finalize` -> `FinalizedConfig`
//! (merged across files) -> CLI overrides + `validate_tls` -> `resolve`
//! -> `ResolvedMqtt`. Values rendered at load time are finalized through
//! minijinja; per-message and click-time rendering stay as `Template`s.

use anyhow::{Context, Result, bail};
use clap::Parser;
use minijinja::Value;
use serde::{Deserialize, Deserializer, de::Error as DeError};
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    path::PathBuf,
    str::FromStr,
};
use tracing::{debug, warn};

use crate::path::DottedPath;
use crate::render::{ArgTemplate, LoadEnvironment, UrlTemplate};
use crate::template::{Rendered, Template};
use crate::urlpolicy::{AllowedHosts, HostTemplate};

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
    fn finalize(self, env: &LoadEnvironment) -> Result<RenderedMqtt> {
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

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    #[serde(default)]
    pub(crate) settings: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub(crate) topics: Vec<Topic>,
    #[serde(default)]
    pub(crate) mqtt: MqttSettings,
    /// Exact-host allow-list for image fetches and click-time action URLs.
    /// Entries are minijinja templates, expanded at load time through the
    /// load-time environment; each rendered value must be a bare hostname.
    /// Absent or empty means no restriction.
    #[serde(default)]
    pub(crate) allowed_hosts: Option<Vec<HostTemplate>>,
}

/// Finalized merge unit: [`Config::finalize_file`] output, merged across
/// config files by [`FinalizedConfig::merge_from`]. `settings` values and
/// MQTT connection fields are rendered at load time; each topic carries
/// its icon, resolved at load time. All other topic fields are left
/// as-is: `Template`s for per-message or click-time rendering, plus
/// literal/typed fields (`command`, publish `topic`, `DottedPath`s)
/// that are never rendered.
#[derive(Debug, Default)]
pub(crate) struct FinalizedConfig {
    pub(crate) settings: HashMap<String, serde_json::Value>,
    pub(crate) topics: Vec<FinalizedTopic>,
    pub(crate) mqtt: RenderedMqtt,
    pub(crate) allowed_hosts: Option<AllowedHosts>,
}

/// A topic rule after load-time finalization: the rule itself plus the
/// values resolved through the load-time environment. Fields on `rule`
/// remain templates for per-message or click-time rendering (or are never
/// rendered); the load-time-resolved values live in [`Resolved`].
#[derive(Debug)]
pub(crate) struct FinalizedTopic {
    pub(crate) rule: Topic,
    pub(crate) resolved: Resolved,
}

/// Values rendered once at config load time through the load-time
/// environment, with no payload context. As opposed to the templates on
/// [`FinalizedTopic::rule`], which render per message or at click time.
#[derive(Debug)]
pub(crate) struct Resolved {
    /// `None` when no usable icon was provided: the field is unset or
    /// rendered to empty (daemon default).
    pub(crate) icon: Option<Rendered>,
}

impl Resolved {
    /// Render the topic's icon through the load-time environment with no
    /// payload context. An absent icon, or one rendering to empty, yields
    /// `None`; a render failure aborts with the topic pattern as context.
    pub(crate) fn new(topic: &Topic, env: &LoadEnvironment) -> Result<Self> {
        let icon = match &topic.icon {
            Some(template) => {
                let rendered = template
                    .render(env)
                    .with_context(|| format!("topic '{}': icon", topic.pattern))?;
                if rendered.as_str().is_empty() {
                    warn!(
                        pattern = topic.pattern.as_str(),
                        "topic icon rendered to empty string — icons render at \
                         config load time; payload variables no longer apply, use \
                         env('...') or read('...')"
                    );
                    None
                } else {
                    Some(rendered)
                }
            }
            None => None,
        };
        Ok(Self { icon })
    }
}

impl FinalizedConfig {
    /// Merge another (later) finalized config into self (consumed).
    /// - settings: union (later wins on key conflict)
    /// - topics: append
    /// - mqtt: per-field override
    /// - allowed_hosts: later file wins only when it contains the field
    pub(crate) fn merge_from(&mut self, other: Self) {
        for (k, v) in other.settings {
            self.settings.insert(k, v);
        }
        self.topics.extend(other.topics);
        self.mqtt.merge_from(other.mqtt);
        self.allowed_hosts = other.allowed_hosts.or_else(|| self.allowed_hosts.take());
    }
}

impl Config {
    /// Validate and render one raw config file into its `FinalizedConfig`
    /// merge unit. Validates topic patterns, event-key / `renotify_on` /
    /// `retain` / `ignore` fields, and MQTT publish topics; renders only
    /// string `settings` values, MQTT connection fields (with a
    /// `Value::UNDEFINED` context), `allowed_hosts` entries, and each
    /// topic's icon through the load-time environment. All other topic
    /// fields stay as `Template`s for per-message or click-time rendering.
    /// Any validation or render failure aborts with field context; nothing
    /// is partially finalized.
    fn finalize_file(self, env: &LoadEnvironment) -> Result<FinalizedConfig> {
        for topic in &self.topics {
            validate_topic_pattern(&topic.pattern)?;
            validate_topic_event_fields(topic)?;
            for action in &topic.actions {
                if let Action::Mqtt(mqtt) = &action.action {
                    validate_publish_topic(&mqtt.topic)
                        .map_err(anyhow::Error::msg)
                        .with_context(|| {
                            format!(
                                "topic '{}': invalid mqtt action publish topic",
                                topic.pattern
                            )
                        })?;
                }
            }
        }

        let mut settings = self.settings;
        for (key, value) in settings.iter_mut() {
            if let serde_json::Value::String(s) = value {
                let had_template_syntax = s.contains("{{");
                let rendered = env
                    .environment()
                    .render_str(s, &Value::UNDEFINED)
                    .with_context(|| format!("failed to render setting '{}'", key))?;
                if had_template_syntax && rendered.is_empty() {
                    warn!(
                        setting = %key,
                        "setting contained template syntax but rendered to empty string — \
                         did you mean to use env('...') or read('...')?"
                    );
                }
                *s = rendered;
                debug!(setting = %key, "resolved setting");
            }
        }

        let mqtt = self.mqtt.finalize(env)?;

        // allowed_hosts entries are expanded through the load-time
        // environment; each rendered value must be a bare hostname.
        let allowed_hosts = self
            .allowed_hosts
            .map(|templates| {
                AllowedHosts::from_templates(templates, env)
                    .context("failed to finalize allowed_hosts")
            })
            .transpose()?;

        // The payload is not in scope here, so an MQTT message can never
        // influence the icon (interpreted as a theme name or a file URI).
        let topics = self
            .topics
            .into_iter()
            .map(|topic| -> Result<FinalizedTopic> {
                let resolved = Resolved::new(&topic, env)?;
                Ok(FinalizedTopic {
                    rule: topic,
                    resolved,
                })
            })
            .collect::<Result<Vec<FinalizedTopic>>>()?;

        Ok(FinalizedConfig {
            settings,
            topics,
            mqtt,
            allowed_hosts,
        })
    }
}

macro_rules! action_variants {
    (
        ($first_key:literal, $first_field:ident, $first_variant:ident, $first_payload:ty)
        $(, ($key:literal, $field:ident, $variant:ident, $payload:ty))*
        $(,)?
    ) => {
        /// Config-side action: `navigate`, `exec`, or `publish`, exactly
        /// one per `LabeledAction`.
        #[derive(Clone, Debug, Deserialize)]
        pub(crate) enum Action {
            #[serde(rename = $first_key)]
            $first_variant($first_payload),
            $( #[serde(rename = $key)] $variant($payload), )*
        }

        impl<'de> Deserialize<'de> for LabeledAction {
            fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                // Explicitly capture the variant keys rather than using
                // `#[serde(flatten)]` on the enum: the flattened deserializer
                // buffers the remaining entries, and the externally tagged enum
                // deserializer does not drain that buffer, so a second variant
                // key would be silently dropped instead of rejected.
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Helper {
                    label: Template,
                    #[serde(rename = $first_key)]
                    $first_field: Option<$first_payload>,
                    $( #[serde(rename = $key)] $field: Option<$payload>, )*
                }
                let helper = Helper::deserialize(deserializer)?;
                let count = helper.$first_field.is_some() as usize
                    $( + helper.$field.is_some() as usize )*;
                if count != 1 {
                    let keys: [&str; _] = [$first_key, $($key),*];
                    let quoted: Vec<String> =
                        keys.iter().map(|key| format!("'{key}'")).collect();
                    let list = match quoted.split_last() {
                        Some((last, rest)) if rest.is_empty() => last.clone(),
                        Some((last, rest)) if rest.len() == 1 => {
                            format!("{} or {}", rest[0], last)
                        }
                        Some((last, rest)) => format!("{}, or {}", rest.join(", "), last),
                        None => String::new(),
                    };
                    return Err(DeError::custom(format!(
                        "action must have exactly one of {list}"
                    )));
                }
                let action = if let Some($first_field) = helper.$first_field {
                    Action::$first_variant($first_field)
                } $( else if let Some($field) = helper.$field {
                    Action::$variant($field)
                } )* else {
                    unreachable!("exactly one variant was present (count checked above)")
                };
                Ok(Self {
                    label: helper.label,
                    action,
                })
            }
        }
    };
}

/// Action button: the label is rendered per message; the action payload
/// is rendered at click time.
#[derive(Debug)]
pub(crate) struct LabeledAction {
    pub(crate) label: Template,
    pub(crate) action: Action,
}

action_variants! {
    ("navigate", navigate, Url, UrlTemplate),
    ("exec", exec, Command, CommandAction),
    ("publish", publish, Mqtt, MqttAction),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommandAction {
    /// Executable to spawn. Required; never template-rendered, by design:
    /// rendering it would allow payload-controlled binary substitution.
    /// `args` ARE rendered; see [`Action::to_executable`].
    pub(crate) command: String,
    /// Args for the command, rendered through minijinja with the MQTT
    /// payload as context at click time. An arg whose template does not
    /// start with `-` may not render to something starting with `-`
    /// (literal-prefix rule; enforced in `ArgTemplate::render`).
    #[serde(default)]
    pub(crate) args: Vec<ArgTemplate>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MqttAction {
    /// Publish topic: a literal string, never template-rendered (plain
    /// `String`, not `Template`), so a payload cannot steer the publish
    /// destination. Validated at load time by
    /// [`validate_publish_topic`].
    pub(crate) topic: String,
    /// Payload template, rendered at click time against the retained
    /// payload (like the `navigate` URL template and command `args`).
    pub(crate) payload: Template,
}

/// Default MQTT port when TLS is not active.
const DEFAULT_PLAIN_PORT: Port = Port(1883);
/// Default MQTT port when TLS is active.
const DEFAULT_TLS_PORT: Port = Port(8883);

/// A validated MQTT port. Port 0 is the only invalid value (the `u16`
/// representation bounds the rest of the range), and every construction
/// path — [`TryFrom<u16>`], [`FromStr`], and [`Deserialize`] — rejects it,
/// so an invalid port is unrepresentable in this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Port(u16);

impl Port {
    /// The inner port number, for call sites needing a raw `u16`
    /// (e.g. rumqttc's `MqttOptions::new`).
    pub(crate) fn as_u16(self) -> u16 {
        self.0
    }
}

/// Error constructing a [`Port`] from an unvalidated input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PortError {
    /// The value 0 is not a valid TCP port.
    Zero,
    /// The input could not be parsed as a port number at all.
    NotANumber(std::num::ParseIntError),
}

impl fmt::Display for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PortError::Zero => {
                write!(f, "mqtt port must be between 1 and 65535, got 0")
            }
            PortError::NotANumber(e) => write!(f, "mqtt port must be a number: {e}"),
        }
    }
}

impl std::error::Error for PortError {}

impl TryFrom<u16> for Port {
    type Error = PortError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        if value == 0 {
            return Err(PortError::Zero);
        }
        Ok(Port(value))
    }
}

impl FromStr for Port {
    type Err = PortError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let value: u16 = s.parse().map_err(PortError::NotANumber)?;
        Self::try_from(value)
    }
}

impl<'de> Deserialize<'de> for Port {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = u16::deserialize(deserializer)?;
        Self::try_from(value).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for Port {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// MQTT topic filter from a topic rule's `match` field. Never
/// template-rendered; matching is exact or trailing-`/#` wildcard, see
/// [`TopicPattern::matches`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(transparent)]
pub(crate) struct TopicPattern(String);

impl TopicPattern {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// True only for an identical topic, or when the pattern ends in `/#`
    /// and the topic is the parent or a `/`-separated descendant.
    pub(crate) fn matches(&self, topic: &str) -> bool {
        if self.0 == topic {
            return true;
        }
        if let Some(prefix) = self.0.strip_suffix("/#") {
            topic == prefix || topic.starts_with(&format!("{prefix}/"))
        } else {
            false
        }
    }
}

impl fmt::Display for TopicPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for TopicPattern {
    fn from(s: &str) -> Self {
        TopicPattern(s.to_string())
    }
}

impl From<String> for TopicPattern {
    fn from(s: String) -> Self {
        TopicPattern(s)
    }
}

/// A topic rule. Per-message rendering is implemented in [`crate::render`].
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Topic {
    /// MQTT topic pattern (exact match or trailing `/#` wildcard).
    ///
    /// Only `title`, `body`, `image`, `app_name`, action labels, command
    /// `args`, and publish payloads are rendered from the message payload;
    /// `pattern`, `icon`, `command`, publish `topic`, and the event-field
    /// paths are not. Every message this pattern receives must therefore
    /// share one payload schema for the rendered fields: templates over a
    /// different schema render empty or undefined, and actions may end up
    /// wrong. Use narrowly-targeted topics per payload type.
    #[serde(rename = "match")]
    pub(crate) pattern: TopicPattern,
    pub(crate) title: Template,
    pub(crate) body: Template,
    #[serde(default)]
    pub(crate) image: Option<Template>,
    #[serde(default)]
    pub(crate) actions: Vec<LabeledAction>,
    /// App name shown in the notification center (rendered through minijinja).
    /// Defaults to "mqtt2dbus" when omitted.
    #[serde(default)]
    pub(crate) app_name: Option<Template>,
    /// Icon, resolved once at config load time through the load-time
    /// environment (see [`IconTemplate`]); payload variables do not apply.
    /// When omitted or rendered to empty, the notification daemon's
    /// default icon is used.
    #[serde(default)]
    pub(crate) icon: Option<IconTemplate>,
    /// Dotted path (e.g. `after.id`) identifying the event within the topic.
    /// When set, repeat messages for an already-notified key are suppressed
    /// unless a `renotify_on` value changed since the last emit.
    ///
    /// Like the other payload paths in a topic rule, this key assumes the
    /// schema noted on [`pattern`](Self::pattern); on a topic matching mixed
    /// schemas, messages whose key does not resolve are still emitted
    /// (no dedup applies).
    #[serde(default)]
    pub(crate) event_key: Option<DottedPath>,
    /// Dotted paths whose values trigger a re-notification when they differ
    /// from their values at the last emit for the same event key.
    /// Requires `event_key`.
    #[serde(default)]
    pub(crate) renotify_on: Vec<DottedPath>,
    /// Selects which observed payload click-time action rendering uses for
    /// live notifications of this topic's event key. Defaults to `last`.
    /// Requires `event_key`. Consumed by [`crate::active::ActiveEvents`].
    #[serde(default)]
    pub(crate) retain: Option<RetainStrategy>,
    /// Payload deny-list: dotted paths (e.g. `after.data.person`) mapped to
    /// string literals. A message whose value at any listed path is exactly
    /// (case-sensitive) one of the listed strings is suppressed before
    /// dedup and observation recording. Missing or non-string values do not
    /// suppress. Paths are not templates; literals are not patterns.
    #[serde(default)]
    pub(crate) ignore: BTreeMap<DottedPath, Vec<String>>,
}

/// Config-side icon template. Rendered exactly once, at config load time,
/// through the load-time environment with no payload context, so the MQTT
/// payload can never influence the value handed to the notification daemon
/// (which interprets it as a theme name or a file URI). The inner template
/// is private; [`IconTemplate::render`] is the only exit and takes no
/// context.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub(crate) struct IconTemplate(Template);

impl IconTemplate {
    #[cfg(test)]
    // Deserialization goes through the serde-transparent newtype.
    pub(crate) fn new(t: Template) -> Self {
        Self(t)
    }

    /// Render through the load-time environment with no template context.
    pub(crate) fn render(&self, env: &LoadEnvironment) -> Result<Rendered> {
        env.render(&self.0, &Value::UNDEFINED)
            .with_context(|| format!("failed to render icon template '{}'", self.0))
    }
}

/// Retention policy governing which observed payload click-time action
/// rendering uses per live notification with a resolved event key.
/// Orthogonal to `renotify_on`, which governs popup frequency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RetainStrategy {
    /// Render clicks against the payload from the first sighting of the key
    /// while that entry is live.
    First,
    /// Render clicks against the newest observed payload for the key,
    /// including payloads whose own notification was suppressed.
    #[default]
    Last,
}

impl Topic {
    /// Effective retention strategy: `Last` when `retain` is unset.
    pub(crate) fn retain_strategy(&self) -> RetainStrategy {
        self.retain.unwrap_or_default()
    }
}

/// Validate a topic's `event_key`, `renotify_on`, `retain`, and `ignore`
/// fields. `renotify_on` and `retain` require `event_key`; `ignore` does
/// not. All paths must be syntactically supported by
/// [`crate::path::validate_path`], so malformed paths fail at load time
/// instead of at runtime.
fn validate_topic_event_fields(topic: &Topic) -> Result<()> {
    // `ignore` is independent of `event_key`, so it is checked before the
    // keyless early return below.
    for (path, literals) in &topic.ignore {
        validate_event_field_path(path, &topic.pattern, "ignore")?;
        if literals.is_empty() {
            bail!(
                "topic '{}': 'ignore' path {:?} has an empty literal list",
                topic.pattern,
                path
            );
        }
    }
    if topic.event_key.is_none() {
        if !topic.renotify_on.is_empty() {
            bail!(
                "topic '{}': 'renotify_on' requires 'event_key'",
                topic.pattern
            );
        }
        if topic.retain.is_some() {
            bail!("topic '{}': 'retain' requires 'event_key'", topic.pattern);
        }
        return Ok(());
    }
    if let Some(key) = &topic.event_key {
        validate_event_field_path(key, &topic.pattern, "event_key")?;
    }
    for path in &topic.renotify_on {
        validate_event_field_path(path, &topic.pattern, "renotify_on")?;
    }
    Ok(())
}

fn validate_event_field_path(path: &DottedPath, pattern: &TopicPattern, field: &str) -> Result<()> {
    if crate::path::validate_path(path).is_err() {
        bail!(
            "topic '{}': '{}' path {:?} is not a supported path \
             (dotted segments with optional trailing [N] array indices)",
            pattern,
            field,
            path
        );
    }
    Ok(())
}

/// Validate a publish topic for an MQTT action. The topic is a static
/// literal (never rendered), so every defect is knowable at load time.
/// Rejects empty topics, wildcard characters anywhere, whitespace,
/// control characters, template delimiters, and topics longer than the
/// MQTT topic-name bound of 65535 bytes. The same rules are re-applied
/// at click time by `ExecutableMqttAction::new`. Returns a `String`
/// error rather than `anyhow::Error`, so callers map it into their
/// error type.
pub(crate) fn validate_publish_topic(topic: &str) -> Result<(), String> {
    if topic.is_empty() {
        return Err("publish topic must not be empty".into());
    }
    if topic.len() > 65535 {
        return Err(format!(
            "publish topic is {} bytes (max 65535)",
            topic.len()
        ));
    }
    if topic.chars().any(|c| c.is_whitespace()) {
        return Err(format!(
            "publish topic '{topic}' must not contain whitespace"
        ));
    }
    if topic.chars().any(|c| c.is_control()) {
        return Err("publish topic must not contain control characters".into());
    }
    if ["{{", "{%", "{#"].iter().any(|d| topic.contains(d)) {
        return Err(format!(
            "publish topic '{topic}' contains template syntax; the publish topic is a literal and is never rendered"
        ));
    }
    if topic.contains('#') || topic.contains('+') {
        return Err(format!(
            "publish topic '{topic}' must not contain wildcard characters '#' or '+'"
        ));
    }
    Ok(())
}

/// Validate that a topic pattern uses only supported wildcards.
/// Supported: exact match or trailing `/#`.
/// Rejected: `+` anywhere, bare `#`, mid-pattern `#`, multiple `#`.
/// An empty pattern is accepted: it matches only the empty topic, exactly.
fn validate_topic_pattern(pattern: &TopicPattern) -> Result<()> {
    if pattern.as_str().contains('+') {
        bail!(
            "topic pattern '{}' uses unsupported wildcard '+'; only exact match or trailing '/#' is supported",
            pattern
        );
    }
    let hash_count = pattern.as_str().matches('#').count();
    if hash_count > 1 {
        bail!(
            "topic pattern '{}' contains multiple '#' wildcards; at most one trailing '/#' is supported",
            pattern
        );
    }
    if hash_count == 1 {
        let ends_with_slash_hash = pattern.as_str().ends_with("/#");
        if !ends_with_slash_hash {
            bail!(
                "topic pattern '{}' uses '#' in an unsupported position; only a trailing '/#' wildcard is supported",
                pattern
            );
        }
    }
    Ok(())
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
            mqtt.password = Some(Rendered::literal(password.clone()));
        }
        if let Some(path) = &self.password_file {
            let content = crate::secrets::TextReader::secret_file()
                .read_async(path)
                .await
                .with_context(|| format!("Failed to read password file '{}'", path.display()))?;
            mqtt.password = Some(Rendered::literal(content.trim_end_matches('\n')));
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
                    tls.pkcs12_password = Some(Rendered::literal(pw.clone()));
                }
            }
        }

        Ok(())
    }
}

/// Read, parse, finalize, and merge config files in the given order.
/// Format is chosen by exact, case-sensitive extension: `.toml` or
/// `.json` only. Per-file finalization renders settings, MQTT fields,
/// `allowed_hosts`, and icons and validates topic patterns, event
/// fields, and publish topics. Merge: settings union (later wins),
/// topics appended, MQTT per-field override, `allowed_hosts` replaced
/// only when the later file sets it. The first unreadable, unparseable,
/// or invalid file aborts the whole load -- no partial config is
/// returned. Empty `paths` is an error.
pub(crate) fn load_config_files(
    paths: &[PathBuf],
    env: &LoadEnvironment,
) -> Result<FinalizedConfig> {
    if paths.is_empty() {
        bail!("no config files specified");
    }

    let mut merged = FinalizedConfig::default();

    for path in paths {
        let extension = path.extension().and_then(|e| e.to_str()).ok_or_else(|| {
            anyhow::anyhow!(
                "config file '{}' has no file extension; expected .toml or .json",
                path.display()
            )
        })?;

        let raw = crate::secrets::TextReader::config_file()
            .read(path)
            .with_context(|| format!("failed to read config file: {}", path.display()))?;

        let config: Config = match extension {
            "toml" => toml::from_str(&raw)
                .with_context(|| format!("failed to parse TOML config '{}': ", path.display()))?,
            "json" => serde_json::from_str(&raw)
                .with_context(|| format!("failed to parse JSON config '{}': ", path.display()))?,
            other => bail!(
                "unsupported config file extension '.{}' for '{}'; expected .toml or .json",
                other,
                path.display()
            ),
        };

        let finalized = Config::finalize_file(config, env)
            .with_context(|| format!("failed to finalize config '{}'", path.display()))?;

        merged.merge_from(finalized);
    }

    Ok(merged)
}

/// Resolve the list of config file paths to load.
///
/// Priority: `--config-file` flags, then the `MQTT2DBUS_CONFIG` env var,
/// then the default `<config_dir>/mqtt2dbus/config.toml`. Errors when no
/// explicit path is given and no config directory can be determined, so
/// the caller fails at startup instead of loading from a surprising
/// relative path.
pub(crate) fn resolve_config_paths(
    cli: &Cli,
    env_config_path: Option<String>,
) -> Result<Vec<PathBuf>> {
    if !cli.config_files.is_empty() {
        return Ok(cli.config_files.clone());
    }
    if let Some(path) = env_config_path {
        return Ok(vec![PathBuf::from(path)]);
    }
    Ok(vec![default_config_path(dirs::config_dir())?])
}

/// Default config path under the platform config directory.
///
/// Errors when `config_dir` is `None`, since there is no sensible default
/// location to fall back to.
fn default_config_path(config_dir: Option<PathBuf>) -> Result<PathBuf> {
    let Some(dir) = config_dir else {
        bail!(
            "no config directory could be determined and no explicit config file was given; set --config-file or MQTT2DBUS_CONFIG"
        );
    };
    Ok(dir.join("mqtt2dbus").join("config.toml"))
}

#[cfg(test)]
mod tests;
