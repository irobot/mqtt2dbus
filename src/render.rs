//! Template rendering and action validation.
//!
//! Transforms deserialized config types (from `crate::config`) into
//! fully-rendered runtime values ready for D-Bus dispatch: titles, bodies,
//! images, app names, and action *labels* are rendered here. (Icons are not
//! rendered per message; they are resolved at config load time — see
//! `crate::config::IconTemplate`.) Action
//! *payloads* stay raw; they are rendered and security-validated at click
//! time via [`Action::to_executable`] (URL scheme allow-listing +
//! config-level host allow-list, command null-byte/length checks).
//!
//! Rendering goes through two capability newtypes that the compiler keeps
//! apart: [`LoadEnvironment`] (`env()` + `read()`, config-load-time only)
//! and [`MessageEnvironment`] (`env()` only, per-message and click time),
//! built by [`build_load_environment`] / [`build_message_environment`].

use anyhow::{Context, Result, bail};
use minijinja::{Environment, Value};
use tracing::warn;

use crate::config::{Action, CommandAction, LabeledAction, MqttAction, Topic, UrlAction};
use crate::secrets::read_file_bounded;
use crate::template::{Rendered, Template};
use crate::urlpolicy::AllowedHosts;
use serde::Deserialize;

/// Maximum allowed length (in bytes) for a command or any single argument.
pub const MAX_COMMAND_LEN: usize = 4096;

/// Maximum allowed length (in bytes) for a rendered MQTT action payload.
pub const MAX_PUBLISH_PAYLOAD_LEN: usize = 64 * 1024;

/// Schemes permitted for action-button URLs.
const ALLOWED_URL_SCHEMES: &[&str] = &["http", "https"];

/// Builds the base minijinja template environment with the `env()` function
/// registered. The public factories wrap the result in a capability
/// newtype; additional globals (e.g. `settings`) are attached through the
/// newtype's `add_global`.
fn build_base_environment() -> Environment<'static> {
    let mut env = Environment::new();

    // Register `env()` as a render-time function. Templates can call
    // {{ env('VAR_NAME') }} to read any environment variable directly.
    // Returns undefined (renders as empty string) if the var is not set,
    // so `{{ env('VAR') | default('fallback') }}` works naturally.
    env.add_function("env", |name: String| -> Value {
        std::env::var(&name)
            .map(Value::from)
            .unwrap_or(Value::UNDEFINED)
    });

    env
}

/// Per-message and click-time template environment: `env()` only.
///
/// `read()` is deliberately not registered here: in these contexts the MQTT
/// payload is part of the template context, which would let a publisher
/// influence the file path passed to `read()`. Callers attach additional
/// globals (e.g. `settings`) via [`MessageEnvironment::add_global`].
pub fn build_message_environment() -> MessageEnvironment {
    MessageEnvironment::from_environment(build_base_environment())
}

/// Config-load-time template environment: `env()` + `read()`.
///
/// `read()` is scoped to this environment because config files are authored
/// by the operator, not influenced by the MQTT payload.
pub fn build_load_environment() -> LoadEnvironment {
    let mut env = build_base_environment();

    // Register `read()` as a config-load-time function. Templates can call
    // {{ read('/path/to/file') }} to read a file's contents (e.g. secrets
    // files); trailing newlines are trimmed. Any failure (traversal
    // rejection, missing file, oversize, non-UTF-8) logs a warning and
    // returns undefined, so `{{ read('...') | default('fallback') }}` keeps
    // working and load-time rendering never aborts startup over a file
    // problem. The guards themselves live in `crate::secrets`.
    env.add_function("read", |path: String| -> Value {
        match read_file_bounded(&path) {
            Ok(contents) => Value::from(contents.trim_end_matches('\n')),
            Err(reason) => {
                warn!(path = %path, reason = %reason, "read() refused");
                Value::UNDEFINED
            }
        }
    });

    LoadEnvironment::from_environment(env)
}

/// Config-load-time rendering capability: `env()` + `read()`.
///
/// Wraps the environment built by [`build_load_environment`] so render
/// sites that run at config load (settings values, MQTT connection fields,
/// topic icons, `allowed_hosts` entries) can only be handed this
/// environment class — never the payload-facing [`MessageEnvironment`].
///
/// Review invariant: `from_environment` and the test-only
/// `environment_mut` are crate-internal; nothing structurally prevents a
/// future commit from registering `read()` in [`build_message_environment`]
/// or wrapping a load environment where a message environment belongs.
/// The environment-invariant tests in this module are the regression guard.
pub struct LoadEnvironment(Environment<'static>);

impl LoadEnvironment {
    /// Wrap a raw environment. Crate-internal: production construction goes
    /// through [`build_load_environment`].
    pub(crate) fn from_environment(env: Environment<'static>) -> Self {
        Self(env)
    }

    /// Render a config-side template. Delegates to [`Template::render`],
    /// the only minijinja-level entry point.
    pub fn render(&self, template: &Template, ctx: &Value) -> Result<Rendered> {
        template.render(&self.0, ctx)
    }

    /// Raw environment access for load-time `render_str` calls (settings
    /// values are rendered directly, not through a [`Template`]).
    /// Crate-internal.
    pub(crate) fn environment(&self) -> &Environment<'static> {
        &self.0
    }

    /// Raw mutable environment access, test-only: lets test setup register
    /// custom template functions on an otherwise production-shaped
    /// environment.
    #[cfg(test)]
    pub(crate) fn environment_mut(&mut self) -> &mut Environment<'static> {
        &mut self.0
    }
}

