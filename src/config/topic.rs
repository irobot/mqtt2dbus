use anyhow::{Context, Result, bail};
use minijinja::Value;
use serde::{Deserialize, Deserializer, de::Error as DeError};
use std::{collections::BTreeMap, fmt, str::FromStr};

use crate::path::DottedPath;
use crate::render::{ArgTemplate, LoadEnvironment, UrlTemplate};
use crate::template::{Rendered, Template};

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
pub(crate) const DEFAULT_PLAIN_PORT: Port = Port(1883);
/// Default MQTT port when TLS is active.
pub(crate) const DEFAULT_TLS_PORT: Port = Port(8883);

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
pub(crate) fn validate_topic_event_fields(topic: &Topic) -> Result<()> {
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
pub(crate) fn validate_topic_pattern(pattern: &TopicPattern) -> Result<()> {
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
