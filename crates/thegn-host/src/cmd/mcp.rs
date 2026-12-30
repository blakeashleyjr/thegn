//! `thegn mcp <action>` — user-declared MCP servers (`[mcp_servers.<name>]`)
//! plus `serve`, thegn's own read-only docs/help/config MCP endpoint.
//!
//! `list`/`emit`/`install` manage the servers thegn hands to agents: lists
//! declared servers, emits the `mcpServers` settings block the agent consumes,
//! and installs a server's binary via the shared managed-tool resolver —
//! grant-checked: acquisition proceeds only when the server's capability grants
//! cover it. npm/cargo installers run under bubblewrap filesystem containment.
//!
//! `serve` runs thegn *as* an MCP server over stdio (a Context7-style endpoint):
//! it exposes the in-app help corpus, the generated keybindings/config-reference
//! pages, and the user's current secret-redacted config so a coding agent can
//! learn how thegn works — plus, gated by `--scopes`, live *state* tools
//! (`sessions_list`, `worktrees_list`, `worktrees_sandbox_profile`, `git_status`, `merge_list`, `pr_status`, `leases_list`, `me`, `calendar_events`, `calendar_clocks`, `issues_list`, `issues_get`, `dispatches_list`) answered by the
//! pane daemon over the control client, and daemon-free semantic read tools
//! (`semantic_map`, `semantic_blast_radius`) answered from the state DB + git.
//! The JSON-RPC handling is the pure
//! [`thegn_core::mcp::docs::DocsRouter`] +
//! [`thegn_core::mcp::state::StateRouter`]; this shell only builds their
//! inputs (including the daemon-fetch closure) and pumps
//! stdin→router→stdout. Register it with e.g.
//! `claude mcp add thegn -- thegn mcp serve`.

use anyhow::{Result, bail};
use base64::Engine as _;
use std::fmt::Write as _;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use thegn_core::config::Config;
use thegn_core::grants::Grants;
use thegn_core::mcp::config::{launch_argv, settings_block};
use thegn_core::outln;
use thegn_core::secret_env;

/// The stable CLI grammar + README, embedded so `serve` can hand them to an
/// agent as `thegn://doc/*` resources without touching the filesystem.
const CLI_DOC: &str = include_str!("../../../../docs/cli.md");
const README_DOC: &str = include_str!("../../../../README.md");

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// List declared MCP servers with their launch command, grants, and (per
    /// server) their proxy exposure (exposed-vs-hidden tools).
    List,
    /// Print the `mcpServers` settings block (what agent setup injects).
    /// `--proxy` prints the single secret-free `thegn mcp proxy` entry instead
    /// (what `wire` writes) — no env block, so agent settings hold no secrets.
    Emit {
        /// Emit the aggregated-proxy entry (secret-free) instead of the raw
        /// per-server block.
        #[arg(long)]
        proxy: bool,
    },
    /// Acquire a declared server's binary via the resolver (grant-checked).
    Install {
        /// The `[mcp_servers.<name>]` to install.
        name: String,
        /// Run an npm/cargo installer without bubblewrap containment
        /// (interactive terminals only; install scripts then run with your host files).
        #[arg(long)]
        unsafe_host_install: bool,
    },
    /// Run the aggregation hub: one stdio MCP endpoint over every *exposed*
    /// `[mcp_servers.<name>]` upstream (namespaced `<upstream>__<tool>`). An
    /// agent registers this as its single MCP server. Register with e.g.
    /// `thegn mcp wire`, or `claude mcp add thegn -- thegn mcp proxy`.
    Proxy {
        /// Serve the hub for one named `[mcp]` profile (the Lead's scoped
        /// tool set) instead of the default exposure.
        #[arg(long)]
        profile: Option<String>,
    },
    /// Report the mcp-proxy hub's per-upstream state: exposed/hidden tools,
    /// scope, breaker/handshake. Probes the configured upstreams live.
    Status {
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Re-read config and reconcile the daemon's mcp-proxy upstreams
    /// (start/stop/restart/refilter). Requires a running daemon.
    Reload,
    /// Write thegn's two secret-free entries into agent CLIs' MCP settings:
    /// `thegn` (the `mcp proxy` hub) and `thegn-serve` (thegn's own docs and
    /// live-state server). Marker-tagged, idempotent, reversible, and never
    /// touching an entry thegn did not write. Codex's TOML config is edited in
    /// place, comments kept.
    Wire {
        /// A specific agent kind (claude|codex|pi|cursor|windsurf|vscode|zed|
        /// amp|gemini). Omit to wire every configured `[[agents]]` with a known
        /// adapter plus every such agent installed for you (or pass `--all`).
        #[arg(long)]
        agent: Option<String>,
        /// Wire every supported agent adapter, not just configured ones.
        #[arg(long)]
        all: bool,
        /// Remove thegn's proxy entry (restores the pre-wire state).
        #[arg(long)]
        remove: bool,
        /// Wire (or with `--remove`, unwire) the Lead's MCP entry instead of
        /// the agents' proxy entry.
        #[arg(long, conflicts_with_all = ["agent", "all"])]
        lead: bool,
    },
    /// Manage keyring entries the proxy resolves at spawn (`keyring:<name>`
    /// refs). `list` names entries, never values.
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Curated `[mcp_servers]` presets (memory servers among them): `list`, or
    /// `show <name>` (append with `--write`). References, not dependencies.
    Preset {
        #[command(subcommand)]
        action: PresetAction,
    },
    /// Run thegn's docs/help/config MCP server over stdio, plus scoped
    /// live-state tools that can drive the pane daemon.
    ///
    /// A Context7-style endpoint for coding agents: search + read the help
    /// pages, the effective keymap, the config reference, and your current
    /// (secret-redacted) config — plus live state tools (list sessions/
    /// worktrees/leases, identity, wait) under `--scopes read` (the
    /// default), and mutating tools (open/input/kill a session) under
    /// `--scopes write`. Register with e.g.
    /// `claude mcp add thegn -- thegn mcp serve`.
    Serve {
        /// Scopes granted to the live-state tools (comma-separated:
        /// read,write,git,exec,admin). When omitted, the ceiling is resolved from
        /// config — the global `[mcp.serve] scopes`, narrowed by the active
        /// profile overlay and the startup worktree's trusted
        /// `[workspace.<slug>.mcp_serve]` overlay — defaulting to `read` only
        /// when every level is absent; when given, it intersects that ceiling
        /// (clamp-only, never widening).
        /// The default `read` enables only the listing/observing tools
        /// (`sessions_list`, `worktrees_list`, `worktrees_sandbox_profile`, `git_status`,
        /// `merge_list`, `pr_status`, `leases_list`, `me`,
        /// `agent_sessions`, `sessions_wait`, `sessions_snapshot`, `semantic_map`,
        /// `semantic_blast_radius`); the mutating tools (`sessions_open`,
        /// `sessions_input`, `sessions_kill`, `sessions_resize`, `sessions_split`,
        /// `worktrees_open`, `agent_dispatch`, `agents_run`,
        /// `notify_push`, `dispatches_put`,
        /// `dispatches_set_status`, `issues_update`, `issues_comment`) additionally need
        /// `write`, `folders_assign`, `worktrees_create`, `merge_add` and `merge_drain`
        /// need `git`. Explicit env
        /// selection additionally requires `[mcp.serve] allowed_envs`. Pass
        /// `none` (or any empty/unknown set) to serve docs tools only.
        #[arg(long, value_delimiter = ',')]
        scopes: Option<Vec<String>>,
        /// Also enable `sessions_input` (send raw terminal input/control
        /// characters to a live session) when `write` scope is granted.
        /// Held back by default even under `--scopes write`: unlike opening
        /// or killing a session, sending input types into *whatever is
        /// running* in an arbitrary live session — a materially larger
        /// blast radius for a semi-autonomous MCP caller than the daemon's
        /// other write verbs. This flag is an explicit, per-invocation
        /// opt-in on top of (never instead of) the `write` scope check.
        #[arg(long)]
        allow_session_input: bool,
    },
}

#[derive(clap::Subcommand, Clone)]
pub enum SecretAction {
    /// Store a secret under a keyring account (a `keyring:<name>` ref resolves
    /// to it at upstream spawn). Reads the value from stdin, so it never lands
    /// in argv or shell history.
    Set {
        /// The keyring account name (the `<name>` in `keyring:<name>`).
        name: String,
    },
    /// Remove a keyring entry.
    Rm {
        /// The keyring account name.
        name: String,
    },
    /// List keyring entry names thegn manages (names only, never values).
    List,
}

#[derive(clap::Subcommand, Clone)]
pub enum PresetAction {
    /// List curated presets (name, category, external requirements).
    List,
    /// Print a preset's `[mcp_servers.<name>]` block; `--write` appends it to
    /// your config after printing.
    Show {
        /// The preset name (see `thegn mcp preset list`).
        name: String,
        /// Append the block to the user config (after printing it).
        #[arg(long)]
        write: bool,
    },
}

pub fn run(cfg: &Config, action: Action, config_path: PathBuf) -> Result<()> {
    match action {
        Action::List => list(cfg),
        Action::Emit { proxy } => {
            let block = if proxy {
                super::mcp_proxy_cmd::proxy_emit_block()
            } else {
                // Direct emit copies each server's `env` — including secret
                // values — into the agent settings verbatim. Warn (to stderr,
                // so the stdout block stays pipeable) and point at the
                // secret-free proxy path.
                let leaks: Vec<&String> = cfg
                    .mcp_servers
                    .iter()
                    .filter(|(_, s)| !s.command.is_empty() && !s.env.is_empty())
                    .map(|(n, _)| n)
                    .collect();
                if !leaks.is_empty() {
                    thegn_core::msg::warn(&format!(
                        "`mcp emit` copies env (incl. secrets) into agent settings for: {}.\n\
                         Prefer `thegn mcp wire` / `thegn mcp emit --proxy` — the proxy resolves \
                         secrets only at spawn, so agent files hold no keys.",
                        leaks
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                settings_block(&cfg.mcp_servers)
            };
            outln!("{}", serde_json::to_string_pretty(&block)?);
            Ok(())
        }
        Action::Install {
            name,
            unsafe_host_install,
        } => install(cfg, &name, unsafe_host_install),
        Action::Serve {
            scopes,
            allow_session_input,
        } => serve(cfg, config_path, scopes.as_deref(), allow_session_input),
        Action::Proxy { profile } => crate::lead::mcp::run_proxy(cfg, profile.as_deref()),
        Action::Status { json } => super::mcp_proxy_cmd::status(cfg, json),
        Action::Reload => super::mcp_proxy_cmd::reload(cfg),
        Action::Wire {
            lead: true, remove, ..
        } => crate::lead::mcp::wire_cli(cfg, remove),
        Action::Wire {
            agent, all, remove, ..
        } => super::mcp_proxy_cmd::wire(cfg, agent.as_deref(), all, remove),
        Action::Secret { action } => super::mcp_proxy_cmd::secret(action),
        Action::Preset { action } => super::mcp_proxy_cmd::preset(cfg, config_path, action),
    }
}

/// Load the tolerant MCP startup config projection with the same canonical
/// workspace binding identities that strict admission captures, so alias
/// bindings classify read-only startup exactly as serving resolves them.
pub(crate) fn load_scope_config(
    env: &dyn thegn_core::config::EnvSource,
    cli_overrides: &[String],
    path: Option<PathBuf>,
) -> Config {
    let mut cfg = Config::load_layered(env, cli_overrides, path);
    thegn_core::workspace_overlay::capture_repo_identities(&mut cfg.workspace);
    cfg
}

/// The startup worktree resolved once per invocation and shared by every MCP
/// scope and router decision.
pub(crate) fn startup_worktree() -> PathBuf {
    super::resolve_worktree(None)
}

/// Resolve scopes for an explicit startup worktree and profile. Intent,
/// serving and doctor diagnostics all share this resolver.
pub(crate) fn resolve_serve_scopes_for_profile_with_worktree(
    cfg: &Config,
    flag: Option<&[String]>,
    profile_name: &str,
    worktree: &Path,
) -> (
    thegn_core::control::ScopeSet,
    thegn_core::control::ScopeClamp,
) {
    use thegn_core::control::{Scope, ScopeSet};
    let workspace = if cfg.workspace.is_empty() {
        None
    } else {
        workspace_serve_scope(cfg, worktree)
    };
    let global = cfg.mcp.serve.scope_set();
    let profile = cfg
        .profiles
        .get(profile_name)
        .and_then(|p| p.mcp_serve.scope_set());
    let flag = flag.map(|v| ScopeSet::parse(&v.join(",")));
    thegn_core::control::resolve_serve_scopes(
        global,
        profile,
        workspace,
        flag,
        ScopeSet::of(&[Scope::Read]),
    )
}

/// The workspace overlay clamp for the startup worktree. Verified checkout
/// roots cover both the actual checkout and its main worktree; identity or
/// overlay ambiguity fails closed to the empty set when a workspace block
/// configures a scope ceiling.
fn workspace_serve_scope(cfg: &Config, worktree: &Path) -> Option<thegn_core::control::ScopeSet> {
    use thegn_core::workspace_overlay::WorkspaceOverlay;

    let Some(roots) = thegn_core::repo::verified_checkout_roots(worktree) else {
        return workspace_identity_failure_scope(cfg);
    };
    let mut selected: Vec<(&str, Option<thegn_core::control::ScopeSet>)> = Vec::new();
    let mut refused_ceiling = false;
    for root in &roots {
        match cfg.workspace_overlay(root) {
            WorkspaceOverlay::Selected { key, overlay } => {
                if !selected.iter().any(|(seen, _)| *seen == key) {
                    selected.push((key, overlay.mcp_serve.scope_set()));
                }
            }
            WorkspaceOverlay::Refused(refusal) => {
                refused_ceiling |= refusal_scope_ceiling(cfg, &refusal);
            }
            WorkspaceOverlay::Unconfigured => {}
        }
    }
    if selected.len() > 1 {
        return if refused_ceiling || selected.iter().any(|(_, scope)| scope.is_some()) {
            Some(thegn_core::control::ScopeSet::empty())
        } else {
            None
        };
    }
    if refused_ceiling {
        return Some(thegn_core::control::ScopeSet::empty());
    }
    selected.into_iter().next().and_then(|(_, scope)| scope)
}

/// A checkout whose identity could not be verified must not skip a configured
/// workspace ceiling; absent ceilings keep the ordinary default grant.
fn workspace_identity_failure_scope(cfg: &Config) -> Option<thegn_core::control::ScopeSet> {
    cfg.workspace
        .values()
        .any(|overlay| overlay.mcp_serve.scopes.is_some())
        .then(thegn_core::control::ScopeSet::empty)
}

fn workspace_block_has_scope_ceiling(cfg: &Config, key: &str) -> bool {
    cfg.workspace
        .get(key)
        .is_some_and(|overlay| overlay.mcp_serve.scopes.is_some())
}

fn refusal_scope_ceiling(
    cfg: &Config,
    refusal: &thegn_core::workspace_overlay::OverlayRefusal,
) -> bool {
    use thegn_core::workspace_overlay::{OverlayRefusal, lexical_same_path, normalize_repo_path};

    match refusal {
        OverlayRefusal::AliasCollision { key, aliases } => {
            workspace_block_has_scope_ceiling(cfg, key)
                || aliases
                    .iter()
                    .any(|alias| workspace_block_has_scope_ceiling(cfg, alias))
        }
        OverlayRefusal::NonCanonicalKey { key, canonical } => {
            workspace_block_has_scope_ceiling(cfg, key)
                || workspace_block_has_scope_ceiling(cfg, canonical)
        }
        OverlayRefusal::KeyWithoutSlug { key }
        | OverlayRefusal::AmbiguousRepositories { key, .. }
        | OverlayRefusal::LegacyKeyRequiresBinding { key } => {
            workspace_block_has_scope_ceiling(cfg, key)
        }
        OverlayRefusal::LossyRepositoryPath { key, repo_path } => {
            let path = Path::new(repo_path);
            workspace_block_has_scope_ceiling(cfg, key)
                || cfg.workspace.values().any(|overlay| {
                    overlay.mcp_serve.scopes.is_some()
                        && (overlay
                            .repo_path_normalized
                            .as_deref()
                            .is_some_and(|bound| lexical_same_path(bound, path))
                            || overlay
                                .repo_path
                                .as_deref()
                                .and_then(normalize_repo_path)
                                .is_some_and(|bound| lexical_same_path(&bound, path))
                            || overlay
                                .repo_identity
                                .as_deref()
                                .is_some_and(|identity| lexical_same_path(identity, path)))
                })
        }
        // A block explicitly bound to another checkout does not apply here.
        OverlayRefusal::BoundToOtherCheckout { .. } => false,
        OverlayRefusal::RepoPathCollision { keys, .. } => keys
            .iter()
            .any(|key| workspace_block_has_scope_ceiling(cfg, key)),
    }
}

/// Whether MCP serve's effective grant contains only read-level scopes.
/// Startup uses this for read-only DB admission and the worktree inventory
/// cache; both resolve scopes through the same config ceilings/default read
/// grant as serving.
pub(crate) fn serve_scope_is_read_only_for_worktree(
    cfg: &Config,
    flag: Option<&[String]>,
    profile_name: &str,
    worktree: &Path,
) -> bool {
    use thegn_core::control::Scope;

    let (scopes, _) =
        resolve_serve_scopes_for_profile_with_worktree(cfg, flag, profile_name, worktree);
    ![
        Scope::Write,
        Scope::Git,
        Scope::MergeAdd,
        Scope::Exec,
        Scope::Admin,
    ]
    .into_iter()
    .any(|scope| scopes.contains(scope))
}

/// Serve the docs/help/config (+ scoped live-state) MCP endpoint over stdio
/// (newline-delimited JSON-RPC — the MCP stdio contract). Builds the help
/// registry and the config payload once, then loops reading one request per
/// line. State tools fetch from the pane daemon per call
/// (`block_on` on a current-thread runtime — the loop is synchronous stdio),
/// with a DB-cache fallback for `worktrees_list` when no daemon is up.
fn serve(
    cfg: &Config,
    config_path: PathBuf,
    scopes: Option<&[String]>,
    allow_session_input: bool,
) -> Result<()> {
    use thegn_core::mcp::docs::{DocResource, DocsRouter};

    // Authored pages + the generated keybindings & config-reference pages.
    let (reg, errors) = crate::help::pages::build_registry(cfg);
    for e in &errors {
        tracing::warn!(target: "thegn::help", "help page validation: {e}");
    }

    // Current config as JSON; the router masks its secrets.
    let config_val = serde_json::to_value(cfg).unwrap_or(serde_json::Value::Null);

    let docs = vec![
        DocResource {
            id: "cli".to_string(),
            title: "thegn CLI grammar".to_string(),
            body: CLI_DOC.to_string(),
        },
        DocResource {
            id: "readme".to_string(),
            title: "thegn README".to_string(),
            body: README_DOC.to_string(),
        },
    ];

    // `explain_config` resolves layers from the config file — that I/O lives
    // here (host), not in the pure core router.
    let worktree = startup_worktree();
    let explain_config = cfg.clone();
    let explain_repo = thegn_core::repo::main_worktree(&worktree);
    let explain = move |key: &str| {
        explain_key_loaded(
            key,
            config_path.clone(),
            &explain_config,
            explain_repo.as_deref(),
        )
    };

    // State tools: config-resolved (clamp-only) scope ceiling ∩ `--scopes` →
    // allowed capability set; one current-thread runtime reused across calls,
    // control-client fetch per call. The effective set + clamping level go to
    // stderr (stdout is the JSON-RPC channel) so an operator can see the grant.
    let (scope_set, clamp) = resolve_serve_scopes_for_profile_with_worktree(
        cfg,
        scopes,
        &thegn_core::profile::name(),
        &worktree,
    );
    let csv = scope_set.to_csv();
    thegn_core::msg::info(&format!(
        "thegn mcp serve: effective scopes = [{}] (clamped by: {})",
        if csv.is_empty() { "none" } else { &csv },
        clamp.as_str()
    ));
    let token_addressed = super::session::env_control_addr(&|k| secret_env::var(k)).is_some();
    let allowed_caps = with_terminal_search_opt_in(
        allowed_state_caps(scope_set, allow_session_input),
        cfg.mcp.terminal_search,
    );
    let gate = McpGate {
        scopes: scope_set,
        allowed: without_local_orchestration(allowed_caps.clone(), token_addressed),
    };
    let worktree_scope = Some(worktree.to_string_lossy().into_owned());
    let fetch_worktree = worktree_scope.clone().unwrap_or_default();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let fetch = |cap: &str, args: &serde_json::Value| {
        rt.block_on(fetch_state(cfg, cap, args, &fetch_worktree, &gate))
            .map_err(state_fetch_jsonrpc_error)
    };

    let router = DocsRouter::new(
        &reg,
        config_val,
        docs,
        &crate::fff_backend::fuzzy_rank,
        explain,
    )
    .with_state(
        state_router(allowed_caps, token_addressed, fetch)
            .with_caller(thegn_core::mcp::caller::caller_from_env())
            .with_worktree_scope(worktree_scope),
    );

    let stdin = io::stdin();
    let stdout = io::stdout();
    pump_stdio(stdin.lock(), stdout.lock(), &router)?;
    Ok(())
}

fn pump_stdio<R: BufRead, W: Write>(
    reader: R,
    mut writer: W,
    router: &thegn_core::mcp::docs::DocsRouter<'_>,
) -> io::Result<()> {
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resp) = stdio_response(trimmed, router) {
            writeln!(writer, "{resp}")?;
            writer.flush()?;
        }
    }
    Ok(())
}

fn stdio_response(
    line: &str,
    router: &thegn_core::mcp::docs::DocsRouter<'_>,
) -> Option<serde_json::Value> {
    let val: serde_json::Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(error) => {
            return Some(
                serde_json::json!({ "jsonrpc": "2.0", "id": serde_json::Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {error}") } }),
            );
        }
    };
    // Suppress only valid notifications. Invalid envelopes without an id must
    // reach the router so it can return Invalid Request with a null id.
    if val.as_object().is_some_and(|object| {
        object.get("jsonrpc").and_then(serde_json::Value::as_str) == Some("2.0")
            && object
                .get("method")
                .is_some_and(serde_json::Value::is_string)
            && !object.contains_key("id")
            && object
                .get("params")
                .is_none_or(|params| params.is_object() || params.is_array())
    }) {
        return None;
    }
    Some(router.handle(&val))
}

/// Render a config key's layer-resolution trace (effective value + which layer
/// set it + the value at each layer) as plain text for the `explain_config`
/// tool.
#[cfg(test)]
fn explain_key(key: &str, path: PathBuf) -> String {
    let repo_root = thegn_core::repo::main_worktree(&startup_worktree());
    explain_key_for_repo(key, path, repo_root.as_deref())
}

#[cfg(test)]
fn explain_key_for_repo(key: &str, path: PathBuf, repo_root: Option<&Path>) -> String {
    use thegn_core::config::ProcessEnv;
    use thegn_core::config_resolve;
    let mut origin = match config_resolve::explain(&ProcessEnv, &[], Some(path), key, repo_root) {
        Ok(origin) => origin,
        Err(error) => return format!("{key}: unadmitted configuration: {error}\n"),
    };
    thegn_core::redact::redact_config_origin(&mut origin);
    let rendered = origin.value.to_string();
    let safe_value = thegn_core::pipeline_report::json_terminal_safe(&rendered);
    let mut s = format!(
        "{} = {}\n  set by: {}\n",
        origin.key,
        safe_value,
        origin.origin.as_str()
    );
    for (layer, val) in &origin.trace {
        let rendered = val.to_string();
        let safe = thegn_core::pipeline_report::json_terminal_safe(&rendered);
        writeln!(s, "    {}: {safe}", layer.as_str()).expect("writing to String cannot fail");
    }
    s
}

fn explain_key_loaded(
    key: &str,
    path: PathBuf,
    config: &Config,
    repo_root: Option<&Path>,
) -> String {
    use thegn_core::config::ProcessEnv;
    use thegn_core::config_resolve::{self, Approvals};
    let mut origin = match config_resolve::explain_loaded(
        &ProcessEnv,
        &[],
        Some(path),
        key,
        repo_root,
        config,
        &Approvals::deny_all(),
    ) {
        Ok(origin) => origin,
        Err(error) => return format!("{key}: unadmitted configuration: {error}\n"),
    };
    thegn_core::redact::redact_config_origin(&mut origin);
    let rendered = origin.value.to_string();
    let safe_value = thegn_core::pipeline_report::json_terminal_safe(&rendered);
    let mut text = format!(
        "{} = {}\n  set by: {}\n",
        origin.key,
        safe_value,
        origin.origin.as_str()
    );
    for (layer, value) in origin.trace {
        let rendered = value.to_string();
        let safe = thegn_core::pipeline_report::json_terminal_safe(&rendered);
        writeln!(text, "    {}: {safe}", layer.as_str()).expect("writing to String cannot fail");
    }
    text
}

/// The one scope→caps mapping: a state capability is allowed iff the
/// requested scope set satisfies its verb's
/// [`required_scope`](thegn_core::control::required_scope) — the same
/// policy table control tokens answer to. Pure, so the mapping is unit-tested
/// without a daemon.
///
/// `sessions.input` carries one additional, MCP-specific interlock beyond
/// scope: `allow_session_input` must also be true. This is not a second
/// policy table — the scope check still runs unconditionally for every
/// capability including this one — it is a single named exception for the
/// one tool whose blast radius (arbitrary byte injection into a live
/// session) argued for more than `write` scope alone (see
/// `openspec/changes/add-mcp-write-tools/design.md`). `StateRouter` itself
/// never sees this distinction: it only receives the resulting `allowed`
/// list, so the interlock is enforced at exactly the same choke point as
/// every other scope decision (discovery *and* invocation).
fn allowed_state_caps(
    scopes: thegn_core::control::ScopeSet,
    allow_session_input: bool,
) -> Vec<&'static str> {
    use thegn_core::capability::{lookup, scope_of};
    thegn_core::mcp::state::MCP_STATE_CAPS
        .iter()
        .copied()
        .filter(|id| {
            lookup(id).is_some_and(|c| scopes.allows(scope_of(c)))
                && (*id != "sessions.input" || allow_session_input)
                && (!matches!(*id, "merge.add" | "merge.drain")
                    || thegn_core::control::route_to_host_token_allows_worktree(scopes, "", ""))
        })
        .collect()
}

fn with_terminal_search_opt_in(
    mut caps: Vec<&'static str>,
    terminal_search: bool,
) -> Vec<&'static str> {
    if !terminal_search {
        caps.retain(|id| *id != "sessions.search");
    }
    caps
}

