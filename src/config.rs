//! Configuration loading for mqtt2dbus.
//!
//! Pipeline: raw `Config` -> per-file `finalize` -> `FinalizedConfig`
//! (merged across files) -> CLI overrides + `validate_tls` -> `resolve`
//! -> `ResolvedMqtt`. Values rendered at load time are finalized through
//! minijinja; per-message and click-time rendering stay as `Template`s.

use anyhow::{Context, Result, bail};
use minijinja::Value;
use serde::Deserialize;
use std::{collections::HashMap, path::PathBuf};
use tracing::{debug, warn};

use crate::render::LoadEnvironment;
use crate::template::Rendered;
use crate::urlpolicy::{AllowedHosts, HostTemplate};

mod cli;

pub(crate) use cli::Cli;

mod mqtt;

pub(crate) use mqtt::{MqttSettings, RenderedMqtt, ResolvedMqtt, ResolvedTls, validate_tls};

mod topic;

pub(crate) use topic::{
    Action, CommandAction, LabeledAction, MqttAction, RetainStrategy, Topic,
    validate_publish_topic, validate_topic_event_fields, validate_topic_pattern,
};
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
