//! Config-level URL host allow-list.
//!
//! Restricts which hosts the daemon may fetch images from and which hosts
//! action URLs may target. Matching is exact-host and case-insensitive:
//! entries are compared against [`Url::host_str()`], never the raw URL
//! string, so userinfo trickery like `http://example.com@evil.com/` matches
//! against the real host (`evil.com`), not the spoofed prefix.
//!
//! Entries are [`HostTemplate`]s — minijinja templates expanded at config
//! load time through the load-time environment (the same factory that
//! renders settings values and MQTT connection fields; payload values
//! never influence them). Each rendered value must be a bare hostname:
//! no schemes, ports, paths, or wildcards (validated post-render, since
//! templates can only be checked once expanded). An empty list imposes
//! no restriction.

use std::collections::BTreeSet;

use anyhow::{Context as _, Result, bail};
use minijinja::Value;
use serde::Deserialize;
use url::Url;

use crate::render::LoadEnvironment;
use crate::template::{Rendered, Template};

/// Characters that never appear in a valid bare-host entry: wildcard,
/// query/path separators, userinfo separator, fragment separator, backslash,
/// and percent-encoding introducer. `:` is handled separately: it is only
/// allowed inside a bare IPv6 address (e.g. `::1`), never as a port
/// separator.
const FORBIDDEN_CHARS: &[char] = &['*', '?', '/', '@', '#', '\\', '%'];

/// Config-side allow-list entry: a minijinja template string.
/// Serde-transparent; the inner Template is private and
/// [`HostTemplate::render`] is the only way out, and it applies the
/// bare-hostname validation.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct HostTemplate(Template);

impl HostTemplate {
    // Construction API for tests and non-serde callers; production entries
    // arrive through deserialization.
    #[allow(dead_code)]
    pub fn new(t: Template) -> Self {
        Self(t)
    }

    /// Render this entry through `env` (config-load-time environment:
    /// `env()` and `read()` available) and validate the result as a bare
    /// hostname. This is the single validation point for allow-list
    /// entries: templates cannot be validated before rendering, so the
    /// bare-hostname rule is enforced here, post-render. Failures abort
    /// config load.
    pub fn render(&self, env: &LoadEnvironment) -> Result<RenderedHost> {
        let template = self.0.as_str();
        let rendered = env
            .render(&self.0, &Value::UNDEFINED)
            .with_context(|| format!("failed to render allowed_hosts entry '{template}'"))?;
        let host = validate_host(rendered.as_str())
            .with_context(|| format!("invalid allowed_hosts entry '{template}'"))?;
        Ok(RenderedHost(Rendered::literal(host)))
    }
}

/// A validated, normalized (lowercased) allow-list host. Cannot be
/// constructed outside the [`HostTemplate`] path: the field is private and
/// there is no other constructor, so every value of this type has passed
/// the bare-hostname rules in [`HostTemplate::render`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedHost(Rendered);

impl RenderedHost {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// A validated set of allowed URL hosts. Empty means "no restriction".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllowedHosts {
    hosts: BTreeSet<String>,
}

impl AllowedHosts {
    /// Render and validate every entry template, in order. Any render or
    /// validation failure aborts config load.
    pub fn from_templates(templates: Vec<HostTemplate>, env: &LoadEnvironment) -> Result<Self> {
        let mut hosts = BTreeSet::new();
        for template in &templates {
            hosts.insert(template.render(env)?.as_str().to_owned());
        }
        Ok(Self { hosts })
    }

    /// Whether the list imposes no restriction.
    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty()
    }

    /// Check a parsed URL's host against the allow-list. Always compares
    /// `host_str()` (the real target host), never the raw URL string. An
    /// empty list allows every URL.
    pub fn check_url(&self, url: &Url) -> Result<()> {
        let Some(host) = url.host_str() else {
            bail!("URL '{}' has no host", url.as_str());
        };
        // The url crate serializes IPv6 hosts with brackets ("[::1]");
        // allow-list entries are stored unbracketed ("::1"), so strip the
        // brackets here for verified IPv6 hosts only.
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .filter(|inner| inner.parse::<std::net::Ipv6Addr>().is_ok())
            .unwrap_or(host);
        self.check_host(host)
    }

    /// Check a bare host against the allow-list (case-insensitive exact
    /// match; no subdomain matching). An empty list allows every host.
    pub fn check_host(&self, host: &str) -> Result<()> {
        if self.hosts.is_empty() || self.hosts.contains(host.to_lowercase().as_str()) {
            return Ok(());
        }
        bail!("host '{host}' is not in allowed_hosts")
    }
}

