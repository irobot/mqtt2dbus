use anyhow::{Context, Result, bail};
use clap::Parser;
use minijinja::{Environment, Value};
use serde::Deserialize;
use std::{collections::HashMap, path::PathBuf};
use tracing::{debug, warn};

#[derive(Parser, Default)]
#[command(name = "mqtt2dbus", about = "MQTT → D-Bus notification bridge")]
pub struct Cli {
    /// Path to config file
    #[arg(short, long = "config-file")]
    pub config_file: Option<PathBuf>,

    /// Path to a JSON config file (alternative to --config-file)
    #[arg(long = "config-json-file", conflicts_with = "config_file")]
    pub config_json_file: Option<PathBuf>,

    /// MQTT broker host (overrides config)
    #[arg(long = "mqtt-host")]
    pub host: Option<String>,

    /// MQTT broker port (overrides config)
    #[arg(long = "mqtt-port")]
    pub port: Option<u16>,

    /// MQTT username (overrides config)
    #[arg(long = "mqtt-username")]
    pub username: Option<String>,

    /// MQTT password (overrides config)
    #[arg(long = "mqtt-password", conflicts_with = "password_file")]
    pub password: Option<String>,

    /// Path to a file containing the MQTT password (overrides config; mutually exclusive with --mqtt-password)
    #[arg(long = "mqtt-password-file", conflicts_with = "password")]
    pub password_file: Option<PathBuf>,