/// `agent.dispatch` writes its roster row from this MCP process, so it is
/// neither listed nor runnable when the server reaches the daemon through a
/// scoped control token (`THEGN_CONTROL_ADDR`, the Lead's path). `agents.run`
/// stays listed there: see `forwards_to_daemon`.
fn without_local_orchestration(
    mut caps: Vec<&'static str>,
    token_addressed: bool,
) -> Vec<&'static str> {
    if token_addressed {
        caps.retain(|id| *id != "agent.dispatch");
    }
    caps
}

/// Whether a call is the daemon's to run rather than this process's: over a
/// scoped control token, `agents.run` is the Lead's lane start (THE-4051) and
/// the daemon checks its fields, creates the worktree and records the row.
fn forwards_to_daemon(cap: &str, token_addressed: bool) -> bool {
    token_addressed && cap == "agents.run"
}

fn state_router<'a>(
    caps: Vec<&'static str>,
    token_addressed: bool,
    fetch: impl Fn(&str, &serde_json::Value) -> Result<serde_json::Value, (i32, String)> + 'a,
) -> thegn_core::mcp::state::StateRouter<'a> {
    let caps = without_local_orchestration(caps, token_addressed);
    thegn_core::mcp::state::StateRouter::new_with_error_codes(caps, fetch)
        .with_lead_confinement(token_addressed)
}

/// `(agent, worktree, issue_id, prompt, stage, exec_env, identity)` admitted by `agent.dispatch`.
type AgentDispatchAdmit<'a> = (
    &'a str,
    &'a str,
    &'a str,
    &'a str,
    Option<&'a str>,
    Option<&'a str>,
    (String, String),
);

/// Admission for the local agent launch MCP tools, before any daemon contact:
/// refuses a token-addressed caller, the Lead-only `agents.run` fields, a
/// non-absolute worktree, a bad identity, an unknown stage or a blank task. Returns
/// `(agent, worktree, issue_id, prompt, stage, exec_env, canonical identity)`.
/// Pure over `cfg` and `args`.
fn agent_dispatch_admit<'a>(
    cfg: &Config,
    args: &'a serde_json::Value,
    token_addressed: bool,
) -> Result<AgentDispatchAdmit<'a>, String> {
    if token_addressed {
        return Err(
            "agent.dispatch is not available over a scoped control token; \
             the Lead starts a lane with agents.run"
                .to_string(),
        );
    }
    for lead_only in ["repo", "new_worktree"] {
        if args.get(lead_only).is_some_and(|value| !value.is_null()) {
            return Err(format!(
                "`{lead_only}` applies only to the Lead's lane start over a scoped control \
                 token; name an existing `worktree` instead"
            ));
        }
    }
    let worktree = str_arg(args, "worktree").ok_or("missing `worktree`")?;
    if !std::path::Path::new(worktree).is_absolute() {
        return Err("`worktree` must be an absolute path".to_string());
    }
    let agent = str_arg(args, "agent").ok_or("missing `agent`")?;
    thegn_core::identity::validate_path_identity_name(agent, "agent name", false)
        .map_err(|error| error.to_string())?;
    thegn_core::identity::validate_path_identity_name(agent.trim(), "agent name", false)
        .map_err(|error| error.to_string())?;
    let issue_id = str_arg(args, "issue_id").ok_or("missing `issue_id`")?;
    let prompt = str_arg(args, "prompt").ok_or("missing `prompt`")?;
    let stage = str_arg(args, "stage");
    let exec_env = str_arg(args, "exec_env");
    if let Some(env_name) = exec_env {
        admit_exec_env(cfg, env_name)?;
    }
    super::session::open_preflight(
        cfg,
        stage,
        None,
        Some(issue_id),
        Some(worktree),
        prompt,
        true,
    )
    .map_err(|e| e.to_string())?;
    let identity =
        super::dispatch::dispatch_identity(issue_id, worktree).map_err(|e| e.to_string())?;
    if let Some(stage) = stage {
        super::session::policy_admission(cfg, agent, stage).map_err(|e| e.to_string())?;
    }
    Ok((agent, worktree, issue_id, prompt, stage, exec_env, identity))
}

/// `agents.run` onto an agent-only `exec_env` (THE-2878): the
/// `workers.spawn` body it becomes, or `None` when `exec_env` is absent or
/// not agent-only (the ordinary headless launch). A harness choice other
/// than `worker` and a `stage` are refused with the reason. Pure over `cfg`.
fn agents_run_worker_alias(
    cfg: &Config,
    args: &serde_json::Value,
) -> Result<Option<serde_json::Value>, String> {
    let Some(env) = str_arg(args, "exec_env") else {
        return Ok(None);
    };
    let agent_only = cfg
        .env
        .get(env)
        .is_some_and(|e| e.placement == thegn_core::config::PlacementMode::AgentOnly);
    if !agent_only {
        return Ok(None);
    }
    admit_exec_env(cfg, env)?;
    if let Some(refusal) = thegn_core::worker_api::agent_run_alias_refusal(
        env,
        str_arg(args, "agent").unwrap_or_default(),
        None,
        false,
    ) {
        return Err(refusal);
    }
    if str_arg(args, "stage").is_some() {
        return Err(format!(
            "agent-only env {env} runs its provider's own agent; a pipeline stage cannot be \
             applied (use workers_spawn)"
        ));
    }
    let request = thegn_core::worker_api::WorkerSpawnRequest {
        env: env.to_string(),
        worktree: str_arg(args, "worktree").unwrap_or_default().to_string(),
        prompt: str_arg(args, "prompt").unwrap_or_default().to_string(),
        issue_id: str_arg(args, "issue_id").map(str::to_string),
        ..Default::default()
    };
    request.validate()?;
    serde_json::to_value(request)
        .map(Some)
        .map_err(|e| e.to_string())
}

fn admit_exec_env(cfg: &Config, env_name: &str) -> Result<(), String> {
    thegn_core::identity::validate_path_identity_name(env_name, "execution env name", false)
        .map_err(|error| error.to_string())?;
    if !cfg.env.contains_key(env_name) {
        return Err(format!("unknown execution env `{env_name}`"));
    }
    if !cfg
        .mcp
        .serve
        .allowed_envs
        .iter()
        .any(|allowed| allowed == env_name)
    {
        return Err(format!(
            "execution env `{env_name}` is not allowed for MCP; add it to `[mcp.serve] allowed_envs`"
        ));
    }
    Ok(())
}

fn admit_create_branch(branch: &str) -> Result<(), String> {
    thegn_core::identity::validate_path_identity_name(branch, "branch name", true)
        .map_err(|error| error.to_string())?;
    thegn_core::git_operand::branch_name(branch)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// The control call for an issue write. The route reads `repo` and `account`
/// from the query string, not the body, so they are lifted out of the params
/// before `build_call` turns the rest into the JSON body. Pure.
fn issue_write_call(
    cap: &str,
    args: &serde_json::Value,
) -> Result<(&'static str, String, Option<serde_json::Value>), String> {
    let mut params = routed_params(cap, args)?;
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for key in ["repo", "account"] {
        if let Some(v) = params.remove(key) {
            let v = v
                .as_str()
                .ok_or_else(|| format!("`{key}` must be a string"))?;
            query.append_pair(key, v);
        }
    }
    let (method, mut path, body) = thegn_svc::control::routes::build_call(cap, params)?;
    let query = query.finish();
    if !query.is_empty() {
        path.push('?');
        path.push_str(&query);
    }
    Ok((method, path, body))
}

/// The state tools' clean no-daemon answer (the JSON-RPC error message).
const NO_DAEMON: &str =
    "daemon endpoint unavailable; retry through the allowed host or start `thegn daemon`";

/// Control-route params for the routed state tools (`sessions.resize`,
/// `sessions.snapshot`, `sessions.split`, `worktrees.open`) from the
/// already-validated MCP arguments. The session tools rename the MCP `session`
/// argument to the route's `{s}` path parameter. Resize (and split's optional
/// `rows`/`cols`) refuse a dimension over the daemon's shared PTY bound
/// (`MAX_PTY_ROWS` x `MAX_PTY_COLS`, which the daemon enforces too) before any
/// daemon round-trip; split also checks `dir` against `SplitDir` and turns the
/// `env` object into the body's `[name, value]` pairs. `worktrees.open` passes
/// `OpenWorktreeBody`'s `repo`/`branch` through unchanged.
/// `dispatches.set_status` fills the route's `{id}` path parameter from the MCP
/// `id` argument, which must be a positive integer; its `status`/`lead` body
/// passes through (the daemon owns the closed status set), as does
/// `dispatches.put`'s `DispatchPutReq` body. `issues.update` renames the MCP
/// `assignee` (`me`/`none`) to `IssuePatch.assignee_me` and the 0-4 `priority`
/// to its snake_case name (Linear's numbering); `issues.comment` passes
/// `{id, body}` through. Pure.
fn routed_params(
    cap: &str,
    args: &serde_json::Value,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    use thegn_svc::control::{MAX_PTY_COLS, MAX_PTY_ROWS};
    let mut params = args.as_object().cloned().unwrap_or_default();
    if matches!(
        cap,
        "sessions.resize" | "sessions.snapshot" | "sessions.split"
    ) {
        let session = params.remove("session").ok_or("missing `session`")?;
        params.insert("s".into(), session);
    }
    if matches!(cap, "sessions.resize" | "sessions.split") {
        for (key, max) in [("rows", MAX_PTY_ROWS), ("cols", MAX_PTY_COLS)] {
            let present = params.get(key);
            // Resize requires both; split's are optional (0 inherits).
            if present.is_none() && cap == "sessions.split" {
                continue;
            }
            let fits = present
                .and_then(serde_json::Value::as_u64)
                .is_some_and(|n| n <= u64::from(max));
            if !fits {
                return Err(format!("`{key}` must be an integer from 0 to {max}"));
            }
        }
    }
    if cap == "issues.update" {
        if let Some(a) = params.remove("assignee") {
            let me = match a.as_str() {
                Some("me") => true,
                Some("none") => false,
                _ => return Err("`assignee` must be `me` or `none`".into()),
            };
            params.insert("assignee_me".into(), serde_json::Value::Bool(me));
        }
        if let Some(p) = params.remove("priority") {
            let name = match p.as_i64() {
                Some(0) => "none",
                Some(1) => "urgent",
                Some(2) => "high",
                Some(3) => "medium",
                Some(4) => "low",
                _ => return Err("`priority` must be an integer from 0 to 4".into()),
            };
            params.insert("priority".into(), serde_json::json!(name));
        }
    }
    if cap == "dispatches.set_status" {
        let id = params.get("id").ok_or("missing `id`")?;
        if id.as_i64().is_none_or(|n| n <= 0) {
            return Err("`id` must be a positive integer".into());
        }
    }
    if cap == "sessions.split" {
        if let Some(dir) = params.get("dir")
            && !matches!(dir.as_str(), Some("right" | "down"))
        {
            return Err("`dir` must be `right` or `down`".into());
        }
        if let Some(env) = params.get("env") {
            let map = env.as_object().ok_or("`env` must be an object")?;
            let mut pairs = Vec::with_capacity(map.len());
            for (k, v) in map {
                let v = v
                    .as_str()
                    .ok_or_else(|| format!("env value for `{k}` must be a string"))?;
                pairs.push(serde_json::json!([k, v]));
            }
            params.insert("env".into(), serde_json::Value::Array(pairs));
        }
    }
    Ok(params)
}

enum InputPayload {
    Text { text: String, paste: bool },
    Bytes(Vec<u8>),
    Keys(Vec<String>),
}

fn input_payload(args: &serde_json::Value) -> Result<InputPayload, String> {
    let obj = args
        .as_object()
        .ok_or("state tool arguments must be an object")?;
    let has_text = obj.contains_key("text");
    let has_bytes = obj.contains_key("bytes_b64");
    let has_keys = obj.contains_key("keys");
    let sources = [has_text, has_bytes, has_keys]
        .into_iter()
        .filter(|present| *present)
        .count();
    if sources != 1 {
        return Err(
            "exactly one of `text`, `bytes_b64` or `keys` is required (not more than one)".into(),
        );
    }

    let paste = match obj.get("paste") {
        None => false,
        Some(value) => value.as_bool().ok_or("`paste` must be a boolean")?,
    };
    if has_text {
        let text = obj
            .get("text")
            .and_then(serde_json::Value::as_str)
            .ok_or("`text` must be a string")?;
        return Ok(InputPayload::Text {
            text: text.to_string(),
            paste,
        });
    }
    if paste {
        return Err("`paste` may only be used with `text`".into());
    }
    if has_bytes {
        let b64 = obj
            .get("bytes_b64")
            .and_then(serde_json::Value::as_str)
            .ok_or("`bytes_b64` must be a string")?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("bad `bytes_b64`: {e}"))?;
        return Ok(InputPayload::Bytes(bytes));
    }

    let values = obj
        .get("keys")
        .and_then(serde_json::Value::as_array)
        .ok_or("`keys` must be an array of strings")?;
    if values.len() > super::session::keys::MAX_KEYS {
        return Err(format!(
            "`keys` must contain at most {} keys",
            super::session::keys::MAX_KEYS
        ));
    }
    let mut keys = Vec::with_capacity(values.len());
    for value in values {
        keys.push(
            value
                .as_str()
                .ok_or("`keys` must be an array of strings")?
                .to_string(),
        );
    }
    Ok(InputPayload::Keys(keys))
}

