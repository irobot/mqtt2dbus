//! Dispatch-time rendering and click-time action validation.
//!
//! `Topic::render` renders titles, bodies, image URLs, app names, and action
//! *labels* against a message; the result still has an unfetched image URL
//! and raw (unrendered) action payloads. Icons are resolved at config load
//! time, not per message — see `crate::config::IconTemplate`.
//!
//! At click time, `Action::to_executable` renders and validates action
//! payloads: navigate URLs (http/https scheme + `AllowedHosts`), command
//! args (literal-prefix, null-byte, and length rules), and MQTT actions
//! (literal topic re-validation; payload length and null-byte rules).
//! `command` fields are never template-rendered.
//!
//! Rendering goes through two capability newtypes that the compiler keeps
//! apart: [`LoadEnvironment`] (`env()` + `read()`, config-load-time only)
//! and [`MessageEnvironment`] (`env()` only, per-message and click time),
//! built by [`build_load_environment`] / [`build_message_environment`].

use anyhow::{Context, Result, bail};
use minijinja::{Environment, Value};
use tracing::warn;

use crate::config::{Action, CommandAction, LabeledAction, MqttAction, Topic};
use crate::secrets::TextReader;
use crate::template::{Rendered, Template};
use crate::urlpolicy::AllowedHosts;
use serde::Deserialize;

/// Byte cap enforced on a command string and on each rendered command
/// argument (not on their sum) by `ExecutableCommandAction::new` /
/// `ArgTemplate::render`.
pub(crate) const MAX_COMMAND_AND_ARG_LEN: usize = 4096;

/// Byte cap enforced by `ExecutableMqttAction::new` on rendered MQTT
/// action payloads.
pub(crate) const MAX_PUBLISH_PAYLOAD_LEN: usize = 64 * 1024;

/// Schemes permitted for action-button URLs.
const ALLOWED_URL_SCHEMES: &[&str] = &["http", "https"];

/// Base environment shared by both factories: registers `env()` only.
/// Globals such as `settings` are attached afterwards via
/// `MessageEnvironment::add_global`.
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
pub(crate) fn build_message_environment() -> MessageEnvironment {
    MessageEnvironment::from_environment(build_base_environment())
}

