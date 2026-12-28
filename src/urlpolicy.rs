//! Config-level URL host allow-list.
//!
//! This module checks hosts only, plus one URL-level rejection:
//! any URL carrying userinfo is rejected before the host check.
//! It does not validate URL schemes, ports, paths, or fragments.
//! It is used before fetching images and before opening action URLs.
//!
//! Matching is exact-host and case-insensitive against
//! [`Url::host_str()`], never the raw URL string, so a userinfo
//! prefix such as `example.com` in `http://example.com@evil.com/`
//! is never mistaken for the host (`evil.com`) — and such URLs
//! are rejected outright for carrying userinfo, before any host
//! comparison.
//!
//! Entries are [`HostTemplate`]s — minijinja templates expanded at
//! config load time through the load-time environment, with no
//! message context. Each rendered value must be a bare hostname:
//! non-empty, with no scheme, port, wildcard, path, query, userinfo,
//! fragment, percent-encoding, backslash, or whitespace. The only
//! `:`-containing values are bare IPv6 addresses such as `::1`.
//! Validation happens after rendering. An empty [`AllowedHosts`]
//! imposes no restriction, subject to `check_url` requiring a host
//! and rejecting userinfo.

use std::collections::BTreeSet;

use anyhow::{Context as _, Result, bail};
use minijinja::Value;
use serde::Deserialize;
use url::Url;

use crate::render::LoadEnvironment;
use crate::template::{Rendered, Template};

/// Characters that never appear in a valid bare hostname: `*`
/// (wildcard), `?` (query separator), `/` (path separator), `@`
/// (userinfo separator), `#` (fragment separator), `\` (backslash),
/// and `%` (percent-encoding introducer). `:` is handled separately:
/// it is only allowed inside a bare IPv6 address (e.g. `::1`),
/// never as a port separator.
const FORBIDDEN_BARE_HOST_CHARS: &[char] = &['*', '?', '/', '@', '#', '\\', '%'];

/// Config-side allow-list entry: a minijinja template string.
/// Deserializing a `HostTemplate` does not render or validate it;
/// use [`HostTemplate::render`] to obtain a validated
/// [`RenderedHost`]. `HostTemplate::new` likewise creates an
/// unvalidated entry.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub(crate) struct HostTemplate(Template);

impl HostTemplate {
    #[cfg(test)]
    /// Construct an unvalidated `HostTemplate` from a template string.
    /// Production entries deserialize from config and are validated
    /// only by `render`.
    pub(crate) fn new(t: Template) -> Self {
        Self(t)
    }

    /// Render through `env` (config-load-time environment, so `env()`
    /// and `read()` are available) with no message context, and
    /// validate the result as a bare hostname. Returns the lowercased
    /// [`RenderedHost`] on success and `Err` on render or validation
    /// failure; `from_templates` propagates that `Err`.
    pub(crate) fn render(&self, env: &LoadEnvironment) -> Result<RenderedHost> {
        let template = self.0.as_str();
        let rendered = env
            .render(&self.0, &Value::UNDEFINED)
            .with_context(|| format!("failed to render allowed_hosts entry '{template}'"))?;
        let host = validate_host(rendered.as_str())
            .with_context(|| format!("invalid allowed_hosts entry '{template}'"))?;
        Ok(RenderedHost(Rendered::literal(host)))
    }
}

/// A lowercased, validated bare hostname obtained only via
/// [`HostTemplate::render`]; every value has passed the
/// bare-hostname validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RenderedHost(Rendered);

impl RenderedHost {
    /// Return the validated, lowercased bare hostname.
    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// A validated set of allowed URL hosts, lowercased and
/// deduplicated. Immutable after construction, via
/// [`AllowedHosts::from_templates`] or `Default`. `Default` is the
/// empty set, which imposes no restriction — it is not a deny-all
/// list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AllowedHosts {
    hosts: BTreeSet<String>,
}

impl AllowedHosts {
    /// Render and validate each entry, returning `Err` on the first
    /// failure (later entries are not attempted). Entries are
    /// lowercased and deduplicated; empty input yields the empty,
    /// allow-all set.
    pub(crate) fn from_templates(
        templates: Vec<HostTemplate>,
        env: &LoadEnvironment,
    ) -> Result<Self> {
        let mut hosts = BTreeSet::new();
        for template in &templates {
            hosts.insert(template.render(env)?.as_str().to_owned());
        }
        Ok(Self { hosts })
    }

    #[cfg(test)]
    /// Whether this is the empty, allow-all set. An empty set imposes
    /// no restriction; it is not a deny-all list.
    pub(crate) fn is_allow_all(&self) -> bool {
        self.hosts.is_empty()
    }

    /// Whether the set is empty. An empty set is allow-all; see
    /// `AllowedHosts::is_allow_all`.
    pub(crate) fn is_empty(&self) -> bool {
        self.hosts.is_empty()
    }