/// Fetch (or perform) one state capability's payload against the pane daemon
/// (control client). `args` is the already-schema-validated `tools/call`
/// arguments object (`StateRouter::call` runs `validate_args` before this is
/// ever invoked — see `thegn_core::mcp::state`). `worktrees.list` degrades to
/// the DB cache when no daemon answers; every other tool has no offline
/// truth and errors instead — including the mutating tools, which by
/// construction need a live daemon to act on.
async fn fetch_state(
    cfg: &Config,
    cap: &str,
    args: &serde_json::Value,
    serving_worktree: &str,
    gate: &McpGate,
) -> Result<serde_json::Value, String> {
    use serde_json::json;
    // Semantic read tools answer from the state DB + git listing directly — no
    // daemon required (a repo map is a structural summary of source the caller
    // can already open). Handle them before connecting a control client.
    match cap {
        "semantic.map" => return semantic_map(cfg, args),
        "semantic.blast_radius" => return semantic_blast_radius(args),
        _ => {}
    }
    let token_addressed = super::session::env_control_addr(&|k| std::env::var(k).ok()).is_some();
    if forwards_to_daemon(cap, token_addressed) {
        let client = super::session::connect_read_only(cfg).await;
        let c = client.map_err(|_| NO_DAEMON.to_string())?;
        let params = args.as_object().cloned().unwrap_or_default();
        let (method, path, body) = thegn_svc::control::routes::build_call(cap, params)?;
        return c
            .call_raw(method, &path, body)
            .await
            .map_err(state_control_error_message);
    }
    // THE-2878: `agents.run` with an agent-only `exec_env` is a thin alias
    // for `workers.spawn`; `workers.spawn` itself names its env, which must be
    // on the owner's `[mcp.serve] allowed_envs` list like any MCP env choice.
    if cap == "agents.run"
        && let Some(body) = agents_run_worker_alias(cfg, args)?
    {
        let client = super::session::connect_read_only(cfg).await;
        let c = client.map_err(|_| NO_DAEMON.to_string())?;
        let params = body.as_object().cloned().unwrap_or_default();
        let (method, path, body) = thegn_svc::control::routes::build_call("workers.spawn", params)?;
        return c
            .call_raw(method, &path, body)
            .await
            .map_err(|e| e.to_string());
    }
    if cap == "workers.spawn" {
        admit_exec_env(cfg, str_arg(args, "env").unwrap_or_default())?;
    }
    // Admit a dispatch (token path, worktree, identity, stage, task) before
    // connecting: nothing here touches the daemon or the roster.
    let dispatch = if matches!(cap, "agent.dispatch" | "agents.run") {
        let token_addressed = super::session::env_control_addr(&|k| secret_env::var(k)).is_some();
        Some(agent_dispatch_admit(cfg, args, token_addressed)?)
    } else {
        None
    };
    let create_env = if cap == "worktrees.create" {
        if let Some(branch) = str_arg(args, "branch") {
            admit_create_branch(branch)?;
        }
        str_arg(args, "env")
            .map(|env_name| {
                admit_exec_env(cfg, env_name)?;
                Ok::<_, String>(env_name)
            })
            .transpose()?
    } else {
        None
    };
    if cap == "worktrees.open"
        && let Some(branch) = str_arg(args, "branch")
    {
        admit_create_branch(branch)?;
    }
    if matches!(cap, "sessions.open" | "sessions.fork")
        && let Some(agent) = str_arg(args, "agent")
    {
        thegn_core::identity::validate_path_identity_name(agent, "agent name", false)
            .map_err(|error| error.to_string())?;
        thegn_core::identity::validate_path_identity_name(agent.trim(), "agent name", false)
            .map_err(|error| error.to_string())?;
    }
    let client = super::session::connect_read_only(cfg).await;
    match cap {
        "fleet.list" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            c.call_raw("GET", "/v1/fleet", None)
                .await
                .map_err(|error| error.to_string())
        }
        "worktrees.list" => match client {
            Ok(c) => {
                let wts = c.worktrees().await.map_err(|e| e.to_string())?;
                Ok(json!({ "source": "daemon", "worktrees": wts }))
            }
            // No daemon: the DB is the registration cache the sidebar
            // resurrects from — good enough for a listing, and labeled so.
            Err(_) => db_worktrees()
                .map(|wts| json!({ "source": "db-cache", "worktrees": wts }))
                .map_err(|db_err| format!("{NO_DAEMON}; DB cache also failed: {db_err}")),
        },
        "worktrees.sandbox_profile" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let worktree = str_arg(args, "worktree").ok_or("missing `worktree`")?;
            let reply = c
                .worktree_sandbox_profile(worktree)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(reply).map_err(|e| e.to_string())
        }
        "folders.assign" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let request = thegn_svc::control::FolderAssignReq {
                worktree: str_arg(args, "worktree")
                    .ok_or("missing `worktree`")?
                    .to_string(),
                folder: str_arg(args, "folder").map(str::to_string),
                clear: match args.get("clear") {
                    None | Some(serde_json::Value::Null) => false,
                    Some(serde_json::Value::Bool(b)) => *b,
                    Some(_) => return Err("`clear` must be a boolean".into()),
                },
            };
            c.folder_assign(&request).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "sessions.list" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let sessions = c.sessions().await.map_err(|e| e.to_string())?;
            Ok(json!({ "sessions": sessions_for_worktree(sessions, serving_worktree) }))
        }
        "sessions.search" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let query = str_arg(args, "query").ok_or("missing `query`")?;
            let scope = "worktree";
            let worktree = (scope == "worktree").then_some(serving_worktree);
            let regex = args
                .get("regex")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let reply = c
                .search_sessions(query, scope, worktree, regex)
                .await
                .map_err(|error| error.to_string())?;
            serde_json::to_value(reply).map_err(|error| error.to_string())
        }
        "preview.fetch" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let request = thegn_svc::control::PreviewFetchRequest {
                url: str_arg(args, "url").ok_or("missing `url`")?.to_string(),
                worktree: str_arg(args, "worktree").map(str::to_string),
                include_console: args
                    .get("include_console")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            };
            let reply = c.preview_fetch(&request).await.map_err(|e| e.to_string())?;
            serde_json::to_value(reply).map_err(|e| e.to_string())
        }
        "git.status" | "merge.list" | "env.status" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let worktree = str_arg(args, "worktree")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from(serving_worktree));
            let mut params = serde_json::Map::new();
            params.insert(
                "worktree".into(),
                json!(worktree.to_string_lossy().to_string()),
            );
            let (method, path, body) = thegn_svc::control::routes::build_call(cap, params)
                .map_err(|error| {
                    if cap == "issues.list" {
                        format!("\0jsonrpc:-32602:{error}")
                    } else {
                        error
                    }
                })?;
            c.call_raw(method, &path, body)
                .await
                .map_err(|e| e.to_string())
        }
        // Additive writes routed generically through the control catalog.
        // `merge.add` resolves an omitted `worktree` like `merge.list`; the
        // `notify.push` arguments are exactly the validated `PushedNote`
        // caller fields (automation ancestry is never MCP-supplied).
        "merge.add" | "notify.push" => {
            let c = client.map_err(|error| {
                if cap == "notify.push" {
                    notification_control_error_message(error)
                } else {
                    NO_DAEMON.to_string()
                }
            })?;
            let mut params = args.as_object().cloned().unwrap_or_default();
            if cap == "merge.add" && !params.contains_key("worktree") {
                params.insert("worktree".into(), json!(serving_worktree));
            }
            let (method, path, body) = thegn_svc::control::routes::build_call(cap, params)
                .map_err(|error| {
                    if cap == "issues.list" {
                        format!("\0jsonrpc:-32602:{error}")
                    } else {
                        error
                    }
                })?;
            c.call_raw(method, &path, body)
                .await
                .map_err(state_control_error_message)
        }
        "pr.status" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let rows = c.pr_status().await.map_err(|e| e.to_string())?;
            Ok(json!({ "prs": rows }))
        }
        "leases.list" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            c.leases().await.map_err(|e| e.to_string())
        }
        "me" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            c.me().await.map_err(|e| e.to_string())
        }
        "ci.runs" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let worktree = str_arg(args, "worktree")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| super::resolve_worktree(None));
            let limit = args
                .get("limit")
                .and_then(serde_json::Value::as_u64)
                .map(|v| v as usize);
            let reply = c
                .ci_runs(&worktree.to_string_lossy(), limit)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(reply).map_err(|e| e.to_string())
        }
        "ci.logs" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let worktree = str_arg(args, "worktree")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| super::resolve_worktree(None));
            let run = str_arg(args, "run").ok_or("missing `run`")?;
            let job = str_arg(args, "job").ok_or("missing `job`")?;
            let tail_lines = args
                .get("tail_lines")
                .and_then(serde_json::Value::as_u64)
                .map(|v| v as usize);
            let reply = c
                .ci_logs(&worktree.to_string_lossy(), run, job, tail_lines)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(reply).map_err(|e| e.to_string())
        }
        "issues.list" | "issues.get" | "dispatches.list" | "calendar.events"
        | "calendar.clocks"
        // Lead tool surface (THE-2172): every route is POST, so the params
        // become the JSON body unchanged.
        | "overview.get"
        // b163: producer and inbox state (no args).
        | "producers.status"
        | "notifications.list"
        | "notifications.ack"
        | "automations.put"
        | "automations.rm"
        | "automations.enable"
        | "automations.runs"
        | "approvals.list"
        | "approvals.request"
        | "merge.drain"
        // THE-2197: the Lead's kill switch (no args; resume is never MCP).
        | "automations.pause"
        // THE-2878: agent-only cloud workers (`workers.approve` is never MCP).
        | "workers.spawn"
        | "workers.list"
        | "workers.status"
        | "workers.transcript"
        | "workers.send"
        | "workers.interrupt"
        | "workers.collect"
        | "workers.cancel" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let mut params = args
                .as_object()
                .cloned()
                .ok_or("state tool arguments must be an object")?;
            if matches!(cap, "workers.status" | "workers.transcript") {
                let id = params
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .ok_or("missing `id`")?;
                let (method, path, body) = thegn_svc::control::routes::build_call(
                    "workers.status",
                    serde_json::Map::from_iter([("id".to_string(), json!(id))]),
                )?;
                let status = c
                    .call_raw(method, &path, body)
                    .await
                    .map_err(|error| error.to_string())?;
                if !worker_view_matches_worktree(&status["worker"], serving_worktree) {
                    return Err(format!("tool `{cap}` is scoped to the server's worktree"));
                }
            }
            if cap == "notifications.list" && !params.contains_key("worktree") {
                params.insert("worktree".into(), json!(serving_worktree));
            }
            let (method, path, body) = thegn_svc::control::routes::build_call(cap, params)?;
            let mut result = c
                .call_raw(method, &path, body)
                .await
                .map_err(state_control_error_message)?;
            if cap == "workers.list"
                && let Some(workers) = result["workers"].as_array_mut()
            {
                workers.retain(|worker| worker_view_matches_worktree(worker, serving_worktree));
            }
            Ok(result)
        }
        // A pure filesystem read of the harness session stores — answered
        // locally, no daemon required (like the worktrees.list DB fallback).
        "agent.sessions" => {
            let known = known_agent_worktrees()?;
            let filter = thegn_svc::sessions::SessionFilter {
                worktree: Some(serving_worktree),
                harness: str_arg(args, "harness"),
            };
            let recs = thegn_svc::sessions::discover(cfg, &filter, &known);
            Ok(json!({ "sessions": recs }))
        }
        "sessions.wait" => {
            let c = client.map_err(|_| format!("\0jsonrpc:-32003:{NO_DAEMON}"))?;
            let session = str_arg(args, "session").ok_or("missing `session`")?;
            let sessions = c.sessions().await.map_err(state_control_error_message)?;
            if !sessions_for_worktree(sessions, serving_worktree)
                .iter()
                .any(|info| info.id == session)
            {
                return Err("\0jsonrpc:-32004:session is not in the serving worktree".into());
            }
            let condition_str = str_arg(args, "condition").ok_or("missing `condition`")?;
            let timeout_ms = args.get("timeout_ms").and_then(serde_json::Value::as_i64);
            if let Some(w) = super::session::keys::parse_screen_wait(condition_str)
                .map_err(|e| e.to_string())?
            {
                return super::session::keys::wait_screen(&c, session, &w, timeout_ms)
                    .await
                    .map_err(|e| e.to_string());
            }
            let condition =
                super::session::parse_wait_condition(condition_str).map_err(|e| e.to_string())?;
            c.wait(session, condition, timeout_ms)
                .await
                .map_err(|e| e.to_string())
        }
        "sessions.open" => {
            let spec = open_spec_from_args(args)?;
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let info = c.open(&spec).await.map_err(|e| e.to_string())?;
            serde_json::to_value(&info).map_err(|e| e.to_string())
        }
        "agent.dispatch" | "agents.run" => {
            let (agent, _, _, prompt, stage, exec_env, (issue_id, worktree)) =
                dispatch.ok_or("agent launch was not admitted")?;
            let worktree = worktree.as_str();
            let issue_id = issue_id.as_str();
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let pinned_exec_env = if cap == "agents.run" {
                let (cfg_for_pin, wt_for_pin, explicit_env) =
                    (cfg.clone(), worktree.to_string(), exec_env.map(str::to_string));
                tokio::task::spawn_blocking(move || {
                    use thegn_core::store::WorkspaceStore;
                    let db = thegn_core::db::Db::open()?;
                    let repo_root = db
                        .repo_root_for(&wt_for_pin)?
                        .filter(|root| !root.is_empty())
                        .map(std::path::PathBuf::from)
                        .or_else(|| {
                            thegn_core::repo::main_worktree(std::path::Path::new(&wt_for_pin))
                        })
                        .unwrap_or_else(|| std::path::PathBuf::from(&wt_for_pin));
                    crate::cmd::agent_spawn::pin_env_for_run(
                        &cfg_for_pin,
                        &db,
                        &wt_for_pin,
                        &repo_root,
                        explicit_env.as_deref(),
                    )
                })
                .await
                .map_err(|error| format!("could not pin agent run environment: {error}"))?
                .map_err(|error| error.to_string())?
            } else {
                None
            };
            if cap != "agents.run" && let Some(env_name) = exec_env {
                let path = worktree.to_string();
                let env = env_name.to_string();
                tokio::task::spawn_blocking(move || {
                    use thegn_core::store::WorkspaceStore;
                    thegn_core::db::Db::open()?.set_worktree_env(&path, &env)
                })
                .await
                .map_err(|error| format!("could not pin execution env: {error}"))?
                .map_err(|error| format!("could not pin execution env: {error}"))?;
            }
            let started = std::time::Instant::now();
            let (info, dispatch_id) = super::session::open_plain(
                cfg,
                &c,
                super::session::PlainOpen {
                    agent: Some(agent.to_string()),
                    backend: None,
                    resume: None,
                    stage: stage.map(str::to_string),
                    worktree: Some(worktree.to_string()),
                    prompt: prompt.to_string(),
                    headless: true,
                    // Unlike `agent run --track`: no worktree agent binding,
                    // headless provisioning or CLI preflight.
                    bind: false,
                    adopt: false,
                    track: Some(issue_id),
                    supersede: false,
                    permissions: Vec::new(),
                    widen_permissions: false,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
            let elapsed_ms = started.elapsed().as_millis();
            Ok(json!({
                "status": "running",
                "session_id": info.id,
                "dispatch_id": dispatch_id,
                "final_message": null,
                "duration_ms": thegn_core::time_policy::saturating_i64(elapsed_ms),
                "exit_status": null,
                "exec_env": pinned_exec_env.or_else(|| exec_env.map(str::to_string)),
            }))
        }
        "worktrees.create" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let request = thegn_svc::control::WorktreeCreateReq {
                repo: str_arg(args, "repo").map(str::to_string),
                issue: str_arg(args, "issue").map(str::to_string),
                branch: str_arg(args, "branch").map(str::to_string),
                env_name: create_env.map(str::to_string),
                base: None,
                template: None,
            };
            let info = c.worktree_create(&request).await.map_err(|e| e.to_string())?;
            serde_json::to_value(&info).map_err(|e| e.to_string())
        }
        "sessions.fork" => {
            let spec = thegn_svc::control::ForkSpec {
                session: str_arg(args, "session")
                    .ok_or("missing session")?
                    .to_string(),
                harness: str_arg(args, "harness").map(str::to_string),
                agent: str_arg(args, "agent").map(str::to_string),
                cwd: str_arg(args, "cwd").map(str::to_string),
                worktree: str_arg(args, "worktree").map(str::to_string),
                scrollback: args
                    .get("scrollback")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                tab: args
                    .get("tab")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                adopt: args
                    .get("adopt")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            };
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let info = c.fork(&spec).await.map_err(|e| e.to_string())?;
            serde_json::to_value(&info).map_err(|e| e.to_string())
        }
        "editor.open" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let request = thegn_svc::control::EditorOpenRequest {
                worktree: str_arg(args, "worktree")
                    .ok_or("missing `worktree`")?
                    .to_string(),
                path: str_arg(args, "path").map(str::to_string),
                line: optional_usize_arg(args, "line")?,
                col: optional_usize_arg(args, "col")?,
            };
            // Apply semantic target policy at the MCP boundary as well as at
            // the HTTP server: malformed paths never make a daemon round-trip.
            request.target().map_err(|e| e.to_string())?;
            c.open_editor(&request).await.map_err(|e| e.to_string())?;
            Ok(json!({ "queued": true }))
        }
        "sessions.input" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let session = str_arg(args, "session").ok_or("missing `session`")?;
            let enter = args
                .get("enter")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let payload = input_payload(args)?;
            let (bytes, key_count) = match payload {
                InputPayload::Text { text, paste } => {
                    let bytes = if paste {
                        let (_, rows, cols, ansi) = c
                            .snapshot(session)
                            .await
                            .map_err(|e| e.to_string())?;
                        let modes = super::session::keys::screen_modes(rows, cols, &ansi);
                        super::session::keys::paste_bytes(&text, modes.bracketed_paste)
                            .map_err(|e| e.to_string())?
                    } else {
                        text.into_bytes()
                    };
                    (bytes, None)
                }
                InputPayload::Bytes(bytes) => (bytes, None),
                InputPayload::Keys(keys) => {
                    let (_, rows, cols, ansi) = c
                        .snapshot(session)
                        .await
                        .map_err(|e| e.to_string())?;
                    let modes = super::session::keys::screen_modes(rows, cols, &ansi);
                    let parsed = keys
                        .iter()
                        .map(|key| super::session::keys::parse_key(key).map_err(|e| e.to_string()))
                        .collect::<Result<Vec<_>, _>>()?;
                    let n = parsed.len();
                    let bytes = super::session::keys::encode_keys(&parsed, modes.app_cursor)
                        .map_err(|e| e.to_string())?;
                    (bytes, Some(n))
                }
            };
            let n = bytes.len();
            c.send_input(session, &bytes, enter)
                .await
                .map_err(|e| e.to_string())?;
            let mut answer = json!({ "sent_bytes": n, "session": session, "enter": enter });
            if let Some(key_count) = key_count {
                answer["keys"] = json!(key_count);
            }
            Ok(answer)
        }
        "sessions.kill" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let session = str_arg(args, "session").ok_or("missing `session`")?;
            c.kill(session).await.map_err(|e| e.to_string())?;
            Ok(json!({ "killed": session }))
        }
        // Writes routed generically through the control catalog, preserving
        // each verb's catalog scope and the HTTP authorization check. Git
        // staging and commits require `git`; the remaining writes require
        // `write` and need no MCP-specific interlock.
        // The dispatch-roster writes need `write`, as `POST /v1/dispatches`
        // and `POST /v1/dispatches/{id}/status` do; no extra interlock.
        "git.stage"
        | "git.commit"
        | "sessions.resize"
        | "sessions.split"
        | "worktrees.open"
        | "dispatches.put"
        | "dispatches.set_status" => {
            let params = routed_params(cap, args)?;
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let (method, path, body) = thegn_svc::control::routes::build_call(cap, params)?;
            c.call_raw(method, &path, body)
                .await
                .map_err(|e| e.to_string())
        }
        "sessions.snapshot" => {
            let c = client.map_err(|_| format!("\0jsonrpc:-32003:{NO_DAEMON}"))?;
            let session = str_arg(args, "session").ok_or("missing `session`")?;
            if session.is_empty()
                || session == "."
                || session == ".."
                || session.contains(['/', '?', '#', '%'])
            {
                return Err("invalid `session` id".into());
            }
            let sessions = c.sessions().await.map_err(state_control_error_message)?;
            if !sessions_for_worktree(sessions, serving_worktree)
                .iter()
                .any(|info| info.id == session)
            {
                return Err("\0jsonrpc:-32004:session is not in the serving worktree".into());
            }
            let (seq, rows, cols, ansi) = c
                .snapshot(session)
                .await
                .map_err(state_control_error_message)?;
            let modes = super::session::keys::screen_modes(rows, cols, &ansi);
            let text = super::session::snapshot_text(rows, cols, &ansi);
            let (text, ansi) = redact_snapshot_credentials(text, ansi);
            Ok(json!({
                "session": session,
                "seq": seq,
                "rows": rows,
                "cols": cols,
                "ansi_b64": base64::engine::general_purpose::STANDARD.encode(&ansi),
                "text": text,
                "cursor": { "row": modes.cursor_row, "col": modes.cursor_col },
                "alt_screen": modes.alt_screen,
                "app_cursor": modes.app_cursor,
                "bracketed_paste": modes.bracketed_paste,
            }))
        }
        // Tracker writes: `write`, as `POST /v1/issues/{id}` and its comment
        // route require. `account`/`repo` travel in the query string.
        "issues.create" | "issues.update" | "issues.comment" => {
            let (method, path, body) = issue_write_call(cap, args)?;
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            c.call_raw(method, &path, body)
                .await
                .map_err(|e| e.to_string())
        }
        // THE-3965: greeting, view snapshot and native action registry go
        // through the shared capability → route spine; the daemon applies the
        // same per-verb scope and topic checks as for any HTTP caller.
        "hello" | "views.get" | "actions.list" | "actions.invoke" => {
            // The daemon sees this process as local admin, so the grant, the
            // topic and the action's mapped capability are enforced here, on
            // the scopes this server was started with (`gate`).
            let refusal = match cap {
                "views.get" => {
                    views_get_refusal(str_arg(args, "topic").unwrap_or(""), serving_worktree)
                }
                "actions.invoke" => mcp_action_refusal(str_arg(args, "id").unwrap_or(""), gate),
                _ => None,
            };
            if let Some(why) = refusal {
                return Err(why);
            }
            let params = args.as_object().cloned().unwrap_or_default();
            let c = client.map_err(|_| format!("\0jsonrpc:-32003:{NO_DAEMON}"))?;
            if cap == "actions.invoke" {
                let sessions = c.sessions().await.map_err(state_control_error_message)?;
                let in_worktree = sessions_for_worktree(sessions, serving_worktree);
                if let Some(why) = action_target_refusal(args, serving_worktree, &in_worktree) {
                    return Err(why);
                }
            }
            let (method, path, body) = thegn_svc::control::routes::build_call(cap, params)
                .map_err(|why| format!("\0jsonrpc:-32602:{why}"))?;
            let reply = c
                .call_raw(method, &path, body)
                .await
                .map_err(state_control_error_message)?;
            Ok(match cap {
                "hello" => thegn_core::action_authz::clamp_hello_scopes(reply, gate.scopes),
                "views.get" => retain_serving_sessions(reply, serving_worktree),
                _ => reply,
            })
        }
        "automations.list" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let rules = c.automations_list().await.map_err(|e| e.to_string())?;
            Ok(json!({ "rules": rules }))
        }
        "automations.test" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let request = thegn_svc::control::AutomationTestRequest {
                rule: str_arg(args, "rule").ok_or("missing `rule`")?.to_string(),
                event: args.get("event").cloned().ok_or("missing `event`")?,
                at: args.get("at").and_then(serde_json::Value::as_i64),
            };
            serde_json::to_value(
                c.automations_test(&request)
                    .await
                    .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())
        }
        "tools.run" => {
            let c = client.map_err(|_| NO_DAEMON.to_string())?;
            let request = thegn_svc::control::ToolRunRequest {
                name: str_arg(args, "name").ok_or("missing `name`")?.to_string(),
                worktree: str_arg(args, "worktree").map(str::to_string),
                automation_origin: None,
            };
            serde_json::to_value(c.tools_run(&request).await.map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())
        }
        other => Err(format!("unknown state capability `{other}`")),
    }
}