/// Config-load-time template environment: `env()` + `read()`.
///
/// `read()` is scoped to this environment because config files are authored
/// by the operator, not influenced by the MQTT payload. `read()` failures
/// warn and render as empty (undefined) rather than aborting rendering.
pub(crate) fn build_load_environment() -> LoadEnvironment {
    let mut env = build_base_environment();

    // Register `read()` as a config-load-time function. Templates can call
    // {{ read('/path/to/file') }} to read a file's contents (e.g. secrets
    // files); trailing `\n` characters are trimmed. On failure it warns
    // and returns undefined, so rendering continues and
    // `{{ read('...') | default('fallback') }}` keeps working. The guards
    // themselves live in `crate::secrets`.
    env.add_function("read", |path: String| -> Value {
        match TextReader::secret_file().read(&path) {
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
/// Render sites that run at config load (settings values, MQTT connection
/// fields, topic icons, `allowed_hosts` entries) receive this type rather
/// than [`MessageEnvironment`]. Guarantee: production construction is only
/// possible through [`build_load_environment`], which registers `read()`;
/// the wrapping constructor is private, so no other code can produce a
/// load-time environment with a different function set. Test builds use
/// the `#[cfg(test)]` constructors below.
pub(crate) struct LoadEnvironment(Environment<'static>);

impl LoadEnvironment {
    /// Wrap a raw environment. Private: only [`build_load_environment`]
    /// can construct a load-time environment in production builds.
    fn from_environment(env: Environment<'static>) -> Self {
        Self(env)
    }

    /// Wrap a raw environment for tests that need a custom function set.
    #[cfg(test)]
    pub(crate) fn from_environment_for_test(env: Environment<'static>) -> Self {
        Self(env)
    }

    /// Fresh empty environment for tests that do not need any template
    /// functions.
    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Self {
        Self(Environment::new())
    }

    /// Render a config-side template with `env()` and `read()` available;
    /// rendering errors propagate. (`environment()` additionally exposes
    /// `render_str` for crate-internal load-time rendering of raw strings.)
    pub(crate) fn render(&self, template: &Template, ctx: &Value) -> Result<Rendered> {
        template.render(&self.0, ctx)
    }

    /// Raw environment access for load-time `render_str` calls (settings
    /// values are rendered directly, not through a [`Template`]).
    /// Crate-internal.
    pub(crate) fn environment(&self) -> &Environment<'static> {
        &self.0
    }

    /// Test-only mutable access, e.g. registering a stub template function
    /// in tests outside this module.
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
/// The newtype distinguishes load-time from message-time rendering at
/// render sites, and production construction is only possible through
/// [`build_message_environment`]: the wrapping constructor is private,
/// so no other code can produce a message-time environment with a
/// different function set. Test builds use the `#[cfg(test)]`
/// constructors below.
pub(crate) struct MessageEnvironment(Environment<'static>);

impl MessageEnvironment {
    /// Wrap a raw environment. Private: only
    /// [`build_message_environment`] can construct a message-time
    /// environment in production builds.
    fn from_environment(env: Environment<'static>) -> Self {
        Self(env)
    }

    /// Wrap a raw environment for tests that need a custom function set.
    #[cfg(test)]
    pub(crate) fn from_environment_for_test(env: Environment<'static>) -> Self {
        Self(env)
    }

    /// Fresh empty environment for tests that do not need any template
    /// functions.
    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Self {
        Self(Environment::new())
    }

    /// Render a template against a payload-derived context using only
    /// `env()` (no `read()`); rendering errors propagate.
    pub(crate) fn render(&self, template: &Template, ctx: &Value) -> Result<Rendered> {
        template.render(&self.0, ctx)
    }

    /// Raw environment access, test-only: the environment-invariant tests
    /// assert on the registered function set through it.
    #[cfg(test)]
    pub(crate) fn test_environment(&self) -> &Environment<'static> {
        &self.0
    }

    /// Add a global visible to templates rendered after this call.
    /// Callers attach `settings` before rendering.
    pub(crate) fn add_global(&mut self, name: &'static str, value: Value) {
        self.0.add_global(name, value)
    }
}

/// Config-side newtype for command args. Serde-transparent; the inner
/// Template is private and [`ArgTemplate::render`] is the only way out, and
/// it applies the literal-prefix + null-byte + length rules.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub(crate) struct ArgTemplate(Template);

impl ArgTemplate {
    #[cfg(test)]
    /// Wrap a `Template` for non-serde construction;
    /// deserialization uses the transparent newtype.
    pub(crate) fn new(t: Template) -> Self {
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
    /// - Null bytes and lengths exceeding [`MAX_COMMAND_AND_ARG_LEN`] are rejected.
    ///
    /// An empty rendered arg is allowed.
    pub(crate) fn render(&self, env: &MessageEnvironment, ctx: &Value) -> Result<RenderedArg> {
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
        if arg.len() > MAX_COMMAND_AND_ARG_LEN {
            bail!(
                "an argument is {} bytes (max {})",
                arg.len(),
                MAX_COMMAND_AND_ARG_LEN
            );
        }
        Ok(RenderedArg(rendered))
    }
}

/// Config-side newtype for the `navigate` action payload. Serde-transparent;
/// the inner Template is private and [`UrlTemplate::render`] is the only
/// way out, and it applies the URL scheme and host allow-list rules.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub(crate) struct UrlTemplate(Template);

impl UrlTemplate {
    #[cfg(test)]
    /// Wrap a `Template` for non-serde construction;
    /// deserialization uses the transparent newtype.
    pub(crate) fn new(t: Template) -> Self {
        Self(t)
    }

    /// Render and validate a navigate URL: on success, return the rendered
    /// string verbatim (parsing only validates it), requiring an
    /// `http`/`https` scheme and checking the host against
    /// `allowed_hosts` — an empty list allows every host. Errors on
    /// template failure, unparseable output, disallowed scheme, or host
    /// rejection.
    pub(crate) fn render(
        &self,
        env: &MessageEnvironment,
        ctx: &Value,
        allowed_hosts: &AllowedHosts,
    ) -> Result<Rendered> {
        let rendered = env
            .render(&self.0, ctx)
            .with_context(|| format!("failed to render action URL template '{}'", self.0))?;
        let url_str = rendered.as_str();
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
        allowed_hosts.check_url(&parsed)?;
        Ok(rendered)
    }
}

/// Spawn-safe rendered command arg. Cannot be constructed outside the
/// [`ArgTemplate`] path: the field is private and there is no other
/// constructor, so every value of this type has passed the
/// literal-prefix + null-byte + length rules in [`ArgTemplate::render`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RenderedArg(Rendered);

impl RenderedArg {
    /// The validated argument string, safe to pass as a single argv element
    /// to `tokio::process::Command::arg`.
    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// A command ready for spawning: a literal `command` validated by `new`,
/// plus pre-validated `args`. Prefer `new` — the fields are public, so
/// direct struct construction does not enforce the checks.
#[derive(Clone, Debug)]
pub(crate) struct ExecutableCommandAction {
    /// Never template-rendered, by design: rendering it would allow
    /// payload-controlled binary substitution. Feeds
    /// `tokio::process::Command::new` directly.
    pub(crate) command: String,
    /// Pre-validated via `ArgTemplate::render`; `new` does not re-check them.
    pub(crate) args: Vec<RenderedArg>,
}

impl ExecutableCommandAction {
    /// Fails on empty command, null bytes in the command, and command
    /// strings exceeding [`MAX_COMMAND_AND_ARG_LEN`]. Args arrive
    /// pre-validated via [`ArgTemplate::render`].
    pub(crate) fn new(command: String, args: Vec<RenderedArg>) -> Result<Self, String> {
        if command.is_empty() {
            return Err("command must not be empty".into());
        }
        if let Some(pos) = command.find('\0') {
            return Err(format!(
                "command '{}' contains a null byte",
                &command[..pos]
            ));
        }
        if command.len() > MAX_COMMAND_AND_ARG_LEN {
            return Err(format!(
                "command is {} bytes (max {})",
                command.len(),
                MAX_COMMAND_AND_ARG_LEN
            ));
        }
        Ok(Self { command, args })
    }
}

/// An MQTT publish ready for sending. `new` re-validates the literal
/// `topic` and checks the already-rendered `payload` (null bytes,
/// ≤ `MAX_PUBLISH_PAYLOAD_LEN`); rendering the payload happens in
/// `Action::to_executable`. Fields are public, so direct construction
/// bypasses `new`.
#[derive(Clone, Debug)]
pub(crate) struct ExecutableMqttAction {
    /// Literal publish topic; never template-rendered.
    pub(crate) topic: String,
    /// Rendered payload, at most [`MAX_PUBLISH_PAYLOAD_LEN`] bytes and
    /// free of null bytes.
    pub(crate) payload: Rendered,
}

impl ExecutableMqttAction {
    /// Fails on a topic rejected by `validate_publish_topic`, on null
    /// bytes in the payload, and on payloads exceeding
    /// [`MAX_PUBLISH_PAYLOAD_LEN`]. Topic rules (wildcards, whitespace,
    /// template syntax, length): see `crate::config::validate_publish_topic`.
    /// An empty payload is allowed.
    pub(crate) fn new(topic: String, payload: Rendered) -> Result<Self, String> {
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

/// `Url` is a rendered, scheme- and host-validated URL; `Command` and
/// `Mqtt` carry validated payloads. Prefer `Action::to_executable` over
/// constructing variants directly — variants are public constructors and
/// do not re-validate.
#[derive(Clone, Debug)]
pub(crate) enum ExecutableAction {
    Url(Rendered),
    Command(ExecutableCommandAction),
    Mqtt(ExecutableMqttAction),
}

/// A dispatch-time rendered action: rendered label + the raw, unrendered
/// action (rendered and validated at click time).
#[derive(Clone, Debug)]
pub(crate) struct RenderedAction {
    /// Rendered at dispatch time.
    pub(crate) label: Rendered,
    /// Raw, unrendered config action; rendered and validated at click time.
    pub(crate) action: Action,
}

/// Output of `Topic::render`. Title, body, image, app name, and action
/// labels are rendered; `image` is still a URL to fetch, and each action's
/// payload template remains raw for click time. Icon is absent: it is
/// resolved at config load time, not per message.
#[derive(Debug)]
pub(crate) struct RenderedTopic {
    /// Rendered.
    pub(crate) title: Rendered,
    /// Rendered.
    pub(crate) body: Rendered,
    /// Rendered URL, or `None` if the template is absent or renders empty.
    pub(crate) image: Option<Rendered>,
    /// Labels rendered; action payloads raw.
    pub(crate) actions: Vec<RenderedAction>,
    /// Rendered.
    pub(crate) app_name: Rendered,
}

impl Topic {
    /// Render all templates. Action labels are rendered; action payloads are
    /// carried through raw for click-time rendering and validation. An
    /// image template that renders to an empty string becomes `None`; a
    /// missing `app_name` becomes `Rendered::literal("mqtt2dbus")`. Render
    /// errors abort with context naming the field and topic.
    pub(crate) fn render(&self, env: &MessageEnvironment, ctx: &Value) -> Result<RenderedTopic> {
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
                    action: la.action.clone(),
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
    pub(crate) fn render_label(&self, env: &MessageEnvironment, ctx: &Value) -> Result<Rendered> {
        env.render(&self.label, ctx)
            .with_context(|| format!("failed to render action label '{}'", self.label))
    }
}

impl Action {
    /// Render and validate an action against `ctx` for execution at click time.
    /// `navigate`: render, then require http/https and an allowed host.
    /// `exec`: render args via `ArgTemplate::render` (literal-prefix, null-byte,
    /// and length rules); `command` is used literally, never rendered, then
    /// checked by `ExecutableCommandAction::new`. `publish`: `topic` is a
    /// literal, re-validated by `ExecutableMqttAction::new`; the payload is
    /// rendered and checked there. Any failure returns `Err` and the caller
    /// drops the click.
    pub(crate) fn to_executable(
        &self,
        env: &MessageEnvironment,
        ctx: &Value,
        allowed_hosts: &AllowedHosts,
    ) -> Result<ExecutableAction> {
        match self {
            Action::Url(url) => Ok(ExecutableAction::Url(url.render(
                env,
                ctx,
                allowed_hosts,
            )?)),
            Action::Command(CommandAction { command, args }) => {
                let rendered_args = args
                    .iter()
                    .map(|arg| arg.render(env, ctx))
                    .collect::<Result<Vec<RenderedArg>>>()?;
                let exec = ExecutableCommandAction::new(command.clone(), rendered_args)
                    .map_err(anyhow::Error::msg)
                    .with_context(|| "command action validation failed")?;
                Ok(ExecutableAction::Command(exec))
            }
            Action::Mqtt(MqttAction { topic, payload }) => {
                let rendered = env.render(payload, ctx).with_context(|| {
                    format!("failed to render action payload template '{payload}'")
                })?;
                let exec = ExecutableMqttAction::new(topic.clone(), rendered)
                    .map_err(anyhow::Error::msg)
                    .with_context(|| "mqtt action validation failed")?;
                Ok(ExecutableAction::Mqtt(exec))
            }
        }
    }
}

#[cfg(test)]
mod tests;
