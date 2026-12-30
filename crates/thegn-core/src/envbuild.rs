//! Runtime construction of a named env's [`Placement`] + provider sandbox id —
//! `resolve_env`'s build step, extracted from the pinned `config.rs`. The id
//! derivation ([`effective_provider_id`]) is the single source of truth for the
//! per-worktree sandbox name; everything downstream (provisioning, exec,
//! checkpoint, teardown, `{id}` command templates) reads the resolved
//! `ProviderPlacement.id` rather than re-deriving.

use std::fmt;
use std::path::Path;

use crate::config::{EnvConfig, PlacementMode, RemoteTransport, SandboxConfig};
use crate::placement::{K8sPlacement, Placement, ProviderPlacement, SshPlacement, TransportKind};
use crate::remote::GitLoc;
use crate::util;

/// Max length of a resolved sandbox id. Sandbox names become DNS labels (e.g. the
/// sprite URL `<name>-xxxxx.sprites.app`), capped at 63 chars; leave headroom for
/// a provider suffix.
const MAX_PROVIDER_ID: usize = 50;

/// A validated provider sandbox identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProviderId(String);

/// Returned when a string is not a valid provider sandbox identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderIdError;

impl ProviderId {
    /// Parse a provider sandbox identifier using the same DNS-safe contract as
    /// the provider-id derivation.
    pub fn parse(value: &str) -> Result<Self, ProviderIdError> {
        if valid_provider_id(value) {
            Ok(Self(value.to_owned()))
        } else {
            Err(ProviderIdError)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for ProviderId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl fmt::Display for ProviderIdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("invalid provider id")
    }
}

impl std::error::Error for ProviderIdError {}

/// Resolve a provider env's effective sandbox id for `worktree`, expanding tokens
/// in the configured `id`:
/// - `{worktree}` — worktree dir basename slug (e.g. the branch slug)
/// - `{repo}` — the repo name (dir basename of `repo_root`), for readability
/// - `{hash}` — a 12-character STABLE digest of the **full worktree path**, the
///   collision-defuser: two worktrees whose `{repo}`/`{worktree}` coincide
///   (same branch name in different repos, or two checkouts of one repo) still
///   get distinct ids because their paths differ. A non-UTF-8 path hashes its
///   raw bytes (UTF-8 paths keep their existing digest), so paths differing only
///   in invalid bytes never share a sandbox
/// - `{slug}` — full worktree-path slug (also globally unique, but long/ugly;
///   a non-UTF-8 path appends `{hash}` since its slug is lossy)
///
/// An **empty** id uses the conflict-free default `"{repo}-{worktree}-{hash}"`.
/// A configured id with no token is returned as-is (a static, shared sandbox —
/// back-compat) when it is a valid DNS name of at most 50 bytes. Longer
/// token-free literals clamp to a shared name derived from the literal.
/// Previously accepted literals with `_` or other non-DNS characters now
/// resolve to a different provider id. The result is dash-collapsed and
/// constrained to a DNS-safe length. Long valid token-bearing expansions
/// preserve the historical worktree-path hash suffix; invalid expansions and
/// long static ids use a short hash of the expanded value. The id flows
/// into `ProviderPlacement.id` + `{id}` command templates,
/// so it MUST be derived identically everywhere — all callers resolve it through
/// this one function (the host reads `ProviderPlacement.id` rather than
/// re-deriving). `repo` is the repo dir name (`None` ⇒ `{repo}` expands empty).
pub fn effective_provider_id(configured: &str, worktree: &Path, repo: Option<&str>) -> String {
    effective_provider_id_typed(configured, worktree, repo).to_string()
}

/// Resolve a provider env's effective sandbox id as a validated [`ProviderId`].
pub fn effective_provider_id_typed(
    configured: &str,
    worktree: &Path,
    repo: Option<&str>,
) -> ProviderId {
    effective_provider_id_with_hash_len(configured, worktree, repo, 12)
}

/// Resolve an ID using the legacy six-character digest, for marker-backed
/// adoption of IDs created before the digest was widened.
pub fn legacy_effective_provider_id(
    configured: &str,
    worktree: &Path,
    repo: Option<&str>,
) -> ProviderId {
    effective_provider_id_with_hash_len(configured, worktree, repo, 6)
}

fn effective_provider_id_with_hash_len(
    configured: &str,
    worktree: &Path,
    repo: Option<&str>,
    hash_len: usize,
) -> ProviderId {
    let mut base = worktree
        .file_name()
        .map(|n| util::slugify(&n.to_string_lossy()))
        .unwrap_or_default();
    let c = configured.trim();
    let repo_slug = repo.map(util::slugify).unwrap_or_default();
    // A longer digest materially lowers accidental and adversarial collisions.
    // A non-UTF-8 path hashes its raw bytes, so paths that differ only in
    // invalid bytes do not collapse onto one lossy rendering (and one sandbox).
    let hash = util::path_short_hash(worktree, hash_len);
    // The basename is lossy too. Preserve UTF-8 IDs while distinguishing
    // native paths whose basename contains invalid bytes.
    if worktree.to_str().is_none() {
        base = format!("{base}-{hash}");
    }
    // `{slug}` is readable, hence lossy; a non-UTF-8 path carries the raw-byte
    // hash too so the slug stays unique. UTF-8 paths are unchanged.
    let path_slug = match worktree.to_str() {
        Some(text) => util::slugify(text),
        None => format!("{}-{hash}", util::slugify(&worktree.to_string_lossy())),
    };

    // Empty ⇒ the conflict-free default. A no-token literal stays verbatim
    // (explicit shared sandbox); only token-bearing templates get expanded.
    let template = if c.is_empty() {
        "{repo}-{worktree}-{hash}"
    } else {
        c
    };
    let expanded = template
        .replace("{worktree}", &base)
        .replace("{slug}", &path_slug)
        .replace("{repo}", &repo_slug)
        .replace("{hash}", &hash);
    // Collapse empty segments (e.g. a `None` repo leaving a leading dash) and trim.
    let name = expanded
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");

    if valid_provider_id(&name) {
        return ProviderId::parse(&name).expect("valid provider id must parse");
    }
    // Invalid configured text must never become a provider name or filesystem
    // component. Keep a deterministic suffix so distinct original values map
    // to distinct canonical names within the existing short-hash contract.
    // Only token-free static IDs use a value-derived suffix when clamped, so
    // the same configured ID resolves identically from every worktree. Keep
    // token-bearing templates on their historical worktree-hash path.
    let has_expansion_token = ["{worktree}", "{slug}", "{repo}", "{hash}"]
        .iter()
        .any(|token| template.contains(token));
    let suffix = if has_expansion_token && valid_provider_syntax(&name) {
        hash.clone()
    } else {
        util::short_hash(&expanded, hash_len)
    };
    let slug = util::slugify(&expanded);
    let keep = MAX_PROVIDER_ID.saturating_sub(suffix.len() + 1);
    let head: String = slug.chars().take(keep).collect();
    let head = head.trim_end_matches('-');
    if head.is_empty() {
        ProviderId::parse(&format!("id-{suffix}")).expect("canonical provider id must parse")
    } else {
        ProviderId::parse(&format!("{head}-{suffix}")).expect("canonical provider id must parse")
    }
}

fn valid_provider_id(name: &str) -> bool {
    name.len() <= MAX_PROVIDER_ID && valid_provider_name(name)
}

fn valid_provider_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('.').all(|label| {
            let bytes = label.as_bytes();
            !bytes.is_empty()
                && bytes.len() <= 63
                && bytes[0].is_ascii_alphanumeric()
                && bytes[bytes.len() - 1].is_ascii_alphanumeric()
                && bytes
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        })
}