/// What this MCP server was started with: the effective scopes and the final
/// allowed tool set (scope, `--allow-session-input`, terminal-search and
/// orchestration interlocks already applied). Native actions are authorised
/// against it, because the daemon only sees this process as local admin.
struct McpGate {
    scopes: thegn_core::control::ScopeSet,
    allowed: Vec<&'static str>,
}

/// A refusal carrying the typed JSON-RPC code the router relays.
fn mcp_refusal(code: i32, why: impl std::fmt::Display) -> String {
    format!("\0jsonrpc:{code}:{why}")
}

/// Refuse a `views_get` topic that is user-level, unknown, or outside the
/// serving worktree: sessions are filtered afterwards, a panel must be the
/// serving worktree's own, and the topics that list other worktrees' state
/// are not served over MCP.
fn views_get_refusal(topic: &str, serving_worktree: &str) -> Option<String> {
    use thegn_core::view::TopicId;
    if let Some(why) = thegn_core::action_authz::agent_topic_refusal(topic) {
        return Some(mcp_refusal(-32001, format!("view topic `{topic}`: {why}")));
    }
    let serving = TopicId::Panel(serving_worktree.to_owned()).canonical();
    match TopicId::parse(topic) {
        TopicId::Sessions | TopicId::Worktrees | TopicId::Status => None,
        parsed @ TopicId::Panel(_) if parsed == serving => None,
        _ => Some(mcp_refusal(
            -32004,
            format!("view topic `{topic}` is outside the serving worktree"),
        )),
    }
}

/// Keep only the serving worktree's rows in a `sessions` view reply.
fn retain_serving_sessions(
    mut reply: serde_json::Value,
    serving_worktree: &str,
) -> serde_json::Value {
    if reply.get("topic").and_then(serde_json::Value::as_str) == Some("sessions")
        && let Some(rows) = reply
            .pointer_mut("/body/sessions")
            .and_then(serde_json::Value::as_array_mut)
    {
        rows.retain(|row| row["worktree"].as_str() == Some(serving_worktree));
    }
    reply
}

/// Refuse `actions_invoke` when the mapped capability is not one this server
/// exposes (scope, opt-in or no tool) or the caller lacks a scope it needs.
fn mcp_action_refusal(id: &str, gate: &McpGate) -> Option<String> {
    thegn_core::action_authz::agent_invoke_refusal(id, gate.scopes, |cap| {
        (!gate.allowed.contains(&cap.id.as_str()))
            .then(|| "no MCP tool exposes it under this server's scopes and opt-ins".to_owned())
    })
    .map(|why| mcp_refusal(-32001, why))
}

/// An action's explicit `worktree` / `session` target must be the serving
/// worktree's own, as every other MCP tool requires.
fn action_target_refusal(
    args: &serde_json::Value,
    serving_worktree: &str,
    sessions_in_worktree: &[thegn_svc::control::SessionInfo],
) -> Option<String> {
    if str_arg(args, "worktree").is_some_and(|worktree| worktree != serving_worktree) {
        return Some(mcp_refusal(-32004, "worktree is not the serving worktree"));
    }
    let session = str_arg(args, "session")?;
    (!sessions_in_worktree.iter().any(|info| info.id == session))
        .then(|| mcp_refusal(-32004, "session is not in the serving worktree"))
}

fn worker_view_matches_worktree(worker: &serde_json::Value, serving_worktree: &str) -> bool {
    worker["worktree"].as_str() == Some(serving_worktree)
}

fn sessions_for_worktree(
    sessions: Vec<thegn_svc::control::SessionInfo>,
    worktree: &str,
) -> Vec<thegn_svc::control::SessionInfo> {
    sessions
        .into_iter()
        .filter(|session| session.worktree.as_deref() == Some(worktree))
        .collect()
}

fn state_fetch_jsonrpc_error(message: String) -> (i32, String) {
    if let Some(encoded) = message.strip_prefix("\0jsonrpc:")
        && let Some((code, message)) = encoded.split_once(':')
        && let Ok(code) = code.parse::<i32>()
    {
        return (code, message.to_string());
    }
    (-32000, message)
}

fn state_control_error_message(error: anyhow::Error) -> String {
    let request_code = error
        .downcast_ref::<thegn_svc::control::client::ControlRequestError>()
        .and_then(|request| match request.code() {
            Some(thegn_svc::control::ControlErrorCode::NotFound) => Some(-32004),
            Some(thegn_svc::control::ControlErrorCode::Unavailable) => Some(-32003),
            Some(thegn_svc::control::ControlErrorCode::BadRequest) => Some(-32602),
            _ => None,
        });
    let is_transport_unavailable = error
        .downcast_ref::<thegn_svc::control::client::ControlBoundError>()
        .is_some_and(|bound| {
            matches!(
                bound,
                thegn_svc::control::client::ControlBoundError::ConnectTimeout
                    | thegn_svc::control::client::ControlBoundError::RequestTimeout
            )
        })
        || error
            .downcast_ref::<thegn_svc::control::client::ControlTransportError>()
            .is_some();
    if is_transport_unavailable {
        return format!("\0jsonrpc:-32003:{NO_DAEMON}");
    }
    let code = request_code.unwrap_or(-32000);
    format!("\0jsonrpc:{code}:{error}")
}

fn notification_control_error_message(error: anyhow::Error) -> String {
    let request_code = error
        .downcast_ref::<thegn_svc::control::client::ControlRequestError>()
        .and_then(|request| match request.code() {
            Some(thegn_svc::control::ControlErrorCode::Unavailable) => Some(-32003),
            Some(thegn_svc::control::ControlErrorCode::BadRequest) => Some(-32602),
            _ => None,
        });
    let endpoint_failure = error
        .to_string()
        .starts_with("THEGN_CONTROL_ADDR is set but the daemon")
        || error
            .to_string()
            .starts_with("no thegn pane daemon is running")
        || error
            .downcast_ref::<thegn_svc::control::client::ControlTransportError>()
            .is_some()
        || error
            .downcast_ref::<thegn_svc::control::client::ControlBoundError>()
            .is_some_and(|bound| {
                matches!(
                    bound,
                    thegn_svc::control::client::ControlBoundError::ConnectTimeout
                        | thegn_svc::control::client::ControlBoundError::RequestTimeout
                )
            })
        || error.chain().any(|cause| {
            cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
                matches!(
                    io.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::TimedOut
                )
            })
        });
    if endpoint_failure {
        let message = if std::env::var_os("THEGN_SANDBOX").is_some() {
            "The sandbox cannot reach the daemon notification endpoint; retry through the allowed host path or start `thegn daemon`"
        } else {
            "The daemon notification endpoint is unavailable; check daemon health and retry, or start `thegn daemon`"
        };
        return format!("\0jsonrpc:-32003:{message}");
    }
    let code = request_code.unwrap_or(-32000);
    format!("\0jsonrpc:{code}:{error}")
}

fn state_error_message(error: anyhow::Error) -> String {
    let error = crate::classify_read_only_state_error(error);
    if let Some(message) = crate::sandbox_state_error_message(&error) {
        message
    } else {
        error.to_string()
    }
}

fn redact_snapshot_credentials(text: String, ansi: Vec<u8>) -> (String, Vec<u8>) {
    let scrub = |input: &str| {
        input
            .split_inclusive(|ch: char| ch.is_whitespace())
            .map(|part| {
                let Some((key, _)) = part.split_once('=') else {
                    return part.to_string();
                };
                let key = key.trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_');
                if !thegn_core::redact::is_sensitive(key) {
                    return part.to_string();
                }
                let prefix_len = part.find('=').unwrap_or(0) + 1;
                let suffix_len = part.len() - part.trim_end().len();
                let suffix = &part[part.len() - suffix_len..];
                format!(
                    "{}{}{}",
                    &part[..prefix_len],
                    thegn_core::redact::PLACEHOLDER,
                    suffix
                )
            })
            .collect::<String>()
    };
    let text = scrub(&text);
    let mut redacted_ansi = Vec::with_capacity(ansi.len());
    let mut start = 0;
    while start < ansi.len() {
        let mut end = start;
        while end < ansi.len()
            && !ansi[end].is_ascii_whitespace()
            && cursor_position_end(&ansi, end).is_none()
        {
            end += 1;
        }
        if end == start
            && let Some(cursor_end) = cursor_position_end(&ansi, start)
        {
            redacted_ansi.extend_from_slice(&ansi[start..cursor_end]);
            start = cursor_end;
            continue;
        }
        let chunk = &ansi[start..end];
        if let Some(equal) = chunk.iter().position(|byte| *byte == b'=') {
            let mut key = Vec::new();
            let mut index = 0;
            while index < equal {
                if ansi[start + index] == 0x1b && ansi.get(start + index + 1) == Some(&b'[') {
                    index += 2;
                    while index < equal && !(b'@'..=b'~').contains(&ansi[start + index]) {
                        index += 1;
                    }
                    if index < equal {
                        index += 1;
                    }
                } else {
                    key.push(ansi[start + index]);
                    index += 1;
                }
            }
            // Trim the key exactly as the text scrub does (both ends only), so
            // `x-auth-token=` or `db.password=` is judged on the same key in
            // `ansi_b64` as in `text`.
            let keep = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
            let first = key.iter().position(keep).unwrap_or(key.len());
            let last = key.iter().rposition(keep).map_or(first, |i| i + 1);
            let key = &key[first..last];
            let sensitive = std::str::from_utf8(key)
                .ok()
                .is_some_and(thegn_core::redact::is_sensitive);
            if sensitive {
                redacted_ansi.extend_from_slice(&chunk[..=equal]);
                redacted_ansi.extend_from_slice(thegn_core::redact::PLACEHOLDER.as_bytes());
            } else {
                redacted_ansi.extend_from_slice(chunk);
            }
        } else {
            redacted_ansi.extend_from_slice(chunk);
        }
        if end < ansi.len() && cursor_position_end(&ansi, end).is_none() {
            redacted_ansi.push(ansi[end]);
            start = end + 1;
        } else {
            start = end;
        }
    }
    let ansi = redacted_ansi;
    (text, ansi)
}