/// Per-message and click-time rendering capability: `env()` only, no
/// `read()` — in these contexts the MQTT payload (or its retained copy) is
/// part of the template context, which would let a publisher influence the
/// file path passed to `read()`.
///
/// Wraps the environment built by [`build_message_environment`] so render
/// sites in those contexts can only be handed this environment class —
/// never the load environment with its `read()`.
///
/// Review invariant: see [`LoadEnvironment`]. The newtype enforces *usage*
/// at render sites, not full construction hygiene; `from_environment`,
/// `environment_mut`, and [`MessageEnvironment::add_global`] are
/// crate-internal.
pub struct MessageEnvironment(Environment<'static>);

impl MessageEnvironment {
    /// Wrap a raw environment. Crate-internal: production construction goes
    /// through [`build_message_environment`].
    pub(crate) fn from_environment(env: Environment<'static>) -> Self {
        Self(env)
    }

    /// Render a template against a payload-derived context. Delegates to
    /// [`Template::render`], the only minijinja-level entry point.
    pub fn render(&self, template: &Template, ctx: &Value) -> Result<Rendered> {
        template.render(&self.0, ctx)
    }

    /// Raw environment access, test-only: the environment-invariant tests
    /// assert on the registered function set through it.
    #[cfg(test)]
    pub(crate) fn environment(&self) -> &Environment<'static> {
        &self.0
    }

    /// Add a global (e.g. `settings`) after construction. Crate-internal
    /// thin delegate; the event loop and the click-time listener both
    /// attach `settings` post-construction.
    pub(crate) fn add_global(&mut self, name: &'static str, value: Value) {
        self.0.add_global(name, value)
    }
}

/// Config-side newtype for command args. Serde-transparent; the inner
/// Template is private and [`ArgTemplate::render`] is the only way out, and
/// it applies the literal-prefix + null-byte + length rules.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct ArgTemplate(Template);

impl ArgTemplate {
    // Deserialization goes through the serde-transparent newtype; this is
    // the construction API for tests and non-serde callers.
    #[allow(dead_code)]
    pub fn new(t: Template) -> Self {
        Self(t)
    }

    /// Render and validate this arg template. This is the single validation
    /// point for command args:
    ///
    /// - **Literal-prefix rule:** the rendered output may start with `-`
    ///   only if the raw template starts with `-` (an author-literal prefix).
    ///   Minijinja emits literal text before the first `{{` verbatim, and all
    ///   delimiters (`{{`, `{%`, `{#`) start with `{`, so a raw string starting
    ///   with `-` guarantees a literal `-` in the output; otherwise a leading
    ///   `-` would let the payload mint a flag.
    /// - Null bytes and lengths exceeding [`MAX_COMMAND_LEN`] are rejected.
    pub fn render(&self, env: &MessageEnvironment, ctx: &Value) -> Result<RenderedArg> {
        let template = self.0.as_str();
        let rendered = env
            .render(&self.0, ctx)
            .with_context(|| format!("failed to render command arg template '{template}'"))?;
        if !template.starts_with('-') && rendered.as_str().starts_with('-') {
            bail!(
                "rendered argument starts with '-' but the template does not: '{template}' \
                 (possible flag injection)"
            );
        }
        let arg = rendered.as_str();
        if let Some(pos) = arg.find('\0') {
            bail!("argument '{}' contains a null byte", &arg[..pos]);
        }
        if arg.len() > MAX_COMMAND_LEN {
            bail!(
                "an argument is {} bytes (max {})",
                arg.len(),
                MAX_COMMAND_LEN
            );
        }
        Ok(RenderedArg(rendered))
    }
}

/// Spawn-safe rendered command arg. Cannot be constructed outside the
/// [`ArgTemplate`] path: the field is private and there is no other
/// constructor, so every value of this type has passed the
/// literal-prefix + null-byte + length rules in [`ArgTemplate::render`]
/// (enforced structurally, not by a compile-fail test — no trybuild in this
/// repo).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedArg(Rendered);