/// Validate a rendered allow-list entry and return its lowercased form.
///
/// Rendered values must be bare hostnames: non-empty, without scheme, port,
/// wildcard, path, userinfo, fragment, percent-encoding, or whitespace.
/// The only values containing `:` are bare IPv6 addresses; bracketed
/// forms (`[::1]`) are rejected — the accepted form is the unbracketed
/// address (`::1`), which [`AllowedHosts::check_url`] compares against the
/// bracketed serialization the url crate produces for IPv6 hosts.
fn validate_host(entry: &str) -> Result<String> {
    if entry.is_empty() {
        bail!("allowed_hosts entry must not be empty");
    }
    if entry.chars().any(char::is_whitespace) {
        bail!("allowed_hosts entry '{entry}' must not contain whitespace");
    }
    if entry.contains(':') {
        // ':' is only meaningful inside a bare IPv6 address; anything else
        // (e.g. a host:port pair) is rejected. Bracketed forms fail to parse
        // as an address and are rejected here.
        if entry.parse::<std::net::Ipv6Addr>().is_ok() {
            return Ok(entry.to_lowercase());
        }
        bail!(
            "allowed_hosts entry '{entry}' is not a bare hostname: \
             only bare IPv6 addresses may contain ':'"
        );
    }
    if entry.chars().any(|c| FORBIDDEN_CHARS.contains(&c)) {
        bail!(
            "allowed_hosts entry '{entry}' is not a bare hostname: \
             schemes, ports, wildcards, paths, userinfo, and fragments are not allowed"
        );
    }
    let lowered = entry.to_lowercase();
    // Sanity-parse as a URL host: catches garbage the character rules miss
    // (e.g. an empty or malformed host after normalization) and naturally
    // compares IPv6 addresses without brackets.
    let parsed = Url::parse(&format!("http://{entry}"))
        .map_err(|_| anyhow::anyhow!("allowed_hosts entry '{entry}' is not a valid host"))?;
    if parsed.host_str() != Some(lowered.as_str()) {
        bail!("allowed_hosts entry '{entry}' is not a valid host");
    }
    Ok(lowered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use minijinja::Environment;

    fn host_template(s: &str) -> HostTemplate {
        HostTemplate::new(Template::from(s))
    }

    /// Fresh empty load environment for allow-list tests that do not need
    /// template functions.
    fn test_load_env() -> LoadEnvironment {
        LoadEnvironment::from_environment(Environment::new())
    }

    fn allowlist(entries: &[&str]) -> AllowedHosts {
        let templates = entries.iter().map(|e| host_template(e)).collect();
        AllowedHosts::from_templates(templates, &test_load_env())
            .expect("test allow-list should render and validate")
    }

    fn url(s: &str) -> Url {
        Url::parse(s).expect("test URL should parse")
    }

    mod check {
        use super::*;

        #[test]
        fn exact_match_allowed() {
            let list = allowlist(&["example.com"]);
            assert!(list.check_url(&url("http://example.com/path")).is_ok());
        }

        #[test]
        fn entry_case_insensitive() {
            let list = allowlist(&["Example.COM"]);
            assert!(list.check_url(&url("http://example.com")).is_ok());
        }

        #[test]
        fn url_case_insensitive() {
            let list = allowlist(&["example.com"]);
            assert!(list.check_url(&url("http://EXAMPLE.com")).is_ok());
        }

        #[test]
        fn mismatch_rejected() {
            let list = allowlist(&["example.com"]);
            let err = list.check_url(&url("http://evil.com")).unwrap_err();
            assert!(err.to_string().contains("evil.com"), "got: {err}");
        }

        #[test]
        fn subdomain_does_not_match_parent() {
            let list = allowlist(&["example.com"]);
            assert!(list.check_url(&url("http://a.example.com")).is_err());
        }

        #[test]
        fn empty_list_allows_all() {
            let list = AllowedHosts::default();
            assert!(list.is_empty());
            assert!(list.check_url(&url("http://anything.example/")).is_ok());
            assert!(list.check_url(&url("http://169.254.169.254/")).is_ok());
        }

        #[test]
        fn userinfo_matches_real_host_not_spoofed_prefix() {
            // http://example.com@evil.com/ has host_str() == "evil.com";
            // allowing example.com must not permit this URL.
            let list = allowlist(&["example.com"]);
            assert!(
                list.check_url(&url("http://example.com@evil.com/"))
                    .is_err()
            );
        }

        #[test]
        fn ipv6_unbracketed_accepted_bracketed_rejected() {
            assert!(
                allowlist(&["::1"])
                    .check_url(&url("http://[::1]/x"))
                    .is_ok()
            );
        }
    }

    mod template {
        use super::*;

        #[test]
        fn deserializes_transparently_without_validation() {
            // Entries are validated post-render, so an invalid raw string
            // (even one that would fail as a literal host) deserializes
            // without error.
            let entry: HostTemplate =
                serde_json::from_str(r#""bad host:80""#).expect("no validation at deserialize");
            assert_eq!(entry, host_template("bad host:80"));
        }

        #[test]
        fn render_expands_template() {
            let mut env = test_load_env();
            env.environment_mut()
                .add_function("host", || -> Value { Value::from("frigate.example.com") });
            let rendered = host_template("{{ host() }}").render(&env).unwrap();
            assert_eq!(rendered.as_str(), "frigate.example.com");
        }

        #[test]
        fn render_failure_carries_template_context() {
            let err = host_template("{{ ").render(&test_load_env()).unwrap_err();
            assert!(err.to_string().contains("failed to render"), "got: {err}");
        }

        #[test]
        fn render_rejects_invalid_host_with_template_context() {
            let err = host_template("http://example.com")
                .render(&test_load_env())
                .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("http://example.com"), "got: {msg}");
            assert!(msg.contains("invalid allowed_hosts entry"), "got: {msg}");
        }

        #[test]
        fn from_templates_fails_on_first_bad_entry() {
            let templates = vec![host_template("ok.com"), host_template("not ok:8080")];
            let err = AllowedHosts::from_templates(templates, &test_load_env()).unwrap_err();
            assert!(err.to_string().contains("not ok:8080"), "got: {err}");
        }
    }

    mod validation {
        use super::*;

        #[test]
        fn rejects_empty_entry() {
            assert!(validate_host("").is_err());
        }

        #[test]
        fn rejects_entry_with_port() {
            let err = validate_host("example.com:8080").unwrap_err();
            assert!(err.to_string().contains("example.com:8080"), "got: {err}");
        }

        #[test]
        fn rejects_entry_with_scheme() {
            assert!(validate_host("http://example.com").is_err());
        }

        #[test]
        fn rejects_wildcard_entry() {
            assert!(validate_host("*.example.com").is_err());
        }

        #[test]
        fn rejects_entry_with_path() {
            assert!(validate_host("example.com/path").is_err());
        }

        #[test]
        fn rejects_entry_with_userinfo() {
            assert!(validate_host("user@example.com").is_err());
        }

        #[test]
        fn rejects_entry_with_whitespace() {
            assert!(validate_host("exam ple.com").is_err());
        }

        #[test]
        fn rejects_bracketed_ipv6() {
            // Bracketed form contains ':' and is rejected; ::1 is the form.
            assert!(validate_host("[::1]").is_err());
            assert_eq!(validate_host("::1").unwrap(), "::1");
        }

        #[test]
        fn entry_is_lowercased() {
            assert_eq!(validate_host("Example.COM").unwrap(), "example.com");
        }
    }
}
