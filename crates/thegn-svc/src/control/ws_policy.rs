//! Which web pages may talk to the TCP control listener.
//!
//! Two independent checks, both pure:
//!
//! - **Host** ([`HostPolicy`]) — DNS rebinding. A page on `evil.example` whose
//!   name is re-pointed at a loopback `thegn serve` reaches it with
//!   `Host: evil.example`. Rebinding needs a *name*, so a Host that is an IP
//!   literal or `localhost` is always fine, and a name must be one the
//!   operator advertised.
//! - **Origin** ([`origin_allowed`]) — cross-site WebSocket hijacking. A
//!   browser always sends `Origin` on a WebSocket upgrade; one that names
//!   neither a `[serve] cors_origins` entry nor this listener itself is
//!   refused even if the page somehow holds a valid ticket. Clients that are
//!   not browsers send no `Origin` and are unaffected.

use std::net::IpAddr;

/// The hostnames a listener answers to, besides IP literals and `localhost`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostPolicy {
    names: Vec<String>,
}

impl HostPolicy {
    /// `names` are bare hostnames (no port); case is ignored. Blank entries
    /// are dropped.
    pub fn new(names: impl IntoIterator<Item = String>) -> Self {
        Self {
            names: names
                .into_iter()
                .map(|n| host_part(n.trim()).to_ascii_lowercase())
                .filter(|n| !n.is_empty())
                .collect(),
        }
    }

    /// This policy with one more name.
    #[must_use]
    pub fn with_name(&self, name: &str) -> Self {
        Self::new(self.names.iter().cloned().chain([name.to_string()]))
    }

    /// Whether a request carrying `host` (a `Host` header value, with or
    /// without a port) may be served. A missing Host is refused.
    pub fn allows(&self, host: Option<&str>) -> bool {
        let Some(host) = host else { return false };
        let name = host_part(host.trim()).to_ascii_lowercase();
        if name.is_empty() {
            return false;
        }
        if name.parse::<IpAddr>().is_ok() || name == "localhost" || name.ends_with(".localhost") {
            return true;
        }
        self.names.contains(&name)
    }
}

/// The host of an authority: port stripped, IPv6 brackets removed.
fn host_part(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("");
    }
    // A bare IPv6 literal has several colons and no port; leave it whole.
    if authority.matches(':').count() > 1 {
        return authority;
    }
    authority.split(':').next().unwrap_or("")
}

/// The authority (`host[:port]`) of an `Origin` value, or `None` for `null`
/// and anything that is not `scheme://authority`.
fn origin_authority(origin: &str) -> Option<&str> {
    let (_, rest) = origin.split_once("://")?;
    let authority = rest.split('/').next().unwrap_or("");
    (!authority.is_empty()).then_some(authority)
}

/// Whether a WebSocket upgrade carrying `origin` may proceed.
///
/// No `Origin` header (a non-browser client) is allowed. Otherwise the origin
/// must be an exact `cors_origins` entry, or be this listener's own origin —
/// its authority equals the request's `Host`, and that Host passes `policy`
/// (so a rebound hostname cannot make itself "same-origin").
pub fn origin_allowed(
    origin: Option<&str>,
    host: Option<&str>,
    cors_origins: &[String],
    policy: Option<&HostPolicy>,
) -> bool {
    let Some(origin) = origin else { return true };
    let origin = origin.trim().trim_end_matches('/');
    if origin.eq_ignore_ascii_case("null") {
        return false;
    }
    if cors_origins.iter().any(|allowed| {
        allowed
            .trim()
            .trim_end_matches('/')
            .eq_ignore_ascii_case(origin)
    }) {
        return true;
    }
    let (Some(authority), Some(host)) = (origin_authority(origin), host) else {
        return false;
    };
    authority.eq_ignore_ascii_case(host.trim()) && policy.is_none_or(|p| p.allows(Some(host)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> HostPolicy {
        HostPolicy::new(["Box.Tailnet.ts.net".to_string()])
    }

    #[test]
    fn ip_literals_localhost_and_advertised_names_pass() {
        let p = policy();
        for host in [
            "127.0.0.1:5390",
            "127.0.0.1",
            "[::1]:5390",
            "::1",
            "10.1.2.3:80",
            "localhost:5390",
            "app.localhost",
            "box.tailnet.ts.net:5390",
            "BOX.tailnet.ts.net",
        ] {
            assert!(p.allows(Some(host)), "{host}");
        }
    }

    /// L4: the DNS-rebinding case — a foreign name pointed at the daemon.
    #[test]
    fn a_rebound_foreign_name_is_refused() {
        let p = policy();
        for host in [
            "evil.example:5390",
            "evil.example",
            "localhost.evil.example",
            "",
        ] {
            assert!(!p.allows(Some(host)), "{host}");
        }
        assert!(!p.allows(None), "a missing Host is refused");
        // No advertised names: only IPs and localhost remain.
        assert!(!HostPolicy::default().allows(Some("box.tailnet.ts.net")));
    }

    #[test]
    fn websockets_without_an_origin_are_not_browsers() {
        assert!(origin_allowed(None, Some("127.0.0.1:5390"), &[], None));
    }

    #[test]
    fn a_listed_origin_passes_and_others_do_not() {
        let cors = vec!["https://gui.example".to_string()];
        let p = policy();
        let host = Some("127.0.0.1:5390");
        assert!(origin_allowed(
            Some("https://gui.example"),
            host,
            &cors,
            Some(&p)
        ));
        assert!(origin_allowed(
            Some("https://GUI.example/"),
            host,
            &cors,
            Some(&p)
        ));
        assert!(!origin_allowed(
            Some("https://evil.example"),
            host,
            &cors,
            Some(&p)
        ));
        assert!(!origin_allowed(Some("null"), host, &cors, Some(&p)));
        assert!(!origin_allowed(
            Some("not an origin"),
            host,
            &cors,
            Some(&p)
        ));
    }

    #[test]
    fn the_listeners_own_origin_is_same_origin_only_for_an_allowed_host() {
        let p = policy();
        assert!(origin_allowed(
            Some("http://127.0.0.1:5390"),
            Some("127.0.0.1:5390"),
            &[],
            Some(&p)
        ));
        // Rebinding: the page's origin and Host agree, but the name is foreign.
        assert!(!origin_allowed(
            Some("http://evil.example:5390"),
            Some("evil.example:5390"),
            &[],
            Some(&p)
        ));
        // Different port is a different origin.
        assert!(!origin_allowed(
            Some("http://127.0.0.1:9999"),
            Some("127.0.0.1:5390"),
            &[],
            Some(&p)
        ));
    }
}