impl RenderedArg {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// A fully-rendered, validated command ready for spawning.
/// The command field is validated at construction; args are validated at
/// [`ArgTemplate::render`], so an invalid value cannot exist in this type.
#[derive(Clone, Debug)]
pub struct ExecutableCommandAction {
    /// Never template-rendered, by design: rendering it would allow
    /// payload-controlled binary substitution. Feeds
    /// `std::process::Command::new` directly.
    pub command: String,
    pub args: Vec<RenderedArg>,
}

impl ExecutableCommandAction {
    /// Fails on empty command, null bytes in the command, and command
    /// strings exceeding MAX_COMMAND_LEN. Args arrive pre-validated via
    /// [`ArgTemplate::render`].
    pub fn new(command: String, args: Vec<RenderedArg>) -> Result<Self, String> {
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
        Ok(Self { command, args })
    }
}

/// A fully-rendered, validated MQTT publish ready for sending. The topic
/// is a literal, re-validated at construction; the payload is rendered
/// and capped at click time, so an invalid value cannot exist in this type.
#[derive(Clone, Debug)]
pub struct ExecutableMqttAction {
    /// Literal publish topic; never template-rendered.
    pub topic: String,
    /// Rendered payload, at most [`MAX_PUBLISH_PAYLOAD_LEN`] bytes and
    /// free of null bytes.
    pub payload: Rendered,
}

impl ExecutableMqttAction {
    /// Fails on a topic rejected by `validate_publish_topic`, on null
    /// bytes in the payload, and on payloads exceeding
    /// [`MAX_PUBLISH_PAYLOAD_LEN`]. An empty payload is allowed.
    pub fn new(topic: String, payload: Rendered) -> Result<Self, String> {
        crate::config::validate_publish_topic(&topic)?;
        let payload_str = payload.as_str();
        if let Some(pos) = payload_str.find('\0') {
            return Err(format!(
                "mqtt action payload contains a null byte at offset {pos}"
            ));
        }
        if payload_str.len() > MAX_PUBLISH_PAYLOAD_LEN {
            return Err(format!(
                "mqtt action payload is {} bytes (max {})",
                payload_str.len(),
                MAX_PUBLISH_PAYLOAD_LEN
            ));
        }
        Ok(Self { topic, payload })
    }
}

/// Runtime counterpart to the config-level `Action` enum.
/// Carries final values, validated at construction.
#[derive(Clone, Debug)]
pub enum ExecutableAction {
    Url(Rendered),
    Command(ExecutableCommandAction),
    Mqtt(ExecutableMqttAction),
}

/// A dispatch-time rendered action: rendered label + the raw, unrendered
/// action config (rendered and validated at click time).
#[derive(Clone, Debug)]
pub struct RenderedAction {
    pub label: Rendered,
    pub action: Action,
}

/// The output of `Topic::render()`. All fields are final, concrete values.
/// No templates remain. Image is a URL (fetching happens elsewhere). The
/// icon is deliberately absent: it is resolved at config load time, not per
/// message (see `crate::config::IconTemplate`).
#[derive(Debug)]
pub struct RenderedTopic {
    pub title: Rendered,
    pub body: Rendered,
    pub image: Option<Rendered>,
    pub actions: Vec<RenderedAction>,
    pub app_name: Rendered,
}

/// Validate a rendered action URL: allowed scheme and, unless empty,
/// a host on the configured allow-list.
fn validate_action_url(url: &Rendered, allowlist: &AllowedHosts) -> Result<Rendered> {
    let url_str = url.as_str();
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
    allowlist.check_url(&parsed)?;
    Ok(url.clone())
}

impl Topic {
    /// Render all templates. Action labels are rendered; action payloads are
    /// carried through raw for click-time rendering and validation.
    pub fn render(&self, env: &MessageEnvironment, ctx: &Value) -> Result<RenderedTopic> {
        let title = env
            .render(&self.title, ctx)
            .with_context(|| format!("failed to render title for topic {}", self.pattern))?;

        let body = env
            .render(&self.body, ctx)
            .with_context(|| format!("failed to render body for topic {}", self.pattern))?;

        let image = self
            .image
            .as_ref()
            .map(|template| {
                env.render(template, ctx).with_context(|| {
                    format!(
                        "failed to render image template: {} for topic: {}",
                        self.pattern, template
                    )
                })
            })
            .transpose()?
            .filter(|url| !url.as_str().is_empty());

        let actions = self
            .actions
            .iter()
            .map(|la| {
                let label = la
                    .render_label(env, ctx)
                    .with_context(|| format!("failed to render action '{}'", la.label))?;
                Ok(RenderedAction {
                    label,
                    action: la.config.clone(),
                })
            })
            .collect::<Result<Vec<RenderedAction>>>()?;

        let app_name = self
            .app_name
            .as_ref()
            .map(|template| {
                env.render(template, ctx).with_context(|| {
                    format!("failed to render app_name for topic {}", self.pattern)
                })
            })
            .transpose()?
            .unwrap_or_else(|| Rendered::literal("mqtt2dbus"));

        Ok(RenderedTopic {
            title,
            body,
            image,
            actions,
            app_name,
        })
    }
}

impl LabeledAction {
    /// Render the label template. The action payload is untouched; it is
    /// rendered and validated at click time by [`Action::to_executable`].
    pub fn render_label(&self, env: &MessageEnvironment, ctx: &Value) -> Result<Rendered> {
        env.render(&self.label, ctx)
            .with_context(|| format!("failed to render action label '{}'", self.label))
    }
}

impl Action {
    /// Render templates in this action and convert to its executable form.
    /// The `command` field is intentionally NOT rendered, preventing payload-controlled binary substitution.
    pub fn to_executable(
        &self,
        env: &MessageEnvironment,
        ctx: &Value,
        allowlist: &AllowedHosts,
    ) -> Result<ExecutableAction> {
        match self {
            Action::Url(UrlAction { url }) => {
                let rendered_url = env
                    .render(url, ctx)
                    .with_context(|| format!("failed to render action URL template '{url}'"))?;
                let validated = validate_action_url(&rendered_url, allowlist)?;
                Ok(ExecutableAction::Url(validated))
            }
            Action::Command(CommandAction { command, args }) => {
                let rendered_args = args
                    .iter()
                    .map(|arg| arg.render(env, ctx))
                    .collect::<Result<Vec<RenderedArg>>>()?;
                let exec = ExecutableCommandAction::new(command.clone(), rendered_args)
                    .map_err(|e| anyhow::anyhow!("command action validation failed: {e}"))?;
                Ok(ExecutableAction::Command(exec))
            }
            Action::Mqtt(MqttAction { topic, payload }) => {
                let rendered = env.render(payload, ctx).with_context(|| {
                    format!("failed to render action payload template '{payload}'")
                })?;
                let exec = ExecutableMqttAction::new(topic.clone(), rendered)
                    .map_err(|e| anyhow::anyhow!("mqtt action validation failed: {e}"))?;
                Ok(ExecutableAction::Mqtt(exec))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn tmpl(s: &str) -> crate::template::Template {
        s.into()
    }

    fn arg(s: &str) -> ArgTemplate {
        ArgTemplate::new(tmpl(s))
    }

    fn render_ctx(json: &str) -> Value {
        serde_json::from_str(json).expect("failed to parse render context as JSON")
    }

    /// Build a message environment with an `env()` function backed by
    /// the provided map — no global process env involved.
    fn test_env(vars: &[(&str, &str)]) -> MessageEnvironment {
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
        MessageEnvironment::from_environment(env)
    }

    /// Build a test load environment from the production load-time
    /// factory, so the `read()` tests exercise the real registration.
    fn test_env_with_read() -> LoadEnvironment {
        build_load_environment()
    }

    /// Fresh empty message environment for tests that only need plain
    /// template rendering (no `env()`/`read()` functions).
    fn msg_env() -> MessageEnvironment {
        MessageEnvironment::from_environment(Environment::new())
    }

    /// Fresh empty load environment for tests that call load-time APIs
    /// (e.g. `AllowedHosts::from_templates`).
    fn test_load_env() -> LoadEnvironment {
        LoadEnvironment::from_environment(Environment::new())
    }

    mod topic {
        use super::*;

        #[test]
        fn test_render_drops_empty_image() {
            let env = msg_env();
            let ctx = render_ctx("{}");

            let topic = Topic {
                pattern: "frigate/events".into(),
                title: tmpl("Title"),
                body: tmpl("Body"),
                image: Some(tmpl("")),
                actions: Vec::new(),
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            let rendered = topic.render(&env, &ctx).unwrap();
            assert_eq!(rendered.image, None);
        }

        #[test]
        fn test_render_propagates_error() {
            let env = msg_env();
            let ctx = render_ctx("{}");

            let topic = Topic {
                pattern: "frigate/events".into(),
                title: tmpl("{{ "),
                body: tmpl("Body"),
                image: None,
                actions: Vec::new(),
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            assert!(topic.render(&env, &ctx).is_err());
        }

        #[test]
        fn test_render_replaces_template_variables() {
            let env = msg_env();
            let ctx = render_ctx(r#"{"camera_name": "front_door"}"#);

            let topic = Topic {
                pattern: "frigate/events".into(),
                title: tmpl("{{ camera_name }} snapshot"),
                body: tmpl("Motion detected on {{ camera_name }}"),
                image: None,
                actions: Vec::new(),
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            let rendered = topic.render(&env, &ctx).unwrap();
            assert_eq!(rendered.title.as_str(), "front_door snapshot");
            assert_eq!(rendered.body.as_str(), "Motion detected on front_door");
        }

        #[test]
        fn test_render_replaces_nested_template_variables() {
            let env = msg_env();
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
                pattern: "frigate/reviews".into(),
                title: tmpl("{{ after.severity | capitalize }}"),
                body: tmpl("A {{ after.data.objects | join(', ') }} detected: {{ after.camera }}"),
                image: None,
                actions: Vec::new(),
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            let rendered = topic.render(&env, &ctx).unwrap();
            assert_eq!(rendered.title.as_str(), "Record");
            assert_eq!(rendered.body.as_str(), "A person, car detected: front_door");
        }

        #[test]
        fn test_render_image_template_with_settings() {
            let mut env = msg_env();
            env.add_global(
                "settings",
                Value::from_pairs([("frigate_base_url", "https://frigate.example.com")]),
            );
            let ctx = render_ctx(
                r#"{"after": {"camera": "front_door", "id": "1718987128.947436-g92ztx"}}"#,
            );

            let topic = Topic {
                pattern: "frigate/reviews".into(),
                title: tmpl("Event"),
                body: tmpl("Body"),
                image: Some(tmpl(
                    "{{ settings.frigate_base_url }}/api/events/{{ after.id }}/thumbnail.jpg",
                )),
                actions: Vec::new(),
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            let rendered = topic.render(&env, &ctx).unwrap();
            assert_eq!(
                rendered.image.as_ref().map(Rendered::as_str),
                Some(
                    "https://frigate.example.com/api/events/1718987128.947436-g92ztx/thumbnail.jpg"
                )
            );
        }

        #[test]
        fn test_render_topic_with_valid_actions() {
            let env = msg_env();
            let ctx = render_ctx(r#"{"camera": "front"}"#);

            let topic = Topic {
                pattern: "test".into(),
                title: tmpl("T"),
                body: tmpl("B"),
                image: None,
                actions: vec![
                    LabeledAction {
                        label: tmpl("Open {{ camera }}"),
                        config: Action::Url(UrlAction {
                            url: "https://ex.com/{{ camera }}".into(),
                        }),
                    },
                    LabeledAction {
                        label: tmpl("Play"),
                        config: Action::Command(CommandAction {
                            command: "mpv".into(),
                            args: vec![arg("{{ camera }}.m3u8")],
                        }),
                    },
                ],
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            let rendered = topic.render(&env, &ctx).unwrap();
            assert_eq!(rendered.actions.len(), 2);
            // Labels are rendered at dispatch time...
            assert_eq!(rendered.actions[0].label.as_str(), "Open front");
            // ...action payloads stay raw (templates intact) for click time.
            match &rendered.actions[0].action {
                Action::Url(UrlAction { url }) => {
                    assert_eq!(url, &tmpl("https://ex.com/{{ camera }}"))
                }
                _ => panic!("expected Url"),
            }
            assert_eq!(rendered.actions[1].label.as_str(), "Play");
            match &rendered.actions[1].action {
                Action::Command(cmd) => {
                    assert_eq!(cmd.command, "mpv");
                    assert_eq!(cmd.args, vec![arg("{{ camera }}.m3u8")]);
                }
                _ => panic!("expected Command"),
            }
        }

        #[test]
        fn test_render_app_name_default() {
            let env = msg_env();
            let ctx = render_ctx("{}");

            let topic = Topic {
                pattern: "frigate/events".into(),
                title: tmpl("T"),
                body: tmpl("B"),
                image: None,
                actions: Vec::new(),
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            let rendered = topic.render(&env, &ctx).unwrap();
            assert_eq!(rendered.app_name.as_str(), "mqtt2dbus");
        }

        #[test]
        fn test_render_app_name_payload_rendered() {
            // The icon is finalized at config load time, not per message;
            // app_name stays payload-rendered (display-label only).
            let env = msg_env();
            let ctx = render_ctx(r#"{"camera": "front_door"}"#);

            let topic = Topic {
                pattern: "frigate/events".into(),
                title: tmpl("T"),
                body: tmpl("B"),
                image: None,
                actions: Vec::new(),
                app_name: Some(tmpl("Frigate {{ camera }}")),
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            let rendered = topic.render(&env, &ctx).unwrap();
            assert_eq!(rendered.app_name.as_str(), "Frigate front_door");
        }
    }

    mod actions {
        use super::*;

        #[test]
        fn test_render_labeled_action() {
            let env = msg_env();
            let ctx = render_ctx(r#"{"camera_name": "front_door"}"#);

            let labeled = LabeledAction {
                label: tmpl("Open {{ camera_name }}"),
                config: Action::Url(UrlAction {
                    url: tmpl("https://example.com/{{ camera_name }}"),
                }),
            };

            let label = labeled.render_label(&env, &ctx).unwrap();
            assert_eq!(label.as_str(), "Open front_door");
            // The action config is untouched by label rendering.
            match &labeled.config {
                Action::Url(UrlAction { url }) => {
                    assert_eq!(url, &tmpl("https://example.com/{{ camera_name }}"))
                }
                _ => panic!("expected an Action::Url"),
            }
        }

        #[test]
        fn test_render_action_command_renders_args() {
            let env = msg_env();
            let ctx = render_ctx(r#"{"camera_name": "front_door"}"#);

            let action = Action::Command(CommandAction {
                command: "mpv".to_string(),
                args: vec![arg("{{ camera_name }}/index.m3u8"), arg("--gpu-api=opengl")],
            });

            let rendered = action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .unwrap();
            match rendered {
                ExecutableAction::Command(ExecutableCommandAction { command, args }) => {
                    assert_eq!(command, "mpv");
                    assert_eq!(args.len(), 2);
                    assert_eq!(args[0].as_str(), "front_door/index.m3u8");
                    assert_eq!(args[1].as_str(), "--gpu-api=opengl");
                }
                _ => panic!("expected an ExecutableAction::Command"),
            }
        }

        #[test]
        fn test_render_action_command_does_not_render_command_field() {
            let env = msg_env();
            let ctx = render_ctx(r#"{"camera_name": "evil"}"#);
            let action = Action::Command(CommandAction {
                command: "{{ camera_name }}".to_string(), // would be dangerous if rendered
                args: vec![],
            });
            let rendered = action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .unwrap();
            match rendered {
                ExecutableAction::Command(ExecutableCommandAction { command, .. }) => {
                    assert_eq!(command, "{{ camera_name }}"); // must remain unrendered
                }
                _ => panic!("expected an ExecutableAction::Command"),
            }
        }

        #[test]
        fn test_render_action_url() {
            let env = msg_env();
            let ctx = render_ctx(r#"{"camera_name": "front_door"}"#);

            let action = Action::Url(UrlAction {
                url: tmpl("https://example.com/{{ camera_name }}"),
            });

            let rendered = action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .unwrap();
            match rendered {
                ExecutableAction::Url(url) => {
                    assert_eq!(url.as_str(), "https://example.com/front_door")
                }
                _ => panic!("expected an ExecutableAction::Url"),
            }
        }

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
        fn test_executable_command_new_rejects_long_command() {
            let long = "x".repeat(MAX_COMMAND_LEN + 1);
            let err = ExecutableCommandAction::new(long, vec![]).unwrap_err();
            assert!(err.contains("max"));
        }

        #[test]
        fn test_executable_command_new_accepts_valid() {
            let rendered_arg = arg("-q").render(&msg_env(), &Value::UNDEFINED).unwrap();
            let exec = ExecutableCommandAction::new("mpv".into(), vec![rendered_arg]).unwrap();
            assert_eq!(exec.command, "mpv");
            assert_eq!(exec.args[0].as_str(), "-q");
        }

        #[test]
        fn test_render_action_mqtt_renders_payload_against_context() {
            let mut env = test_env(&[("DOOR_TOKEN", "s3cret")]);
            env.add_global(
                "settings",
                Value::from_pairs([("door_prefix", "home/door")]),
            );
            let ctx = render_ctx(r#"{"after": {"camera": "front_door"}}"#);
            let action = Action::Mqtt(MqttAction {
                topic: "home/door/lock/set".to_string(),
                payload: tmpl("{{ after.camera }}:{{ env('DOOR_TOKEN') }}"),
            });
            let rendered = action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .unwrap();
            match rendered {
                ExecutableAction::Mqtt(ExecutableMqttAction { topic, payload }) => {
                    assert_eq!(topic, "home/door/lock/set");
                    assert_eq!(payload.as_str(), "front_door:s3cret");
                }
                _ => panic!("expected an ExecutableAction::Mqtt"),
            }
        }

        #[test]
        fn test_render_action_mqtt_topic_not_rendered() {
            let env = msg_env();
            let ctx = render_ctx(r#"{"camera": "evil"}"#);
            let action = Action::Mqtt(MqttAction {
                topic: "home/door/lock/set".to_string(),
                payload: tmpl("{{ camera }}"),
            });
            let rendered = action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .unwrap();
            match rendered {
                ExecutableAction::Mqtt(ExecutableMqttAction { topic, .. }) => {
                    assert_eq!(topic, "home/door/lock/set");
                }
                _ => panic!("expected an ExecutableAction::Mqtt"),
            }
        }

        #[test]
        fn test_render_action_mqtt_empty_payload_allowed() {
            let env = msg_env();
            let ctx = render_ctx(r#"{"missing": "x"}"#);
            let action = Action::Mqtt(MqttAction {
                topic: "home/door/lock/set".to_string(),
                payload: tmpl("{{ absent }}"),
            });
            let rendered = action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .unwrap();
            match rendered {
                ExecutableAction::Mqtt(ExecutableMqttAction { payload, .. }) => {
                    assert_eq!(payload.as_str(), "");
                }
                _ => panic!("expected an ExecutableAction::Mqtt"),
            }
        }

        #[test]
        fn test_render_action_mqtt_over_cap_payload_rejected() {
            let env = msg_env();
            let action = Action::Mqtt(MqttAction {
                topic: "home/door/lock/set".to_string(),
                payload: tmpl("{{ big }}"),
            });
            let ctx = render_ctx(
                &serde_json::json!({"big": "x".repeat(MAX_PUBLISH_PAYLOAD_LEN + 1)}).to_string(),
            );
            let err = action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .expect_err("over-cap payload should be rejected");
            assert!(
                format!("{err:#}").contains("mqtt action validation failed"),
                "unexpected error: {err:#}"
            );
        }

        #[test]
        fn test_render_action_mqtt_null_byte_payload_rejected() {
            let env = msg_env();
            let ctx = render_ctx(r#"{"value": "a\u0000b"}"#);
            let action = Action::Mqtt(MqttAction {
                topic: "home/door/lock/set".to_string(),
                payload: tmpl("{{ value }}"),
            });
            assert!(
                action
                    .to_executable(&env, &ctx, &AllowedHosts::default())
                    .is_err(),
                "payload with a null byte should be rejected"
            );
        }

        #[test]
        fn test_render_action_mqtt_template_error_propagates() {
            let env = msg_env();
            let ctx = render_ctx(r#"{"value": 42}"#);
            let action = Action::Mqtt(MqttAction {
                topic: "home/door/lock/set".to_string(),
                payload: tmpl("{{ value | unknown_filter }}"),
            });
            assert!(
                action
                    .to_executable(&env, &ctx, &AllowedHosts::default())
                    .is_err(),
                "template error should propagate"
            );
        }

        #[test]
        fn test_executable_mqtt_new_rejects_invalid_topic() {
            let err =
                ExecutableMqttAction::new("home/#/set".into(), Rendered::literal("x")).unwrap_err();
            assert!(err.contains("wildcard"), "unexpected error: {err}");
            let err = ExecutableMqttAction::new("home door/set".into(), Rendered::literal("x"))
                .unwrap_err();
            assert!(err.contains("whitespace"), "unexpected error: {err}");
            let err = ExecutableMqttAction::new("home/{{x}}/set".into(), Rendered::literal("x"))
                .unwrap_err();
            assert!(err.contains("template syntax"), "unexpected error: {err}");
        }

        #[test]
        fn test_executable_mqtt_new_accepts_valid() {
            let exec =
                ExecutableMqttAction::new("home/door/lock/set".into(), Rendered::literal("unlock"))
                    .unwrap();
            assert_eq!(exec.topic, "home/door/lock/set");
            assert_eq!(exec.payload.as_str(), "unlock");
        }

        #[test]
        fn test_url_scheme_http_allowed() {
            let env = msg_env();
            let ctx = render_ctx(r#"{}"#);
            let action = Action::Url(UrlAction {
                url: tmpl("http://example.com"),
            });
            let rendered = action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .unwrap();
            match rendered {
                ExecutableAction::Url(url) => assert_eq!(url.as_str(), "http://example.com"),
                _ => panic!("expected Url variant"),
            }
        }

        #[test]
        fn test_url_scheme_https_allowed() {
            let env = msg_env();
            let ctx = render_ctx(r#"{}"#);
            let action = Action::Url(UrlAction {
                url: tmpl("https://example.com"),
            });
            let rendered = action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .unwrap();
            match rendered {
                ExecutableAction::Url(url) => assert_eq!(url.as_str(), "https://example.com"),
                _ => panic!("expected Url variant"),
            }
        }

        #[test]
        fn test_url_scheme_file_rejected() {
            let env = msg_env();
            let ctx = render_ctx(r#"{}"#);
            let action = Action::Url(UrlAction {
                url: tmpl("file:///etc/passwd"),
            });
            assert!(
                action
                    .to_executable(&env, &ctx, &AllowedHosts::default())
                    .is_err()
            );
        }

        #[test]
        fn test_url_scheme_custom_app_rejected() {
            let env = msg_env();
            let ctx = render_ctx(r#"{}"#);
            let action = Action::Url(UrlAction {
                url: tmpl("myapp://open/something"),
            });
            assert!(
                action
                    .to_executable(&env, &ctx, &AllowedHosts::default())
                    .is_err()
            );
        }

        #[test]
        fn test_url_scheme_payload_controlled_rejected() {
            // Simulates a compromised publisher injecting a file:// URL via template
            let env = msg_env();
            let ctx = render_ctx(r#"{"url": "file:///etc/shadow"}"#);
            let action = Action::Url(UrlAction {
                url: tmpl("{{ url }}"),
            });
            assert!(
                action
                    .to_executable(&env, &ctx, &AllowedHosts::default())
                    .is_err()
            );
        }

        #[test]
        fn test_url_scheme_invalid_url_rejected() {
            let env = msg_env();
            let ctx = render_ctx(r#"{}"#);
            let action = Action::Url(UrlAction {
                url: tmpl("not a url"),
            });
            assert!(
                action
                    .to_executable(&env, &ctx, &AllowedHosts::default())
                    .is_err()
            );
        }

        #[test]
        fn test_render_topic_with_invalid_command_fails_at_click_time() {
            let env = msg_env();
            let ctx = render_ctx("{}");

            let topic = Topic {
                pattern: "test".into(),
                title: tmpl("T"),
                body: tmpl("B"),
                image: None,
                actions: vec![LabeledAction {
                    label: tmpl("Bad"),
                    config: Action::Command(CommandAction {
                        command: String::new(), // empty → invalid
                        args: vec![],
                    }),
                }],
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            // Dispatch-time rendering no longer validates action payloads...
            let rendered = topic.render(&env, &ctx).expect("render should succeed");
            // ...the invalid command only fails when the action is executed.
            let err = rendered.actions[0]
                .action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .expect_err("click-time validation should reject the empty command");
            assert!(err.to_string().contains("must not be empty"));
        }

        #[test]
        fn test_payload_controlled_file_url_passes_render_rejected_at_click() {
            // A compromised publisher injects a file:// URL via the payload.
            // Dispatch-time rendering keeps the template verbatim; the scheme
            // allow-list only applies when the action is rendered at click time.
            let env = msg_env();
            let ctx = render_ctx(r#"{"url": "file:///etc/shadow"}"#);

            let topic = Topic {
                pattern: "test".into(),
                title: tmpl("T"),
                body: tmpl("B"),
                image: None,
                actions: vec![LabeledAction {
                    label: tmpl("Open"),
                    config: Action::Url(UrlAction {
                        url: tmpl("{{ url }}"),
                    }),
                }],
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            let rendered = topic.render(&env, &ctx).expect("render should succeed");
            let action = &rendered.actions[0].action;
            assert!(
                action
                    .to_executable(&env, &ctx, &AllowedHosts::default())
                    .is_err(),
                "click-time validation should reject the file:// URL"
            );
        }

        #[test]
        fn test_payload_controlled_url_to_disallowed_host_rejected_at_click() {
            // Same shape as the file:// test, but for the host allow-list:
            // dispatch-time rendering keeps the template verbatim; the
            // host policy applies when the action is rendered at click time.
            let env = msg_env();
            let ctx = render_ctx(r#"{"url": "http://169.254.169.254/latest/meta-data"}"#);
            let allowlist = AllowedHosts::from_templates(
                vec![crate::urlpolicy::HostTemplate::new(tmpl("example.com"))],
                &test_load_env(),
            )
            .expect("valid test allow-list");

            let topic = Topic {
                pattern: "test".into(),
                title: tmpl("T"),
                body: tmpl("B"),
                image: None,
                actions: vec![LabeledAction {
                    label: tmpl("Open"),
                    config: Action::Url(UrlAction {
                        url: tmpl("{{ url }}"),
                    }),
                }],
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            let rendered = topic.render(&env, &ctx).expect("render should succeed");
            let action = &rendered.actions[0].action;
            let err = action
                .to_executable(&env, &ctx, &allowlist)
                .expect_err("click-time validation should reject the disallowed host");
            assert!(err.to_string().contains("allowed_hosts"), "got: {err}");
        }

        #[test]
        fn test_payload_controlled_url_to_allowed_host_passes_at_click() {
            let env = msg_env();
            let ctx = render_ctx(r#"{"url": "http://example.com/open"}"#);
            let allowlist = AllowedHosts::from_templates(
                vec![crate::urlpolicy::HostTemplate::new(tmpl("example.com"))],
                &test_load_env(),
            )
            .expect("valid test allow-list");

            let topic = Topic {
                pattern: "test".into(),
                title: tmpl("T"),
                body: tmpl("B"),
                image: None,
                actions: vec![LabeledAction {
                    label: tmpl("Open"),
                    config: Action::Url(UrlAction {
                        url: tmpl("{{ url }}"),
                    }),
                }],
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            let rendered = topic.render(&env, &ctx).expect("render should succeed");
            let action = &rendered.actions[0].action;
            let executable = action
                .to_executable(&env, &ctx, &allowlist)
                .expect("allowed host should pass click-time validation");
            match executable {
                ExecutableAction::Url(url) => {
                    assert_eq!(url.as_str(), "http://example.com/open")
                }
                _ => panic!("expected an ExecutableAction::Url"),
            }
        }
    }

    /// Literal-prefix rule tests: the rendered arg may start with `-` only
    /// when the raw template starts with `-` (author-literal prefix).
    mod args {
        use super::*;

        fn render_arg(template: &str, ctx_json: &str) -> Result<RenderedArg> {
            let env = msg_env();
            let ctx = render_ctx(ctx_json);
            arg(template).render(&env, &ctx)
        }

        #[test]
        fn test_static_dash_arg_passes() {
            assert_eq!(render_arg("-e", "{}").unwrap().as_str(), "-e");
        }

        #[test]
        fn test_payload_minted_flag_rejected() {
            let err = render_arg("{{ x }}", r#"{"x": "--no-config"}"#).unwrap_err();
            assert!(err.to_string().contains("flag injection"), "got: {err}");
        }

        #[test]
        fn test_literal_prefix_before_expression_passes() {
            let rendered = render_arg("--url={{ x }}", r#"{"x": "evil"}"#).unwrap();
            assert_eq!(rendered.as_str(), "--url=evil");
        }

        #[test]
        fn test_leading_literal_text_hides_payload_flag() {
            let rendered = render_arg("foo{{ x }}", r#"{"x": "--flag"}"#).unwrap();
            assert_eq!(rendered.as_str(), "foo--flag");
        }

        #[test]
        fn test_payload_rendering_without_leading_dash_passes() {
            let rendered = render_arg("{{ x }}", r#"{"x": "normal"}"#).unwrap();
            assert_eq!(rendered.as_str(), "normal");
        }

        #[test]
        fn test_template_that_is_exactly_a_dash_passes() {
            let rendered = render_arg("-", "{}").unwrap();
            assert_eq!(rendered.as_str(), "-");
        }

        #[test]
        fn test_empty_render_passes() {
            let rendered = render_arg("{{ x }}", r#"{"x": ""}"#).unwrap();
            assert_eq!(rendered.as_str(), "");
        }

        #[test]
        fn test_whitespace_control_does_not_grant_trust() {
            // `{{-` starts with `{`, not `-`, so the rendered output is not
            // trusted even though the expression is payload-controlled.
            let err = render_arg("{{- x }}", r#"{"x": "--flag"}"#).unwrap_err();
            assert!(err.to_string().contains("flag injection"), "got: {err}");
            let rendered = render_arg("{{- x }}", r#"{"x": "ok"}"#).unwrap();
            assert_eq!(rendered.as_str(), "ok");
        }

        #[test]
        fn test_arg_template_rejects_null_byte_in_rendered_arg() {
            // NUL arrives via the payload context; the literal-prefix rule is
            // not triggered, the null-byte check is.
            let err = render_arg("{{ x }}", r#"{"x": "a\u0000b"}"#).unwrap_err();
            assert!(err.to_string().contains("null byte"), "got: {err}");
        }

        #[test]
        fn test_arg_template_rejects_over_length_arg() {
            let long = arg(&"x".repeat(MAX_COMMAND_LEN + 1));
            let err = long.render(&msg_env(), &render_ctx("{}")).unwrap_err();
            assert!(err.to_string().contains("max"), "got: {err}");
        }

        #[test]
        fn test_end_to_end_hostile_payload_rejected() {
            let env = msg_env();
            let ctx = render_ctx(r#"{"x": "--config=/evil"}"#);
            let action = Action::Command(CommandAction {
                command: "someapp".to_string(),
                args: vec![arg("{{ x }}")],
            });
            let err = action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .unwrap_err();
            assert!(err.to_string().contains("flag injection"), "got: {err}");
        }

        #[test]
        fn test_end_to_end_literal_prefixed_template_passes() {
            let env = msg_env();
            let ctx = render_ctx(r#"{"x": "opengl"}"#);
            let action = Action::Command(CommandAction {
                command: "someapp".to_string(),
                args: vec![arg("--gpu-api={{ x }}")],
            });
            let rendered = action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .unwrap();
            match rendered {
                ExecutableAction::Command(ExecutableCommandAction { command, args }) => {
                    assert_eq!(command, "someapp");
                    assert_eq!(args[0].as_str(), "--gpu-api=opengl");
                }
                _ => panic!("expected an ExecutableAction::Command"),
            }
        }
    }

    mod environments {
        use super::*;

        #[test]
        fn test_render_env_function_resolves_var() {
            let env = test_env(&[("MY_VAR", "render_value")]);
            let ctx = render_ctx("{}");

            let topic = Topic {
                pattern: "t".into(),
                title: tmpl("{{ env('MY_VAR') }}"),
                body: tmpl("b"),
                image: None,
                actions: Vec::new(),
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            let rendered = topic.render(&env, &ctx).unwrap();
            assert_eq!(rendered.title.as_str(), "render_value");
        }

        #[test]
        fn test_render_env_function_missing_var_empty() {
            let env = test_env(&[]);
            let ctx = render_ctx("{}");

            let topic = Topic {
                pattern: "t".into(),
                title: tmpl("[{{ env('DOES_NOT_EXIST') }}]"),
                body: tmpl("b"),
                image: None,
                actions: Vec::new(),
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            let rendered = topic.render(&env, &ctx).unwrap();
            // Missing var → UNDEFINED → renders as empty string.
            assert_eq!(rendered.title.as_str(), "[]");
        }

        #[test]
        fn test_render_env_function_no_recursion() {
            let env = test_env(&[("RECUR", "{{ env('OTHER') }}")]);
            let ctx = render_ctx("{}");

            let topic = Topic {
                pattern: "t".into(),
                title: tmpl("{{ env('RECUR') }}"),
                body: tmpl("b"),
                image: None,
                actions: Vec::new(),
                app_name: None,
                icon: None,
                event_key: None,
                renotify_on: Vec::new(),
                retain: None,
            };

            let rendered = topic.render(&env, &ctx).unwrap();
            // The function returns the raw string; it is NOT re-parsed as a template.
            assert_eq!(rendered.title.as_str(), "{{ env('OTHER') }}");
        }

        #[test]
        fn test_render_read_function_reads_file() {
            let mut file = tempfile::NamedTempFile::new().expect("failed to create temp file");
            use std::io::Write;
            file.write_all(b"my_secret_value\n")
                .expect("failed to write temp file");

            let env = test_env_with_read();
            let ctx = render_ctx("{}");

            // `read()` is a load-time capability: it is exercised through a
            // plain Template rendered by the load environment, not through
            // `Topic::render` (which only accepts a MessageEnvironment).
            let template = tmpl(&format!("{{{{ read('{}') }}}}", file.path().display()));
            let rendered = env.render(&template, &ctx).unwrap();
            // Trailing newline is trimmed.
            assert_eq!(rendered.as_str(), "my_secret_value");
        }

        #[test]
        fn test_render_read_function_missing_file_empty() {
            // Create a temp file then delete it, leaving a unique non-existent path.
            let temp = tempfile::NamedTempFile::new().expect("failed to create temp file");
            let path = temp.path().to_path_buf();
            std::fs::remove_file(&path).expect("failed to remove temp file");

            let env = test_env_with_read();
            let ctx = render_ctx("{}");

            let template = tmpl(&format!("[{{{{ read('{}') }}}}]", path.display()));
            let rendered = env.render(&template, &ctx).unwrap();
            // Missing file → UNDEFINED → renders as empty string.
            assert_eq!(rendered.as_str(), "[]");
        }

        #[test]
        fn test_render_read_function_trims_trailing_newline() {
            let mut file = tempfile::NamedTempFile::new().expect("failed to create temp file");
            use std::io::Write;
            file.write_all(b"line1\nline2\n")
                .expect("failed to write temp file");

            let env = test_env_with_read();
            let ctx = render_ctx("{}");

            let template = tmpl(&format!("[{{{{ read('{}') }}}}]", file.path().display()));
            let rendered = env.render(&template, &ctx).unwrap();
            // Only the final trailing newline is trimmed; internal newlines preserved.
            assert_eq!(rendered.as_str(), "[line1\nline2]");
        }

        #[test]
        fn test_newtype_render_delegates_to_template_render() {
            // Both newtypes expose render() as the only template entry;
            // the raw environment stays private.
            let load_env = test_load_env();
            let message_env = msg_env();
            let ctx = render_ctx(r#"{"k": "v"}"#);
            assert_eq!(
                load_env.render(&tmpl("static"), &ctx).unwrap().as_str(),
                "static"
            );
            assert_eq!(
                message_env.render(&tmpl("{{ k }}"), &ctx).unwrap().as_str(),
                "v"
            );
        }

        #[test]
        fn test_message_environment_has_env_but_not_read() {
            let env = build_message_environment();
            let ctx = render_ctx("{}");

            // env() is registered: rendering succeeds (undefined renders empty).
            assert!(
                env.environment()
                    .render_str("[{{ env('NO_SUCH_VAR') }}]", &ctx)
                    .is_ok()
            );
            // read() is not: calling an unknown function is a render error.
            let err = env
                .environment()
                .render_str("{{ read('/etc/hostname') }}", &ctx)
                .expect_err("read() must not be callable in the message environment");
            assert!(err.to_string().contains("unknown"), "got: {err}");
        }

        #[test]
        fn test_load_environment_has_env_and_read() {
            let mut file = tempfile::NamedTempFile::new().expect("failed to create temp file");
            use std::io::Write;
            file.write_all(b"load-secret\n")
                .expect("failed to write temp file");

            let env = build_load_environment();
            let ctx = render_ctx("{}");

            assert!(
                env.environment()
                    .render_str("[{{ env('NO_SUCH_VAR') }}]", &ctx)
                    .is_ok()
            );
            assert_eq!(
                env.environment()
                    .render_str(
                        &format!("{{{{ read('{}') }}}}", file.path().display()),
                        &ctx
                    )
                    .unwrap(),
                "load-secret"
            );
        }

        #[test]
        fn test_load_environment_reads_file_via_template_render() {
            // End-to-end load-time path: a Template rendered through the load
            // environment picks up the file contents.
            let mut file = tempfile::NamedTempFile::new().expect("failed to create temp file");
            use std::io::Write;
            file.write_all(b"secret-from-file\n")
                .expect("failed to write temp file");

            let env = build_load_environment();
            let ctx = render_ctx("{}");
            let template = tmpl(&format!("{{{{ read('{}') }}}}", file.path().display()));
            let rendered = env.render(&template, &ctx).unwrap();
            assert_eq!(rendered.as_str(), "secret-from-file");
        }
    }
}