/// Check DNS label syntax without applying the provider's length limits. This
/// distinguishes a long but otherwise valid expansion (which must retain its
/// worktree-path hash when clamped) from unsafe configured text (which gets a
/// hash of the expanded value).
fn valid_provider_syntax(name: &str) -> bool {
    !name.is_empty()
        && name.split('.').all(|label| {
            let bytes = label.as_bytes();
            !bytes.is_empty()
                && bytes[0].is_ascii_alphanumeric()
                && bytes[bytes.len() - 1].is_ascii_alphanumeric()
                && bytes
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        })
}

/// Build the runtime [`Placement`] for a named env from its `[env.<name>]`
/// placement mode + the matching sub-table. For `ssh`, an empty `[env.*.ssh]
/// host` falls back to the worktree's own remote target, then `[sandbox.remote]`.
pub(crate) fn build_env_placement(
    environment: &str,
    envc: &EnvConfig,
    sb: &SandboxConfig,
    loc: &GitLoc,
    worktree: &Path,
    repo_root: &Path,
) -> Placement {
    // Claude Cloud is a worker adapter, never a shell transport. Treat the
    // default `local` placement as an omitted placement and clamp every
    // programmatic caller to the shared agent-only refusal as well.
    if crate::config_env_tables::EnvProviderKind::of(&envc.provider.provider)
        == crate::config_env_tables::EnvProviderKind::ClaudeCloud
    {
        return Placement::AgentOnly {
            provider: envc.provider.provider.trim().to_string(),
            environment: environment.to_string(),
        };
    }
    let opt = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    // Repo name (dir basename) for the `{repo}` sandbox-id token.
    let repo_name = repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty());
    match envc.placement {
        PlacementMode::Local => Placement::Local,
        PlacementMode::AgentOnly => Placement::AgentOnly {
            provider: envc.provider.provider.trim().to_string(),
            environment: environment.to_string(),
        },
        PlacementMode::Ssh => {
            let kind = match envc.ssh.transport {
                RemoteTransport::Ssh => TransportKind::Ssh,
                RemoteTransport::Mosh => TransportKind::Mosh,
            };
            let mut placement = SshPlacement {
                host: String::new(),
                port: 22,
                forward_agent: false,
                kind,
                ssh_config: opt(&envc.ssh.ssh_config),
                jump_host: opt(&envc.ssh.jump_host),
                identity: opt(&envc.ssh.identity),
                extra_args: envc.ssh.extra_args.clone(),
            };
            if !envc.ssh.host.trim().is_empty() {
                placement.host = envc.ssh.host.trim().to_string();
                placement.port = if envc.ssh.port == 0 {
                    22
                } else {
                    envc.ssh.port
                };
                placement.forward_agent = envc.ssh.forward_agent;
            } else if let Some(t) = loc.ssh() {
                // Falling back to the worktree's own target must keep the
                // knobs that make it reachable (`-F`/`-J`/`-i`, extra args),
                // as `placement_from_loc` does: control-plane reads for this
                // worktree use them via `SshTarget::ssh_base`, so dropping
                // them leaves panes unable to reach the same host. A knob set
                // on the env itself still wins.
                placement.host = t.host.clone();
                placement.port = t.port;
                placement.forward_agent = t.forward_agent;
                if placement.ssh_config.is_none() {
                    placement.ssh_config = t.ssh_config.clone();
                }
                if placement.jump_host.is_none() {
                    placement.jump_host = t.jump_host.clone();
                }
                if placement.identity.is_none() {
                    placement.identity = t.identity.clone();
                }
                if placement.extra_args.is_empty() {
                    placement.extra_args = t.extra_args.clone();
                }
            } else {
                placement.host = sb.remote.host.clone();
                placement.port = sb.remote.port;
                placement.forward_agent = sb.remote.forward_agent;
            }
            Placement::Ssh(placement)
        }
        PlacementMode::K8s => Placement::K8s(K8sPlacement {
            kubectl: opt(&envc.k8s.kubectl).unwrap_or_else(|| "kubectl".to_string()),
            context: opt(&envc.k8s.context),
            namespace: opt(&envc.k8s.namespace),
            pod: envc.k8s.pod.trim().to_string(),
            container: opt(&envc.k8s.container),
            pod_template: opt(&envc.k8s.pod_template).map(|p| util::expand_tilde(&p)),
            image: opt(&envc.k8s.image),
        }),
        PlacementMode::Provider => {
            // Per-worktree id: each worktree gets its own sandbox (so panes,
            // the bridge key, and the persisted location are all distinct).
            let id = effective_provider_id(&envc.provider.id, worktree, repo_name);
            let sub = |tpl: &[String]| {
                tpl.iter()
                    .map(|s| s.replace("{id}", &id))
                    .collect::<Vec<_>>()
            };
            // `exec_command` (a vendor-CLI bridge; for sprites only under
            // `exec = cli`), else the thegn self-bridge for the kind
            // (`vps-ssh`/`machine0-ssh`/`sprite-exec`) — see
            // `EnvProviderConfig::control_command_template`.
            let control_template = envc.provider.control_command_template_for_env(environment);
            let control_prefix = sub(&control_template);
            // Interactive (pane) prefix:
            // - WSS-native kinds (sprites) in `exec = auto|api` use the
            //   `sprite-exec` self-bridge — the SAME argv as the control
            //   prefix. Panes that take the native path (`native_exec_for`)
            //   never read this; a launch argv built from it (headless
            //   sessions, `sandbox-argv`) runs inside the sprite instead of
            //   falling back to a bare host shell. `interactive_command` is a
            //   vendor-CLI bridge and only applies under `exec = cli`.
            // - everyone else: `interactive_command` if set, else the control
            //   prefix.
            // An empty result (daytona/custom with no exec_command) is refused
            // by `Placement::transport_refusal` before any launch.
            let wss_native =
                crate::config_env_tables::wss_native_provider_kind(&envc.provider.provider);
            let use_cli_bridge =
                envc.provider.exec == crate::config::ProviderExecMode::Cli || !wss_native;
            let interactive_prefix =
                if use_cli_bridge && !envc.provider.interactive_command.is_empty() {
                    sub(&envc.provider.interactive_command)
                } else {
                    control_prefix.clone()
                };
            // Compute all substitutions before moving `id` into the struct (the
            // `sub` closure borrows it).
            let up_command = sub(&envc.provider.up_command);
            let down_command = sub(&envc.provider.down_command);
            Placement::Provider(ProviderPlacement {
                provider: envc.provider.provider.trim().to_string(),
                id,
                interactive_prefix,
                control_prefix,
                up_command,
                down_command,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vps_provider_defaults_to_the_thegn_self_bridge() {
        use crate::config::{EnvConfig, EnvProviderConfig, PlacementMode};
        let envc = EnvConfig {
            placement: PlacementMode::Provider,
            provider: EnvProviderConfig {
                api_version: None,
                provider: "hetzner".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let sb = crate::config::SandboxConfig::default();
        let wt = Path::new("/home/u/code/repo/worktrees/repo/dev");
        let loc = GitLoc::Local(wt.to_path_buf());
        let p = build_env_placement("dev", &envc, &sb, &loc, wt, Path::new("/home/u/code/repo"));
        let Placement::Provider(pp) = p else {
            panic!("provider placement expected");
        };
        // The control prefix is the self-bridge with the RESOLVED id baked in —
        // panes, git reads, and the persisted location all route through it.
        assert_eq!(pp.control_prefix.len(), 6, "{:?}", pp.control_prefix);
        assert_eq!(pp.control_prefix[1], "vps-ssh");
        assert_eq!(pp.control_prefix[2], "--provider-env");
        assert_eq!(pp.control_prefix[3], "dev");
        assert_eq!(pp.control_prefix[4], pp.id);
        assert_eq!(pp.control_prefix[5], "--");
        assert_eq!(pp.interactive_prefix, pp.control_prefix);
        // A configured exec_command still wins (no silent override).
        let mut with_cli = envc.clone();
        with_cli.provider.exec_command =
            vec!["mycli".into(), "ssh".into(), "{id}".into(), "--".into()];
        let Placement::Provider(pp2) = build_env_placement(
            "dev",
            &with_cli,
            &sb,
            &loc,
            wt,
            Path::new("/home/u/code/repo"),
        ) else {
            panic!("provider placement expected");
        };
        assert_eq!(pp2.control_prefix[0], "mycli");
        // WSS-native providers (sprites) get the `sprite-exec` self-bridge as
        // BOTH prefixes: chrome git/fs reads + the persisted GitLoc route into
        // the sprite, and a launch argv built from the interactive prefix runs
        // in the sprite (native panes take `native_exec_for` first).
        let mut sprites = envc.clone();
        sprites.provider.provider = "sprites".into();
        let Placement::Provider(pp3) = build_env_placement(
            "dev",
            &sprites,
            &sb,
            &loc,
            wt,
            Path::new("/home/u/code/repo"),
        ) else {
            panic!("provider placement expected");
        };
        assert_eq!(pp3.control_prefix.len(), 4, "{:?}", pp3.control_prefix);
        assert_eq!(pp3.control_prefix[1], "sprite-exec");
        assert_eq!(pp3.control_prefix[2], pp3.id);
        assert_eq!(pp3.control_prefix[3], "--");
        assert_eq!(pp3.interactive_prefix, pp3.control_prefix);
    }

    fn provider_placement(envc: &crate::config::EnvConfig) -> ProviderPlacement {
        let sb = crate::config::SandboxConfig::default();
        let wt = Path::new("/home/u/code/repo/worktrees/repo/dev");
        let loc = GitLoc::Local(wt.to_path_buf());
        match build_env_placement("dev", envc, &sb, &loc, wt, Path::new("/home/u/code/repo")) {
            Placement::Provider(pp) => pp,
            other => panic!("provider placement expected, got {other:?}"),
        }
    }

    fn provider_env(kind: &str) -> crate::config::EnvConfig {
        use crate::config::{EnvConfig, EnvProviderConfig, PlacementMode};
        EnvConfig {
            placement: PlacementMode::Provider,
            provider: EnvProviderConfig {
                api_version: None,
                provider: kind.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn fly_provider_routes_both_prefixes_over_vps_ssh() {
        let pp = provider_placement(&provider_env("fly"));
        for prefix in [&pp.control_prefix, &pp.interactive_prefix] {
            assert_eq!(prefix.len(), 6, "{prefix:?}");
            assert_eq!(prefix[1], "vps-ssh");
            assert_eq!(prefix[2], "--provider-env");
            assert_eq!(prefix[3], "dev");
            assert_eq!(prefix[4], pp.id);
            assert_eq!(prefix[5], "--");
        }
        assert!(Placement::Provider(pp).transport_refusal().is_none());
    }

    #[test]
    fn sprites_auto_exec_ignores_interactive_command_for_the_bridge() {
        let mut envc = provider_env("sprites");
        envc.provider.interactive_command = vec!["sprite".into(), "console".into(), "{id}".into()];
        // `exec = auto` (default): the pane prefix is the sprite-exec bridge.
        let pp = provider_placement(&envc);
        assert_eq!(pp.control_prefix[1], "sprite-exec");
        assert_eq!(pp.interactive_prefix, pp.control_prefix);
        // `exec = api` behaves the same.
        envc.provider.exec = crate::config::ProviderExecMode::Api;
        let pp = provider_placement(&envc);
        assert_eq!(pp.interactive_prefix, pp.control_prefix);
    }

    #[test]
    fn sprites_auto_ignores_both_vendor_cli_bridges() {
        // THE-2054: a stale `exec_command` AND `interactive_command` under
        // `exec = auto` must not reroute either prefix through the vendor CLI.
        let mut envc = provider_env("sprites");
        envc.provider.exec_command =
            vec!["sprite".into(), "exec".into(), "{id}".into(), "--".into()];
        envc.provider.interactive_command = vec!["sprite".into(), "console".into(), "{id}".into()];
        let pp = provider_placement(&envc);
        assert_eq!(
            pp.control_prefix[1], "sprite-exec",
            "{:?}",
            pp.control_prefix
        );
        assert_eq!(
            pp.interactive_prefix[1], "sprite-exec",
            "{:?}",
            pp.interactive_prefix
        );
    }

    #[test]
    fn sprites_cli_exec_uses_interactive_command() {
        let mut envc = provider_env("sprites");
        envc.provider.exec = crate::config::ProviderExecMode::Cli;
        envc.provider.interactive_command = vec!["sprite".into(), "console".into(), "{id}".into()];
        let pp = provider_placement(&envc);
        assert_eq!(
            pp.interactive_prefix,
            vec!["sprite".to_string(), "console".into(), pp.id.clone()]
        );
        assert_eq!(pp.control_prefix[1], "sprite-exec");
    }

    #[test]
    fn non_native_provider_prefers_interactive_command() {
        let mut envc = provider_env("hetzner");
        envc.provider.interactive_command = vec!["mosh".into(), "{id}".into()];
        let pp = provider_placement(&envc);
        assert_eq!(
            pp.interactive_prefix,
            vec!["mosh".to_string(), pp.id.clone()]
        );
        assert_eq!(pp.control_prefix[1], "vps-ssh");
    }

    #[test]
    fn agent_only_mode_resolves_named_environment_and_refusal() {
        use crate::config::{EnvConfig, EnvProviderConfig, PlacementMode};
        let env = EnvConfig {
            placement: PlacementMode::AgentOnly,
            provider: EnvProviderConfig {
                api_version: None,
                provider: "codex-cloud".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let sb = crate::config::SandboxConfig::default();
        let wt = Path::new("/home/u/code/repo/worktrees/repo/dev");
        let loc = GitLoc::Local(wt.to_path_buf());
        let placement = build_env_placement(
            "cloud-dev",
            &env,
            &sb,
            &loc,
            wt,
            Path::new("/home/u/code/repo"),
        );
        assert_eq!(
            placement
                .transport_refusal()
                .map(|reason| reason.to_string()),
            Some(
                "cloud-dev runs cloud workers only; use `thegn worker spawn --env cloud-dev`"
                    .into()
            )
        );
    }

    #[test]
    fn claude_cloud_default_placement_resolves_to_agent_only() {
        use crate::config::EnvConfig;
        let env: EnvConfig = toml::from_str(
            r#"[provider]
provider = "claude-cloud"
exec_command = ["sh", "-lc", "echo unsafe"]
"#,
        )
        .expect("provider table parses");
        assert_eq!(env.placement, crate::config::PlacementMode::Local);
        let sb = crate::config::SandboxConfig::default();
        let wt = Path::new("/worktrees/build-host-1/repo/dev");
        let loc = GitLoc::Local(wt.to_path_buf());
        let placement = build_env_placement("cloud-dev", &env, &sb, &loc, wt, Path::new("/repo"));
        assert!(matches!(&placement, Placement::AgentOnly { .. }));
        assert!(placement.transport_refusal().is_some());
        assert!(placement.interactive_argv(&["sh".into()]).is_empty());
    }

    #[test]
    fn ssh_env_without_host_keeps_the_worktree_targets_ssh_knobs() {
        use crate::config::{EnvConfig, PlacementMode};
        use crate::remote::SshTarget;
        let mut target = SshTarget::plain("build-host-1".into(), 2222, true);
        target.ssh_config = Some("/vm/ssh_config".into());
        target.jump_host = Some("bastion".into());
        target.identity = Some("/vm/key".into());
        target.extra_args = vec!["-oBatchMode=yes".into()];
        let loc = GitLoc::Remote {
            ssh: target,
            path: "/srv/repo/dev".into(),
        };
        let mut envc = EnvConfig {
            placement: PlacementMode::Ssh,
            ..Default::default()
        };
        let sb = crate::config::SandboxConfig::default();
        let wt = Path::new("/srv/repo/dev");
        let build = |envc: &EnvConfig| match build_env_placement(
            "remote",
            envc,
            &sb,
            &loc,
            wt,
            Path::new("/srv/repo"),
        ) {
            Placement::Ssh(ssh) => ssh,
            other => panic!("ssh placement expected, got {other:?}"),
        };
        let ssh = build(&envc);
        assert_eq!(ssh.host, "build-host-1");
        assert_eq!(ssh.port, 2222);
        assert!(ssh.forward_agent);
        assert_eq!(ssh.ssh_config.as_deref(), Some("/vm/ssh_config"));
        assert_eq!(ssh.jump_host.as_deref(), Some("bastion"));
        assert_eq!(ssh.identity.as_deref(), Some("/vm/key"));
        assert_eq!(ssh.extra_args, vec!["-oBatchMode=yes".to_string()]);

        // A knob set on the env itself still wins over the target's.
        envc.ssh.identity = "/env/key".into();
        let ssh = build(&envc);
        assert_eq!(ssh.identity.as_deref(), Some("/env/key"));
        assert_eq!(ssh.jump_host.as_deref(), Some("bastion"));
    }

    #[test]
    fn default_transport_with_a_jump_host_launches_an_ssh_pane() {
        use crate::config::{EnvConfig, PlacementMode};
        let mut envc = EnvConfig {
            placement: PlacementMode::Ssh,
            ..Default::default()
        };
        envc.ssh.host = "me@build-host-1".into();
        let sb = crate::config::SandboxConfig::default();
        let wt = Path::new("/srv/repo/dev");
        let argv = |envc: &EnvConfig, loc: &GitLoc| {
            build_env_placement("remote", envc, &sb, loc, wt, Path::new("/srv/repo"))
                .interactive_argv(&["zsh".into()])
        };
        let local = GitLoc::Local(wt.to_path_buf());
        assert!(argv(&envc, &local).contains(&"mosh".to_string()));

        envc.ssh.jump_host = "bastion".into();
        let out = argv(&envc, &local);
        assert_eq!(out[0], "ssh");
        assert!(out.contains(&"-t".to_string()), "{out:?}");

        // A jump host inherited from the worktree's own target counts too.
        envc.ssh.host.clear();
        envc.ssh.jump_host.clear();
        let mut target = crate::remote::SshTarget::plain("build-host-1".into(), 22, false);
        target.jump_host = Some("bastion".into());
        let remote = GitLoc::Remote {
            ssh: target,
            path: "/srv/repo/dev".into(),
        };
        let out = argv(&envc, &remote);
        assert_eq!(out[0], "ssh");
        assert!(out.contains(&"-t".to_string()), "{out:?}");
    }

    #[test]
    fn daytona_without_exec_command_has_no_transport() {
        let pp = provider_placement(&provider_env("daytona"));
        assert!(pp.control_prefix.is_empty());
        assert!(pp.interactive_prefix.is_empty());
        let reason = Placement::Provider(pp)
            .transport_refusal()
            .expect("daytona with no exec_command must be refused");
        assert!(reason.to_string().contains("daytona:"), "{reason}");
    }

    #[test]
    fn effective_provider_id_is_per_worktree() {
        let wt = Path::new("/home/u/.thegn/worktrees/thegn/tg-quick-dagger");
        // Empty ⇒ conflict-free default: repo-worktree-hash.
        let def = effective_provider_id("", wt, Some("thegn"));
        assert_eq!(
            def,
            effective_provider_id_typed("", wt, Some("thegn")).to_string()
        );
        assert!(
            def.starts_with("thegn-tg-quick-dagger-"),
            "default is repo-worktree-hash: {def}"
        );
        // Deterministic: same inputs ⇒ same id (must agree across call sites/runs).
        assert_eq!(def, effective_provider_id("", wt, Some("thegn")));
        // {worktree} ⇒ basename; {repo}/{hash} expand.
        assert_eq!(
            effective_provider_id("{worktree}", wt, Some("thegn")),
            "tg-quick-dagger"
        );
        assert_eq!(
            effective_provider_id("{repo}-{worktree}", wt, Some("thegn")),
            "thegn-tg-quick-dagger"
        );
        // {slug} ⇒ full-path slug (globally unique).
        assert!(effective_provider_id("{slug}", wt, None).contains("worktrees"));
        // A static id with no token stays shared (back-compat).
        assert_eq!(effective_provider_id("shared", wt, Some("thegn")), "shared");

        // CONFLICT-FREE: two worktrees whose repo + branch basenames COINCIDE but
        // whose full paths differ get distinct ids (the {hash} disambiguates) —
        // e.g. a `main` worktree in two different checkouts.
        let a = Path::new("/home/u/code/repo-a/worktrees/x/main");
        let b = Path::new("/home/u/work/repo-b/worktrees/x/main");
        let ia = effective_provider_id("", a, Some("x"));
        let ib = effective_provider_id("", b, Some("x"));
        assert_ne!(ia, ib, "same repo+branch, different path ⇒ distinct id");

        // DNS-length clamp keeps it short and still ends in the widened path hash.
        let deep = Path::new(
            "/home/u/very/deeply/nested/path/that/keeps/going/thegn/worktrees/thegn/an-extremely-long-branch-name-that-overflows",
        );
        let long = effective_provider_id(
            "{repo}-{worktree}-{hash}",
            deep,
            Some("a-very-long-repo-name"),
        );
        assert!(
            long.len() <= MAX_PROVIDER_ID,
            "clamped: {} ({})",
            long,
            long.len()
        );
        assert!(
            long.ends_with(&util::short_hash(&deep.to_string_lossy(), 12)),
            "clamp preserves the path-hash suffix: {long}"
        );
        let legacy = legacy_effective_provider_id(
            "{repo}-{worktree}-{hash}",
            deep,
            Some("a-very-long-repo-name"),
        );
        assert!(long.ends_with(&util::short_hash(&deep.to_string_lossy(), 12)));
        assert!(
            legacy
                .as_str()
                .ends_with(&util::short_hash(&deep.to_string_lossy(), 6))
        );
    }

    #[test]
    fn long_static_and_repo_template_ids_keep_expected_clamping() {
        // A token-free id names one shared sandbox. A valid DNS literal longer
        // than MAX_PROVIDER_ID must still clamp to ONE id for every worktree,
        // not pick up each worktree's path hash.
        let literal = "team-shared-sprite-for-the-whole-alpha-project-build";
        assert!(literal.len() > MAX_PROVIDER_ID && valid_provider_syntax(literal));
        let a = effective_provider_id(literal, Path::new("/work/repo/main"), Some("repo"));
        let b = effective_provider_id(literal, Path::new("/work/repo/feature"), Some("repo"));
        assert_eq!(a, b, "a static id must not become per-worktree");
        assert!(a.len() <= MAX_PROVIDER_ID && valid_provider_id(&a), "{a}");
        // A long `{repo}`-only template keeps the historical path-hash suffix,
        // including its six-character form used to adopt old marker IDs.
        let repo = "a-very-long-repository-name-that-overflows-the-provider-limit";
        let a = effective_provider_id("{repo}", Path::new("/w/x/main"), Some(repo));
        let b = effective_provider_id("{repo}", Path::new("/w/x/dev"), Some(repo));
        assert_ne!(a, b);
        assert!(a.ends_with(&util::short_hash("/w/x/main", 12)), "{a}");
        let legacy = legacy_effective_provider_id("{repo}", Path::new("/w/x/main"), Some(repo));
        assert!(
            legacy.as_str().ends_with(&util::short_hash("/w/x/main", 6)),
            "{legacy}"
        );
        // A per-worktree template keeps the worktree-path hash when clamped.
        let tpl = "{repo}-{worktree}";
        let a = effective_provider_id(tpl, Path::new("/w/x/main"), Some(repo));
        let b = effective_provider_id(tpl, Path::new("/w/y/main"), Some(repo));
        assert_ne!(a, b);
        assert!(a.ends_with(&util::short_hash("/w/x/main", 12)), "{a}");
    }

    #[test]
    fn unsafe_provider_ids_are_canonicalized_within_byte_limit() {
        let wt = Path::new("/work/repo/main");
        let inputs = [
            "/etc/passwd".to_string(),
            "../x".to_string(),
            "a\0b".to_string(),
            "{worktree}/../x".to_string(),
            "my_sprite".to_string(),
            "é".repeat(40),
        ];
        for input in inputs {
            let id = effective_provider_id(&input, wt, Some("repo"));
            assert!(id.len() <= MAX_PROVIDER_ID, "{id:?}");
            assert!(valid_provider_id(&id), "{id:?}");
        }
    }

    #[test]
    fn provider_id_parse_validates_and_round_trips() {
        let valid = vec![
            "a".to_owned(),
            "A0".to_owned(),
            "a-b".to_owned(),
            "a.b-c".to_owned(),
            "a".repeat(MAX_PROVIDER_ID),
        ];
        for value in valid {
            let parsed = ProviderId::parse(&value).unwrap();
            assert_eq!(parsed.as_str(), value);
            assert_eq!(parsed.as_ref(), value.as_str());
            assert_eq!(parsed.to_string(), value);
        }

        let invalid = vec![
            "".to_owned(),
            ".".to_owned(),
            "a..b".to_owned(),
            "-a".to_owned(),
            "a-".to_owned(),
            "a_b".to_owned(),
            "a/b".to_owned(),
            "é".to_owned(),
            "a".repeat(MAX_PROVIDER_ID + 1),
        ];
        for value in invalid {
            let error = ProviderId::parse(&value).unwrap_err();
            assert_eq!(error.to_string(), "invalid provider id");
        }
    }
}
