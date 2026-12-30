//! Vercel sandbox egress policy: deny by default, an opt-in registry preset,
//! or an explicit allow-all, merged with the `[sandbox]` network lists into the
//! one effective policy ([`NetworkLists::effective`]). Pure; the service layer
//! applies the result on create, on resume and at admission (see
//! `thegn_svc::vercel`).

use serde::{Deserialize, Serialize};

use crate::config::SandboxEgress;
use crate::egress::pattern::{HostPattern, PatternKind, PortSpec};
use crate::vercel::admit::AdmitError;

/// Hosts a build needs: package registries and git hosting. Exact names only,
/// so the preset never widens to a whole domain. Used by
/// [`SandboxEgress::Registries`].
pub const REGISTRY_PRESET: &[&str] = &[
    "crates.io",
    "static.crates.io",
    "index.crates.io",
    "registry.npmjs.org",
    "pypi.org",
    "files.pythonhosted.org",
    "github.com",
    "codeload.github.com",
    "objects.githubusercontent.com",
];

/// Hosts a selected cargo Job attempt needs on top of the env's allow list:
/// rustup and the toolchain (`sh.rustup.rs`, `static.rust-lang.org`), the crates
/// index and downloads, and the OS package mirrors the launcher uses to install
/// a C linker (Ubuntu, Debian, Amazon Linux, Alpine), fetched over HTTPS (the
/// launcher rewrites apt sources to `https://`). Exact names only.
pub const JOB_TOOLCHAIN_HOSTS: &[&str] = &[
    "sh.rustup.rs",
    "static.rust-lang.org",
    "index.crates.io",
    "static.crates.io",
    "crates.io",
    "archive.ubuntu.com",
    "security.ubuntu.com",
    "ports.ubuntu.com",
    "deb.debian.org",
    "security.debian.org",
    "cdn.amazonlinux.com",
    "dl-cdn.alpinelinux.org",
];

/// The host lists one sandbox runs with on top of the env's resolved provider
/// egress ([`resolve`]), in the host-pattern grammar: `[sandbox] network_allow`
/// and `network_block`, or a selected Job's toolchain hosts. Recorded per
/// sandbox, so every process that resumes it computes the same policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkLists {
    pub allow: Vec<String>,
    pub block: Vec<String>,
}

impl NetworkLists {
    pub fn new(allow: &[String], block: &[String]) -> Self {
        NetworkLists {
            allow: allow.to_vec(),
            block: block.to_vec(),
        }
    }

    /// The lists of a selected Job sandbox: exactly [`JOB_TOOLCHAIN_HOSTS`].
    pub fn for_job() -> Self {
        NetworkLists {
            allow: JOB_TOOLCHAIN_HOSTS
                .iter()
                .map(|h| format!("={h}"))
                .collect(),
            block: Vec::new(),
        }
    }