/// End of a daemon repaint cursor-position escape (`ESC[row;colH`). The
/// sequence separates rows even when the painted row has no trailing blanks.
fn cursor_position_end(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start..start + 2)? != b"\x1b[" {
        return None;
    }
    let mut index = start + 2;
    let mut digits = 0;
    let mut separator = false;
    while let Some(byte) = bytes.get(index) {
        match byte {
            b'0'..=b'9' => digits += 1,
            b';' if !separator && digits > 0 => {
                separator = true;
                digits = 0;
            }
            b'H' if separator && digits > 0 => return Some(index + 1),
            _ => return None,
        }
        index += 1;
    }
    None
}

/// A tool call's string argument by name (the JSON-RPC `arguments` object,
/// already validated against the tool's schema — this just extracts).
fn str_arg<'a>(args: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(serde_json::Value::as_str)
}

fn optional_usize_arg(args: &serde_json::Value, key: &str) -> Result<Option<usize>, String> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    let n = value
        .as_u64()
        .ok_or_else(|| format!("`{key}` must be a non-negative integer"))?;
    usize::try_from(n)
        .map(Some)
        .map_err(|_| format!("`{key}` is too large"))
}

/// The worktree a semantic tool targets: the `worktree` argument, else the
/// server's own worktree resolution (env / cwd git toplevel).
fn semantic_root(args: &serde_json::Value) -> std::path::PathBuf {
    match str_arg(args, "worktree") {
        Some(w) => std::path::PathBuf::from(w),
        None => super::resolve_worktree(None),
    }
}

/// `semantic.map`: the ranked, budgeted repo map for a worktree, read from the
/// entity index (built inline and capped on first use). Never fabricates — a
/// worktree with no indexable files says so via `has_indexable_files: false`.
fn semantic_map(cfg: &Config, args: &serde_json::Value) -> Result<serde_json::Value, String> {
    use serde_json::json;
    let root = semantic_root(args);
    let budget = args
        .get("budget")
        .and_then(serde_json::Value::as_u64)
        .map(|b| (b as usize).max(1))
        .unwrap_or_else(|| cfg.semantic.budget());
    let cap = cfg.semantic.file_cap();
    let db = thegn_core::db::Db::open_read_only_current().map_err(state_error_message)?;
    let load =
        crate::repo_index::load_repo_map_read_only(&root, cap, db.as_ref(), str_arg(args, "file"))
            .map_err(|e| e.to_string())?;
    let rows = load.map.rows(budget);
    Ok(json!({
        "worktree": root.to_string_lossy(),
        "has_indexable_files": load.has_ts_files,
        "available": load.unavailable.is_none(),
        "message": load.unavailable.as_ref().map(ToString::to_string),
        "partial": load.map.partial(),
        "total": load.map.total(),
        "shown": rows.len(),
        "rows": rows,
    }))
}

/// `semantic.blast_radius`: the changed entities + callers + untested set + risk
/// band for a worktree's pending changes, from the persisted graph. Returns a
/// clear "graph unavailable" result (never an error or fabricated emptiness)
/// when no graph contributes.
fn semantic_blast_radius(args: &serde_json::Value) -> Result<serde_json::Value, String> {
    use serde_json::json;
    let root = semantic_root(args);
    let db = thegn_core::db::Db::open_read_only_current().map_err(state_error_message)?;
    match db
        .as_ref()
        .and_then(|db| crate::blast_radius::blast_report_for_worktree(&root, db))
    {
        Some(report) => {
            let mut v = serde_json::to_value(&report).map_err(|e| e.to_string())?;
            if let Some(obj) = v.as_object_mut() {
                obj.insert("worktree".into(), json!(root.to_string_lossy()));
                obj.insert("available".into(), json!(true));
            }
            Ok(v)
        }
        None => Ok(json!({
            "worktree": root.to_string_lossy(),
            "available": false,
            "message": "graph unavailable — no changes with resolvable callers \
                        (LSP off, graph not yet built, or the change has no dependents)",
        })),
    }
}

/// Parse `sessions_open`'s tool arguments into the control API's `OpenSpec`.
/// `adopt`/`already_capped` are deliberately not exposed as tool arguments —
/// see design.md §2: `adopt` asks a *running compositor* to graft the
/// session into a real pane (a local-UI concern no MCP caller should
/// request), and `already_capped` exists only for the compositor's own
/// already-sandboxed spawn path, so an MCP-originated open must always get
/// the resource cap applied for it.
fn open_spec_from_args(args: &serde_json::Value) -> Result<thegn_svc::control::OpenSpec, String> {
    use thegn_svc::control::{AgentLaunch, OpenSpec};

    let argv: Vec<String> = args
        .get("argv")
        .and_then(serde_json::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let env = match args.get("env") {
        Some(serde_json::Value::Object(map)) => {
            let mut out = Vec::with_capacity(map.len());
            for (k, v) in map {
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("env value for `{k}` must be a string"))?;
                out.push((k.clone(), s.to_string()));
            }
            out
        }
        _ => Vec::new(),
    };

    // Bound the geometry before narrowing to u16: a bare `as u16` wrapped
    // 65560 to 24 (and 65536 to 0), slipping past the daemon's size check.
    let dim = |key: &str, default: u16, max: u16| -> Result<u16, String> {
        match args.get(key) {
            None => Ok(default),
            Some(v) => v
                .as_u64()
                .filter(|n| *n <= u64::from(max))
                .and_then(|n| u16::try_from(n).ok())
                .ok_or_else(|| format!("`{key}` must be an integer from 0 to {max}")),
        }
    };
    let rows = dim("rows", 24, thegn_svc::control::MAX_PTY_ROWS)?;
    let cols = dim("cols", 80, thegn_svc::control::MAX_PTY_COLS)?;

    let agent = str_arg(args, "agent").map(|agent| AgentLaunch {
        agent: agent.to_string(),
        backend: None,
        prompt: str_arg(args, "prompt").unwrap_or_default().to_string(),
        headless: args.get("headless").and_then(serde_json::Value::as_bool),
        bind_worktree: args
            .get("bind_worktree")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        resume: str_arg(args, "resume").map(str::to_string),
        // The transport-retry observer is the only continue_last caller (THE-86);
        // the MCP tool surface stays resume/cold.
        continue_last: false,
        stage: str_arg(args, "stage").map(str::to_string),
        permissions: Vec::new(),
        widen_permissions: false,
        fork: false,
        native_session_id: None,
    });

    Ok(OpenSpec {
        argv,
        cwd: str_arg(args, "cwd").map(str::to_string),
        env,
        rows,
        cols,
        worktree: str_arg(args, "worktree").map(str::to_string),
        agent,
        adopt: false,
        already_capped: false,
        automation_origin: None,
        pane_request_id: None,
        secret_env_file_path: None,
        program: None,
        parent_session: None,
        remote_composed: false,
    })
}

/// The DB-cache worktree listing (same rows the daemon serves), shaped like
/// the control API's `WorktreeInfo`.
fn db_worktrees() -> Result<Vec<serde_json::Value>, String> {
    use thegn_core::store::WorkspaceStore;
    let Some(db) = thegn_core::db::Db::open_read_only_current().map_err(state_error_message)?
    else {
        return Ok(Vec::new());
    };
    let rows = db.worktrees().map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "path": r.worktree,
                "branch": r.branch,
                "repo_root": r.repo_root,
                "location": r.location,
                "created_at": r.created_at,
            })
        })
        .collect())
}

fn known_agent_worktrees() -> Result<std::collections::HashSet<String>, String> {
    known_agent_worktrees_with(thegn_core::db::Db::open_read_only_current)
}

fn known_agent_worktrees_with(
    open: impl FnOnce() -> anyhow::Result<Option<thegn_core::db::Db>>,
) -> Result<std::collections::HashSet<String>, String> {
    use thegn_core::store::WorkspaceStore;

    let Some(db) = open().map_err(state_error_message)? else {
        return Ok(std::collections::HashSet::new());
    };
    db.worktree_paths()
        .map(|paths| paths.into_iter().collect())
        .map_err(|error| error.to_string())
}

fn list(cfg: &Config) -> Result<()> {
    if cfg.mcp_servers.is_empty() {
        outln!("no MCP servers declared ([mcp_servers.<name>])");
        return Ok(());
    }
    for (name, srv) in &cfg.mcp_servers {
        outln!("{name}: {}", launch_argv(srv).join(" "));
        if srv.source.is_some() {
            outln!("  source: {}", source_label(srv));
        }
        if srv.grants.is_empty() {
            outln!("  grants: (none — acquisition will be refused)");
        } else {
            for g in &srv.grants {
                outln!("  grant: {} {}", g.kind, g.scope);
            }
        }
        // Proxy exposure — default-deny: shown so the effective policy is visible.
        match &srv.proxy {
            Some(p) if p.is_exposed() => {
                outln!(
                    "  proxy: exposed (scope={}, tools=[{}])",
                    p.scope,
                    p.tools.join(", ")
                );
            }
            _ => {
                outln!("  proxy: not exposed (default-deny — add [mcp_servers.{name}.proxy] tools)")
            }
        }
    }
    Ok(())
}

fn source_label(srv: &thegn_core::mcp::config::McpServerConfig) -> String {
    use thegn_core::mcp::config::McpSource;
    match &srv.source {
        Some(McpSource::Npm {
            package, version, ..
        }) => format!("npm {package}@{version}"),
        Some(McpSource::Cargo {
            crate_name,
            version,
            ..
        }) => format!("cargo {crate_name}@{version}"),
        None => "(none)".to_string(),
    }
}

fn host_install_choice(
    unsafe_flag: bool,
    interactive: bool,
) -> Result<crate::managed_tool::HostInstall> {
    if unsafe_flag && !interactive {
        bail!(
            "--unsafe-host-install requires an interactive terminal; connect a terminal and rerun the install"
        );
    }
    Ok(if unsafe_flag {
        crate::managed_tool::HostInstall::AllowUnsafe
    } else {
        crate::managed_tool::HostInstall::Refuse
    })
}

fn mcp_install_tool(
    source: &thegn_core::mcp::config::McpSource,
    name: &str,
) -> Result<thegn_core::managed_tool::ManagedTool> {
    source.validate_bin_name(name).map_err(anyhow::Error::msg)?;
    Ok(source.tool_for(name))
}

fn install_mcp_source(
    cfg: &Config,
    name: &str,
    install_tool: impl FnOnce(&thegn_core::managed_tool::ManagedTool) -> Result<()>,
) -> Result<thegn_core::managed_tool::ManagedTool> {
    let Some(srv) = cfg.mcp_servers.get(name) else {
        bail!("no such MCP server `{name}` in [mcp_servers]");
    };
    let Some(source) = &srv.source else {
        bail!(
            "MCP server `{name}` has no `source` to install (put its binary on PATH, or add [mcp_servers.{name}.source])"
        );
    };
    let tool = mcp_install_tool(source, name)?;
    let grants = Grants::new(srv.grants.clone());
    let action = source.install_action();
    if !grants.allows(&action) {
        bail!(
            "refusing to install `{name}`: {}",
            grants.deny_reason(&action)
        );
    }
    install_tool(&tool)?;
    Ok(tool)
}

