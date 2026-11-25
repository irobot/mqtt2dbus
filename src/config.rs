use anyhow::{Context, Result, bail};
use clap::Parser;
use minijinja::{Environment, Value};
use serde::Deserialize;
use std::{collections::HashMap, path::PathBuf};
use tracing::{debug, warn};

#[derive(Parser)]
#[command(name = "mqtt2dbus", about = "MQTT → D-Bus notification bridge")]
pub struct Cli {
    /// Path to config file
    #[arg(short, long)]
    pub config: Option<PathBuf>,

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
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MqttSettings {
    pub broker: String,
    #[serde(default = "default_mqtt_port")]
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

fn default_mqtt_port() -> u16 {
    1883
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub settings: HashMap<String, String>,
    pub topics: Vec<Topic>,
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

/// Maximum allowed length (in bytes) for a command or any single argument.
pub const MAX_COMMAND_LEN: usize = 4096;

/// A fully-rendered, validated command ready for spawning.
/// Construction validates; an invalid value cannot exist in this type.
#[derive(Clone, Debug)]
pub struct ExecutableCommandAction {
    pub command: String,
    pub args: Vec<String>,
}

impl ExecutableCommandAction {
    /// Validate and construct. Rejects empty commands, null bytes, and strings exceeding MAX_COMMAND_LEN.
    pub fn new(command: String, args: Vec<String>) -> Result<Self, String> {
        if command.is_empty() {
            return Err("command must not be empty".into());
        }
        if let Some(pos) = command.find('\0') {
            return Err(format!(
                "command '{}' contains a null byte",
                &command[..pos]
            ));
        }
        if command.len() > MAX_COMMAND_LEN {
            return Err(format!(
                "command is {} bytes (max {})",
                command.len(),
                MAX_COMMAND_LEN
            ));
        }
        for arg in &args {
            if let Some(pos) = arg.find('\0') {
                return Err(format!("argument '{}' contains a null byte", &arg[..pos]));
            }
            if arg.len() > MAX_COMMAND_LEN {
                return Err(format!(
                    "an argument is {} bytes (max {})",
                    arg.len(),
                    MAX_COMMAND_LEN
                ));
            }
        }
        Ok(Self { command, args })
    }
}

/// Runtime counterpart to the config-level `Action` enum.
/// Carries final values, validated at construction.
#[derive(Clone, Debug)]
pub enum ExecutableAction {
    Url(String),
    Command(ExecutableCommandAction),
}

/// A rendered action: label + validated executable payload.
#[derive(Clone, Debug)]
pub struct RenderedAction {
    pub label: String,
    pub executable: ExecutableAction,
}

/// The output of `Topic::render()`. All fields are final, concrete values.
/// No templates remain. Image is a URL (fetching happens elsewhere).
#[derive(Debug)]
pub struct RenderedTopic {
    pub title: String,
    pub body: String,
    pub image: Option<String>,
    pub actions: Vec<RenderedAction>,
    pub app_name: String,
    pub icon: String,
}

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

impl Topic {
    /// Render all templates and convert actions to their executable forms.
    /// Returns the final actionable data for this notification.
    /// Any rendering or validation error is fatal (returns Err).
    pub fn render(&self, env: &Environment<'_>, ctx: &Value) -> Result<RenderedTopic> {
        let title = env
            .render_str(&self.title, ctx)
            .with_context(|| format!("failed to render title for topic {}", self.pattern))?;

        let body = env
            .render_str(&self.body, ctx)
            .with_context(|| format!("failed to render body for topic {}", self.pattern))?;

        let image = self
            .image
            .as_ref()
            .map(|template| {
                env.render_str(template, ctx).with_context(|| {
                    format!(
                        "failed to render image template: {} for topic: {}",
                        self.pattern, template
                    )
                })
            })
            .transpose()?
            .filter(|s| !s.is_empty());

        let actions = self
            .actions
            .iter()
            .map(|la| {
                la.render_executable(env, ctx)
                    .with_context(|| format!("failed to render action '{}'", la.label))
            })
            .collect::<Result<Vec<RenderedAction>>>()?;

        let app_name = self
            .app_name
            .as_ref()
            .map(|template| {
                env.render_str(template, ctx).with_context(|| {
                    format!("failed to render app_name for topic {}", self.pattern)
                })
            })
            .transpose()?
            .unwrap_or_else(|| "mqtt2dbus".to_string());

        let icon = self
            .icon
            .as_ref()
            .map(|template| {
                env.render_str(template, ctx)
                    .with_context(|| format!("failed to render icon for topic {}", self.pattern))
            })
            .transpose()?
            .unwrap_or_default();

        Ok(RenderedTopic {
            title,
            body,
            image,
            actions,
            app_name,
            icon,
        })
    }
}

impl LabeledAction {
    /// Render the label template and convert the action to its executable form.
    pub fn render_executable(&self, env: &Environment<'_>, ctx: &Value) -> Result<RenderedAction> {
        let label = env
            .render_str(&self.label, ctx)
            .with_context(|| format!("failed to render action label '{}'", self.label))?;
        let executable = self.config.to_executable(env, ctx)?;
        Ok(RenderedAction { label, executable })
    }
}

/// Schemes permitted for action-button URLs.
/// If other schemes are needed (e.g. `mailto:` or a custom app URI),
/// use a `command` action with `xdg-open` instead.
const ALLOWED_URL_SCHEMES: &[&str] = &["http", "https"];

/// Validate that a rendered URL uses an allowed scheme.
/// Returns the URL string on success, or an error describing the rejection.
fn validate_url_scheme(url_str: &str) -> Result<String> {
    let parsed = url::Url::parse(url_str)
        .with_context(|| format!("rendered action URL is not a valid URL: '{url_str}'"))?;
    if !ALLOWED_URL_SCHEMES.contains(&parsed.scheme()) {
        bail!(
            "action URL scheme '{}' is not allowed (only {} permitted): '{}'",
            parsed.scheme(),
            ALLOWED_URL_SCHEMES.join("/"),
            url_str
        );
    }
    Ok(url_str.to_string())
}

impl Action {
    /// Render templates in this action and convert to its executable form.
    /// The `command` field is intentionally NOT rendered (W3 security fix).
    pub fn to_executable(&self, env: &Environment<'_>, ctx: &Value) -> Result<ExecutableAction> {
        match self {
            Action::Url(UrlAction { url }) => {
                let rendered_url = env
                    .render_str(url, ctx)
                    .with_context(|| format!("failed to render action URL template '{url}'"))?;
                let validated = validate_url_scheme(&rendered_url)?;
                Ok(ExecutableAction::Url(validated))
            }
            Action::Command(CommandAction { command, args }) => {
                let rendered_args = args
                    .iter()
                    .map(|arg| env.render_str(arg, ctx))
                    .collect::<Result<Vec<_>, _>>()?;
                let exec = ExecutableCommandAction::new(command.clone(), rendered_args)
                    .map_err(|e| anyhow::anyhow!("command action validation failed: {e}"))?;
                Ok(ExecutableAction::Command(exec))
            }
        }
    }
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

impl Config {
    /// Load config from file, rendering settings and mqtt credentials through
    /// the provided minijinja environment (resolves `{{ env('VAR') }}` references).
    pub fn load(path: &PathBuf, env: &Environment<'_>) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read config: {}", path.display()))?;

        let mut config: Config = toml::from_str(&raw).context("Failed to parse config TOML")?;

        // Validate topic patterns at load time (N9: reject unsupported wildcards).
        for topic in &config.topics {
            validate_topic_pattern(&topic.pattern)?;
        }

        // Render settings values through minijinja (resolves {{ env('VAR') }}).
        for (key, value) in config.settings.iter_mut() {
            let had_template_syntax = value.contains("{{");
            let rendered = env
                .render_str(value, &Value::UNDEFINED)
                .with_context(|| format!("failed to render setting '{}'", key))?;
            if had_template_syntax && rendered.is_empty() {
                warn!(
                    "setting '{}' contained template syntax but rendered to empty string — \
                     did you mean to use env('...') or read('...')?",
                    key
                );
            }
            *value = rendered;
            debug!("resolved setting '{}'", key);
        }

        // Render mqtt settings through minijinja.
        config.mqtt.broker = env
            .render_str(&config.mqtt.broker, &Value::UNDEFINED)
            .with_context(|| "failed to render mqtt broker")?;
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

/// Resolve the config path: CLI flag > env var > default.
pub fn resolve_config_path(cli: &Cli, env_config_path: Option<String>) -> PathBuf {
    if let Some(path) = cli.config.clone().or(env_config_path.map(PathBuf::from)) {
        return path;
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("mqtt2dbus")
        .join("config.toml")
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

    // Config path resolution

    #[test]
    fn test_resolve_config_path_cli_flag_wins() {
        let cli = Cli {
            config: Some(PathBuf::from("/cli/wins.toml")),
            host: None,
            port: None,
            username: None,
            password: None,
            password_file: None,
        };
        assert_eq!(
            resolve_config_path(&cli, Some("/should/not/be/used.toml".into())),
            PathBuf::from("/cli/wins.toml")
        );
    }

    #[test]
    fn test_resolve_config_path_env_var() {
        let cli = Cli {
            config: None,
            host: None,
            port: None,
            username: None,
            password: None,
            password_file: None,
        };
        assert_eq!(
            resolve_config_path(&cli, Some("/from/env.toml".into())),
            PathBuf::from("/from/env.toml")
        );
    }

    #[test]
    fn test_resolve_config_path_default() {
        // Skip if the platform has no standard config dir.
        if dirs::config_dir().is_none() {
            return;
        }

        let cli = Cli {
            config: None,
            host: None,
            port: None,
            username: None,
            password: None,
            password_file: None,
        };
        let path = resolve_config_path(&cli, None);
        assert!(
            path.ends_with("mqtt2dbus/config.toml"),
            "expected default path to end with mqtt2dbus/config.toml, got: {}",
            path.display()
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
        let config = Config::load(&path.path().to_path_buf(), &Environment::new())?;

        assert_eq!(config.mqtt.broker, "localhost");
        assert_eq!(config.mqtt.port, 1883); // defaults when unset
        assert_eq!(
            config.settings.get("camera").map(String::as_str),
            Some("front_door")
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
        let err = Config::load(&path.path().to_path_buf(), &Environment::new())
            .expect_err("invalid TOML should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("Failed to parse config TOML"),
            "expected a TOML parse error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_missing_required_sections() -> Result<()> {
        let path = write_temp_config("[settings]\n");
        let err = Config::load(&path.path().to_path_buf(), &Environment::new())
            .expect_err("missing required sections should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("Failed to parse config TOML"),
            "expected a TOML parse error, got: {chain}"
        );
        assert!(
            chain.contains("topics"),
            "error should mention the missing `topics` field, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_missing_mqtt_broker() -> Result<()> {
        let path = write_temp_config("[mqtt]\nport = 1883\n");
        let err = Config::load(&path.path().to_path_buf(), &Environment::new())
            .expect_err("missing mqtt.broker should fail to load");
        // This must fail at deserialization (missing field), not the
        // empty-broker validation — the two have distinct messages.
        let chain = err_chain(&err);
        assert!(
            chain.contains("Failed to parse config TOML"),
            "expected a TOML parse error, got: {chain}"
        );
        assert!(
            chain.contains("broker"),
            "error should mention the missing `broker` field, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_topic_missing_required_fields() -> Result<()> {
        let path = write_temp_config(
            "[mqtt]\nbroker = \"localhost\"\n\n[[topics]]\nmatch = \"frigate/events\"\nbody = \"hello\"\n",
        );
        let err = Config::load(&path.path().to_path_buf(), &Environment::new())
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
        let config = Config::load(&path.path().to_path_buf(), &Environment::new())?;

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
        let err = Config::load(&path.path().to_path_buf(), &Environment::new())
            .expect_err("an action with both `url` and `command` should be rejected");
        let chain = err_chain(&err);
        assert!(
            chain.contains("Failed to parse config TOML"),
            "expected a TOML parse error, got: {chain}"
        );
        Ok(())
    }

    // Rendering — application logic

    fn render_ctx(json: &str) -> Value {
        serde_json::from_str(json).expect("failed to parse render context as JSON")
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
    fn test_render_drops_empty_image() {
        let env = Environment::new();
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "frigate/events".to_string(),
            title: "Title".to_string(),
            body: "Body".to_string(),
            image: Some(String::new()),
            actions: Vec::new(),
            app_name: None,
            icon: None,
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.image, None);
    }

    #[test]
    fn test_render_action_command_renders_args() {
        let env = Environment::new();
        let ctx = render_ctx(r#"{"camera_name": "front_door"}"#);

        let action = Action::Command(CommandAction {
            command: "mpv".to_string(),
            args: vec![
                "{{ camera_name }}/index.m3u8".to_string(),
                "--gpu-api=opengl".to_string(),
            ],
        });

        let rendered = action.to_executable(&env, &ctx).unwrap();
        match rendered {
            ExecutableAction::Command(ExecutableCommandAction { command, args }) => {
                assert_eq!(command, "mpv");
                assert_eq!(args.len(), 2);
                assert_eq!(args[0], "front_door/index.m3u8");
                assert_eq!(args[1], "--gpu-api=opengl");
            }
            _ => panic!("expected an ExecutableAction::Command"),
        }
    }

    #[test]
    fn test_render_action_command_does_not_render_command_field() {
        let env = Environment::new();
        let ctx = render_ctx(r#"{"camera_name": "evil"}"#);
        let action = Action::Command(CommandAction {
            command: "{{ camera_name }}".to_string(), // would be dangerous if rendered
            args: vec![],
        });
        let rendered = action.to_executable(&env, &ctx).unwrap();
        match rendered {
            ExecutableAction::Command(ExecutableCommandAction { command, .. }) => {
                assert_eq!(command, "{{ camera_name }}"); // must remain unrendered
            }
            _ => panic!("expected an ExecutableAction::Command"),
        }
    }

    #[test]
    fn test_render_action_url() {
        let env = Environment::new();
        let ctx = render_ctx(r#"{"camera_name": "front_door"}"#);

        let action = Action::Url(UrlAction {
            url: "https://example.com/{{ camera_name }}".to_string(),
        });

        let rendered = action.to_executable(&env, &ctx).unwrap();
        match rendered {
            ExecutableAction::Url(url) => assert_eq!(url, "https://example.com/front_door"),
            _ => panic!("expected an ExecutableAction::Url"),
        }
    }

    #[test]
    fn test_render_labeled_action() {
        let env = Environment::new();
        let ctx = render_ctx(r#"{"camera_name": "front_door"}"#);

        let labeled = LabeledAction {
            label: "Open {{ camera_name }}".to_string(),
            config: Action::Url(UrlAction {
                url: "https://example.com".to_string(),
            }),
        };

        let rendered = labeled.render_executable(&env, &ctx).unwrap();
        assert_eq!(rendered.label, "Open front_door");
        match rendered.executable {
            ExecutableAction::Url(url) => assert_eq!(url, "https://example.com"),
            _ => panic!("expected an ExecutableAction::Url"),
        }
    }

    #[test]
    fn test_render_propagates_error() {
        let env = Environment::new();
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "frigate/events".to_string(),
            title: "{{ ".to_string(),
            body: "Body".to_string(),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
        };

        assert!(topic.render(&env, &ctx).is_err());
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
        let config = Config::load(&path.path().to_path_buf(), &env)?;

        assert_eq!(
            config.settings.get("api_key").map(String::as_str),
            Some("resolved_value")
        );
        assert_eq!(
            config.settings.get("plain").map(String::as_str),
            Some("no_ref_here")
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
        let config = Config::load(&path.path().to_path_buf(), &env)?;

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
        let config = Config::load(&path.path().to_path_buf(), &env)?;

        assert_eq!(config.mqtt.password.as_deref(), Some("s3cret"));
        Ok(())
    }

    // Rendering — template interpolation (integration)
    // These tests are mostly testing minijinja itself,
    // so it's more of a "just in case minijinja breaks"
    // rather than "in case the app logic breaks".

    #[test]
    fn test_render_replaces_template_variables() {
        let env = Environment::new();
        let ctx = render_ctx(r#"{"camera_name": "front_door"}"#);

        let topic = Topic {
            pattern: "frigate/events".to_string(),
            title: "{{ camera_name }} snapshot".to_string(),
            body: "Motion detected on {{ camera_name }}".to_string(),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.title, "front_door snapshot");
        assert_eq!(rendered.body, "Motion detected on front_door");
    }

    #[test]
    fn test_render_replaces_nested_template_variables() {
        let env = Environment::new();
        let ctx = render_ctx(
            r#"{
                "after": {
                    "id": 42,
                    "camera": "front_door",
                    "severity": "record",
                    "data": { "objects": ["person", "car"] }
                }
            }"#,
        );

        let topic = Topic {
            pattern: "frigate/reviews".to_string(),
            title: "{{ after.severity | capitalize }}".to_string(),
            body: "A {{ after.data.objects | join(', ') }} detected: {{ after.camera }}"
                .to_string(),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.title, "Record");
        assert_eq!(rendered.body, "A person, car detected: front_door");
    }

    #[test]
    fn test_render_image_template_with_settings() {
        let mut env = Environment::new();
        env.add_global(
            "settings",
            Value::from_pairs([("frigate_base_url", "https://frigate.example.com")]),
        );
        let ctx = render_ctx(r#"{"after": {"camera": "front_door"}}"#);

        let topic = Topic {
            pattern: "frigate/reviews".to_string(),
            title: "Event".to_string(),
            body: "Body".to_string(),
            image: Some(
                "{{ settings.frigate_base_url }}/api/events/{{ after.camera }}/thumbnail.jpg"
                    .to_string(),
            ),
            actions: Vec::new(),
            app_name: None,
            icon: None,
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(
            rendered.image.as_deref(),
            Some("https://frigate.example.com/api/events/front_door/thumbnail.jpg")
        );
    }

    // Rendering — env() function (render-time)

    #[test]
    fn test_render_env_function_resolves_var() {
        let env = test_env(&[("MY_VAR", "render_value")]);
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "t".to_string(),
            title: "{{ env('MY_VAR') }}".to_string(),
            body: "b".to_string(),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.title, "render_value");
    }

    #[test]
    fn test_render_env_function_missing_var_empty() {
        let env = test_env(&[]);
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "t".to_string(),
            title: "[{{ env('DOES_NOT_EXIST') }}]".to_string(),
            body: "b".to_string(),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        // Missing var → UNDEFINED → renders as empty string.
        assert_eq!(rendered.title, "[]");
    }

    #[test]
    fn test_render_env_function_no_recursion() {
        let env = test_env(&[("RECUR", "{{ env('OTHER') }}")]);
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "t".to_string(),
            title: "{{ env('RECUR') }}".to_string(),
            body: "b".to_string(),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        // The function returns the raw string; it is NOT re-parsed as a template.
        assert_eq!(rendered.title, "{{ env('OTHER') }}");
    }

    // Rendering — read() function (render-time)

    /// Build a minijinja Environment with a `read()` function registered,
    /// mirroring the production registration in main.rs.
    fn test_env_with_read() -> Environment<'static> {
        let mut env = Environment::new();
        env.add_function("read", |path: String| -> Value {
            std::fs::read_to_string(&path)
                .map(|s| Value::from(s.trim_end_matches('\n')))
                .unwrap_or(Value::UNDEFINED)
        });
        env
    }

    #[test]
    fn test_render_read_function_reads_file() {
        let mut file = tempfile::NamedTempFile::new().expect("failed to create temp file");
        use std::io::Write;
        file.write_all(b"my_secret_value\n")
            .expect("failed to write temp file");

        let env = test_env_with_read();
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "t".to_string(),
            title: format!("{{{{ read('{}') }}}}", file.path().display()),
            body: "b".to_string(),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        // Trailing newline is trimmed.
        assert_eq!(rendered.title, "my_secret_value");
    }

    #[test]
    fn test_render_read_function_missing_file_empty() {
        // Create a temp file then delete it, leaving a unique non-existent path.
        let temp = tempfile::NamedTempFile::new().expect("failed to create temp file");
        let path = temp.path().to_path_buf();
        std::fs::remove_file(&path).expect("failed to remove temp file");

        let env = test_env_with_read();
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "t".to_string(),
            title: format!("[{{{{ read('{}') }}}}]", path.display()),
            body: "b".to_string(),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        // Missing file → UNDEFINED → renders as empty string.
        assert_eq!(rendered.title, "[]");
    }

    #[test]
    fn test_render_read_function_trims_trailing_newline() {
        let mut file = tempfile::NamedTempFile::new().expect("failed to create temp file");
        use std::io::Write;
        file.write_all(b"line1\nline2\n")
            .expect("failed to write temp file");

        let env = test_env_with_read();
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "t".to_string(),
            title: format!("[{{{{ read('{}') }}}}]", file.path().display()),
            body: "b".to_string(),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        // Only the final trailing newline is trimmed; internal newlines preserved.
        assert_eq!(rendered.title, "[line1\nline2]");
    }

    // ExecutableCommandAction validation

    #[test]
    fn test_executable_command_new_rejects_empty() {
        let err = ExecutableCommandAction::new(String::new(), vec![]).unwrap_err();
        assert!(err.contains("must not be empty"));
    }

    #[test]
    fn test_executable_command_new_rejects_null_byte_in_command() {
        let err = ExecutableCommandAction::new("bad\0cmd".into(), vec![]).unwrap_err();
        assert!(err.contains("null byte"));
    }

    #[test]
    fn test_executable_command_new_rejects_null_byte_in_arg() {
        let err = ExecutableCommandAction::new("ok".into(), vec!["a\0b".into()]).unwrap_err();
        assert!(err.contains("null byte"));
    }

    #[test]
    fn test_executable_command_new_rejects_long_command() {
        let long = "x".repeat(MAX_COMMAND_LEN + 1);
        let err = ExecutableCommandAction::new(long, vec![]).unwrap_err();
        assert!(err.contains("max"));
    }

    #[test]
    fn test_executable_command_new_rejects_long_arg() {
        let long = "x".repeat(MAX_COMMAND_LEN + 1);
        let err = ExecutableCommandAction::new("ok".into(), vec![long]).unwrap_err();
        assert!(err.contains("max"));
    }

    #[test]
    fn test_executable_command_new_accepts_valid() {
        let exec = ExecutableCommandAction::new("mpv".into(), vec!["-q".into()]).unwrap();
        assert_eq!(exec.command, "mpv");
        assert_eq!(exec.args, vec!["-q"]);
    }

    // Topic::render() with actions → RenderedTopic

    #[test]
    fn test_render_topic_with_valid_actions() {
        let env = Environment::new();
        let ctx = render_ctx(r#"{"camera": "front"}"#);

        let topic = Topic {
            pattern: "test".to_string(),
            title: "T".to_string(),
            body: "B".to_string(),
            image: None,
            actions: vec![
                LabeledAction {
                    label: "Open {{ camera }}".to_string(),
                    config: Action::Url(UrlAction {
                        url: "https://ex.com/{{ camera }}".into(),
                    }),
                },
                LabeledAction {
                    label: "Play".to_string(),
                    config: Action::Command(CommandAction {
                        command: "mpv".into(),
                        args: vec!["{{ camera }}.m3u8".into()],
                    }),
                },
            ],
            app_name: None,
            icon: None,
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.actions.len(), 2);
        assert_eq!(rendered.actions[0].label, "Open front");
        match &rendered.actions[0].executable {
            ExecutableAction::Url(url) => assert_eq!(url, "https://ex.com/front"),
            _ => panic!("expected Url"),
        }
        assert_eq!(rendered.actions[1].label, "Play");
        match &rendered.actions[1].executable {
            ExecutableAction::Command(cmd) => {
                assert_eq!(cmd.command, "mpv");
                assert_eq!(cmd.args, vec!["front.m3u8"]);
            }
            _ => panic!("expected Command"),
        }
    }

    // Action URL scheme validation (W4 security fix)

    #[test]
    fn test_url_scheme_http_allowed() {
        let env = Environment::new();
        let ctx = render_ctx(r#"{}"#);
        let action = Action::Url(UrlAction {
            url: "http://example.com".to_string(),
        });
        let rendered = action.to_executable(&env, &ctx).unwrap();
        match rendered {
            ExecutableAction::Url(url) => assert_eq!(url, "http://example.com"),
            _ => panic!("expected Url variant"),
        }
    }

    #[test]
    fn test_url_scheme_https_allowed() {
        let env = Environment::new();
        let ctx = render_ctx(r#"{}"#);
        let action = Action::Url(UrlAction {
            url: "https://example.com".to_string(),
        });
        let rendered = action.to_executable(&env, &ctx).unwrap();
        match rendered {
            ExecutableAction::Url(url) => assert_eq!(url, "https://example.com"),
            _ => panic!("expected Url variant"),
        }
    }

    #[test]
    fn test_url_scheme_file_rejected() {
        let env = Environment::new();
        let ctx = render_ctx(r#"{}"#);
        let action = Action::Url(UrlAction {
            url: "file:///etc/passwd".to_string(),
        });
        assert!(action.to_executable(&env, &ctx).is_err());
    }

    #[test]
    fn test_url_scheme_custom_app_rejected() {
        let env = Environment::new();
        let ctx = render_ctx(r#"{}"#);
        let action = Action::Url(UrlAction {
            url: "myapp://open/something".to_string(),
        });
        assert!(action.to_executable(&env, &ctx).is_err());
    }

    #[test]
    fn test_url_scheme_payload_controlled_rejected() {
        // Simulates a compromised publisher injecting a file:// URL via template
        let env = Environment::new();
        let ctx = render_ctx(r#"{"url": "file:///etc/shadow"}"#);
        let action = Action::Url(UrlAction {
            url: "{{ url }}".to_string(),
        });
        assert!(action.to_executable(&env, &ctx).is_err());
    }

    #[test]
    fn test_url_scheme_invalid_url_rejected() {
        let env = Environment::new();
        let ctx = render_ctx(r#"{}"#);
        let action = Action::Url(UrlAction {
            url: "not a url".to_string(),
        });
        assert!(action.to_executable(&env, &ctx).is_err());
    }

    #[test]
    fn test_render_topic_with_invalid_command_returns_err() {
        let env = Environment::new();
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "test".to_string(),
            title: "T".to_string(),
            body: "B".to_string(),
            image: None,
            actions: vec![LabeledAction {
                label: "Bad".to_string(),
                config: Action::Command(CommandAction {
                    command: String::new(), // empty → invalid
                    args: vec![],
                }),
            }],
            app_name: None,
            icon: None,
        };

        let result = topic.render(&env, &ctx);
        assert!(result.is_err());
    }

    // N3: app_name and icon fields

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
    fn test_render_app_name_and_icon_defaults() {
        let env = Environment::new();
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "frigate/events".to_string(),
            title: "T".to_string(),
            body: "B".to_string(),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.app_name, "mqtt2dbus");
        assert_eq!(rendered.icon, "");
    }

    #[test]
    fn test_render_app_name_and_icon_custom() {
        let env = Environment::new();
        let ctx = render_ctx(r#"{"camera": "front_door"}"#);

        let topic = Topic {
            pattern: "frigate/events".to_string(),
            title: "T".to_string(),
            body: "B".to_string(),
            image: None,
            actions: Vec::new(),
            app_name: Some("Frigate {{ camera }}".to_string()),
            icon: Some("video-camera".to_string()),
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.app_name, "Frigate front_door");
        assert_eq!(rendered.icon, "video-camera");
    }

    // N9: load-time validation of topic patterns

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
        let err = Config::load(&path.path().to_path_buf(), &Environment::new())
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
        let err = Config::load(&path.path().to_path_buf(), &Environment::new())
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
        let err = Config::load(&path.path().to_path_buf(), &Environment::new())
            .expect_err("mid-pattern '#' should be rejected at load time");
        let chain = err_chain(&err);
        assert!(
            chain.contains("'#' in an unsupported position"),
            "error should mention unsupported '#', got: {chain}"
        );
        Ok(())
    }

    // W1: deny_unknown_fields on Config and MqttSettings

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
        let err = Config::load(&path.path().to_path_buf(), &Environment::new())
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
        let err = Config::load(&path.path().to_path_buf(), &Environment::new())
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
        let config = Config::load(&path.path().to_path_buf(), &Environment::new())?;
        assert_eq!(config.topics[0].pattern, "frigate/events/#");
        Ok(())
    }
}