    /// The one effective policy of a sandbox: `base` (the env's [`resolve`]d
    /// list) plus `allow` minus `block`, in the form
    /// [`network_policy_body`](crate::vercel::api::network_policy_body) takes
    /// (empty ⇒ deny-all, `["*"]` ⇒ allow-all, else sorted and deduplicated).
    ///
    /// Vercel has allow lists only. A block inside an allowed subtree therefore
    /// drops the subtree's wildcard and keeps its apex; a block that no allow
    /// list can express (inside allow-all or an explicit `*.x.com`) is refused.
    pub fn effective(&self, base: &[String]) -> Result<Vec<String>, AdmitError> {
        let mut blocked: Vec<String> = Vec::new();
        for entry in entries(&self.block) {
            if entry == "*" {
                return Ok(Vec::new());
            }
            blocked.extend(expand_entry(entry).map_err(|e| AdmitError {
                field: "network_block",
                ..e
            })?);
        }
        let mut out = base.to_vec();
        for entry in entries(&self.allow) {
            if entry == "*" {
                out.push(entry.to_string());
            } else {
                out.extend(expand_entry(entry).map_err(|e| AdmitError {
                    field: "network_allow",
                    ..e
                })?);
            }
        }
        if out.iter().any(|h| h == "*") {
            out = vec!["*".to_string()];
        }
        out.retain(|host| !blocked.iter().any(|b| covers(b, host)));
        let hosts = out.clone();
        out.retain(|host| {
            let has_apex = host
                .strip_prefix("*.")
                .is_some_and(|apex| hosts.iter().any(|h| h == apex));
            !(has_apex && blocked.iter().any(|b| splits(host, b)))
        });
        if out
            .iter()
            .any(|host| blocked.iter().any(|b| splits(host, b)))
        {
            return Err(AdmitError {
                field: "network_block",
                reason: "vercel cannot block a host inside an allowed wildcard; narrow the \
                         allow list",
            });
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Whether `observed` is the policy a model-login upload narrowed a sandbox
    /// to ([`narrowed_egress`](crate::vercel::creds::narrowed_egress)) under
    /// these lists: at least one model host, nothing beyond the model hosts, the
    /// agent registry and the allowed hosts, nothing a block reaches, and every
    /// allowed host the blocks leave still there.
    pub fn is_login_narrowed(&self, observed: &[String]) -> bool {
        use crate::vercel::creds::is_model_egress_host;
        let blocks = NetworkLists::new(&[], &self.block);
        let allowed: Vec<String> = entries(&self.allow)
            .filter_map(|e| expand_entry(e).ok())
            .flatten()
            .collect();
        let Ok(user) = blocks.effective(&allowed) else {
            return false;
        };
        let mut sorted = observed.to_vec();
        sorted.sort();
        sorted.dedup();
        // Applying the blocks to an acceptable policy changes nothing.
        if blocks.effective(&sorted).as_ref() != Ok(&sorted) {
            return false;
        }
        observed.iter().any(|h| is_model_egress_host(h))
            && observed
                .iter()
                .all(|h| is_model_egress_host(h) || h == "registry.npmjs.org" || user.contains(h))
            && user.iter().all(|h| observed.contains(h))
    }
}

/// The non-blank entries of a configured host list, trimmed.
fn entries(list: &[String]) -> impl Iterator<Item = &str> {
    list.iter().map(|e| e.trim()).filter(|e| !e.is_empty())
}

/// Whether every name `host` allows is matched by `block` (both expanded: an
/// exact name or `*.suffix`).
fn covers(block: &str, host: &str) -> bool {
    block == host
        || block
            .strip_prefix("*.")
            .is_some_and(|suffix| strictly_below(host.strip_prefix("*.").unwrap_or(host), suffix))
}

/// Whether `block` matches some, but not all, of what the wildcard `host` allows.
fn splits(host: &str, block: &str) -> bool {
    host == "*"
        || host
            .strip_prefix("*.")
            .is_some_and(|suffix| strictly_below(block.strip_prefix("*.").unwrap_or(block), suffix))
}

fn strictly_below(name: &str, suffix: &str) -> bool {
    name.strip_suffix(suffix)
        .is_some_and(|rest| rest.len() > 1 && rest.ends_with('.'))
}

fn err(reason: &'static str) -> AdmitError {
    AdmitError {
        field: "egress_allow",
        reason,
    }
}

/// Expand one `egress_allow` entry (the host-pattern grammar) into the names
/// Vercel's allow list takes: a bare `x.com` is the apex and every subdomain,
/// so it becomes `x.com` and `*.x.com`. A catch-all `*` and port suffixes are
/// refused (allow-all is the explicit `egress = "allow-all"` choice).
pub(crate) fn expand_entry(raw: &str) -> Result<Vec<String>, AdmitError> {
    let pattern = HostPattern::parse(raw).map_err(|_| err("each entry must be a host pattern"))?;
    if pattern.kind == PatternKind::Any {
        return Err(err(
            "'*' is not accepted; set egress = \"allow-all\" to open egress",
        ));
    }
    if pattern.ports != PortSpec::Default {
        return Err(err("port suffixes are not supported on vercel"));
    }
    let name = pattern.name.as_str();
    Ok(match pattern.kind {
        PatternKind::Subtree => {
            let mut expanded = vec![name.to_string()];
            let wildcard = format!("*.{name}");
            if wildcard.len() <= 253 {
                expanded.push(wildcard);
            }
            expanded
        }
        PatternKind::Subdomains => {
            let wildcard = format!("*.{name}");
            if wildcard.len() <= 253 {
                vec![wildcard]
            } else {
                Vec::new()
            }
        }
        PatternKind::Exact | PatternKind::Any => vec![name.to_string()],
    })
}

/// Check every `egress_allow` entry.
pub fn validate_allow(allow: &[String]) -> Result<(), AdmitError> {
    allow.iter().try_for_each(|e| expand_entry(e).map(|_| ()))
}

/// The allowed-domain list to send as Vercel's network policy for `mode` plus
/// `allow`: empty ⇒ deny-all, `["*"]` ⇒ allow-all, else a sorted custom list.
/// `allow-all` ignores `allow`.
pub fn resolve(mode: SandboxEgress, allow: &[String]) -> Result<Vec<String>, AdmitError> {
    if mode == SandboxEgress::AllowAll {
        return Ok(vec!["*".to_string()]);
    }
    let mut out: Vec<String> = if mode == SandboxEgress::Registries {
        REGISTRY_PRESET.iter().map(|h| (*h).to_string()).collect()
    } else {
        Vec::new()
    };
    for entry in allow {
        out.extend(expand_entry(entry)?);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_string()).collect()
    }

    fn lists(allow: &[&str], block: &[&str]) -> NetworkLists {
        NetworkLists::new(&s(allow), &s(block))
    }

    #[test]
    fn effective_is_base_plus_allow_minus_block() {
        let base = resolve(SandboxEgress::Registries, &[]).unwrap();
        let d = lists(&["example.com", " "], &["crates.io"])
            .effective(&base)
            .unwrap();
        for host in ["example.com", "*.example.com", "github.com"] {
            assert!(d.iter().any(|h| h == host), "{host}: {d:?}");
        }
        // A bare block is the apex and every subdomain.
        assert!(!d.iter().any(|h| h.ends_with("crates.io")), "{d:?}");

        assert_eq!(lists(&["*"], &[]).effective(&[]).unwrap(), s(&["*"]));
        for denied in [
            lists(&["a.com"], &["*"]),
            lists(&["a.com"], &["a.com"]),
            lists(&[], &["a.com"]),
        ] {
            let d = denied.effective(&[]).unwrap();
            assert!(d.is_empty(), "{denied:?}: {d:?}");
        }
    }

    #[test]
    fn a_block_inside_a_wildcard_narrows_or_is_refused() {
        // The apex survives; the wildcard that would reach the block does not.
        for block in ["a.x.com", "*.x.com"] {
            let d = lists(&["x.com"], &[block]).effective(&[]).unwrap();
            assert_eq!(d, s(&["x.com"]), "{block}");
        }
        assert!(lists(&["*.x.com"], &["a.x.com"]).effective(&[]).is_err());
        assert!(lists(&[], &["a.com"]).effective(&s(&["*"])).is_err());
        // Label boundary: `badx.com` is not below `x.com`.
        assert_eq!(
            lists(&["=badx.com"], &["x.com"]).effective(&[]).unwrap(),
            s(&["badx.com"])
        );
    }

    #[test]
    fn effective_names_the_list_of_a_bad_entry() {
        let allow = lists(&["a.com:443"], &[]).effective(&[]).unwrap_err();
        assert_eq!(allow.field, "network_allow");
        let block = lists(&[], &["a b"]).effective(&[]).unwrap_err();
        assert_eq!(block.field, "network_block");
    }

    #[test]
    fn login_narrowed_policy_is_recognised() {
        let l = lists(&["example.com"], &[]);
        let narrowed =
            crate::vercel::creds::narrowed_egress(&s(&["codex"]), &s(&["example.com"]), true);
        assert!(l.is_login_narrowed(&narrowed), "{narrowed:?}");
        let mut wider = narrowed.clone();
        wider.push("evil.example".into());
        assert!(!l.is_login_narrowed(&wider));
        // A host allowed after the login is missing from the policy.
        assert!(!lists(&["example.com", "new.org"], &[]).is_login_narrowed(&narrowed));
        // The plain effective policy carries no model host.
        assert!(!l.is_login_narrowed(&l.effective(&[]).unwrap()));
    }

    #[test]
    fn a_login_policy_reaching_a_blocked_host_is_not_accepted() {
        // The bare block covers the allowed subdomain.
        let l = lists(&["api.x.com"], &["x.com"]);
        assert!(!l.is_login_narrowed(&s(&["*.api.x.com", "api.openai.com", "api.x.com"])));
        assert!(l.is_login_narrowed(&s(&["api.openai.com"])));
        // A block inside the allowed subtree leaves only its apex.
        let l = lists(&["x.com"], &["a.x.com"]);
        assert!(!l.is_login_narrowed(&s(&["*.x.com", "api.openai.com", "x.com"])));
        assert!(l.is_login_narrowed(&s(&["api.openai.com", "x.com"])));
        // Blocked model hosts count too.
        for block in ["*", "openai.com"] {
            let l = lists(&[], &[block]);
            assert!(!l.is_login_narrowed(&s(&["api.openai.com"])), "{block}");
        }
    }

    #[test]
    fn job_lists_add_toolchain_hosts_to_a_deny_env() {
        let d = NetworkLists::for_job().effective(&[]).unwrap();
        for host in ["sh.rustup.rs", "static.rust-lang.org", "index.crates.io"] {
            assert!(d.iter().any(|h| h == host), "{host}");
        }
        assert_eq!(d.len(), JOB_TOOLCHAIN_HOSTS.len(), "exact names: {d:?}");
        assert_eq!(
            crate::vercel::api::network_policy_body(&d)["mode"],
            "custom"
        );
        assert!(d.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn job_lists_keep_user_hosts_and_allow_all() {
        let job = NetworkLists::for_job();
        let d = job.effective(&s(&["example.com", "crates.io"])).unwrap();
        assert!(d.iter().any(|h| h == "example.com"));
        assert_eq!(d.iter().filter(|h| *h == "crates.io").count(), 1);
        assert_eq!(job.effective(&s(&["*"])).unwrap(), s(&["*"]));
    }

    #[test]
    fn default_resolves_to_deny_all() {
        let domains = resolve(SandboxEgress::default(), &[]).unwrap();
        assert!(domains.is_empty());
        assert_eq!(
            crate::vercel::api::network_policy_body(&domains),
            serde_json::json!({"mode": "deny-all"})
        );
    }

    #[test]
    fn registries_expands_the_preset() {
        let d = resolve(SandboxEgress::Registries, &[]).unwrap();
        for host in [
            "crates.io",
            "static.crates.io",
            "registry.npmjs.org",
            "pypi.org",
            "files.pythonhosted.org",
            "github.com",
            "codeload.github.com",
            "objects.githubusercontent.com",
        ] {
            assert!(d.iter().any(|h| h == host), "{host}");
        }
        assert!(!d.iter().any(|h| h == "*"));
    }

    #[test]
    fn allow_all_is_a_single_star_and_ignores_the_list() {
        assert_eq!(
            resolve(SandboxEgress::AllowAll, &s(&["a.com"])).unwrap(),
            s(&["*"])
        );
    }

    #[test]
    fn extra_entries_expand_by_the_pattern_grammar() {
        let d = resolve(SandboxEgress::Deny, &s(&["x.com", "*.y.com", "=z.com"])).unwrap();
        assert_eq!(d, s(&["*.x.com", "*.y.com", "x.com", "z.com"]));
        let both = resolve(SandboxEgress::Registries, &s(&["github.com"])).unwrap();
        assert_eq!(both.iter().filter(|h| *h == "github.com").count(), 1);
    }

    #[test]
    fn bad_entries_are_refused() {
        for bad in ["*", "a.com:443", "", "a b"] {
            assert!(validate_allow(&s(&[bad])).is_err(), "{bad}");
        }
        assert!(validate_allow(&s(&["a.com", "*.b.org"])).is_ok());
    }
}