    /// Return `Ok(())` iff the URL carries no userinfo and
    /// `url.host_str()` names an allowed host (exact, case-insensitive;
    /// IPv6 brackets stripped before comparison). Any username and/or
    /// password is rejected before the host check — even when the
    /// host itself is allowed, and even for an empty, allow-all
    /// list. Returns `Err` if the URL has no host or the host is
    /// not allowed. An empty list allows every host-carrying URL
    /// without userinfo. Only the host is checked otherwise;
    /// scheme, port, and path are not validated here.
    pub(crate) fn check_url(&self, url: &Url) -> Result<()> {
        if !url.username().is_empty() || url.password().is_some() {
            bail!(
                "URL '{}' contains userinfo; URLs with a username or password are not allowed",
                url.as_str()
            );
        }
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

    /// Return `Ok(())` iff `host` names an allowed host (exact,
    /// case-insensitive; no subdomain matching). Does not parse,
    /// validate, or trim the input — pass an unbracketed bare host,
    /// as produced by `check_url` after bracket stripping. An empty
    /// list returns `Ok(())` for any string.
    pub(crate) fn check_host(&self, host: &str) -> Result<()> {
        if self.hosts.is_empty() || self.hosts.contains(host.to_lowercase().as_str()) {
            return Ok(());
        }
        bail!("host '{host}' is not in allowed_hosts")
    }
}

/// Validate a rendered allow-list entry and return its lowercased form.
///
/// Rendered values must be bare hostnames: non-empty, without scheme,
/// port, wildcard, path, query, userinfo, fragment, percent-encoding,
/// backslash, or whitespace. The only values containing `:` are bare
/// IPv6 addresses; bracketed forms (`[::1]`) are rejected — the
/// accepted form is the unbracketed address (`::1`), which
/// [`AllowedHosts::check_url`] compares against after stripping the
/// brackets from the bracketed serialization the url crate produces
/// for IPv6 hosts.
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
    if entry
        .chars()
        .any(|c| FORBIDDEN_BARE_HOST_CHARS.contains(&c))
    {
        bail!(
            "allowed_hosts entry '{entry}' is not a bare hostname: \
             schemes, ports, wildcards, paths, userinfo, and fragments are not allowed"
        );
    }
    let lowered = entry.to_lowercase();
    // Round-trip through Url::parse and require the parsed host to
    // equal the lowercased entry, rejecting hosts that pass the
    // character checks but are not valid URL hosts.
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

    fn host_template(s: &str) -> HostTemplate {
        HostTemplate::new(Template::from(s))
    }

    /// Fresh empty load environment for allow-list tests that do not need
    /// template functions.
    fn test_load_env() -> LoadEnvironment {
        LoadEnvironment::empty_for_test()
    }

    fn allow_list(entries: &[&str]) -> AllowedHosts {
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
            let list = allow_list(&["example.com"]);
            assert!(list.check_url(&url("http://example.com/path")).is_ok());
        }

        #[test]
        fn entry_case_insensitive() {
            let list = allow_list(&["Example.COM"]);
            assert!(list.check_url(&url("http://example.com")).is_ok());
        }

        #[test]
        fn url_case_insensitive() {
            let list = allow_list(&["example.com"]);
            assert!(list.check_url(&url("http://EXAMPLE.com")).is_ok());
        }

        #[test]
        fn mismatch_rejected() {
            let list = allow_list(&["example.com"]);
            let err = list.check_url(&url("http://evil.com")).unwrap_err();
            assert!(err.to_string().contains("evil.com"), "got: {err}");
        }

        #[test]
        fn subdomain_does_not_match_parent() {
            let list = allow_list(&["example.com"]);
            assert!(list.check_url(&url("http://a.example.com")).is_err());
        }

        #[test]
        fn empty_list_allows_all() {
            let list = AllowedHosts::default();
            assert!(list.is_empty());
            assert!(list.is_allow_all());
            assert!(list.check_url(&url("http://anything.example/")).is_ok());
            assert!(list.check_url(&url("http://169.254.169.254/")).is_ok());
        }

        #[test]
        fn userinfo_rejected_even_when_real_host_allowed() {
            let list = allow_list(&["example.com"]);
            let err = list
                .check_url(&url("http://user:pass@example.com/"))
                .unwrap_err();
            assert!(err.to_string().contains("userinfo"), "got: {err}");
            assert!(list.check_url(&url("http://user@example.com/")).is_err());
            assert!(list.check_url(&url("http://:pass@example.com/")).is_err());
            // The spoofed-prefix form has host_str() == "evil.com", and
            // allowing example.com must not permit it either.
            assert!(
                list.check_url(&url("http://example.com@evil.com/"))
                    .is_err()
            );
        }

        #[test]
        fn userinfo_rejected_for_empty_allow_all_list() {
            let list = AllowedHosts::default();
            let err = list
                .check_url(&url("http://user:pass@example.com/"))
                .unwrap_err();
            assert!(err.to_string().contains("userinfo"), "got: {err}");
        }

        #[test]
        fn plain_allowed_host_still_passes() {
            let list = allow_list(&["example.com"]);
            assert!(list.check_url(&url("http://example.com/path")).is_ok());
            assert!(list.check_url(&url("https://example.com:8443/x")).is_ok());
        }

        #[test]
        fn ipv6_unbracketed_accepted_bracketed_rejected() {
            assert!(
                allow_list(&["::1"])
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
            // Bracketed `[::1]` is rejected; unbracketed `::1` is the accepted form.
            assert!(validate_host("[::1]").is_err());
            assert_eq!(validate_host("::1").unwrap(), "::1");
        }

        #[test]
        fn entry_is_lowercased() {
            assert_eq!(validate_host("Example.COM").unwrap(), "example.com");
        }
    }
}