fn install(cfg: &Config, name: &str, unsafe_host_install: bool) -> Result<()> {
    let choice = host_install_choice(
        unsafe_host_install,
        std::io::IsTerminal::is_terminal(&std::io::stdin()),
    )?;
    let tool = install_mcp_source(cfg, name, |tool| {
        crate::managed_tool::install_with(tool, false, choice)
    })?;
    outln!("installed `{name}` → {}", tool.bin_path().display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::McpGate;
    use super::agents_run_worker_alias;
    use super::allowed_state_caps;
    use super::explain_key;
    use super::explain_key_loaded;
    use super::fetch_state;
    use super::host_install_choice;
    use super::input_payload;
    use super::install_mcp_source;
    use super::issue_write_call;

    use super::open_spec_from_args;

    use super::known_agent_worktrees_with;
    use super::mcp_action_refusal;
    use super::notification_control_error_message;
    use super::redact_snapshot_credentials;
    use super::retain_serving_sessions;
    use super::routed_params;
    use super::sessions_for_worktree;
    use super::state_error_message;
    use super::state_fetch_jsonrpc_error;
    use super::views_get_refusal;
    use super::with_terminal_search_opt_in;
    use thegn_core::config::Config;
    use thegn_core::control::ScopeSet;

    #[test]
    fn agent_sessions_known_worktrees_use_read_only_db_and_surface_errors() {
        use thegn_core::store::WorkspaceStore;

        let dir = tempfile::tempdir().expect("temporary DB directory");
        let path = dir.path().join("state.db");
        let writer = thegn_core::db::Db::open_at(&path).expect("create state DB");
        writer
            .put_worktree("tab", "/repo", "/repo/feature", "feature", None, None)
            .expect("register worktree");
        drop(writer);

        let known =
            known_agent_worktrees_with(|| thegn_core::db::Db::open_read_only_current_at(&path))
                .expect("read registered worktrees");
        assert!(known.contains("/repo/feature"));

        let missing = known_agent_worktrees_with(|| Ok(None)).expect("missing DB is empty");
        assert!(missing.is_empty());

        let error = known_agent_worktrees_with(|| Err(anyhow::anyhow!("state DB unavailable")))
            .expect_err("DB errors must reach the MCP caller");
        assert!(error.contains("state DB unavailable"));
    }

    #[test]
    fn mcp_install_selects_declared_binary_and_recognizes_current_copy() {
        let dir = tempfile::tempdir().expect("managed install directory");
        let bin = dir.path().join("node_modules/.bin/mcp-server-git");
        std::fs::create_dir_all(bin.parent().expect("bin parent")).expect("create bin dir");
        std::fs::write(&bin, "fixture").expect("write installed binary");
        std::fs::write(dir.path().join(".version"), "0.5.0\n").expect("write version marker");

        let mut cfg = Config::default();
        cfg.mcp_servers.insert(
            "git".into(),
            thegn_core::mcp::config::McpServerConfig {
                source: Some(thegn_core::mcp::config::McpSource::Npm {
                    package: "@modelcontextprotocol/server-git".into(),
                    version: "0.5.0".into(),
                    bin: Some("mcp-server-git".into()),
                }),
                grants: vec![thegn_core::grants::Grant {
                    kind: "npm:install".into(),
                    scope: "@modelcontextprotocol/*".into(),
                }],
                ..Default::default()
            },
        );

        let mut acquisitions = 0;
        let tool = install_mcp_source(&cfg, "git", |tool| {
            assert!(
                tool.bin_path()
                    .ends_with("node_modules/.bin/mcp-server-git")
            );
            assert!(tool.is_current_at(dir.path()));
            if !tool.is_current_at(dir.path()) {
                acquisitions += 1;
            }
            Ok(())
        })
        .expect("install selection succeeds");
        assert_eq!(tool.name, "git");
        assert_eq!(acquisitions, 0, "already-current binary is reused");
    }

    #[test]
    fn stdio_validates_envelopes_before_suppressing_notifications() {
        let (registry, _) = thegn_core::help::HelpRegistry::build(&[], &[]);
        let router = thegn_core::mcp::docs::DocsRouter::new(
            &registry,
            serde_json::json!({}),
            vec![],
            &crate::fff_backend::fuzzy_rank,
            |_| String::new(),
        );
        let input = concat!(
            "{}\n",
            r#"{"jsonrpc":"1.0","id":9,"method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#,
            "\n",
        );
        let mut output = Vec::new();
        super::pump_stdio(std::io::Cursor::new(input), &mut output, &router).unwrap();
        let output = String::from_utf8(output).unwrap();
        let replies: Vec<serde_json::Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        assert_eq!(replies.len(), 3, "{replies:?}");
        assert_eq!(replies[0]["error"]["code"], -32600, "{replies:?}");
        assert_eq!(replies[0]["id"], serde_json::Value::Null, "{replies:?}");
        assert_eq!(replies[1]["error"]["code"], -32600, "{replies:?}");
        assert_eq!(replies[1]["id"], 9, "{replies:?}");
        assert_eq!(replies[2]["id"], 7, "{replies:?}");
        assert_eq!(replies[2]["result"], serde_json::json!({}), "{replies:?}");
    }

    const READ_CAPS: &[&str] = &[
        // THE-2020: the provider fleet inventory read (no daemon required at
        // CLI scope, but the MCP tool routes through the daemon's HTTP route).
        "fleet.list",
        "env.status",
        "sessions.list",
        "sessions.search",
        "worktrees.list",
        "worktrees.sandbox_profile",
        "git.status",
        "merge.list",
        "leases.list",
        "me",
        "pr.status",
        "ci.runs",
        "ci.logs",
        "calendar.events",
        "calendar.clocks",
        "issues.list",
        "issues.get",
        "dispatches.list",
        "agent.sessions",
        "sessions.wait",
        "sessions.snapshot",
        "semantic.map",
        "semantic.blast_radius",
        "automations.list",
        "automations.test",
        // Lead tool surface (THE-2172).
        "overview.get",
        "notifications.list",
        "automations.runs",
        "approvals.list",
        // b163.
        "producers.status",
        // THE-2878: the cloud-worker ledger reads.
        "workers.list",
        "workers.status",
        "workers.transcript",
        // THE-3965: greeting, view snapshot and native action registry.
        "hello",
        "views.get",
        "actions.list",
    ];

    #[test]
    fn mcp_state_tool_scoped_to_worktree() {
        let current = thegn_svc::control::SessionInfo {
            worktree: Some("/repo/current".to_string()),
            ..Default::default()
        };
        let other = thegn_svc::control::SessionInfo {
            worktree: Some("/repo/other".to_string()),
            ..Default::default()
        };
        let unbound = thegn_svc::control::SessionInfo::default();
        let sessions = vec![current, other, unbound];
        let router = thegn_core::mcp::state::StateRouter::new(vec!["sessions.list"], move |_, _| {
            Ok(serde_json::json!({ "sessions": sessions_for_worktree(sessions.clone(), "/repo/current") }))
        })
        .with_worktree_scope(Some("/repo/current".to_string()));
        let reply = router
            .call("sessions_list", &serde_json::json!({}))
            .unwrap()
            .unwrap();
        let payload: serde_json::Value =
            serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
        let rows = payload["sessions"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["worktree"], "/repo/current");
        let rejected = router
            .call(
                "sessions_list",
                &serde_json::json!({"worktree":"/repo/other"}),
            )
            .expect("known tool")
            .unwrap_err();
        assert_eq!(rejected.0, -32602);
    }

    #[test]
    fn mcp_snapshot_redacts_credentials_in_text_and_ansi() {
        let original = "API_TOKEN=mcp-snapshot-secret".to_string();
        let (text, ansi) =
            redact_snapshot_credentials(original.clone(), original.as_bytes().to_vec());
        let router =
            thegn_core::mcp::state::StateRouter::new(vec!["sessions.snapshot"], move |_, _| {
                Ok(serde_json::json!({
                    "text": text,
                    "ansi_b64": base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        ansi.clone(),
                    ),
                }))
            });
        let reply = router
            .call("sessions_snapshot", &serde_json::json!({"session":"s1"}))
            .unwrap()
            .unwrap();
        let encoded = reply["content"][0]["text"].as_str().unwrap();
        assert!(!encoded.contains("mcp-snapshot-secret"));
        let payload: serde_json::Value = serde_json::from_str(encoded).unwrap();
        assert!(
            !payload["text"]
                .as_str()
                .unwrap()
                .contains("mcp-snapshot-secret")
        );
        let ansi = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            payload["ansi_b64"].as_str().unwrap(),
        )
        .unwrap();
        assert!(
            !String::from_utf8(ansi)
                .unwrap()
                .contains("mcp-snapshot-secret")
        );
    }

    #[test]
    fn mcp_snapshot_fetch_errors_keep_missing_and_unavailable_codes() {
        for (code, message) in [(-32004, "session missing"), (-32003, "daemon unavailable")] {
            assert_eq!(
                state_fetch_jsonrpc_error(format!("\0jsonrpc:{code}:{message}")),
                (code, message.to_string())
            );
        }
    }

    #[test]
    fn readonly_wal_failure_is_a_safe_jsonrpc_state_error() {
        // The sandbox-specific recovery wording is keyed on the sandbox marker.
        let _env = crate::testenv::EnvVarGuard::set(&[("THEGN_SANDBOX", "1")]);
        let error = anyhow::Error::new(thegn_core::db::ReadOnlyOpenError::WalWithoutIndex {
            path: std::path::PathBuf::from("/private/state/thegn.db"),
        });
        let message = state_error_message(error);
        let (code, rendered) = state_fetch_jsonrpc_error(message);
        assert_eq!(code, -32000);
        assert!(rendered.contains("sandbox cannot recover it"));
        assert!(rendered.contains("allowed host or daemon path"));
        assert!(!rendered.contains("/private/state"));
        let response = serde_json::json!({
            "jsonrpc": "2.0", "id": 9,
            "error": { "code": code, "message": rendered }
        });
        assert_eq!(response["jsonrpc"], "2.0");
        assert!(response["error"]["code"].is_i64());
        assert!(response["error"]["message"].is_string());
    }

    #[test]
    fn notification_transport_failure_uses_safe_jsonrpc_unavailable_mapping() {
        let _env = crate::testenv::EnvVarGuard::set(&[("THEGN_SANDBOX", "1")]);
        let message = notification_control_error_message(anyhow::Error::new(
            thegn_svc::control::client::ControlTransportError,
        ));
        let (code, rendered) = state_fetch_jsonrpc_error(message);
        assert_eq!(code, -32003);
        assert!(rendered.contains("sandbox cannot reach the daemon notification endpoint"));
        assert!(rendered.contains("allowed host"));
        assert!(rendered.contains("thegn daemon"));

        let disappeared =
            anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
                .context("connect failed for /private/control/endpoint.sock");
        let message = notification_control_error_message(disappeared);
        let (code, rendered) = state_fetch_jsonrpc_error(message);
        assert_eq!(code, -32003);
        assert!(rendered.contains("sandbox cannot reach"));
        assert!(!rendered.contains("/private/control"));

        let authorization = thegn_svc::control::client::ControlRequestError::with_code(
            403,
            "write scope required",
            Some(thegn_svc::control::ControlErrorCode::NoScope),
        );
        let message = notification_control_error_message(anyhow::Error::new(authorization));
        assert!(message.contains("write scope required"));
        assert!(!message.contains("daemon endpoint unavailable"));
    }

    /// The Lead's write-scoped MCP tools (THE-2172).
    const LEAD_WRITE_CAPS: &[&str] = &[
        "notifications.ack",
        "automations.put",
        "automations.rm",
        "automations.enable",
        "approvals.request",
        "automations.pause",
    ];

    #[test]
    fn unsafe_host_install_requires_a_terminal() {
        assert!(matches!(
            host_install_choice(true, false),
            Err(error) if error.to_string().contains("--unsafe-host-install")
        ));
        assert_eq!(
            host_install_choice(true, true).unwrap(),
            crate::managed_tool::HostInstall::AllowUnsafe
        );
        assert_eq!(
            host_install_choice(false, false).unwrap(),
            crate::managed_tool::HostInstall::Refuse
        );
        assert_eq!(
            host_install_choice(false, true).unwrap(),
            crate::managed_tool::HostInstall::Refuse
        );
    }

    fn sorted(mut v: Vec<&'static str>) -> Vec<&'static str> {
        v.sort_unstable();
        v
    }

    #[test]
    fn mcp_scope_mapping_read_covers_only_the_read_scope_tools() {
        // The default `--scopes read` enables the listing/observing tools —
        // NOT the mutating ones. This is the deliberate split this change
        // introduces (see `every_state_cap_maps_to_the_scope_it_documents`
        // in thegn-core for the scope-table half of this pin).
        assert_eq!(
            sorted(allowed_state_caps(ScopeSet::parse("read"), false)),
            sorted(READ_CAPS.to_vec()),
            "--scopes read"
        );
        assert_eq!(READ_CAPS.len(), 36);
    }

    #[test]
    fn session_search_is_read_scoped_and_requires_server_opt_in() {
        let read = allowed_state_caps(ScopeSet::parse("read"), false);
        assert!(read.contains(&"sessions.search"));
        assert!(!with_terminal_search_opt_in(read.clone(), false).contains(&"sessions.search"));
        assert!(with_terminal_search_opt_in(read, true).contains(&"sessions.search"));

        let no_read = allowed_state_caps(ScopeSet::empty(), false);
        assert!(!with_terminal_search_opt_in(no_read, true).contains(&"sessions.search"));
    }

    #[test]
    fn mcp_scope_mapping_write_adds_open_and_kill_but_not_input() {
        let allowed = allowed_state_caps(ScopeSet::parse("write"), false);
        assert!(allowed.contains(&"sessions.open"), "{allowed:?}");
        assert!(allowed.contains(&"sessions.kill"), "{allowed:?}");
        assert!(allowed.contains(&"editor.open"), "{allowed:?}");
        assert!(!allowed.contains(&"git.stage"), "{allowed:?}");
        assert!(!allowed.contains(&"git.commit"), "{allowed:?}");
        assert!(!allowed.contains(&"sessions.input"), "{allowed:?}");
        assert!(!allowed.contains(&"tools.run"), "{allowed:?}");
        // read-scope tools are still covered (write implies read).
        for cap in READ_CAPS {
            assert!(allowed.contains(cap), "{allowed:?} missing {cap}");
        }
    }

    #[test]
    fn read_plus_git_adds_git_actions_and_worktree_tools() {
        // `git` grants commit/stage, merge enqueue and worktree operations,
        // alongside folder assignment.
        let mut expected = READ_CAPS.to_vec();
        expected.push("git.stage");
        expected.push("git.commit");
        expected.push("folders.assign");
        expected.push("merge.add");
        expected.push("merge.drain");
        expected.push("worktrees.create");
        expected.push("workers.collect");
        assert_eq!(
            sorted(allowed_state_caps(ScopeSet::parse("read,git"), false)),
            sorted(expected),
            "--scopes read,git"
        );
    }

    #[test]
    fn lead_read_scope_exposes_only_the_lead_reads() {
        let read = allowed_state_caps(ScopeSet::parse("read"), true);
        for cap in [
            "overview.get",
            "notifications.list",
            "automations.runs",
            "approvals.list",
        ] {
            assert!(read.contains(&cap), "{read:?} missing {cap}");
        }
        for cap in LEAD_WRITE_CAPS
            .iter()
            .chain(&["merge.drain", "approvals.resolve"])
        {
            assert!(!read.contains(cap), "--scopes read must not grant {cap}");
        }
    }

    #[test]
    fn lead_write_scope_adds_ack_put_rm_enable_and_request() {
        let write = allowed_state_caps(ScopeSet::parse("write"), false);
        for cap in LEAD_WRITE_CAPS {
            assert!(write.contains(cap), "{write:?} missing {cap}");
            assert!(!READ_CAPS.contains(cap), "{cap} must not be read-scoped");
        }
        assert!(!write.contains(&"merge.drain"), "{write:?}");
    }

    #[test]
    fn merge_drain_is_gated_exactly_like_merge_add() {
        for scopes in ["read", "write", "merge_add", "exec", "read,write,exec"] {
            let allowed = allowed_state_caps(ScopeSet::parse(scopes), true);
            assert!(!allowed.contains(&"merge.drain"), "--scopes {scopes}");
        }
        // A naked merge_add grant is a worktree-bound route-to-host scope;
        // unbound MCP callers need git, as for merge.add.
        assert!(allowed_state_caps(ScopeSet::parse("merge_add"), false).is_empty());
        for scopes in ["git", "admin"] {
            let allowed = allowed_state_caps(ScopeSet::parse(scopes), false);
            assert!(allowed.contains(&"merge.drain"), "--scopes {scopes}");
            assert!(allowed.contains(&"merge.add"), "--scopes {scopes}");
        }
    }

    #[test]
    fn automations_resume_is_never_listed_on_any_scope() {
        // THE-2197: resume is Admin and http+cli only; pause needs write.
        for scopes in ["none", "read", "write", "git", "merge_add", "exec", "admin"] {
            let allowed = allowed_state_caps(ScopeSet::parse(scopes), true);
            assert!(
                !allowed.contains(&"automations.resume"),
                "--scopes {scopes}"
            );
        }
        assert!(!allowed_state_caps(ScopeSet::parse("read"), true).contains(&"automations.pause"));
        assert!(allowed_state_caps(ScopeSet::parse("write"), false).contains(&"automations.pause"));
    }

    #[test]
    fn workers_approve_is_never_an_mcp_tool_and_writes_need_write() {
        for scopes in ["none", "read", "write", "git", "merge_add", "exec", "admin"] {
            let allowed = allowed_state_caps(ScopeSet::parse(scopes), true);
            assert!(!allowed.contains(&"workers.approve"), "--scopes {scopes}");
        }
        let read = allowed_state_caps(ScopeSet::parse("read"), false);
        let write = allowed_state_caps(ScopeSet::parse("write"), false);
        for cap in [
            "workers.spawn",
            "workers.send",
            "workers.interrupt",
            "workers.cancel",
        ] {
            assert!(!read.contains(&cap), "--scopes read must not grant {cap}");
            assert!(write.contains(&cap), "--scopes write must grant {cap}");
        }
        assert!(!write.contains(&"workers.collect"), "collect is git-scoped");
    }

    fn worker_cfg(allowed: bool) -> Config {
        let mut cfg = Config::default();
        cfg.env.insert(
            "cloud".into(),
            thegn_core::config::EnvConfig {
                placement: thegn_core::config::PlacementMode::AgentOnly,
                provider: thegn_core::config::EnvProviderConfig {
                    api_version: None,
                    provider: "fake-worker".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        cfg.env
            .insert("local".into(), thegn_core::config::EnvConfig::default());
        if allowed {
            cfg.mcp.serve.allowed_envs = vec!["cloud".into(), "local".into()];
        }
        cfg
    }

    #[test]
    fn agents_run_on_an_agent_only_env_becomes_workers_spawn() {
        let args = |agent: &str, env: &str| {
            serde_json::json!({
                "agent": agent,
                "worktree": "/w/feature",
                "issue_id": "linear:THE-1",
                "prompt": "fix it",
                "exec_env": env,
            })
        };
        let cfg = worker_cfg(true);
        let body = agents_run_worker_alias(&cfg, &args("worker", "cloud"))
            .unwrap()
            .expect("routes to workers.spawn");
        assert_eq!(body["env"], "cloud");
        assert_eq!(body["worktree"], "/w/feature");
        assert_eq!(body["issue_id"], "linear:THE-1");
        // A non-agent-only env keeps the ordinary headless launch.
        assert!(
            agents_run_worker_alias(&cfg, &args("worker", "local"))
                .unwrap()
                .is_none()
        );
        // Harness choice and a stage are refused with the reason.
        let harness = agents_run_worker_alias(&cfg, &args("claude", "cloud")).unwrap_err();
        assert!(harness.contains("harness `claude`"), "{harness}");
        let mut staged = args("worker", "cloud");
        staged["stage"] = serde_json::json!("review");
        assert!(agents_run_worker_alias(&cfg, &staged).is_err());
        // The owner allow list gates the env choice (shared with THE-2792).
        let denied =
            agents_run_worker_alias(&worker_cfg(false), &args("worker", "cloud")).unwrap_err();
        assert!(denied.contains("allowed_envs"), "{denied}");
    }

    #[test]
    fn approvals_resolve_is_never_listed_on_any_scope() {
        for scopes in ["none", "read", "write", "git", "merge_add", "exec", "admin"] {
            let allowed = allowed_state_caps(ScopeSet::parse(scopes), true);
            assert!(!allowed.contains(&"approvals.resolve"), "--scopes {scopes}");
        }
    }

    #[test]
    fn merge_add_and_notify_push_are_write_tools_never_read() {
        for cap in ["merge.add", "notify.push"] {
            assert!(!READ_CAPS.contains(&cap), "{cap} must not be read-scoped");
            assert!(
                !allowed_state_caps(ScopeSet::parse("read"), true).contains(&cap),
                "--scopes read must not grant {cap}"
            );
        }
        let write = allowed_state_caps(ScopeSet::parse("write"), false);
        assert!(write.contains(&"notify.push"), "{write:?}");
        assert!(!write.contains(&"merge.add"), "{write:?}");
        // A naked merge_add grant is a worktree-bound route-to-host scope; unbound MCP callers need git (parity with HTTP/plugin).
        assert!(allowed_state_caps(ScopeSet::parse("merge_add"), false).is_empty());
        let git = allowed_state_caps(ScopeSet::parse("git"), false);
        assert!(git.contains(&"merge.add"), "{git:?}");
        assert!(!git.contains(&"notify.push"), "{git:?}");
        let both = allowed_state_caps(ScopeSet::parse("write,git"), false);
        assert!(both.contains(&"merge.add") && both.contains(&"notify.push"));
    }

    #[test]
    fn sessions_resize_and_worktrees_open_need_write_like_http_and_plugins() {
        for cap in ["sessions.resize", "worktrees.open"] {
            assert!(!READ_CAPS.contains(&cap), "{cap} must not be read-scoped");
            for scopes in ["read", "git", "merge_add", "read,git", "exec"] {
                assert!(
                    !allowed_state_caps(ScopeSet::parse(scopes), true).contains(&cap),
                    "--scopes {scopes} must not grant {cap}"
                );
            }
            // Write alone grants both; unlike sessions.input there is no
            // MCP-only interlock (HTTP and plugin host.call require write only).
            assert!(
                allowed_state_caps(ScopeSet::parse("write"), false).contains(&cap),
                "--scopes write must grant {cap}"
            );
            assert!(
                allowed_state_caps(ScopeSet::parse("read,write"), true).contains(&cap),
                "{cap}"
            );
        }
    }

    #[test]
    fn sessions_snapshot_is_read_and_split_needs_write() {
        assert!(READ_CAPS.contains(&"sessions.snapshot"));
        assert!(!READ_CAPS.contains(&"sessions.split"));
        // Snapshot: read alone grants it, with or without the input interlock.
        for flag in [false, true] {
            assert!(
                allowed_state_caps(ScopeSet::parse("read"), flag).contains(&"sessions.snapshot")
            );
        }
        assert!(!allowed_state_caps(ScopeSet::parse("none"), false).contains(&"sessions.snapshot"));
        // Split: write only, no MCP-only interlock (it sends no input).
        for scopes in ["read", "git", "merge_add", "read,git", "exec"] {
            assert!(
                !allowed_state_caps(ScopeSet::parse(scopes), true).contains(&"sessions.split"),
                "--scopes {scopes} must not grant sessions.split"
            );
        }
        for (scopes, flag) in [("write", false), ("read,write", true)] {
            assert!(allowed_state_caps(ScopeSet::parse(scopes), flag).contains(&"sessions.split"));
        }
    }

    #[test]
    fn snapshot_and_split_params_fill_the_route_path_and_validate_the_body() {
        let params = routed_params(
            "sessions.snapshot",
            &serde_json::json!({ "session": "a/b" }),
        )
        .unwrap();
        let (method, path, body) =
            thegn_svc::control::routes::build_call("sessions.snapshot", params).unwrap();
        assert_eq!(method, "GET");
        assert_eq!(path, "/v1/sessions/a%2Fb/snapshot");
        assert!(body.is_none());
        assert!(routed_params("sessions.snapshot", &serde_json::json!({})).is_err());

        let args = serde_json::json!({
            "session": "s1", "dir": "down", "argv": ["sh"], "cwd": "/w",
            "env": { "A": "1" }, "rows": 30, "cols": 100
        });
        let params = routed_params("sessions.split", &args).unwrap();
        let (method, path, body) =
            thegn_svc::control::routes::build_call("sessions.split", params).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/v1/sessions/s1/split");
        assert_eq!(
            body.unwrap(),
            serde_json::json!({
                "dir": "down", "argv": ["sh"], "cwd": "/w",
                "env": [["A", "1"]], "rows": 30, "cols": 100
            })
        );
        // Only `session` is required.
        assert!(routed_params("sessions.split", &serde_json::json!({ "session": "s" })).is_ok());
        for bad in [
            serde_json::json!({ "session": "s", "dir": "left" }),
            serde_json::json!({ "session": "s", "rows": 1001 }),
            serde_json::json!({ "session": "s", "cols": -1 }),
            serde_json::json!({ "session": "s", "env": { "A": 1 } }),
            serde_json::json!({ "dir": "down" }),
        ] {
            assert!(routed_params("sessions.split", &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn input_payload_enforces_exactly_one_source_and_key_limit() {
        assert!(input_payload(&serde_json::json!({})).is_err());
        assert!(
            input_payload(&serde_json::json!({
                "text": "hello",
                "bytes_b64": "aGVsbG8="
            }))
            .is_err()
        );
        assert!(
            input_payload(&serde_json::json!({
                "text": "hello",
                "keys": ["enter"]
            }))
            .is_err()
        );

        let text = input_payload(&serde_json::json!({
            "text": "hello",
            "paste": true
        }))
        .unwrap();
        assert!(matches!(
            text,
            super::InputPayload::Text { text, paste: true } if text == "hello"
        ));
        assert!(
            input_payload(&serde_json::json!({
                "bytes_b64": "aGVsbG8=",
                "paste": true
            }))
            .is_err()
        );
        assert!(
            input_payload(&serde_json::json!({
                "keys": ["enter"],
                "paste": true
            }))
            .is_err()
        );

        let too_many = serde_json::Value::Array(
            (0..=super::super::session::keys::MAX_KEYS)
                .map(|_| serde_json::json!("a"))
                .collect(),
        );
        assert!(input_payload(&serde_json::json!({ "keys": too_many })).is_err());
    }

    #[test]
    fn dispatches_put_and_set_status_need_write_like_http() {
        for cap in ["dispatches.put", "dispatches.set_status"] {
            assert!(!READ_CAPS.contains(&cap), "{cap} must not be read-scoped");
            for scopes in ["none", "read", "git", "merge_add", "read,git", "exec"] {
                assert!(
                    !allowed_state_caps(ScopeSet::parse(scopes), true).contains(&cap),
                    "--scopes {scopes} must not grant {cap}"
                );
            }
            // Write alone grants both; no MCP-only interlock.
            for (scopes, flag) in [("write", false), ("read,write", true)] {
                assert!(
                    allowed_state_caps(ScopeSet::parse(scopes), flag).contains(&cap),
                    "--scopes {scopes} must grant {cap}"
                );
            }
        }
    }

    #[test]
    fn dispatch_params_fill_the_route_path_and_pass_the_body_through() {
        let args = serde_json::json!({
            "issue_id": "THE-203", "worktree_path": "/w", "agent_name": "coder",
            "stage": "code", "parent_id": 7
        });
        let params = routed_params("dispatches.put", &args).unwrap();
        let (method, path, body) =
            thegn_svc::control::routes::build_call("dispatches.put", params).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/v1/dispatches");
        assert_eq!(body.unwrap(), args);

        let lead = serde_json::json!({ "lease": "pipeline", "owner": "lead-1", "lease_gen": 3 });
        let args = serde_json::json!({ "id": 42, "status": "done", "lead": lead });
        let params = routed_params("dispatches.set_status", &args).unwrap();
        let (method, path, body) =
            thegn_svc::control::routes::build_call("dispatches.set_status", params).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/v1/dispatches/42/status");
        assert_eq!(
            body.unwrap(),
            serde_json::json!({ "status": "done", "lead": lead })
        );
        // `lead` is optional; an unknown status passes through to the daemon.
        let params = routed_params(
            "dispatches.set_status",
            &serde_json::json!({ "id": 42, "status": "no_such_status" }),
        )
        .unwrap();
        let (_, path, body) =
            thegn_svc::control::routes::build_call("dispatches.set_status", params).unwrap();
        assert_eq!(path, "/v1/dispatches/42/status");
        assert_eq!(
            body.unwrap(),
            serde_json::json!({ "status": "no_such_status" })
        );

        for bad in [
            serde_json::json!({}),
            serde_json::json!({ "status": "done" }),
            serde_json::json!({ "id": 0, "status": "done" }),
            serde_json::json!({ "id": -1, "status": "done" }),
            serde_json::json!({ "id": "x", "status": "done" }),
        ] {
            assert!(
                routed_params("dispatches.set_status", &bad).is_err(),
                "{bad}"
            );
        }
        assert_eq!(
            routed_params(
                "dispatches.set_status",
                &serde_json::json!({ "id": 0, "status": "done" })
            )
            .unwrap_err(),
            "`id` must be a positive integer"
        );
    }

    #[test]
    fn issue_writes_need_write_like_http() {
        for cap in ["issues.create", "issues.update", "issues.comment"] {
            assert!(!READ_CAPS.contains(&cap), "{cap} must not be read-scoped");
            for scopes in ["none", "read", "git", "merge_add", "read,git", "exec"] {
                assert!(
                    !allowed_state_caps(ScopeSet::parse(scopes), true).contains(&cap),
                    "--scopes {scopes} must not grant {cap}"
                );
            }
            for (scopes, flag) in [("write", false), ("read,write", true)] {
                assert!(
                    allowed_state_caps(ScopeSet::parse(scopes), flag).contains(&cap),
                    "--scopes {scopes} must grant {cap}"
                );
            }
        }
    }

    #[test]
    fn issue_create_maps_payload_and_account_to_the_create_route() {
        let args = serde_json::json!({
            "title": "Follow-up",
            "body": "repro steps",
            "parent_id": "linear:T-1",
            "labels": ["bug"],
            "priority": "high",
            "project_id": "project-id",
            "account": "work",
            "repo": "/repo"
        });
        let (method, path, body) = issue_write_call("issues.create", &args).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/v1/issues?repo=%2Frepo&account=work");
        let draft: thegn_core::issue::IssueDraft = serde_json::from_value(body.unwrap()).unwrap();
        assert_eq!(draft.title, "Follow-up");
        assert_eq!(draft.body.as_deref(), Some("repro steps"));
        assert_eq!(draft.parent_id.as_deref(), Some("linear:T-1"));
        assert_eq!(draft.labels, ["bug"]);
        assert_eq!(draft.priority, thegn_core::issue::IssuePriority::High);
        assert_eq!(draft.project_id.as_deref(), Some("project-id"));
        assert!(!allowed_state_caps(ScopeSet::parse("read"), false).contains(&"issues.create"));
    }

    #[test]
    fn issue_update_maps_to_the_patch_body_and_lifts_account_into_the_query() {
        let args = serde_json::json!({
            "id": "linear:T-1", "status": "in_progress", "assignee": "me",
            "priority": 1, "title": "New", "account": "work acct", "repo": "/r"
        });
        let (method, path, body) = issue_write_call("issues.update", &args).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/v1/issues/linear%3AT-1?repo=%2Fr&account=work+acct");
        assert_eq!(
            body.unwrap(),
            serde_json::json!({
                "status": "in_progress", "assignee_me": true,
                "priority": "urgent", "title": "New"
            })
        );
        // The body deserializes as the daemon's IssuePatch.
        let none = serde_json::json!({ "id": "x:1", "assignee": "none", "priority": 0 });
        let (_, _, body) = issue_write_call("issues.update", &none).unwrap();
        let patch: thegn_core::issue::IssuePatch = serde_json::from_value(body.unwrap()).unwrap();
        assert_eq!(patch.assignee_me, Some(false));
        assert_eq!(patch.priority, Some(thegn_core::issue::IssuePriority::None));
        for (n, name) in [(2, "high"), (3, "medium"), (4, "low")] {
            let args = serde_json::json!({ "id": "x:1", "priority": n });
            let (_, _, body) = issue_write_call("issues.update", &args).unwrap();
            assert_eq!(body.unwrap()["priority"], name);
        }
        let bad_priority = serde_json::json!({ "id": "x:1", "priority": 9 });
        assert!(issue_write_call("issues.update", &bad_priority).is_err());
        let bad_assignee = serde_json::json!({ "id": "x:1", "assignee": "bob" });
        assert!(issue_write_call("issues.update", &bad_assignee).is_err());
    }

    #[test]
    fn issue_comment_maps_to_the_comment_route() {
        let args = serde_json::json!({ "id": "linear:T-1", "body": "hello" });
        let (method, path, body) = issue_write_call("issues.comment", &args).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/v1/issues/linear%3AT-1/comment");
        assert_eq!(body.unwrap(), serde_json::json!({ "body": "hello" }));
        let args = serde_json::json!({ "id": "linear:T-1", "body": "b", "account": "w" });
        let (_, path, body) = issue_write_call("issues.comment", &args).unwrap();
        assert_eq!(path, "/v1/issues/linear%3AT-1/comment?account=w");
        assert_eq!(body.unwrap(), serde_json::json!({ "body": "b" }));
    }

    #[test]
    fn resize_params_fill_the_route_path_and_open_params_mirror_the_body() {
        let args = serde_json::json!({ "session": "a/b", "rows": 40, "cols": 120 });
        let params = routed_params("sessions.resize", &args).unwrap();
        let (method, path, body) =
            thegn_svc::control::routes::build_call("sessions.resize", params).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/v1/sessions/a%2Fb/resize");
        assert_eq!(
            body.unwrap(),
            serde_json::json!({ "rows": 40, "cols": 120 })
        );

        for bad in [
            serde_json::json!({ "session": "s", "rows": 65_536, "cols": 80 }),
            serde_json::json!({ "session": "s", "rows": 24, "cols": -1 }),
            serde_json::json!({ "session": "s", "rows": 24, "cols": 1001 }),
            serde_json::json!({ "session": "s", "rows": 1001, "cols": 80 }),
            serde_json::json!({ "rows": 24, "cols": 80 }),
        ] {
            assert!(routed_params("sessions.resize", &bad).is_err(), "{bad}");
        }

        let at_bound = serde_json::json!({ "session": "s", "rows": 1000, "cols": 1000 });
        assert!(routed_params("sessions.resize", &at_bound).is_ok());
        let err = routed_params(
            "sessions.resize",
            &serde_json::json!({ "session": "s", "rows": 24, "cols": 1001 }),
        )
        .unwrap_err();
        assert_eq!(err, "`cols` must be an integer from 0 to 1000");

        let args = serde_json::json!({ "repo": "/repo", "branch": "main" });
        let params = routed_params("worktrees.open", &args).unwrap();
        let (method, path, body) =
            thegn_svc::control::routes::build_call("worktrees.open", params).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/v1/worktrees/open");
        assert_eq!(body.unwrap(), args);
    }

    #[test]
    fn sandbox_profile_set_is_never_an_mcp_tool() {
        for flag in [false, true] {
            let allowed = allowed_state_caps(ScopeSet::parse("read,write,git,exec,admin"), flag);
            assert!(
                allowed.contains(&"worktrees.sandbox_profile"),
                "{allowed:?}"
            );
            assert!(
                !allowed.contains(&"worktrees.sandbox_profile_set"),
                "{allowed:?}"
            );
        }
    }

    #[test]
    fn folder_assignment_is_git_scoped_on_mcp() {
        for csv in ["read", "write"] {
            for flag in [false, true] {
                assert!(
                    !allowed_state_caps(ScopeSet::parse(csv), flag).contains(&"folders.assign"),
                    "--scopes {csv} (input flag {flag}) must not grant folders.assign"
                );
            }
        }
        assert!(allowed_state_caps(ScopeSet::parse("git"), false).contains(&"folders.assign"));
    }

    #[test]
    fn mcp_scope_mapping_session_input_needs_write_and_the_flag() {
        // Neither alone is enough…
        assert!(!allowed_state_caps(ScopeSet::parse("write"), false).contains(&"sessions.input"));
        assert!(!allowed_state_caps(ScopeSet::parse("read"), true).contains(&"sessions.input"));
        // …admin scope does not bypass the interlock either — it is not a
        // scope decision, it is an explicit, separate per-invocation opt-in.
        assert!(!allowed_state_caps(ScopeSet::parse("admin"), false).contains(&"sessions.input"));
        // …both together enable it.
        assert!(allowed_state_caps(ScopeSet::parse("write"), true).contains(&"sessions.input"));
        assert!(allowed_state_caps(ScopeSet::parse("admin"), true).contains(&"sessions.input"));
    }

    #[test]
    fn mcp_scope_mapping_none_disables_state_tools() {
        // `none` (or any unknown name) parses to the empty set → docs only.
        assert!(allowed_state_caps(ScopeSet::parse("none"), true).is_empty());
        assert!(allowed_state_caps(ScopeSet::empty(), true).is_empty());
    }

    #[test]
    fn mcp_scope_mapping_write_and_flag_covers_every_implemented_cap() {
        assert_eq!(
            sorted(allowed_state_caps(ScopeSet::parse("write,git,exec"), true)),
            sorted(thegn_core::mcp::state::MCP_STATE_CAPS.to_vec()),
        );
    }

    fn workspace_scope_block(
        repo: &std::path::Path,
        scopes: &[&str],
    ) -> thegn_core::config::WorkspaceConfig {
        thegn_core::config::WorkspaceConfig {
            repo_path: Some(repo.to_string_lossy().into_owned()),
            mcp_serve: thegn_core::config::McpServeConfig {
                scopes: Some(scopes.iter().map(|scope| (*scope).to_string()).collect()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn assert_tool_surface(scopes: ScopeSet, expect_read: bool) {
        use thegn_core::control::Scope;
        use thegn_core::mcp::docs::DocsRouter;
        use thegn_core::mcp::state::StateRouter;

        let allowed = super::allowed_state_caps(scopes, false);
        let (registry, _) = thegn_core::help::HelpRegistry::build(&[], &[]);
        let router = DocsRouter::new(
            &registry,
            serde_json::json!({}),
            Vec::new(),
            &crate::fff_backend::fuzzy_rank,
            |_| String::new(),
        )
        .with_state(StateRouter::new_with_error_codes(allowed, |_, _| {
            Ok::<serde_json::Value, (i32, String)>(serde_json::json!({}))
        }));
        let list = router.handle(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/list"
        }));
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(
            !names.contains(&"sessions_open"),
            "write tool listed: {names:?}"
        );
        assert_eq!(names.contains(&"sessions_list"), expect_read, "{names:?}");
        let call = router.handle(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "sessions_open", "arguments": {} }
        }));
        assert_eq!(call["error"]["code"], -32001, "{call}");
        let message = call["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("requires scope `write`"), "{call}");
        assert!(scopes.contains(Scope::Read) == expect_read);
    }

    #[test]
    fn mcp_serve_scope_resolution_uses_verified_workspace_checkout() {
        use thegn_core::control::{Scope, ScopeClamp};

        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().join("app");
        std::fs::create_dir_all(&main).expect("main checkout dir");
        assert!(thegn_core::util::git_ok(&main, &["init", "-q"]));
        assert!(thegn_core::util::git_ok(
            &main,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ]
        ));
        let main = std::fs::canonicalize(&main).expect("canonical main checkout");
        let linked = dir.path().join("app-wt");
        assert!(thegn_core::util::git_ok(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                linked.to_str().unwrap()
            ]
        ));
        let linked = std::fs::canonicalize(&linked).expect("canonical linked worktree");

        let separate = dir.path().join("separate");
        let admin = dir.path().join("separate-admin");
        std::fs::create_dir_all(&separate).expect("separate checkout dir");
        assert!(thegn_core::util::git_ok(
            &separate,
            &["init", "-q", "--separate-git-dir", admin.to_str().unwrap()]
        ));
        let separate = std::fs::canonicalize(&separate).expect("canonical separate checkout");

        let refused = dir.path().join("refused");
        std::fs::create_dir_all(&refused).expect("refused checkout dir");
        let refused = std::fs::canonicalize(&refused).expect("canonical refused checkout");

        let mut cfg = Config::default();
        cfg.mcp.serve.scopes = Some(vec!["read".into(), "write".into()]);
        cfg.workspace
            .insert("app".into(), workspace_scope_block(&main, &["read"]));
        cfg.workspace.insert(
            "separate".into(),
            workspace_scope_block(&separate, &["read"]),
        );
        cfg.workspace.insert(
            "refused-one".into(),
            workspace_scope_block(&refused, &["read"]),
        );
        cfg.workspace.insert(
            "refused-two".into(),
            workspace_scope_block(&refused, &["read"]),
        );

        for (label, worktree) in [
            ("main checkout", &main),
            ("linked worktree", &linked),
            ("separate git dir", &separate),
        ] {
            let (scopes, clamp) = super::resolve_serve_scopes_for_profile_with_worktree(
                &cfg, None, "default", worktree,
            );
            assert_eq!(clamp, ScopeClamp::Workspace, "{label}");
            assert!(scopes.contains(Scope::Read), "{label}");
            assert!(!scopes.contains(Scope::Write), "{label}");
            assert_tool_surface(scopes, true);
        }

        let (scopes, clamp) =
            super::resolve_serve_scopes_for_profile_with_worktree(&cfg, None, "default", &refused);
        assert_eq!(clamp, ScopeClamp::Workspace);
        assert_eq!(scopes, ScopeSet::empty());
        assert_tool_surface(scopes, false);
    }

    #[test]
    fn mcp_workspace_scope_refuses_hostile_git_metadata() {
        use thegn_core::control::ScopeClamp;

        if !crate::platform::test_fifo_supported() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.mcp.serve.scopes = Some(vec!["read".into(), "write".into()]);

        let fifo_git = dir.path().join("fifo-git");
        std::fs::create_dir_all(&fifo_git).expect("fifo repo dir");
        crate::platform::test_fifo(&fifo_git.join(".git")).expect("hostile .git fifo");
        let fifo_git = std::fs::canonicalize(&fifo_git).expect("canonical fifo repo");
        cfg.workspace.insert(
            "fifo-git".into(),
            workspace_scope_block(&fifo_git, &["read"]),
        );

        let pointer = dir.path().join("pointer");
        let admin = dir.path().join("pointer-admin");
        std::fs::create_dir_all(&pointer).expect("pointer checkout dir");
        std::fs::create_dir_all(admin.join("objects")).expect("admin objects dir");
        std::fs::create_dir_all(admin.join("refs")).expect("admin refs dir");
        std::fs::write(admin.join("HEAD"), "ref: refs/heads/main\n").expect("admin HEAD");
        std::fs::write(
            pointer.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .expect("gitdir pointer");
        crate::platform::test_fifo(&admin.join("commondir")).expect("hostile commondir fifo");
        let pointer = std::fs::canonicalize(&pointer).expect("canonical pointer checkout");
        cfg.workspace
            .insert("pointer".into(), workspace_scope_block(&pointer, &["read"]));

        for (label, worktree) in [("dot-git fifo", &fifo_git), ("commondir fifo", &pointer)] {
            let (scopes, clamp) = super::resolve_serve_scopes_for_profile_with_worktree(
                &cfg, None, "default", worktree,
            );
            assert_eq!(clamp, ScopeClamp::Workspace, "{label}");
            assert_eq!(scopes, ScopeSet::empty(), "{label}");
        }
    }

    #[test]
    fn mcp_workspace_refused_without_scope_ceiling_keeps_default_grant() {
        use thegn_core::control::{Scope, ScopeClamp};

        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("app");
        std::fs::create_dir_all(&repo).expect("repo dir");
        let repo = std::fs::canonicalize(&repo).expect("canonical repo");
        let mut cfg = Config::default();
        cfg.workspace.insert(
            "app".into(),
            thegn_core::config::WorkspaceConfig {
                repo_path: None,
                ..Default::default()
            },
        );
        let (scopes, clamp) =
            super::resolve_serve_scopes_for_profile_with_worktree(&cfg, None, "default", &repo);
        assert_eq!(clamp, ScopeClamp::Default);
        assert!(scopes.contains(Scope::Read));
        assert!(!scopes.contains(Scope::Write));

        cfg.workspace
            .get_mut("app")
            .expect("app block")
            .mcp_serve
            .scopes = Some(vec!["read".into()]);
        let (scopes, clamp) =
            super::resolve_serve_scopes_for_profile_with_worktree(&cfg, None, "default", &repo);
        assert_eq!(clamp, ScopeClamp::Workspace);
        assert!(scopes.is_empty());
    }

    #[test]
    fn mcp_explain_config_redacts_effective_values_and_every_trace_layer() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[[calendar.accounts]]
name = "work"
provider = "ics_url"
url = "https://cal.example.test/feed.ics?sig=mcp-url-sentinel-1a2"
username = "mcp-user-sentinel-3b4"
command = ["khal-thegn", "--auth", "mcp-argv-sentinel-5c6"]
env = { KHAL_AUTH = "mcp-env-sentinel-7d8" }

[issues.linear]
api_key = "mcp-token-sentinel-9e0"
"#,
        )
        .expect("write config");

        let calendar = explain_key("calendar.accounts.0", path.clone());
        let token = explain_key("issues.linear.api_key", path);
        let output = format!("{calendar}{token}");
        for sentinel in [
            "mcp-url-sentinel-1a2",
            "mcp-user-sentinel-3b4",
            "mcp-argv-sentinel-5c6",
            "mcp-env-sentinel-7d8",
            "mcp-token-sentinel-9e0",
        ] {
            assert!(!output.contains(sentinel), "leaked {sentinel}: {output}");
        }
        assert!(calendar.contains("work"), "{calendar}");
        assert!(calendar.contains("khal-thegn"), "{calendar}");
        assert!(calendar.contains("KHAL_AUTH"), "{calendar}");
        assert!(token.contains(thegn_core::redact::PLACEHOLDER), "{token}");
    }

    /// The served path (`explain_key_loaded`), on success and on both refusals:
    /// neither a trace layer nor an error may quote the config source.
    #[test]
    fn mcp_explain_config_loaded_path_and_errors_stay_redacted() {
        const SENTINEL: &str = "mcp-loaded-sentinel-7c1";
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("config.toml");
        let key = "issues.linear.api_key";
        let valid = format!("[issues.linear]\napi_key = \"{SENTINEL}\"\n");
        let cfg: thegn_core::config::Config = toml::from_str(&valid).expect("parse config");
        std::fs::write(&path, &valid).expect("write config");
        let traced = explain_key_loaded(key, path.clone(), &cfg, None);
        assert!(!traced.contains(SENTINEL), "{traced}");
        assert!(traced.contains(thegn_core::redact::PLACEHOLDER), "{traced}");

        for invalid in [
            format!("[issues.linear]\napi_key = \"{SENTINEL}\n"),
            format!("{valid}team = [\"{SENTINEL}\"]\n[sandbox]\nbackend = 7\n"),
        ] {
            std::fs::write(&path, &invalid).expect("write config");
            let refused = explain_key_loaded(key, path.clone(), &cfg, None);
            assert!(refused.contains("unadmitted configuration"), "{refused}");
            assert!(!refused.contains(SENTINEL), "{refused}");
        }
    }

    #[test]
    fn mcp_explain_config_reports_workspace_override() {
        use thegn_core::config::{MergeQueueOverlay, WorkspaceConfig};

        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("example-repo");
        std::fs::create_dir(&repo).expect("repo dir");
        let mut cfg = thegn_core::config::Config::default();
        cfg.workspace.insert(
            thegn_core::config::workspace_slug(&repo),
            WorkspaceConfig {
                repo_path: Some(repo.to_string_lossy().into_owned()),
                merge_queue: MergeQueueOverlay {
                    gate_command: Some("just verify".into()),
                    ..MergeQueueOverlay::default()
                },
                ..WorkspaceConfig::default()
            },
        );
        let path = dir.path().join("config.toml");
        std::fs::write(&path, toml::to_string(&cfg).expect("serialize config"))
            .expect("write config");

        let output = explain_key_loaded("merge_queue.gate_command", path, &cfg, Some(&repo));
        assert!(
            output.contains("merge_queue.gate_command = \"just verify\""),
            "{output}"
        );
        assert!(output.contains("workspace:"), "{output}");
    }

    #[test]
    fn agent_dispatch_admission_refuses_before_the_daemon() {
        let cfg = thegn_core::config::Config::default();
        let ok = serde_json::json!({
            "agent": "worker",
            "worktree": "/tmp/not-a-worktree",
            "issue_id": "linear:THE 2586",
            "prompt": "private task text"
        });
        let mut unsafe_agent = ok.clone();
        unsafe_agent["agent"] = serde_json::json!("../worker");
        let err =
            super::agent_dispatch_admit(&cfg, &unsafe_agent, false).expect_err("unsafe agent name");
        assert!(err.contains("agent name"), "got {err}");
        let err = super::agent_dispatch_admit(&cfg, &ok, false).expect_err("bad identity");
        assert!(err.contains("invalid pipeline issue id"), "got {err}");
        assert!(!err.contains("private task text"), "got {err}");

        let relative = serde_json::json!({
            "agent": "worker",
            "worktree": "relative/wt",
            "issue_id": "linear:THE-2586",
            "prompt": "task"
        });
        let err = super::agent_dispatch_admit(&cfg, &relative, false).expect_err("relative");
        assert!(err.contains("absolute"), "got {err}");

        // A scoped-token caller (the Lead) is refused before anything else.
        let err = super::agent_dispatch_admit(&cfg, &ok, true).expect_err("token");
        assert!(err.contains("scoped control token"), "got {err}");
    }

    #[test]
    fn selected_execution_env_requires_owner_allowlist_and_known_env() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.env.insert("build".into(), Default::default());
        let unsafe_name = super::admit_exec_env(&cfg, "../build").expect_err("unsafe env name");
        assert!(unsafe_name.contains("execution env name"), "{unsafe_name}");
        let denied = super::admit_exec_env(&cfg, "build").expect_err("empty allowlist");
        assert!(denied.contains("not allowed"), "{denied}");
        cfg.mcp.serve.allowed_envs.push("build".into());
        super::admit_exec_env(&cfg, "build").expect("allowed env");
        let unknown = super::admit_exec_env(&cfg, "missing").expect_err("unknown env");
        assert!(unknown.contains("unknown execution env"), "{unknown}");

        // Admission resolves the worktree root, so it must be a real git checkout.
        let parent = tempfile::tempdir().expect("tempdir");
        let repo = parent.path().join("repo");
        std::fs::create_dir(&repo).expect("repository directory");
        let root = std::fs::canonicalize(&repo).expect("canonical repo root");
        assert!(thegn_core::util::git_ok(&root, &["init", "-q"]));
        #[cfg(unix)]
        let worktree = {
            let alias = parent.path().join("repo-alias");
            std::os::unix::fs::symlink(&root, &alias).expect("worktree alias");
            alias
        };
        #[cfg(not(unix))]
        let worktree = root.clone();
        let args = serde_json::json!({
            "agent": "worker",
            "worktree": worktree.to_str().expect("utf-8 path"),
            "issue_id": " LINEAR:THE-2586 ",
            "prompt": "task",
            "exec_env": "build"
        });
        let admitted = super::agent_dispatch_admit(&cfg, &args, false).expect("dispatch admitted");
        assert_eq!(admitted.5, Some("build"));
        assert_eq!(admitted.6.0, "linear:THE-2586");
        assert_eq!(admitted.6.1, root.to_string_lossy());
    }

    #[test]
    fn mcp_worktree_create_refuses_option_like_branch_names() {
        let error = super::admit_create_branch("--help").expect_err("option-like branch");
        assert!(error.contains("branch name"), "{error}");
        assert!(super::admit_create_branch("feature/topic").is_ok());
    }

    fn no_gate() -> McpGate {
        McpGate {
            scopes: ScopeSet::parse("admin"),
            allowed: Vec::new(),
        }
    }

    fn gate_for(scopes: &str, allow_session_input: bool) -> McpGate {
        let scopes = ScopeSet::parse(scopes);
        McpGate {
            scopes,
            allowed: allowed_state_caps(scopes, allow_session_input),
        }
    }

    #[test]
    fn native_actions_are_authorised_against_the_servers_own_grant() {
        let code = |refusal: Option<String>| {
            let text = refusal.expect("refused");
            assert!(text.starts_with("\0jsonrpc:"), "{text}");
            text["\0jsonrpc:".len()..]
                .split(':')
                .next()
                .expect("code")
                .to_owned()
        };
        // Write alone cannot reach a Git-mapped or an Admin-mapped action.
        let write = gate_for("write", false);
        for id in ["git-fetch", "sandbox-profile"] {
            assert_eq!(code(mcp_action_refusal(id, &write)), "-32001", "{id}");
        }
        // Even an admin-scoped server never exposes the sandbox profile writer.
        let admin = gate_for("admin", true);
        let refused = mcp_action_refusal("sandbox-profile", &admin);
        assert_eq!(code(refused), "-32001");
        // Terminal input through a mapped action keeps the input opt-in.
        let refused = mcp_action_refusal("paste-register", &write);
        assert_eq!(code(refused), "-32001");
        let with_input = gate_for("write", true);
        assert_eq!(mcp_action_refusal("paste-register", &with_input), None);
        // A permitted mapped action and an unmapped local one still pass.
        assert_eq!(mcp_action_refusal("fork-session", &write), None);
        assert_eq!(mcp_action_refusal("help", &write), None);
        // A read-only server cannot invoke anything.
        assert_eq!(
            code(mcp_action_refusal("fork-session", &gate_for("read", false))),
            "-32001"
        );
    }

    #[tokio::test]
    async fn refused_actions_and_topics_never_reach_the_daemon() {
        let cfg = Config::default();
        let write = gate_for("write", false);
        let paste =
            serde_json::json!({"id": "paste-register", "session": "s1", "args": {"text": "x"}});
        let error = fetch_state(&cfg, "actions.invoke", &paste, "/repo/current", &write)
            .await
            .expect_err("terminal input is opt-in");
        assert!(error.starts_with("\0jsonrpc:-32001:"), "{error}");
        let shares = serde_json::json!({"topic": "shares"});
        let error = fetch_state(&cfg, "views.get", &shares, "/repo/current", &write)
            .await
            .expect_err("user-level topic");
        assert!(error.starts_with("\0jsonrpc:-32001:"), "{error}");
    }

    #[test]
    fn view_topics_are_confined_to_the_serving_worktree() {
        let serving = "/repo/current";
        for ok in [
            "sessions",
            "worktrees",
            "status",
            "panel:%2Frepo%2Fcurrent",
            "panel:/repo/current",
        ] {
            assert_eq!(views_get_refusal(ok, serving), None, "{ok}");
        }
        for other in [
            "panel:%2Frepo%2Fother",
            "sidebar",
            "pipeline",
            "panel:/repo/current/../other",
        ] {
            let why = views_get_refusal(other, serving).expect("outside the worktree");
            assert!(why.starts_with("\0jsonrpc:-3200"), "{other}: {why}");
        }
        let reply = serde_json::json!({
            "topic": "sessions",
            "body": { "sessions": [
                { "id": "mine", "worktree": "/repo/current" },
                { "id": "theirs", "worktree": "/repo/other" },
                { "id": "loose", "worktree": null },
            ] },
        });
        let kept = retain_serving_sessions(reply, serving);
        let ids: Vec<_> = kept["body"]["sessions"]
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| row["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, ["mine"]);
        let worktrees = serde_json::json!({"topic": "worktrees", "body": {"worktrees": [1, 2]}});
        assert_eq!(
            retain_serving_sessions(worktrees.clone(), serving),
            worktrees
        );
    }

    #[tokio::test]
    async fn mcp_entry_routes_refuse_names_before_connecting_or_forwarding() {
        let cfg = Config::default();
        for (cap, args, expected) in [
            (
                "worktrees.create",
                serde_json::json!({"branch": "--help"}),
                "branch name",
            ),
            (
                "worktrees.open",
                serde_json::json!({"branch": "\n"}),
                "branch name",
            ),
            (
                "sessions.open",
                serde_json::json!({"agent": "-agent"}),
                "agent name",
            ),
            (
                "sessions.fork",
                serde_json::json!({"agent": "../agent"}),
                "agent name",
            ),
        ] {
            let error = fetch_state(&cfg, cap, &args, "/repo/current", &no_gate())
                .await
                .expect_err("unsafe name should be rejected before the daemon call");
            assert!(error.contains(expected), "{cap}: {error}");
        }
    }

    #[test]
    fn agents_run_forwards_over_a_scoped_token() {
        assert!(super::forwards_to_daemon("agents.run", true));
        assert!(!super::forwards_to_daemon("agents.run", false));
        assert!(!super::forwards_to_daemon("agent.dispatch", true));
        // What the Lead sends is what the daemon's route receives.
        let args = serde_json::json!({
            "issue_id": "linear:THE-1", "repo": "/r", "new_worktree": true
        });
        let (method, path, body) = thegn_svc::control::routes::build_call(
            "agents.run",
            args.as_object().cloned().unwrap(),
        )
        .unwrap();
        assert_eq!((method, path.as_str()), ("POST", "/v1/agents/run"));
        assert_eq!(body, Some(args.clone()));
        // The local tool refuses the Lead-only fields rather than ignoring them.
        let cfg = thegn_core::config::Config::default();
        let err = super::agent_dispatch_admit(&cfg, &args, false).expect_err("lead-only field");
        assert!(err.contains("`repo`"), "{err}");
    }

    #[test]
    fn agent_dispatch_is_not_listed_over_a_scoped_token() {
        let write = allowed_state_caps(ScopeSet::parse("read,write"), true);
        assert!(write.contains(&"agent.dispatch"));
        assert!(write.contains(&"agents.run"));
        let token_router =
            super::state_router(write.clone(), true, |_, _| Ok(serde_json::Value::Null));
        let token_entries = token_router.tool_entries();
        let token_names: Vec<&str> = token_entries
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        assert!(!token_names.contains(&"agent_dispatch"));
        assert!(!token_names.contains(&"sessions_split"));
        assert!(!token_names.contains(&"sessions_fork"));
        // The Lead's lane start: listed, and forwarded to the daemon.
        assert!(token_names.contains(&"agents_run"));
        assert!(token_names.contains(&"sessions_input"));

        let local_router = super::state_router(write, false, |_, _| Ok(serde_json::Value::Null));
        let local_entries = local_router.tool_entries();
        let local_names: Vec<&str> = local_entries
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        assert!(local_names.contains(&"sessions_split"));
        assert!(local_names.contains(&"sessions_fork"));
        assert!(local_names.contains(&"agents_run"));
        assert!(local_names.contains(&"sessions_input"));
    }

    #[test]
    fn mcp_snapshot_redacts_punctuated_keys_in_ansi_like_text() {
        // The text scrub trims only the key's ends; the ANSI scrub used to stop
        // at the first `-`/`.`, so `x-auth-token` was judged as `x` and the
        // secret stayed in `ansi_b64` while `text` was masked.
        let original = "x-auth-token=hunter2 db.password=pw-two".to_string();
        let ansi = b"\x1b[1mx-auth-token\x1b[0m=hunter2 db.password=pw-two".to_vec();
        let (text, ansi) = redact_snapshot_credentials(original, ansi);
        let ansi = String::from_utf8(ansi).unwrap();
        for secret in ["hunter2", "pw-two"] {
            assert!(!text.contains(secret), "text leaked {secret}: {text}");
            assert!(!ansi.contains(secret), "ansi leaked {secret}: {ansi:?}");
        }
        // Non-secret keys stay as they were in both.
        let (text, ansi) =
            redact_snapshot_credentials("x-mode=fast".to_string(), b"x-mode=fast".to_vec());
        assert_eq!(text, "x-mode=fast");
        assert_eq!(ansi, b"x-mode=fast");
    }

    #[test]
    fn mcp_snapshot_redacts_credentials_across_daemon_repaint_rows() {
        use base64::Engine as _;
        use thegn_core::term_snapshot::{ScreenSnapshot, SnapCell, encode_ansi};

        for (first, second) in [
            ("mode=fast", "db.password=fixture"),
            ("db.password=fixture", "mode=fast"),
        ] {
            let mut cells = vec![SnapCell::default(); 2 * 24];
            for (index, ch) in first.chars().enumerate() {
                cells[index] = SnapCell {
                    text: ch.to_string(),
                    ..SnapCell::default()
                };
            }
            for (index, ch) in second.chars().enumerate() {
                cells[24 + index] = SnapCell {
                    text: ch.to_string(),
                    ..SnapCell::default()
                };
            }
            let snapshot = ScreenSnapshot {
                rows: 2,
                cols: 24,
                cursor: (0, 0),
                cursor_visible: true,
                alt_screen: false,
                app_cursor: false,
                bracketed_paste: false,
                modify_other_keys: 0,
                mouse: 0,
                sgr_mouse: false,
                utf8_mouse: false,
                focus_reporting: false,
                application_keypad: false,
                alternate_scroll: false,
                kitty_keyboard_flags: 0,
                title: String::new(),
                history_tail: String::new(),
                cells,
                seq: 0,
            };
            let (text, ansi) =
                redact_snapshot_credentials(format!("{first}\n{second}"), encode_ansi(&snapshot));
            let ansi_b64 = base64::engine::general_purpose::STANDARD.encode(&ansi);
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(ansi_b64)
                .unwrap();
            let decoded = String::from_utf8(decoded).unwrap();
            assert!(!text.contains("fixture"), "text leaked: {text}");
            assert!(!decoded.contains("fixture"), "ansi_b64 leaked: {decoded:?}");
            assert!(
                decoded.contains("mode=fast"),
                "neighbor row lost: {decoded:?}"
            );
        }
    }

    #[test]
    fn sessions_open_refuses_geometry_that_does_not_fit_instead_of_wrapping() {
        use thegn_svc::control::{MAX_PTY_COLS, MAX_PTY_ROWS};
        let spec = open_spec_from_args(&serde_json::json!({})).unwrap();
        assert_eq!((spec.rows, spec.cols), (24, 80));
        let spec =
            open_spec_from_args(&serde_json::json!({ "rows": MAX_PTY_ROWS, "cols": MAX_PTY_COLS }))
                .unwrap();
        assert_eq!((spec.rows, spec.cols), (MAX_PTY_ROWS, MAX_PTY_COLS));
        // 65560 used to wrap to 24 and 65536 to 0, passing the daemon's bound.
        for bad in [
            serde_json::json!({ "rows": 65_560 }),
            serde_json::json!({ "cols": 65_536 }),
            serde_json::json!({ "rows": u64::from(MAX_PTY_ROWS) + 1 }),
            serde_json::json!({ "cols": -1 }),
        ] {
            assert!(open_spec_from_args(&bad).is_err(), "{bad}");
        }
    }
}