    /// Path to a JSON file containing extra settings (overrides config.toml `[settings]`)
    #[arg(long = "settings-json-file")]
    pub settings_json_file: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MqttSettings {
    #[serde(default)]
    pub broker: String,
    #[serde(default = "default_mqtt_port")]
    pub port: u16,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

impl Default for MqttSettings {
    fn default() -> Self {
        Self {
            broker: String::new(),
            port: 1883,
            username: None,
            password: None,
        }
    }
}

fn default_mqtt_port() -> u16 {
    1883
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub settings: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub topics: Vec<Topic>,
    #[serde(default)]
    pub mqtt: MqttSettings,
}

#[derive(Debug, Deserialize)]
pub struct LabeledAction {
    pub label: String,
    #[serde(flatten)]
    pub config: Action,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum Action {
    Url(UrlAction),
    Command(CommandAction),
}

/// Schema-based open via xdg-open (e.g. in browser).
/// `deny_unknown_fields` so a config with both `url` and `command`
/// is rejected instead of silently matching the first variant
/// and dropping the other key.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UrlAction {
    pub url: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandAction {
    /// if present, spawn this
    pub command: String,
    /// Args for the command. These are rendered through minijinja with the
    /// MQTT payload as context, so their values are attacker-influenced.
    /// The invoked program should treat them as untrusted input.
    #[serde(default)]
    pub args: Vec<String>,
}

/// A topic rule. Per-message rendering is implemented in [`crate::render`].
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Topic {
    /// MQTT topic pattern (exact or trailing # wildcard)
    #[serde(rename = "match")]
    pub pattern: String,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub actions: Vec<LabeledAction>,
    /// App name shown in the notification center (rendered through minijinja).
    /// Defaults to "mqtt2dbus" when omitted.
    #[serde(default)]
    pub app_name: Option<String>,
    /// Icon name for the notification (rendered through minijinja).
    /// Defaults to "" (theme/default icon) when omitted.
    #[serde(default)]
    pub icon: Option<String>,
}

/// Validate that a topic pattern uses only supported wildcards.
/// Supported: exact match or trailing `/#`.
/// Rejected: `+` anywhere, bare `#`, mid-pattern `#`, multiple `#`.
fn validate_topic_pattern(pattern: &str) -> Result<()> {
    if pattern.contains('+') {
        bail!(
            "topic pattern '{}' uses unsupported wildcard '+'; only exact match or trailing '/#' is supported",
            pattern
        );
    }
    let hash_count = pattern.matches('#').count();
    if hash_count > 1 {
        bail!(
            "topic pattern '{}' contains multiple '#' wildcards; at most one trailing '/#' is supported",
            pattern
        );
    }
    if hash_count == 1 {
        let ends_with_slash_hash = pattern.ends_with("/#");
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
    /// Load settings from a JSON file and merge into the given map.
    /// Keys in the JSON file override existing keys (CLI takes precedence).
    pub fn apply_settings_override(
        &self,
        settings: &mut HashMap<String, serde_json::Value>,
    ) -> Result<()> {
        if let Some(path) = &self.settings_json_file {
            let raw = std::fs::read_to_string(path).with_context(|| {
                format!("Failed to read settings JSON file: {}", path.display())
            })?;
            let extra: HashMap<String, serde_json::Value> = serde_json::from_str(&raw)
                .with_context(|| {
                    format!(
                        "Failed to parse settings JSON file '{}' — expected a JSON object",
                        path.display()
                    )
                })?;
            debug!("Merging {} setting(s) from {}", extra.len(), path.display());
            for (key, value) in extra {
                if settings.contains_key(&key) {
                    debug!("setting '{}' overridden by --settings-json-file", key);
                }
                settings.insert(key, value);
            }
        }
        Ok(())
    }

    /// Cli-provided values override config file values
    pub fn apply_overrides(&self, mqtt: &mut MqttSettings) -> Result<()> {
        if let Some(host) = &self.host {
            mqtt.broker = host.clone();
        }
        if let Some(port) = self.port {
            mqtt.port = port;
        }
        if let Some(username) = &self.username {
            mqtt.username = Some(username.clone());
        }
        if let Some(password) = &self.password {
            mqtt.password = Some(password.clone());
        }
        if let Some(path) = &self.password_file {
            let content = std::fs::read_to_string(path)
                .with_context(|| format!("Failed to read password file: {}", path.display()))?;
            mqtt.password = Some(content.trim_end_matches('\n').to_string());
        }
        Ok(())
    }
}

impl Config {
    /// Load config from a TOML file, rendering settings and mqtt credentials through
    /// the provided minijinja environment (resolves `{{ env('VAR') }}` references).
    /// Convenience wrapper for tests; production uses [`ConfigSource::load`].
    #[cfg(test)]
    pub fn load(path: &std::path::Path, env: &Environment<'_>) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read config: {}", path.display()))?;

        let config: Config = toml::from_str(&raw).context("Failed to parse config TOML")?;
        Self::finalize(config, env)
    }

    fn finalize(mut config: Self, env: &Environment<'_>) -> Result<Self> {
        // Validate topic patterns at load time.
        for topic in &config.topics {
            validate_topic_pattern(&topic.pattern)?;
        }

        // Render settings values through minijinja (resolves {{ env('VAR') }}).
        // Only string variants are rendered; non-string values pass through unchanged.
        for (key, value) in config.settings.iter_mut() {
            if let serde_json::Value::String(s) = value {
                let had_template_syntax = s.contains("{{");
                let rendered = env
                    .render_str(s, &Value::UNDEFINED)
                    .with_context(|| format!("failed to render setting '{}'", key))?;
                if had_template_syntax && rendered.is_empty() {
                    warn!(
                        "setting '{}' contained template syntax but rendered to empty string — \
                         did you mean to use env('...') or read('...')?",
                        key
                    );
                }
                *s = rendered;
                debug!("resolved setting '{}'", key);
            }
        }

        // Render mqtt settings through minijinja.
        if !config.mqtt.broker.is_empty() {
            config.mqtt.broker = env
                .render_str(&config.mqtt.broker, &Value::UNDEFINED)
                .with_context(|| "failed to render mqtt broker")?;
        }
        if let Some(ref mut user) = config.mqtt.username {
            *user = env
                .render_str(user, &Value::UNDEFINED)
                .with_context(|| "failed to render mqtt username")?;
        }
        if let Some(ref mut pass) = config.mqtt.password {
            *pass = env
                .render_str(pass, &Value::UNDEFINED)
                .with_context(|| "failed to render mqtt password")?;
        }

        Ok(config)
    }
}

/// Source of a config file: TOML or JSON.
#[derive(Debug)]
pub enum ConfigSource {
    Toml(PathBuf),
    Json(PathBuf),
}

impl std::fmt::Display for ConfigSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigSource::Toml(path) => write!(f, "TOML config at {}", path.display()),
            ConfigSource::Json(path) => write!(f, "JSON config at {}", path.display()),
        }
    }
}

impl ConfigSource {
    /// Read the file, deserialize (TOML or JSON), and finalize.
    pub fn load(self, env: &Environment<'_>) -> Result<Config> {
        let path = match &self {
            ConfigSource::Toml(p) | ConfigSource::Json(p) => p,
        };
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read config: {}", path.display()))?;
        let config: Config = match self {
            ConfigSource::Toml(_) => toml::from_str(&raw).context("Failed to parse config TOML")?,
            ConfigSource::Json(_) => {
                serde_json::from_str(&raw).context("Failed to parse config JSON")?
            }
        };
        Config::finalize(config, env)
    }
}

/// Simple MQTT-style topic matching:
/// - Exact match
/// - Trailing `/#` matches the parent and all children
pub fn topic_matches(pattern: &str, topic: &str) -> bool {
    if pattern == topic {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix("/#") {
        topic == prefix || topic.starts_with(&format!("{prefix}/"))
    } else {
        false
    }
}

/// Resolve the config source: CLI JSON flag > CLI TOML flag > env var > default.
pub fn resolve_config_source(cli: &Cli, env_config_path: Option<String>) -> ConfigSource {
    if let Some(path) = &cli.config_json_file {
        return ConfigSource::Json(path.clone());
    }
    let path = cli
        .config_file
        .clone()
        .or(env_config_path.map(PathBuf::from))
        .unwrap_or_else(|| {
            dirs::config_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("mqtt2dbus")
                .join("config.toml")
        });
    ConfigSource::Toml(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    // MQTT topic validation

    #[test]
    fn test_exact_match() {
        assert!(topic_matches("frigate/events", "frigate/events"));
        assert!(!topic_matches("frigate/events", "frigate/other"));
    }

    #[test]
    fn test_wildcard_match() {
        assert!(topic_matches(
            "homeassistant/notifications/#",
            "homeassistant/notifications/kitchen"
        ));
        assert!(topic_matches(
            "homeassistant/notifications/#",
            "homeassistant/notifications"
        ));
        assert!(!topic_matches(
            "homeassistant/notifications/#",
            "homeassistant/something/else"
        ));
    }

    #[test]
    fn test_wildcard_nested_match() {
        // `/#` should match all descendants, not just direct children
        assert!(topic_matches("frigate/events/#", "frigate/events/camera1"));
        assert!(topic_matches(
            "frigate/events/#",
            "frigate/events/camera1/subdir"
        ));
    }

    #[test]
    fn test_wildcard_prefix_boundary() {
        // Must not match similarly-prefixed topics that aren't real children
        assert!(!topic_matches("frigate/events/#", "frigate/events-other"));
        assert!(!topic_matches("frigate/events/#", "frigate"));
    }

    // Config source resolution

    #[test]
    fn test_resolve_config_source_json_flag_wins() {
        let cli = Cli {
            config_json_file: Some(PathBuf::from("/json/config.json")),
            ..Default::default()
        };
        assert!(matches!(
            resolve_config_source(&cli, None),
            ConfigSource::Json(ref p) if p == &PathBuf::from("/json/config.json")
        ));
    }

    #[test]
    fn test_resolve_config_source_cli_toml_flag_wins() {
        let cli = Cli {
            config_file: Some(PathBuf::from("/cli/wins.toml")),
            ..Default::default()
        };
        assert!(matches!(
            resolve_config_source(&cli, Some("/should/not/be/used.toml".into())),
            ConfigSource::Toml(ref p) if p == &PathBuf::from("/cli/wins.toml")
        ));
    }

    #[test]
    fn test_resolve_config_source_env_var() {
        let cli = Cli::default();
        assert!(matches!(
            resolve_config_source(&cli, Some("/from/env.toml".into())),
            ConfigSource::Toml(ref p) if p == &PathBuf::from("/from/env.toml")
        ));
    }

    #[test]
    fn test_resolve_config_source_default() {
        // Skip if the platform has no standard config dir.
        if dirs::config_dir().is_none() {
            return;
        }

        let cli = Cli::default();
        match resolve_config_source(&cli, None) {
            ConfigSource::Toml(path) => assert!(
                path.ends_with("mqtt2dbus/config.toml"),
                "expected default path to end with mqtt2dbus/config.toml, got: {}",
                path.display()
            ),
            other => panic!("expected ConfigSource::Toml, got: {other:?}"),
        }
    }

    // Topic deserialization
    #[test]
    fn test_topic_parses_match_key() {
        let raw = r#"
            match = "frigate/events"
            title = "Front door"
            body = "Someone is home"
        "#;
        let topic: Topic = toml::from_str(raw).unwrap();

        assert_eq!(topic.pattern, "frigate/events");
        assert_eq!(topic.title, "Front door");
        assert_eq!(topic.body, "Someone is home");
    }

    #[test]
    fn test_topic_missing_required_fields_error() {
        let no_match = r#"
        title = "t"
        body = "b"
        "#;

        let no_title = r#"
        match = "t"
        body = "b"
        "#;

        let no_body = r#"
        match = "t"
        title = "s"
        "#;

        assert!(toml::from_str::<Topic>(no_match).is_err());
        assert!(toml::from_str::<Topic>(no_title).is_err());
        assert!(toml::from_str::<Topic>(no_body).is_err());
    }

    #[test]
    fn test_topic_optional_fields_default() {
        let raw = r#"
        match = "a"
        title = "t"
        body = "b"
        "#;
        let topic: Topic = toml::from_str(raw).unwrap();

        assert!(topic.image.is_none());
        assert!(topic.actions.is_empty());
    }

    #[test]
    fn test_topic_reject_unknown_fields() {
        let raw = r#"
        match = "a"
        title = "t"
        body = "b"
        pattern = "e"
        "#;

        let result = toml::from_str::<Topic>(raw);
        let err = result.expect_err("unknown field should be rejected by deny_unknown_fields");
        assert!(
            err.to_string().contains("pattern"),
            "error message should mention the unknown field name, got: {err}"
        );
    }

    // Config deserialization

    const VALID_CONFIG: &str = r#"
        [settings]
        camera = "front_door"

        [[topics]]
        match = "frigate/events"
        title = "Front door event"
        body = "Someone is at the front door"

        [mqtt]
        broker = "localhost"
    "#;

    /// Format an error with its full cause chain. `Display` on an anyhow
    /// error shows only the outermost context, hiding the underlying
    /// deserialization/validation message we want to assert on.
    fn err_chain(err: &anyhow::Error) -> String {
        let mut msg = err.to_string();
        let mut source = err.source();
        while let Some(src) = source {
            msg.push_str(": ");
            msg.push_str(&src.to_string());
            source = src.source();
        }
        msg
    }

    /// Create a uniquely-named temp file with the given contents.
    /// The `NamedTempFile` is RAII: it's deleted when dropped, so no
    /// manual cleanup and no collisions between parallel/crashed runs.
    fn write_temp_config(contents: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().expect("failed to create temp config");
        use std::io::Write;
        file.write_all(contents.as_bytes())
            .expect("failed to write temp config");
        file
    }

    #[test]
    fn test_load_valid_config() -> Result<()> {
        let path = write_temp_config(VALID_CONFIG);
        let config = Config::load(path.path(), &Environment::new())?;

        assert_eq!(config.mqtt.broker, "localhost");
        assert_eq!(config.mqtt.port, 1883); // defaults when unset
        assert_eq!(
            config.settings.get("camera"),
            Some(&serde_json::json!("front_door"))
        );
        assert_eq!(config.topics.len(), 1);
        assert_eq!(config.topics[0].pattern, "frigate/events");
        Ok(())
    }

    #[test]
    fn test_load_missing_file() -> Result<()> {
        // Create a temp file then delete it, leaving a unique
        // non-existent path (a fixed name could exist from other runs).
        let temp = tempfile::NamedTempFile::new().expect("failed to create temp config");
        let path = temp.path().to_path_buf();
        std::fs::remove_file(&path).expect("failed to remove temp file");

        let err =
            Config::load(&path, &Environment::new()).expect_err("missing file should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("Failed to read config"),
            "expected a file-read error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_invalid_toml() -> Result<()> {
        let path = write_temp_config("this is {{{ not valid toml");
        let err = Config::load(path.path(), &Environment::new())
            .expect_err("invalid TOML should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("Failed to parse config TOML"),
            "expected a TOML parse error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_minimal_config_defaults() -> Result<()> {
        let path = write_temp_config("[settings]\n");
        let config = Config::load(path.path(), &Environment::new())?;

        assert!(config.topics.is_empty());
        assert_eq!(config.mqtt.broker, "");
        assert_eq!(config.mqtt.port, 1883);
        Ok(())
    }

    #[test]
    fn test_load_mqtt_without_broker_defaults_to_empty() -> Result<()> {
        let path = write_temp_config("[mqtt]\nport = 1883\n");
        let config = Config::load(path.path(), &Environment::new())?;

        assert_eq!(config.mqtt.broker, "");
        assert_eq!(config.mqtt.port, 1883);
        Ok(())
    }

    #[test]
    fn test_load_topic_missing_required_fields() -> Result<()> {
        let path = write_temp_config(
            "[mqtt]\nbroker = \"localhost\"\n\n[[topics]]\nmatch = \"frigate/events\"\nbody = \"hello\"\n",
        );
        let err = Config::load(path.path(), &Environment::new())
            .expect_err("topic missing `title` should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("Failed to parse config TOML"),
            "expected a TOML parse error, got: {chain}"
        );
        assert!(
            chain.contains("title"),
            "error should mention the missing `title` field, got: {chain}"
        );
        Ok(())
    }

    // Action parsing

    #[test]
    fn test_action_url() {
        let action: Action = serde_json::from_str(r#"{"url": "https://example.com"}"#).unwrap();
        let Action::Url(UrlAction { url }) = action else {
            panic!("expected Action::Url");
        };
        assert_eq!(url, "https://example.com");
    }

    #[test]
    fn test_action_command_with_args() {
        let action: Action = serde_json::from_str(
            r#"{"command": "somecommand", "args": ["-e", "display notification"]}"#,
        )
        .unwrap();
        let Action::Command(CommandAction { command, args }) = action else {
            panic!("expected Action::Command");
        };
        assert_eq!(command, "somecommand");
        assert_eq!(
            args,
            vec!["-e".to_string(), "display notification".to_string()]
        );
    }

    #[test]
    fn test_action_command_without_args() {
        // Requires #[serde(default)] on args in the Command variant.
        let action: Action = serde_json::from_str(r#"{"command": "mpv"}"#).unwrap();
        let Action::Command(CommandAction { command, args }) = action else {
            panic!("expected Action::Command");
        };
        assert_eq!(command, "mpv");
        assert!(args.is_empty());
    }

    #[test]
    fn test_action_requires_url_or_command() {
        let result: Result<Action, _> = serde_json::from_str(r#"{}"#);
        assert!(result.is_err());
    }

    // Action parsing — TOML (the format real configs use)

    #[test]
    fn test_load_actions_toml_both_variants() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]
                camera = "front_door"

                [[topics]]
                match = "frigate/events"
                title = "Front door event"
                body = "Someone is at the front door"

                [[topics.actions]]
                label = "Open"
                url = "https://example.com/{{ camera }}"

                [[topics.actions]]
                label = "Play"
                command = "mpv"
                args = ["{{ camera }}"]

                [mqtt]
                broker = "localhost"
            "#,
        );
        let config = Config::load(path.path(), &Environment::new())?;

        assert_eq!(config.topics.len(), 1);
        let actions = &config.topics[0].actions;
        assert_eq!(actions.len(), 2, "expected both actions to parse");

        // First action: Url variant.
        assert_eq!(actions[0].label, "Open");
        match &actions[0].config {
            Action::Url(UrlAction { url }) => {
                assert_eq!(url, "https://example.com/{{ camera }}");
            }
            other => panic!("expected Action::Url for first action, got: {other:?}"),
        }

        // Second action: Command variant with args.
        assert_eq!(actions[1].label, "Play");
        match &actions[1].config {
            Action::Command(CommandAction { command, args }) => {
                assert_eq!(command, "mpv");
                assert_eq!(args.as_slice(), ["{{ camera }}"]);
            }
            other => panic!("expected Action::Command for second action, got: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn test_load_action_with_url_and_command_rejected() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]

                [[topics]]
                match = "frigate/events"
                title = "t"
                body = "b"

                [[topics.actions]]
                label = "Both"
                url = "https://example.com"
                command = "mpv"

                [mqtt]
                broker = "localhost"
            "#,
        );
        let err = Config::load(path.path(), &Environment::new())
            .expect_err("an action with both `url` and `command` should be rejected");
        let chain = err_chain(&err);
        assert!(
            chain.contains("Failed to parse config TOML"),
            "expected a TOML parse error, got: {chain}"
        );
        Ok(())
    }

    /// Build a minijinja Environment with an `env()` function backed by
    /// the provided map — no global process env involved.
    fn test_env(vars: &[(&str, &str)]) -> Environment<'static> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let mut env = Environment::new();
        env.add_function("env", move |name: String| -> Value {
            map.get(name.as_str())
                .map(Value::from)
                .unwrap_or(Value::UNDEFINED)
        });
        env
    }

    #[test]
    fn test_load_resolves_settings_env_refs() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]
                api_key = "{{ env('API_KEY') }}"
                plain = "no_ref_here"

                [[topics]]
                match = "t"
                title = "t"
                body = "b"

                [mqtt]
                broker = "localhost"
            "#,
        );
        let env = test_env(&[("API_KEY", "resolved_value")]);
        let config = Config::load(path.path(), &env)?;

        assert_eq!(
            config.settings.get("api_key"),
            Some(&serde_json::json!("resolved_value"))
        );
        assert_eq!(
            config.settings.get("plain"),
            Some(&serde_json::json!("no_ref_here"))
        );
        Ok(())
    }

    #[test]
    fn test_load_resolves_mqtt_broker_env_ref() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]

                [[topics]]
                match = "t"
                title = "t"
                body = "b"

                [mqtt]
                broker = "{{ env('MQTT_HOST') }}"
            "#,
        );
        let env = test_env(&[("MQTT_HOST", "broker.example.com")]);
        let config = Config::load(path.path(), &env)?;

