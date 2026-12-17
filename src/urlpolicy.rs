//! Config-level URL host allow-list.
//!
//! Restricts which hosts the daemon may fetch images from and which hosts
//! action URLs may target. Matching is exact-host and case-insensitive:
//! entries are compared against [`Url::host_str()`], never the raw URL
//! string, so userinfo trickery like `http://example.com@evil.com/` matches
//! against the real host (`evil.com`), not the spoofed prefix. Entries are
//! bare hostnames: no schemes, ports, paths, or wildcards (each rejected at
//! config load). An empty list imposes no restriction.

use std::collections::BTreeSet;

use anyhow::{Result, bail};
use serde::{Deserialize, Deserializer};
use url::Url;

/// Characters that never appear in a valid bare-host entry: wildcard,
/// query/path separators, userinfo separator, fragment separator, backslash,
/// and percent-encoding introducer. `:` is handled separately: it is only
/// allowed inside a bare IPv6 address (e.g. `::1`), never as a port
/// separator.
const FORBIDDEN_CHARS: &[char] = &['*', '?', '/', '@', '#', '\\', '%'];

/// A validated set of allowed URL hosts. Empty means "no restriction".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllowedHosts {
    hosts: BTreeSet<String>,
}

impl AllowedHosts {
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

/// Validate a single allow-list entry and return its lowercased form.
///
/// Entries must be bare hostnames: non-empty, without scheme, port,
/// wildcard, path, userinfo, fragment, percent-encoding, or whitespace.
/// The only entries containing `:` are bare IPv6 addresses; bracketed
/// forms (`[::1]`) are rejected — the accepted form is the unbracketed
/// address (`::1`), which [`AllowedHosts::check_url`] compares against the
/// bracketed serialization the url crate produces for IPv6 hosts.
fn validate_entry(entry: &str) -> Result<String> {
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

impl<'de> Deserialize<'de> for AllowedHosts {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let entries = Vec::<String>::deserialize(deserializer)?;
        let mut hosts = BTreeSet::new();
        for entry in entries {
            let host = validate_entry(&entry).map_err(serde::de::Error::custom)?;
            hosts.insert(host);
        }
        Ok(Self { hosts })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowlist(entries: &[&str]) -> AllowedHosts {
        let json = format!(
            "[{}]",
            entries
                .iter()
                .map(|e| format!("\"{e}\""))
                .collect::<Vec<_>>()
                .join(",")
        );
        serde_json::from_str(&json).expect("test allow-list should deserialize")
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

    mod validation {
        use super::*;

        #[test]
        fn rejects_empty_entry() {
            assert!(validate_entry("").is_err());
        }

        #[test]
        fn rejects_entry_with_port() {
            let err = validate_entry("example.com:8080").unwrap_err();
            assert!(err.to_string().contains("example.com:8080"), "got: {err}");
        }

        #[test]
        fn rejects_entry_with_scheme() {
            assert!(validate_entry("http://example.com").is_err());
        }

        #[test]
        fn rejects_wildcard_entry() {
            assert!(validate_entry("*.example.com").is_err());
        }

        #[test]
        fn rejects_entry_with_path() {
            assert!(validate_entry("example.com/path").is_err());
        }

        #[test]
        fn rejects_entry_with_userinfo() {
            assert!(validate_entry("user@example.com").is_err());
        }

        #[test]
        fn rejects_entry_with_whitespace() {
            assert!(validate_entry("exam ple.com").is_err());
        }

        #[test]
        fn rejects_bracketed_ipv6() {
            // Bracketed form contains ':' and is rejected; ::1 is the form.
            assert!(validate_entry("[::1]").is_err());
            assert_eq!(validate_entry("::1").unwrap(), "::1");
        }

        #[test]
        fn entry_is_lowercased() {
            assert_eq!(validate_entry("Example.COM").unwrap(), "example.com");
        }

        #[test]
        fn deserialization_rejects_invalid_entry() {
            let err = serde_json::from_str::<AllowedHosts>(r#"["ok.com", "bad host:80"]"#)
                .expect_err("invalid entry should fail deserialization");
            assert!(err.to_string().contains("bad host:80"), "got: {err}");
        }
    }
}
