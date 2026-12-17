//! The `Template`/`Rendered` pair: minijinja input and output newtypes.
//!
//! `Template` is a config-supplied string that is rendered through
//! minijinja against a context (MQTT payload, settings, etc.). `Rendered`
//! is the output of such a rendering — or a deliberate literal. Values of
//! type `Rendered` have already been rendered and must never be fed to
//! `Environment::render_str` again; the type system enforces this: there is
//! no `Deserialize` impl and no `From<String>`/`From<&str>` for `Rendered`.
//! The only ways to obtain one are [`Template::render`] and
//! [`Rendered::literal`].

use std::fmt;

use anyhow::Result;
use minijinja::{Environment, Value};
use serde::Deserialize;

/// A minijinja template string from config, rendered against a context at
/// render time.
///
/// `#[serde(transparent)]` keeps the on-disk config format a plain string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(transparent)]
pub struct Template(String);

impl Template {
    /// Construct from a `String`. Test helpers and non-`&str` callers use
    /// this; the `From` impls cover the common cases.
    // No production call site in the binary crate today; the constructor is
    // part of the config-side construction API (exercised by tests).
    #[allow(dead_code)]
    pub fn new(s: String) -> Self {
        Self(s)
    }

    /// The raw template string, before rendering. Lets validation inspect
    /// literal structure of the source template (e.g. a leading `-` prefix).
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Render through `env` against `ctx`. No error context is added here;
    /// each call site supplies its own (they carry distinct messages).
    pub fn render(&self, env: &Environment<'_>, ctx: &Value) -> Result<Rendered> {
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

/// A fully-rendered value, or a deliberate literal.
///
/// Invariant: values of this type have already been rendered (or are known
/// literals) and must never be rendered through minijinja again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Rendered(String);

impl Rendered {
    /// Construct a known-literal value: built-in defaults, CLI-supplied
    /// values. Never for template output — use [`Template::render`] for
    /// that.
    pub fn literal(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    /// The empty rendered value (e.g. the icon default).
    pub const EMPTY: Rendered = Rendered(String::new());

    pub fn as_str(&self) -> &str {
        &self.0
    }

    // No production call site in the binary crate today (D-Bus and command
    // boundaries unwrap via `as_str()`); kept as the consuming accessor.
    #[allow(dead_code)]
    pub fn into_string(self) -> String {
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

    fn tmpl(s: &str) -> Template {
        s.into()
    }

    /// `Template` deserializes transparently: a config string field lands
    /// verbatim in the `Template`, and a `Topic` parses unchanged.
    #[test]
    fn template_deserializes_transparently_from_toml_topic() {
        let raw = r#"
            match = "frigate/events"
            title = "Front {{ after.camera }}"
            body = "on {{ after.camera }}"
        "#;
        let topic: crate::config::Topic = toml::from_str(raw).unwrap();
        assert_eq!(topic.title, tmpl("Front {{ after.camera }}"));
        assert_eq!(topic.body, tmpl("on {{ after.camera }}"));
    }

    #[test]
    fn template_deserializes_transparently_from_json_topic() {
        let raw = r#"{"match": "t", "title": "T {{ x }}", "body": "b"}"#;
        let topic: crate::config::Topic = serde_json::from_str(raw).unwrap();
        assert_eq!(topic.title, tmpl("T {{ x }}"));
    }

    #[test]
    fn template_new_matches_from() {
        assert_eq!(Template::new("a".to_string()), tmpl("a"));
    }

    #[test]
    fn template_as_str_returns_raw_string() {
        assert_eq!(
            tmpl("Front {{ after.camera }}").as_str(),
            "Front {{ after.camera }}"
        );
    }

    #[test]
    fn template_render_success() {
        let env = Environment::new();
        let ctx: minijinja::Value = serde_json::from_str(r#"{"name": "front_door"}"#).unwrap();
        let rendered = tmpl("{{ name }}!").render(&env, &ctx).unwrap();
        assert_eq!(rendered.as_str(), "front_door!");
    }

    #[test]
    fn template_render_error_propagates() {
        let env = Environment::new();
        let ctx: minijinja::Value = serde_json::from_str("{}").unwrap();
        assert!(tmpl("{{ ").render(&env, &ctx).is_err());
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
        let r = tmpl("hello")
            .render(&Environment::new(), &minijinja::Value::UNDEFINED)
            .unwrap();
        assert_eq!(r.to_string(), "hello");
        assert_eq!(r.into_string(), "hello".to_string());
    }
}
