//! `Template` is a config-supplied string rendered through minijinja against a
//! caller-supplied `minijinja::Value` context. `Rendered` is that render's
//! output, or a literal supplied directly (see [`Rendered::literal`]).
//!
//! A `Rendered` value is final output and must not be rendered again.
//! Construction is restricted: no `Deserialize` or `From<String>`/`From<&str>`.
//! That restriction does not prevent re-rendering an already-obtained value
//! through `as_str()`; callers must not do so.
//!
//! The only ways to obtain one are [`Template::render`], [`Rendered::literal`],
//! and [`Rendered::EMPTY`].

use std::fmt;

use anyhow::Result;
use minijinja::{Environment, Value};
use serde::Deserialize;

/// Unrendered minijinja template supplied in config.
///
/// Stored verbatim; syntax and evaluation are not checked until
/// [`Template::render`].
///
/// `#[serde(transparent)]` keeps the on-disk config format a plain string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(transparent)]
pub(crate) struct Template(String);

impl Template {
    /// The template source exactly as written in config, before any rendering.
    ///
    /// Returns the literal text, including any `{{ … }}` expressions,
    /// exactly as supplied. Reading it never evaluates the template or
    /// checks its syntax, so callers can inspect its structure (for
    /// example, whether it contains template delimiters) without
    /// triggering a render.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// Render this template with `env` against `ctx`, returning the evaluated
    /// string as a `Rendered`.
    ///
    /// Returns `Err` on a syntax or evaluation failure, with no error context
    /// added here. Performs no validation beyond minijinja evaluation — no
    /// scheme, host, length, or null-byte checks — and may return an empty
    /// string; validation, where required, is the caller's responsibility.
    pub(crate) fn render(&self, env: &Environment<'_>, ctx: &Value) -> Result<Rendered> {
        Ok(Rendered(env.render_str(&self.0, ctx)?))
    }
}

impl From<&str> for Template {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl From<String> for Template {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl fmt::Display for Template {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Final rendered string, or a literal supplied directly via
/// [`Rendered::literal`] / [`Rendered::EMPTY`].
///
/// This type performs no validation: scheme, host, length, and null-byte
/// rules, where required, are enforced by the caller that produced or
/// consumes the value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Rendered(String);

impl Rendered {
    /// Construct a `Rendered` from a value known not to need rendering,
    /// stored verbatim: `{{ … }}` in `s` is not evaluated, and no validation
    /// is performed. Typical uses are built-in defaults and CLI/file-supplied
    /// overrides. Do not use for template output; use [`Template::render`].
    pub(crate) fn literal(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    /// The empty string as a `Rendered` value.
    pub(crate) const EMPTY: Rendered = Rendered(String::new());

    /// The final string value, ready to use as-is.
    ///
    /// Returns the evaluated template output, or the literal text supplied
    /// when the value was created directly. The returned text is final: it
    /// must be used as plain text and not passed through template
    /// rendering again.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    #[cfg(test)]
    /// Consume this value and return the owned string.
    pub(crate) fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for Rendered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unrendered(s: &str) -> Template {
        s.into()
    }

    /// `Template` deserializes transparently: TOML string fields land verbatim
    /// in `Template`.
    #[test]
    fn template_deserializes_transparently_from_toml_topic() {
        let raw = r#"
            match = "frigate/events"
            title = "Front {{ after.camera }}"
            body = "on {{ after.camera }}"
        "#;
        let topic: crate::config::Topic = toml::from_str(raw).unwrap();
        assert_eq!(topic.title, unrendered("Front {{ after.camera }}"));
        assert_eq!(topic.body, unrendered("on {{ after.camera }}"));
    }

    #[test]
    fn template_deserializes_transparently_from_json_topic() {
        let raw = r#"{"match": "t", "title": "T {{ x }}", "body": "b"}"#;
        let topic: crate::config::Topic = serde_json::from_str(raw).unwrap();
        assert_eq!(topic.title, unrendered("T {{ x }}"));
    }

    #[test]
    fn template_as_str_returns_raw_string() {
        assert_eq!(
            unrendered("Front {{ after.camera }}").as_str(),
            "Front {{ after.camera }}"
        );
    }

    #[test]
    fn template_render_success() {
        let env = Environment::new();
        let ctx: minijinja::Value = serde_json::from_str(r#"{"name": "front_door"}"#).unwrap();
        let rendered = unrendered("{{ name }}!").render(&env, &ctx).unwrap();
        assert_eq!(rendered.as_str(), "front_door!");
    }

    #[test]
    fn template_render_error_propagates() {
        let env = Environment::new();
        let ctx: minijinja::Value = serde_json::from_str("{}").unwrap();
        assert!(unrendered("{{ ").render(&env, &ctx).is_err());
    }

    #[test]
    fn rendered_literal_and_empty() {
        let lit = Rendered::literal("mqtt2dbus");
        assert_eq!(lit.as_str(), "mqtt2dbus");
        assert_eq!(lit, Rendered::literal(String::from("mqtt2dbus")));
        assert_eq!(Rendered::EMPTY, Rendered::literal(""));
        assert_eq!(Rendered::EMPTY.as_str(), "");
    }

    #[test]
    fn rendered_display_and_into_string() {
        let r = unrendered("hello")
            .render(&Environment::new(), &minijinja::Value::UNDEFINED)
            .unwrap();
        assert_eq!(r.to_string(), "hello");
        assert_eq!(r.into_string(), "hello".to_string());
    }
}
