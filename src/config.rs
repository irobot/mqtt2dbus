use anyhow::{Context, Result, bail};
use clap::Parser;
use minijinja::{Environment, Value};
use serde::Deserialize;
use std::{collections::HashMap, path::PathBuf};
use tracing::{debug, warn};

#[derive(Parser, Default)]
#[command(name = "mqtt2dbus", about = "MQTT → D-Bus notification bridge")]
pub struct Cli {
    /// Path(s) to config file(s). Repeatable; later files override earlier ones.
    #[arg(short, long = "config-file", num_args = 1)]
    pub config_files: Vec<PathBuf>,

    /// MQTT broker host (overrides config)
    #[arg(long = "mqtt-host")]
    pub host: Option<String>,

    /// MQTT broker port (overrides config)
    #[arg(long = "mqtt-port")]
    pub port: Option<u16>,

    /// MQTT username (overrides config)
    #[arg(long = "mqtt-username")]
    pub username: Option<String>,

    /// MQTT password (overrides config; mutually exclusive with --mqtt-password-file)
    #[arg(long = "mqtt-password", conflicts_with = "password_file")]
    pub password: Option<String>,

    /// Path to a file containing the MQTT password (mutually exclusive with --mqtt-password)
    #[arg(long = "mqtt-password-file", conflicts_with = "password")]
    pub password_file: Option<PathBuf>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MqttSettings {
    pub broker: Option<String>,
    pub port: Option<u16>,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl MqttSettings {
    /// Merge `other` into self. Fields present in `other` override self.
    pub fn merge_from(&mut self, other: Self) {
        if let Some(v) = other.broker {
            self.broker = Some(v);
        }
        if let Some(v) = other.port {
            self.port = Some(v);
        }
        if let Some(v) = other.username {
            self.username = Some(v);
        }
        if let Some(v) = other.password {
            self.password = Some(v);
        }
    }

    /// Resolve to concrete values, applying defaults for unset fields.
    pub fn resolve(self) -> ResolvedMqtt {
        ResolvedMqtt {
            broker: self.broker.unwrap_or_default(),
            port: self.port.unwrap_or(1883),
            username: self.username,
            password: self.password,
        }
    }
}

/// Concrete MQTT connection parameters after merging and defaulting.
#[derive(Debug)]
pub struct ResolvedMqtt {
    pub broker: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub settings: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub topics: Vec<Topic>,
    #[serde(default)]
    pub mqtt: MqttSettings,
}

impl Config {
    /// Merge another (later) config into self.
    /// - settings: union (later wins on key conflict)
    /// - topics: append
    /// - mqtt: per-field override
    pub fn merge_from(&mut self, other: Self) {
        for (k, v) in other.settings {
            self.settings.insert(k, v);
        }
        self.topics.extend(other.topics);
        self.mqtt.merge_from(other.mqtt);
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
        if let Some(ref mut broker) = config.mqtt.broker {
            *broker = env
                .render_str(broker, &Value::UNDEFINED)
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
    /// Cli-provided values override config file values
    pub fn apply_overrides(&self, mqtt: &mut MqttSettings) -> Result<()> {
        if let Some(host) = &self.host {
            mqtt.broker = Some(host.clone());
        }
        if let Some(port) = self.port {
            mqtt.port = Some(port);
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

/// Load and merge multiple config files in order. Later files override earlier ones.
/// Format is determined by file extension (.toml or .json).
pub fn load_config_files(paths: &[PathBuf], env: &Environment<'_>) -> Result<Config> {
    if paths.is_empty() {
        bail!("no config files specified");
    }

    let mut merged = Config::default();

    for path in paths {
        let extension = path.extension().and_then(|e| e.to_str()).ok_or_else(|| {
            anyhow::anyhow!(
                "config file '{}' has no file extension; expected .toml or .json",
                path.display()
            )
        })?;

        let raw = std::fs::read_to_string(path)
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

        let finalized = Config::finalize(config, env)
            .with_context(|| format!("failed to finalize config '{}'", path.display()))?;

        merged.merge_from(finalized);
    }

    Ok(merged)
}

/// Resolve the list of config file paths.
/// Priority: --config-file flags > MQTT2DBUS_CONFIG env var > default path.
pub fn resolve_config_paths(cli: &Cli, env_config_path: Option<String>) -> Vec<PathBuf> {
    if !cli.config_files.is_empty() {
        return cli.config_files.clone();
    }
    if let Some(path) = env_config_path {
        return vec![PathBuf::from(path)];
    }
    vec![
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("mqtt2dbus")
            .join("config.toml"),
    ]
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

    // Path resolution

    #[test]
    fn test_resolve_paths_cli_wins_over_env() {
        let cli = Cli {
            config_files: vec![PathBuf::from("/cli/a.toml"), PathBuf::from("/cli/b.json")],
            ..Default::default()
        };
        let paths = resolve_config_paths(&cli, Some("/env/config.toml".into()));
        assert_eq!(
            paths,
            vec![PathBuf::from("/cli/a.toml"), PathBuf::from("/cli/b.json")]
        );
    }

    #[test]
    fn test_resolve_paths_env_when_no_cli() {
        let cli = Cli::default();
        let paths = resolve_config_paths(&cli, Some("/env/config.toml".into()));
        assert_eq!(paths, vec![PathBuf::from("/env/config.toml")]);
    }

    #[test]
    fn test_resolve_paths_default_when_nothing() {
        if dirs::config_dir().is_none() {
            return;
        }
        let cli = Cli::default();
        let paths = resolve_config_paths(&cli, None);
        assert_eq!(paths.len(), 1);
        assert!(
            paths[0].ends_with("mqtt2dbus/config.toml"),
            "expected default path to end with mqtt2dbus/config.toml, got: {}",
            paths[0].display()
        );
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

    /// Create a uniquely-named temp file with the given contents and a .toml suffix.
    fn write_temp_config(contents: &str) -> tempfile::NamedTempFile {
        let mut builder = tempfile::Builder::new();
        builder.suffix(".toml");
        let mut file = builder.tempfile().expect("failed to create temp config");
        use std::io::Write;
        file.write_all(contents.as_bytes())
            .expect("failed to write temp config");
        file
    }

    /// Create a uniquely-named temp file with the given contents and a .json suffix.
    fn write_temp_json_config(contents: &str) -> tempfile::NamedTempFile {
        let mut builder = tempfile::Builder::new();
        builder.suffix(".json");
        let mut file = builder
            .tempfile()
            .expect("failed to create temp json config");
        use std::io::Write;
        file.write_all(contents.as_bytes())
            .expect("failed to write temp json config");
        file
    }

    #[test]
    fn test_load_valid_config() -> Result<()> {
        let path = write_temp_config(VALID_CONFIG);
        let config = load_config_files(&[path.path().to_path_buf()], &Environment::new())?;

        assert_eq!(config.mqtt.broker.as_deref(), Some("localhost"));
        assert_eq!(config.mqtt.port, None);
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
        let temp = write_temp_config("");
        let path = temp.path().to_path_buf();
        std::fs::remove_file(&path).expect("failed to remove temp file");

        let err = load_config_files(&[path], &Environment::new())
            .expect_err("missing file should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to read config file"),
            "expected a file-read error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_invalid_toml() -> Result<()> {
        let path = write_temp_config("this is {{{ not valid toml");
        let err = load_config_files(&[path.path().to_path_buf()], &Environment::new())
            .expect_err("invalid TOML should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to parse TOML config"),
            "expected a TOML parse error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_minimal_config_defaults() -> Result<()> {
        let path = write_temp_config("[settings]\n");
        let config = load_config_files(&[path.path().to_path_buf()], &Environment::new())?;

        assert!(config.topics.is_empty());
        assert_eq!(config.mqtt.broker, None);
        assert_eq!(config.mqtt.port, None);
        Ok(())
    }

    #[test]
    fn test_load_mqtt_without_broker_defaults_to_empty() -> Result<()> {
        let path = write_temp_config("[mqtt]\nport = 1883\n");
        let config = load_config_files(&[path.path().to_path_buf()], &Environment::new())?;

        assert_eq!(config.mqtt.broker, None);
        assert_eq!(config.mqtt.port, Some(1883));
        Ok(())
    }

    #[test]
    fn test_load_topic_missing_required_fields() -> Result<()> {
        let path = write_temp_config(
            "[mqtt]\nbroker = \"localhost\"\n\n[[topics]]\nmatch = \"frigate/events\"\nbody = \"hello\"\n",
        );
        let err = load_config_files(&[path.path().to_path_buf()], &Environment::new())
            .expect_err("topic missing `title` should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to parse TOML config"),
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
        let config = load_config_files(&[path.path().to_path_buf()], &Environment::new())?;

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
        let err = load_config_files(&[path.path().to_path_buf()], &Environment::new())
            .expect_err("an action with both `url` and `command` should be rejected");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to parse TOML config"),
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
        let config = load_config_files(&[path.path().to_path_buf()], &env)?;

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
        let config = load_config_files(&[path.path().to_path_buf()], &env)?;

        assert_eq!(config.mqtt.broker.as_deref(), Some("broker.example.com"));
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
        let config = load_config_files(&[path.path().to_path_buf()], &env)?;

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
        let err = load_config_files(&[path.path().to_path_buf()], &Environment::new())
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
        let err = load_config_files(&[path.path().to_path_buf()], &Environment::new())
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
        let err = load_config_files(&[path.path().to_path_buf()], &Environment::new())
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
        let err = load_config_files(&[path.path().to_path_buf()], &Environment::new())
            .expect_err("unknown top-level field should be rejected at load time");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to parse TOML config"),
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
        let err = load_config_files(&[path.path().to_path_buf()], &Environment::new())
            .expect_err("unknown mqtt field should be rejected at load time");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to parse TOML config"),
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
        let config = load_config_files(&[path.path().to_path_buf()], &Environment::new())?;
        assert_eq!(config.topics[0].pattern, "frigate/events/#");
        Ok(())
    }

    // JSON config loading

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
        let path = write_temp_json_config(VALID_JSON_CONFIG);
        let config = load_config_files(&[path.path().to_path_buf()], &Environment::new())?;

        assert_eq!(config.mqtt.broker.as_deref(), Some("localhost"));
        assert_eq!(config.mqtt.port, None);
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
        let path = write_temp_json_config(TOPICS_ONLY_JSON);
        let config = load_config_files(&[path.path().to_path_buf()], &Environment::new())?;

        assert_eq!(config.mqtt.broker, None);
        assert_eq!(config.topics.len(), 1);
        assert_eq!(config.topics[0].pattern, "frigate/events");
        assert!(config.settings.is_empty());
        Ok(())
    }

    #[test]
    fn test_load_json_rejects_unknown_fields() -> Result<()> {
        let path = write_temp_json_config(
            r#"{"topics": [], "mqtt": {"broker": "localhost"}, "unknown_field": 1}"#,
        );
        let err = load_config_files(&[path.path().to_path_buf()], &Environment::new())
            .expect_err("unknown field should be rejected");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to parse JSON config"),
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
        let path = write_temp_json_config(
            r#"{"topics": [{"match": "t", "title": "t", "body": "b", "actions": [{"label": "Open", "url": "https://example.com"}]}], "mqtt": {"broker": "localhost"}}"#,
        );
        let config = load_config_files(&[path.path().to_path_buf()], &Environment::new())?;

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
        let path = write_temp_json_config(
            r#"{"topics": [{"match": "t", "title": "t", "body": "b", "actions": [{"label": "Run", "command": "/bin/echo", "args": ["hi"]}]}], "mqtt": {"broker": "localhost"}}"#,
        );
        let config = load_config_files(&[path.path().to_path_buf()], &Environment::new())?;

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

    // Merge semantics

    #[test]
    fn test_merge_settings_union_later_wins() -> Result<()> {
        let file1 = write_temp_config("[settings]\nkey_a = \"first\"\nshared = \"from_first\"\n");
        let file2 = write_temp_config("[settings]\nkey_b = \"second\"\nshared = \"from_second\"\n");

        let config = load_config_files(
            &[file1.path().to_path_buf(), file2.path().to_path_buf()],
            &Environment::new(),
        )?;

        assert_eq!(
            config.settings.get("key_a"),
            Some(&serde_json::json!("first"))
        );
        assert_eq!(
            config.settings.get("key_b"),
            Some(&serde_json::json!("second"))
        );
        assert_eq!(
            config.settings.get("shared"),
            Some(&serde_json::json!("from_second"))
        );
        Ok(())
    }

    #[test]
    fn test_merge_topics_append() -> Result<()> {
        let file1 = write_temp_config("[[topics]]\nmatch = \"a\"\ntitle = \"t1\"\nbody = \"b1\"\n");
        let file2 = write_temp_config("[[topics]]\nmatch = \"b\"\ntitle = \"t2\"\nbody = \"b2\"\n");

        let config = load_config_files(
            &[file1.path().to_path_buf(), file2.path().to_path_buf()],
            &Environment::new(),
        )?;

        assert_eq!(config.topics.len(), 2);
        assert_eq!(config.topics[0].pattern, "a");
        assert_eq!(config.topics[1].pattern, "b");
        Ok(())
    }

    #[test]
    fn test_merge_mqtt_per_field_override() -> Result<()> {
        let file1 = write_temp_config("[mqtt]\nbroker = \"first\"\nport = 1234\n");
        let file2 = write_temp_config("[mqtt]\nbroker = \"second\"\n");

        let config = load_config_files(
            &[file1.path().to_path_buf(), file2.path().to_path_buf()],
            &Environment::new(),
        )?;

        assert_eq!(config.mqtt.broker.as_deref(), Some("second"));
        assert_eq!(config.mqtt.port, Some(1234)); // retained from first file
        Ok(())
    }

    #[test]
    fn test_load_config_files_mixed_formats() -> Result<()> {
        let toml_file = write_temp_config("[settings]\nfrom_toml = \"yes\"\n[mqtt]\nport = 9999\n");
        let json_file = write_temp_json_config(
            r#"{"settings": {"from_json": "yes"}, "mqtt": {"broker": "json-broker"}}"#,
        );

        let config = load_config_files(
            &[
                toml_file.path().to_path_buf(),
                json_file.path().to_path_buf(),
            ],
            &Environment::new(),
        )?;

        assert_eq!(
            config.settings.get("from_toml"),
            Some(&serde_json::json!("yes"))
        );
        assert_eq!(
            config.settings.get("from_json"),
            Some(&serde_json::json!("yes"))
        );
        assert_eq!(config.mqtt.broker.as_deref(), Some("json-broker"));
        assert_eq!(config.mqtt.port, Some(9999));
        Ok(())
    }

    #[test]
    fn test_load_config_files_no_extension() -> Result<()> {
        let builder = tempfile::Builder::new();
        // No suffix — the file has no extension
        let file = builder.tempfile().expect("failed to create temp file");
        std::fs::write(file.path(), "[mqtt]\nbroker = \"localhost\"\n")?;

        let err = load_config_files(&[file.path().to_path_buf()], &Environment::new())
            .expect_err("no extension should fail");
        let chain = err_chain(&err);
        assert!(
            chain.contains("has no file extension"),
            "expected a no-extension error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_config_files_unsupported_extension() -> Result<()> {
        let mut builder = tempfile::Builder::new();
        builder.suffix(".yaml");
        let file = builder.tempfile().expect("failed to create temp file");
        std::fs::write(file.path(), "broker: localhost\n")?;

        let err = load_config_files(&[file.path().to_path_buf()], &Environment::new())
            .expect_err("unsupported extension should fail");
        let chain = err_chain(&err);
        assert!(
            chain.contains("unsupported config file extension"),
            "expected an unsupported-extension error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_config_files_empty_list() -> Result<()> {
        let err = load_config_files(&[], &Environment::new()).expect_err("empty list should fail");
        assert!(err.to_string().contains("no config files specified"));
        Ok(())
    }

    // MqttSettings resolve and merge

    #[test]
    fn test_mqtt_resolve_defaults() {
        let mqtt = MqttSettings::default();
        let resolved = mqtt.resolve();
        assert_eq!(resolved.broker, "");
        assert_eq!(resolved.port, 1883);
        assert!(resolved.username.is_none());
        assert!(resolved.password.is_none());
    }

    #[test]
    fn test_mqtt_resolve_preserves_values() {
        let mqtt = MqttSettings {
            broker: Some("myhost".into()),
            port: Some(9999),
            username: Some("user".into()),
            password: Some("pass".into()),
        };
        let resolved = mqtt.resolve();
        assert_eq!(resolved.broker, "myhost");
        assert_eq!(resolved.port, 9999);
        assert_eq!(resolved.username.as_deref(), Some("user"));
        assert_eq!(resolved.password.as_deref(), Some("pass"));
    }

    #[test]
    fn test_mqtt_merge_from_overrides_present_fields() {
        let mut base = MqttSettings {
            broker: Some("base".into()),
            port: Some(1111),
            username: None,
            password: None,
        };
        let other = MqttSettings {
            broker: Some("other".into()),
            port: None,
            username: Some("u".into()),
            password: None,
        };
        base.merge_from(other);
        assert_eq!(base.broker.as_deref(), Some("other"));
        assert_eq!(base.port, Some(1111)); // retained
        assert_eq!(base.username.as_deref(), Some("u"));
    }
}