        assert_eq!(config.mqtt.broker, "broker.example.com");
        Ok(())
    }

    #[test]
    fn test_load_resolves_mqtt_password_env_ref() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]

                [[topics]]
                match = "t"
                title = "t"
                body = "b"

                [mqtt]
                broker = "localhost"
                password = "{{ env('MQTT_PASS') }}"
            "#,
        );
        let env = test_env(&[("MQTT_PASS", "s3cret")]);
        let config = Config::load(path.path(), &env)?;

        assert_eq!(config.mqtt.password.as_deref(), Some("s3cret"));
        Ok(())
    }

    #[test]
    fn test_topic_app_name_and_icon_default() {
        let raw = r#"
            match = "frigate/events"
            title = "Front door"
            body = "Someone is home"
        "#;
        let topic: Topic = toml::from_str(raw).unwrap();

        assert!(topic.app_name.is_none());
        assert!(topic.icon.is_none());
    }

    #[test]
    fn test_topic_app_name_and_icon_parsed() {
        let raw = r#"
            match = "frigate/events"
            title = "Front door"
            body = "Someone is home"
            app_name = "Frigate"
            icon = "video-camera"
        "#;
        let topic: Topic = toml::from_str(raw).unwrap();

        assert_eq!(topic.app_name.as_deref(), Some("Frigate"));
        assert_eq!(topic.icon.as_deref(), Some("video-camera"));
    }

    #[test]
    fn test_validate_pattern_exact_ok() {
        assert!(validate_topic_pattern("frigate/events").is_ok());
        assert!(validate_topic_pattern("a/b/c").is_ok());
        assert!(validate_topic_pattern("single").is_ok());
    }

    #[test]
    fn test_validate_pattern_trailing_hash_ok() {
        assert!(validate_topic_pattern("frigate/#").is_ok());
        assert!(validate_topic_pattern("a/b/c/#").is_ok());
    }

    #[test]
    fn test_validate_pattern_plus_rejected() {
        assert!(validate_topic_pattern("frigate/+").is_err());
        assert!(validate_topic_pattern("+/events").is_err());
        assert!(validate_topic_pattern("a/+/c").is_err());
    }

    #[test]
    fn test_validate_pattern_bare_hash_rejected() {
        assert!(validate_topic_pattern("#").is_err());
    }

    #[test]
    fn test_validate_pattern_mid_hash_rejected() {
        assert!(validate_topic_pattern("frigate/#/events").is_err());
        assert!(validate_topic_pattern("#/frigate/events").is_err());
    }

    #[test]
    fn test_validate_pattern_multiple_hash_rejected() {
        assert!(validate_topic_pattern("a/#/b/#").is_err());
        assert!(validate_topic_pattern("#/#").is_err());
    }

    #[test]
    fn test_load_rejects_plus_wildcard() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]

                [[topics]]
                match = "frigate/+"
                title = "t"
                body = "b"

                [mqtt]
                broker = "localhost"
            "#,
        );
        let err = Config::load(path.path(), &Environment::new())
            .expect_err("pattern with '+' should be rejected at load time");
        let chain = err_chain(&err);
        assert!(
            chain.contains("unsupported wildcard '+"),
            "error should mention the unsupported '+', got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_rejects_bare_hash() -> Result<()> {
        let path = write_temp_config(
            r##"
                [settings]

                [[topics]]
                match = "#"
                title = "t"
                body = "b"

                [mqtt]
                broker = "localhost"
            "##,
        );
        let err = Config::load(path.path(), &Environment::new())
            .expect_err("bare '#' pattern should be rejected at load time");
        let chain = err_chain(&err);
        assert!(
            chain.contains("'#' in an unsupported position"),
            "error should mention unsupported '#', got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_rejects_mid_pattern_hash() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]

                [[topics]]
                match = "frigate/#/events"
                title = "t"
                body = "b"

                [mqtt]
                broker = "localhost"
            "#,
        );
        let err = Config::load(path.path(), &Environment::new())
            .expect_err("mid-pattern '#' should be rejected at load time");
        let chain = err_chain(&err);
        assert!(
            chain.contains("'#' in an unsupported position"),
            "error should mention unsupported '#', got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_config_rejects_unknown_top_level_field() {
        let raw = r#"
            [settings]
            camera = "front_door"

            [[topics]]
            match = "frigate/events"
            title = "t"
            body = "b"

            [mqtt]
            broker = "localhost"

            topcis = []
        "#;
        let err =
            toml::from_str::<Config>(raw).expect_err("unknown top-level field should be rejected");
        assert!(
            err.to_string().contains("topcis"),
            "error should mention the unknown field name, got: {err}"
        );
    }

    #[test]
    fn test_mqtt_settings_rejects_unknown_field() {
        let raw = r#"
            [settings]

            [[topics]]
            match = "t"
            title = "t"
            body = "b"

            [mqtt]
            broker = "localhost"
            keep_alive = 60
        "#;
        let err = toml::from_str::<Config>(raw).expect_err("unknown mqtt field should be rejected");
        assert!(
            err.to_string().contains("keep_alive"),
            "error should mention the unknown field name, got: {err}"
        );
    }

    #[test]
    fn test_load_rejects_unknown_top_level_field() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]
                camera = "front_door"

                [[topics]]
                match = "frigate/events"
                title = "t"
                body = "b"

                [mqtt]
                broker = "localhost"

                brocker = "localhost"
            "#,
        );
        let err = Config::load(path.path(), &Environment::new())
            .expect_err("unknown top-level field should be rejected at load time");
        let chain = err_chain(&err);
        assert!(
            chain.contains("Failed to parse config TOML"),
            "expected a TOML parse error, got: {chain}"
        );
        assert!(
            chain.contains("brocker"),
            "error should mention the unknown field name, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_rejects_unknown_mqtt_field() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]

                [[topics]]
                match = "t"
                title = "t"
                body = "b"

                [mqtt]
                broker = "localhost"
                keep_alive = 60
            "#,
        );
        let err = Config::load(path.path(), &Environment::new())
            .expect_err("unknown mqtt field should be rejected at load time");
        let chain = err_chain(&err);
        assert!(
            chain.contains("Failed to parse config TOML"),
            "expected a TOML parse error, got: {chain}"
        );
        assert!(
            chain.contains("keep_alive"),
            "error should mention the unknown field name, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_accepts_trailing_hash() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]

                [[topics]]
                match = "frigate/events/#"
                title = "t"
                body = "b"

                [mqtt]
                broker = "localhost"
            "#,
        );
        let config = Config::load(path.path(), &Environment::new())?;
        assert_eq!(config.topics[0].pattern, "frigate/events/#");
        Ok(())
    }

    // Settings JSON file merge

    #[test]
    fn test_apply_settings_override_merges_and_overrides() -> Result<()> {
        let mut settings: HashMap<String, serde_json::Value> = HashMap::from([
            ("existing".to_string(), serde_json::json!("old_value")),
            ("config_only".to_string(), serde_json::json!("keep_me")),
        ]);

        let json_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            json_file.path(),
            r#"{"existing": "cli_wins", "new_key": 42}"#,
        )?;

        let cli = Cli {
            settings_json_file: Some(json_file.path().to_path_buf()),
            ..Default::default()
        };
        cli.apply_settings_override(&mut settings)?;

        assert_eq!(
            settings.get("existing"),
            Some(&serde_json::json!("cli_wins"))
        );
        assert_eq!(
            settings.get("config_only"),
            Some(&serde_json::json!("keep_me"))
        );
        assert_eq!(settings.get("new_key"), Some(&serde_json::json!(42)));
        Ok(())
    }

    #[test]
    fn test_apply_settings_override_accepts_non_string_values() -> Result<()> {
        let json_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            json_file.path(),
            r#"{"port": 8080, "enabled": true, "urls": ["http://a.com", "http://b.com"]}"#,
        )
        .unwrap();

        let cli = Cli {
            settings_json_file: Some(json_file.path().to_path_buf()),
            ..Default::default()
        };
        let mut settings: HashMap<String, serde_json::Value> = HashMap::new();
        cli.apply_settings_override(&mut settings)?;

        assert_eq!(settings.get("port"), Some(&serde_json::json!(8080)));
        assert_eq!(settings.get("enabled"), Some(&serde_json::json!(true)));
        assert_eq!(
            settings.get("urls"),
            Some(&serde_json::json!(["http://a.com", "http://b.com"]))
        );
        Ok(())
    }

    #[test]
    fn test_apply_settings_override_noop_when_none() -> Result<()> {
        let cli = Cli::default();
        let mut settings: HashMap<String, serde_json::Value> =
            HashMap::from([("a".into(), serde_json::json!("b"))]);
        cli.apply_settings_override(&mut settings)?;
        assert_eq!(settings.len(), 1);
        Ok(())
    }

    // JSON config loading via ConfigSource

    const VALID_JSON_CONFIG: &str = r#"{
        "settings": {"camera": "front_door"},
        "topics": [{"match": "frigate/events", "title": "Front door event", "body": "Someone is at the front door"}],
        "mqtt": {"broker": "localhost"}
    }"#;

    const TOPICS_ONLY_JSON: &str = r#"{
        "topics": [{"match": "frigate/events", "title": "Front door event", "body": "Someone is at the front door"}]
    }"#;

    #[test]
    fn test_load_json_valid_config() -> Result<()> {
        let path = write_temp_config(VALID_JSON_CONFIG);
        let config = ConfigSource::Json(path.path().to_path_buf()).load(&Environment::new())?;

        assert_eq!(config.mqtt.broker, "localhost");
        assert_eq!(config.mqtt.port, 1883);
        assert_eq!(
            config.settings.get("camera"),
            Some(&serde_json::json!("front_door"))
        );
        assert_eq!(config.topics.len(), 1);
        assert_eq!(config.topics[0].pattern, "frigate/events");
        Ok(())
    }

    #[test]
    fn test_load_json_topics_only() -> Result<()> {
        let path = write_temp_config(TOPICS_ONLY_JSON);
        let config = ConfigSource::Json(path.path().to_path_buf()).load(&Environment::new())?;

        assert_eq!(config.mqtt.broker, "");
        assert_eq!(config.topics.len(), 1);
        assert_eq!(config.topics[0].pattern, "frigate/events");
        assert!(config.settings.is_empty());
        Ok(())
    }

    #[test]
    fn test_load_json_rejects_unknown_fields() -> Result<()> {
        let path = write_temp_config(
            r#"{"topics": [], "mqtt": {"broker": "localhost"}, "unknown_field": 1}"#,
        );
        let err = ConfigSource::Json(path.path().to_path_buf())
            .load(&Environment::new())
            .expect_err("unknown field should be rejected");
        let chain = err_chain(&err);
        assert!(
            chain.contains("Failed to parse config JSON"),
            "expected a JSON parse error, got: {chain}"
        );
        assert!(
            chain.contains("unknown_field"),
            "error should mention the unknown field name, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_json_action_url() -> Result<()> {
        let path = write_temp_config(
            r#"{"topics": [{"match": "t", "title": "t", "body": "b", "actions": [{"label": "Open", "url": "https://example.com"}]}], "mqtt": {"broker": "localhost"}}"#,
        );
        let config = ConfigSource::Json(path.path().to_path_buf()).load(&Environment::new())?;

        assert_eq!(config.topics[0].actions.len(), 1);
        assert_eq!(config.topics[0].actions[0].label, "Open");
        match &config.topics[0].actions[0].config {
            Action::Url(UrlAction { url }) => assert_eq!(url, "https://example.com"),
            other => panic!("expected Action::Url, got: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn test_load_json_action_command() -> Result<()> {
        let path = write_temp_config(
            r#"{"topics": [{"match": "t", "title": "t", "body": "b", "actions": [{"label": "Run", "command": "/bin/echo", "args": ["hi"]}]}], "mqtt": {"broker": "localhost"}}"#,
        );
        let config = ConfigSource::Json(path.path().to_path_buf()).load(&Environment::new())?;

        assert_eq!(config.topics[0].actions.len(), 1);
        assert_eq!(config.topics[0].actions[0].label, "Run");
        match &config.topics[0].actions[0].config {
            Action::Command(CommandAction { command, args }) => {
                assert_eq!(command, "/bin/echo");
                assert_eq!(args.as_slice(), ["hi"]);
            }
            other => panic!("expected Action::Command, got: {other:?}"),
        }
        Ok(())
    }
}
