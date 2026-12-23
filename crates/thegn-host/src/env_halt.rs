//! [`env_halt_reason`] — the cheap, **loop-safe** pre-spawn check that decides
//! whether a worktree's pane must HALT (with a warning modal) instead of opening
//! a host-degraded shell. Extracted from the pinned `agent.rs`; the failover
//! `halt`/`ask` policy and the `SandboxHalt` it returns live in `agent.rs`.

use std::path::{Path, PathBuf};

use thegn_core::channel::Feature;
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::remote::GitLoc;
use thegn_core::store::WorkspaceStore;

use crate::agent::{SandboxHalt, force_host_requested, native_exec_healthy};

/// Cheap, **loop-safe** (no network, subprocess, or secret backend I/O) check
/// made right before a worktree pane spawns: should this worktree HALT with a warning instead of
/// opening a (host-degraded) pane? Returns `Some` for unreadable worktree
/// isolation, or for a NON-LOCAL env (every failover mode blocks — `auto`
/// halts like `halt`, THE-418) whose bring-up is already known to be
/// impossible — its API token is known to be unset, or its native exec is in the
/// post-failure cooldown (the live signal a recent connect/auth attempt failed,
/// e.g. the sprites 401). `None` (proceed normally) for local envs, when the
/// worktree was pinned to the host, or when there's no cheap evidence of failure
/// yet — in which case a later bring-up failure is caught in
/// `prepare_sandbox_env` / the native relay, which flip the health flag so the
/// next spawn halts here. An unreadable selection always halts rather than
/// resolving a default environment.
///
/// The repo root comes from the worktree's DB row; without one it falls back to
/// the MEMOISED `repo::main_worktree` answer only (never a `git` subprocess),
/// and to the worktree path itself on a memo miss. Worker threads that can
/// afford a `git rev-parse` call [`env_halt_reason_off_loop`] instead.
pub fn env_halt_reason(cfg: &Config, worktree: &str) -> Option<SandboxHalt> {
    env_halt_reason_with(cfg, worktree, Db::open, true, |dir| {
        thegn_core::repo::main_worktree_memoised(dir).flatten()
    })
}

/// [`env_halt_reason`] for callers OFF the event loop (`spawn_blocking`, the
/// materialize/prewarm workers): a worktree with no `repo_root` row may resolve
/// its repo through `git rev-parse --git-common-dir` on a memo miss.
pub fn env_halt_reason_off_loop(cfg: &Config, worktree: &str) -> Option<SandboxHalt> {
    env_halt_reason_with(
        cfg,
        worktree,
        Db::open,
        false,
        thegn_core::repo::main_worktree,
    )
}

fn env_halt_reason_with(
    cfg: &Config,
    worktree: &str,
    open_db: impl FnOnce() -> anyhow::Result<Db>,
    loop_safe: bool,
    main_worktree: impl FnOnce(&Path) -> Option<PathBuf>,
) -> Option<SandboxHalt> {
    use thegn_core::config::ProviderExecMode;
    // One DB open serves the location, repo-root, and selection reads below.
    let db = open_db();
    let loc = match &db {
        Ok(db) => match db.location_for(worktree) {
            Ok(Some(location)) => GitLoc::from_db(worktree, Some(&location)),
            Ok(None) | Err(_) => GitLoc::from_db(worktree, None),
        },
        Err(_) => GitLoc::from_db(worktree, None),
    };
    let recorded_root = match &db {
        Ok(db) => match db.repo_root_for(worktree) {
            Ok(root) => root.filter(|root| !root.is_empty()),
            Err(_) => None,
        },
        Err(_) => None,
    };
    let repo_root: PathBuf = recorded_root
        .map(PathBuf::from)
        .or_else(|| main_worktree(Path::new(worktree)))
        .unwrap_or_else(|| PathBuf::from(worktree));
    // Refuse to silently ignore a malformed repo `.thegn.*` overlay that was
    // SELECTING a non-local env: `load_repo_overlay` drops a file that fails to
    // parse, so its `env = "sprites"` selection vanishes and resolution falls back
    // to local (host) — exactly the silent degradation failover-off forbids. Catch
    // it BEFORE resolve_env (which has already lost the selection) and surface the
    // same warning modal. (No halt for a parse error that wasn't selecting a
    // non-local env, or when that env opts into failover.)
    // A repo `.thegn.*` that tries to define a `kind = "command"` metrics
    // collector is refused — command collectors are global config only, since
    // one would run an argv on opening the repo. Surface the rejection (naming
    // the target) so the ignored config is visible; nothing from the overlay is
    // ever merged into the scraper. Reads the same already-cached overlay file
    // as the parse-error check below, so it stays loop-safe.
    for w in cfg.repo_command_collector_warnings(&repo_root) {
        tracing::warn!(target: "thegn::config", path = %repo_root.display(), "{w}");
    }
    for w in cfg.repo_automation_warnings(&repo_root) {
        tracing::warn!(target: "thegn::config", path = %repo_root.display(), "{w}");
    }
    if let Some(conflict) = thegn_core::config::repo_overlay_conflict(&repo_root) {
        tracing::warn!(
            target: "thegn::sandbox",
            path = %repo_root.display(),
            "HALT: {conflict}"
        );
        return Some(SandboxHalt {
            env_name: "ambiguous repo overlay".to_string(),
            placement: "unknown".to_string(),
            reason: conflict,
            ask: false,
            dormant: None,
            sealed_home: false,
        });
    }
    // A worktree the user pinned to the host ("run on host" in this very
    // modal) must not re-block, as with the other halts below.
    if let Some(pe) = thegn_core::config::repo_overlay_parse_error(&repo_root)
        && !pe.selected_env.is_empty()
        && !force_host_requested(worktree)
        && let Some(envc) = cfg.env.get(&pe.selected_env)
        && !matches!(envc.placement, thegn_core::config::PlacementMode::Local)
        && cfg.env_failover_mode(&repo_root, &pe.selected_env).blocks()
    {
        tracing::warn!(
            target: "thegn::sandbox",
            path = %pe.path.display(), env = %pe.selected_env,
            "HALT: repo overlay failed to parse, dropping a non-local env selection"
        );
        return Some(SandboxHalt {
            env_name: pe.selected_env.clone(),
            placement: envc.placement.as_str().to_string(),
            reason: format!(
                "{} failed to parse ({}){OVERLAY_PARSE_DROPPED}",
                pe.path.display(),
                pe.error.lines().next().unwrap_or("").trim(),
            ),
            ask: matches!(
                cfg.env_failover_mode(&repo_root, &pe.selected_env),
                thegn_core::config::FailoverMode::Ask
            ),
            dormant: None,
            sealed_home: false,
        });
    }
    let selection = match db
        .and_then(|db| db.effective_env_selection(worktree, &repo_root.to_string_lossy()))
    {
        Ok(selection) => selection,
        Err(error) => {
            let halt = unreadable_selection_halt(worktree, &error);
            tracing::warn!(
                target: "thegn::sandbox",
                worktree,
                error = %format!("{error:#}"),
                "HALT: worktree isolation selection unreadable"
            );
            return Some(halt);
        }
    };
    let environment = if loop_safe {
        cfg.resolve_env_loop_safe(&repo_root, &loc, Path::new(worktree), &selection)
    } else {
        cfg.resolve_env(&repo_root, &loc, Path::new(worktree), &selection)
    };
    // A non-default env was SELECTED (per-worktree pin, repo `.thegn.*` overlay, or
    // `default_env`) but didn't resolve to an `[env.<name>]` table, so resolution
    // fell back to Local carrying the requested name (`unresolved_selection`). That
    // silent drop is exactly what failover-off forbids — surface it like the repo
    // overlay parse error above, BEFORE the `is_local()` early return below swallows
    // it. `env_failover_mode` falls through to the global `[sandbox] failover` for a
    // name that has no `[env.<name>]`.
    if environment.unresolved_selection {
        let mode = cfg.env_failover_mode(&repo_root, &environment.name);
        if mode.blocks() && !force_host_requested(worktree) {
            tracing::warn!(
                target: "thegn::sandbox",
                env = %environment.name,
                "HALT: selected env is not defined under [env.<name>]; selection dropped"
            );
            return Some(SandboxHalt {
                env_name: environment.name.clone(),
                placement: format!("env {}", environment.name),
                reason: unresolved_env_reason(&environment.name),
                ask: matches!(mode, thegn_core::config::FailoverMode::Ask),
                dormant: None,
                sealed_home: false,
            });
        }
    }
    if matches!(
        &environment.placement,
        thegn_core::placement::Placement::Provider(_)
    ) && let Some(refusal) = thegn_core::sandbox_floor::provider_refusal_for(
        true,
        &environment.sandbox,
        &environment.name,
        Some(worktree),
    ) {
        return Some(SandboxHalt {
            env_name: environment.name.clone(),
            placement: environment.placement.label(),
            reason: refusal.to_string(),
            ask: false,
            dormant: None,
            sealed_home: environment.sandbox.profile.hides_home(),
        });
    }
    // Local envs never halt; a worktree the user pinned to the host ("run on
    // host") must not re-block. Every failover mode surfaces a modal — `auto`
    // halts like `halt` (THE-418); only `ask` adds the run-on-host choice.
    let mode = cfg.env_failover_mode(&repo_root, &environment.name);
    if environment.placement.is_local() || !mode.blocks() || force_host_requested(worktree) {
        return None;
    }
    let ask = matches!(mode, thegn_core::config::FailoverMode::Ask);
    let placement = environment.placement.label();
    if let thegn_core::placement::Placement::Provider(_) = &environment.placement {
        let pc = &cfg.env.get(&environment.name)?.provider;
        // Token check: explicit `api_key_env`, else the provider's built-in
        // default (machine0 ⇒ MACHINE0_API_KEY). `effective_token_env` preserves
        // the SecretRef scheme; this pre-spawn check must not resolve backends.
        let var = crate::env_ui::effective_token_env(pc);
        // Never resolve `file:` or `keyring:` refs on the event loop. Those
        // backends may block, so only use direct env/literal values and an
        // already-warm presence memo here. An unknown memo does not make this
        // pre-spawn check claim the token is missing; the launch path continues
        // with its existing provider resolution behavior.
        let token_present = crate::secret::resolve_present_nonblocking(&var);
        let healthy = native_exec_healthy(&pc.provider);
        if var.is_empty() {
            tracing::debug!(
                target: "thegn::sandbox",
                env = %environment.name, %placement, provider = %pc.provider,
                token_setting = "missing", token_present, native_exec_healthy = healthy,
                exec = ?pc.exec,
                "env_halt_reason: evaluating provider env"
            );
        } else {
            tracing::debug!(
                target: "thegn::sandbox",
                env = %environment.name, %placement, provider = %pc.provider,
                token_var = %var, token_present, native_exec_healthy = healthy,
                exec = ?pc.exec,
                "env_halt_reason: evaluating provider env"
            );
        }
        if token_present == Some(false) {
            if var.is_empty() {
                tracing::warn!(target: "thegn::sandbox", env = %environment.name, "HALT: API token setting is missing");
            } else {
                tracing::warn!(target: "thegn::sandbox", env = %environment.name, token_var = %var, "HALT: API token not set");
            }
            return Some(SandboxHalt {
                env_name: environment.name.clone(),
                placement,
                reason: missing_token_reason(&environment.name, &pc.provider, &var),
                ask,
                dormant: None,
                sealed_home: false,
            });
        }
        // Connect-failure cooldown: a recent connect/auth failure (401, or an ssh
        // connect/resolve failure) marked the provider unhealthy. Failover off ⇒
        // surface the halt. Covers WSS native-exec (sprites, tracked in-process) AND
        // ssh-reached providers (machine0/fly/vps, tracked at pane-exit).
        let native_exec_tracked =
            pc.exec != ProviderExecMode::Cli && thegn_svc::provider::exec_api_by_name(&pc.provider);
        if (native_exec_tracked || thegn_core::config::ssh_reached_provider_kind(&pc.provider))
            && !healthy
        {
            tracing::warn!(target: "thegn::sandbox", env = %environment.name, provider = %pc.provider, "HALT: provider unhealthy (recent connection failure)");
            return Some(SandboxHalt {
                env_name: environment.name.clone(),
                placement,
                reason: format!(
                    "provider '{}' is unreachable or rejected authentication (recent connection failure)",
                    pc.provider
                ),
                ask,
                dormant: None,
                sealed_home: false,
            });
        }
        tracing::debug!(target: "thegn::sandbox", env = %environment.name, "env_halt_reason: provider OK, no halt");
    }
    None
}

/// Suffix of the halt reason for a repo overlay that failed to parse while it
/// was selecting a non-local env (see `env_halt_reason_with`).
const OVERLAY_PARSE_DROPPED: &str = "; the env selection was dropped";

/// Prefix of the core `repo_overlay_conflict` message (two overlay formats).
const OVERLAY_CONFLICT_PREFIX: &str = "multiple repo overlay formats are present";

/// Suffix of the halt reason for a selected env that did not resolve (see
/// `unresolved_env_reason`).
const UNRESOLVED_ENV_SUFFIX: &str = "; its selection was dropped";

/// True when the reason is the unconditional repo-overlay conflict: several
/// overlay formats are present, so failover choices cannot change the gate.
pub(crate) fn overlay_halt_is_conflict(reason: &str) -> bool {
    reason.starts_with(OVERLAY_CONFLICT_PREFIX)
}

/// The halt reason for a provider env whose API token is unavailable. An empty
/// `var` means there is nothing to resolve at all: no `api_key_env` and no
/// built-in default for the provider, so name the missing setting instead of a
/// blank variable.
fn missing_token_reason(env_name: &str, provider: &str, var: &str) -> String {
    if var.is_empty() {
        format!(
            "no api_key_env set in [env.{env_name}.provider] and provider '{provider}' has no default token variable"
        )
    } else {
        format!("API token {var}{TOKEN_UNRESOLVED_SUFFIX}")
    }
}

const TOKEN_UNRESOLVED_SUFFIX: &str = " could not be resolved";

/// True for the reason `missing_token_reason` builds for a named token source.
/// The source name is user-chosen (`api_key_env`), so its words must not be
/// read as provider evidence (a `file:/srv/balance/fly.tok` is not a funds error).
fn is_unresolved_token_reason(reason: &str) -> bool {
    reason.starts_with("API token ") && reason.ends_with(TOKEN_UNRESOLVED_SUFFIX)
}

/// An unreadable worktree selection is a typed halt: the sandbox pin cannot be
/// inferred safely, even for a local shell.
fn unreadable_selection_halt(worktree: &str, error: &anyhow::Error) -> SandboxHalt {
    let recovery = thegn_core::sandbox_floor::clear_profile_hint(worktree);
    SandboxHalt {
        env_name: "worktree isolation".into(),
        placement: worktree.to_string(),
        reason: format!(
            "thegn cannot read this worktree's isolation setting ({error:#}); refusing launch. Run `thegn doctor`, or once the database opens: {recovery}."
        ),
        ask: false,
        dormant: None,
        sealed_home: false,
    }
}

/// True when the release channel clamps the remote/provider features.
pub(crate) fn remote_features_clamped() -> bool {
    crate::channel_state::clamped(Feature::Remote)
        || crate::channel_state::clamped(Feature::Providers)
        || crate::channel_state::clamped(Feature::CloudWorkers)
}

pub(crate) fn unresolved_env_reason(name: &str) -> String {
    if remote_features_clamped() {
        format!(
            "env '{name}' is not available on the stable channel: Kubernetes ([env.{name}] placement = \"k8s\"), cloud-provider environments other than Sprites and Vercel, and agent-only cloud workers are dev-channel only, so thegn dropped it (ssh and mosh environments are stable; to use this one {}), or [env.{name}] is missing{UNRESOLVED_ENV_SUFFIX}",
            crate::channel_state::enable_hint()
        )
    } else {
        format!("env '{name}' is not defined ([env.{name}] missing){UNRESOLVED_ENV_SUFFIX}")
    }
}

/// Install hint when a halt reason says `mosh-server` is absent on the remote
/// host. `None` for any other reason.
pub(crate) fn mosh_server_hint(reason: &str) -> Option<&'static str> {
    let r = reason.to_ascii_lowercase();
    (r.contains("mosh-server")
        && (r.contains("not found") || r.contains("missing") || r.contains("absent")))
    .then_some(
        "install mosh-server on the remote host (Debian/Ubuntu: `sudo apt-get install mosh`; Fedora: `sudo dnf install mosh`; macOS: `brew install mosh`; Nix: `nix profile install nixpkgs#mosh`), or set transport = \"ssh\" on the env",
    )
}

/// remedy_text plus a `mosh-server` install hint for a remote halt whose reason
/// names the missing server.
pub(crate) fn remedy_text_for(class: HaltClass, env_name: &str, reason: &str) -> String {
    let base = remedy_text(class, env_name);
    match (class, mosh_server_hint(reason)) {
        (HaltClass::Remote, Some(hint)) => format!("{hint}; {base}"),
        _ => base,
    }
}

/// Which kind of fix a non-local halt needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HaltClass {
    ProviderAuth,
    ProviderFunds,
    Unprovisioned,
    Remote,
    LocalRuntime,
    /// The selected env has no `[env.<name>]` table (or the channel dropped it).
    UndefinedEnv,
    /// The repo `.thegn.*` overlay is ambiguous (several formats) or failed to
    /// parse while selecting a non-local env: the fix is the file, not the env.
    RepoOverlay,
}

pub(crate) fn classify_halt(placement: &str, reason: &str) -> HaltClass {
    // `unresolved_env_reason`: the selection named an env that does not resolve.
    // Match only the fixed suffix so user-controlled path/token words cannot win.
    if reason.ends_with(UNRESOLVED_ENV_SUFFIX) {
        return HaltClass::UndefinedEnv;
    }
    if overlay_halt_is_conflict(reason) || reason.ends_with(OVERLAY_PARSE_DROPPED) {
        return HaltClass::RepoOverlay;
    }
    let placement = placement.to_ascii_lowercase();
    // `Placement::label()` shapes: `local`, `ssh:<host>`, `mosh:<host>`,
    // `k8s:<pod>`, `<provider>:<id>`; some gates use a bare `provider`/`ssh`/`k8s`.
    let scheme = placement
        .split_once(':')
        .map_or(placement.as_str(), |(scheme, _)| scheme);
    if matches!(scheme, "ssh" | "mosh" | "k8s") {
        return HaltClass::Remote;
    }
    let provider = scheme == "provider"
        || (placement.contains(':')
            && scheme != "local"
            && scheme.len() > 1
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    if !provider {
        return HaltClass::LocalRuntime;
    }
    let r = reason.to_ascii_lowercase();
    if r.contains("no api_key_env set in [env.") || is_unresolved_token_reason(reason) {
        return HaltClass::ProviderAuth;
    }
    let has = |keys: &[&str]| keys.iter().any(|k| r.contains(k));
    if has(&["insufficient_funds", "available: $", "balance"]) {
        HaltClass::ProviderFunds
    } else if has(&["token", "401", "403", "unauthorized", "forbidden"]) {
        HaltClass::ProviderAuth
    } else if has(&["never been provisioned", "not provisioned", "provisioning"]) {
        HaltClass::Unprovisioned
    } else {
        HaltClass::Remote
    }
}

pub(crate) fn remedy_text(class: HaltClass, env_name: &str) -> String {
    match class {
        HaltClass::ProviderFunds => format!(
            "top up the provider account, then retry (`thegn env test {env_name}` shows the provider's answer)"
        ),
        HaltClass::ProviderAuth => format!(
            "check the provider token (`thegn env test {env_name}`; `api_key_env` in [env.{env_name}.provider])"
        ),
        HaltClass::Unprovisioned => {
            "provision it first: `thegn env up` (headless) or open it once in the TUI".to_string()
        }
        HaltClass::Remote => format!(
            "check that the host is reachable (`thegn env test {env_name}`), or choose another env (`thegn env set`)"
        ),
        HaltClass::LocalRuntime => {
            "install/start a container runtime (`thegn doctor` shows which)".to_string()
        }
        HaltClass::UndefinedEnv => format!(
            "define it (`thegn env create {env_name} …` or [env.{env_name}] in config.toml), or choose another env (`thegn env set`)"
        ),
        HaltClass::RepoOverlay => {
            "fix the repo overlay named above (keep a single `.thegn.*` file and make it parse)"
                .to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HaltClass, classify_halt, env_halt_reason, missing_token_reason, remedy_text,
        remedy_text_for, unreadable_selection_halt, unresolved_env_reason,
    };
    use crate::agent::SandboxHalt;

    fn halt(placement: &str, reason: &str, ask: bool) -> SandboxHalt {
        SandboxHalt {
            env_name: "box".into(),
            placement: placement.into(),
            reason: reason.into(),
            ask,
            dormant: None,
            sealed_home: false,
        }
    }

    #[test]
    fn pane_halts_and_names_conflicting_repo_overlay_formats() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        let toml_path = repo.path().join(".thegn.toml");
        let yaml_path = repo.path().join(".thegn.yaml");
        std::fs::write(&toml_path, "env = \"remote\"\n").unwrap();
        std::fs::write(&yaml_path, "env: remote\n").unwrap();

        let worktree = repo.path().to_string_lossy();
        let halt = env_halt_reason(&thegn_core::config::Config::default(), worktree.as_ref())
            .expect("ambiguous repo placement must halt pane admission");
        assert!(halt.reason.contains(&toml_path.display().to_string()));
        assert!(halt.reason.contains(&yaml_path.display().to_string()));
    }

    #[test]
    fn repo_overlay_halts_name_the_overlay_fix_not_a_container_runtime() {
        // Regression: an ambiguous overlay (placement `unknown`) and an overlay
        // parse error on an agent-only env (placement `agentonly`) classed as a
        // local-runtime halt, so the text told the user to install a container
        // runtime; a parse error on a provider env read keywords out of the
        // path/parse error (e.g. `token`) and gave an unrelated remedy.
        let _state = crate::testenv::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join(".thegn.toml"), "env = \"remote\"\n").unwrap();
        std::fs::write(repo.path().join(".thegn.yaml"), "env: remote\n").unwrap();
        let worktree = repo.path().to_string_lossy();
        let conflict = env_halt_reason(&thegn_core::config::Config::default(), worktree.as_ref())
            .expect("ambiguous repo placement must halt pane admission");
        assert_eq!(
            classify_halt(&conflict.placement, &conflict.reason),
            HaltClass::RepoOverlay
        );
        let text = conflict.to_string();
        assert!(!text.contains("container runtime"), "{text}");
        assert!(text.contains("fix the repo overlay"), "{text}");

        for placement in ["agent-only", "provider"] {
            let reason = format!(
                "/r/.thegn.toml failed to parse (unexpected token at line 1){}",
                super::OVERLAY_PARSE_DROPPED
            );
            assert_eq!(
                classify_halt(placement, &reason),
                HaltClass::RepoOverlay,
                "{placement}"
            );
            for ask in [false, true] {
                let text = halt(placement, &reason, ask).to_string();
                assert!(!text.contains("container runtime"), "{text}");
                assert!(!text.contains("check the provider token"), "{text}");
                assert!(text.contains("fix the repo overlay"), "{text}");
            }
        }
    }

    #[test]
    fn unresolved_token_halt_stays_auth_whatever_the_token_source_is_named() {
        // Regression: the user-chosen token source is part of the reason, so a
        // ref such as `file:/srv/balance/fly.tok` classed the halt as a funds
        // problem and told the user to top up the account.
        for var in [
            "file:/srv/balance/fly.tok",
            "file:/srv/its selection was dropped/token",
            "file:/srv/mosh-server/missing.tok",
            "env:PROVISIONING_KEY",
            "FLY_API_TOKEN",
        ] {
            let reason = missing_token_reason("fly", "fly", var);
            let class = classify_halt("fly:", &reason);
            assert_eq!(class, HaltClass::ProviderAuth, "{var}");
            let remedy = remedy_text_for(class, "fly", &reason);
            assert!(remedy.contains("check the provider token"), "{remedy}");
            assert!(!remedy.contains("top up the provider account"), "{remedy}");
            assert!(!remedy.contains("thegn env create"), "{remedy}");
            assert!(!remedy.contains("install mosh-server"), "{remedy}");
        }
    }

    #[test]
    fn misleading_overlay_path_words_do_not_change_halt_class_or_remedy() {
        // Regression: an overlay in a directory named with unresolved-env or
        // provider/funds/mosh keywords must stay RepoOverlay and get the
        // overlay remedy, not the keyword-matched remedy.
        let _state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let misleading = "its selection was dropped balance mosh-server missing \
                          no sandbox backend is ready";

        let conflict_root = base.path().join(format!("conflict {misleading}"));
        std::fs::create_dir_all(&conflict_root).unwrap();
        std::fs::write(conflict_root.join(".thegn.toml"), "env = \"remote\"\n").unwrap();
        std::fs::write(conflict_root.join(".thegn.yaml"), "env: remote\n").unwrap();
        let conflict_path = conflict_root.to_string_lossy().into_owned();
        let conflict = env_halt_reason(
            &thegn_core::config::Config::default(),
            &conflict_path,
        )
        .expect("ambiguous repo placement must halt pane admission");
        assert_eq!(conflict.placement, "unknown");
        assert_eq!(
            classify_halt(&conflict.placement, &conflict.reason),
            HaltClass::RepoOverlay
        );
        let conflict_remedy =
            remedy_text_for(HaltClass::RepoOverlay, &conflict.env_name, &conflict.reason);
        assert!(
            conflict_remedy.contains("fix the repo overlay"),
            "{conflict_remedy}"
        );
        assert!(
            !conflict_remedy.contains("check the provider token")
                && !conflict_remedy.contains("top up the provider account")
                && !conflict_remedy.contains("thegn env create")
                && !conflict_remedy.contains("install mosh-server"),
            "{conflict_remedy}"
        );

        let parse_root = base.path().join(format!("parse {misleading}"));
        std::fs::create_dir_all(&parse_root).unwrap();
        std::fs::write(
            parse_root.join(".thegn.toml"),
            "env = \"remote\"\n[[[not toml\n",
        )
        .unwrap();
        let cfg: thegn_core::config::Config = toml::from_str(
            "[sandbox]\nfailover = \"halt\"\n[env.remote]\nplacement = \"provider\"\n[env.remote.provider]\nprovider = \"machine0\"\n",
        )
        .unwrap();
        let parse_path = parse_root.to_string_lossy().into_owned();
        let parse = env_halt_reason(&cfg, &parse_path)
            .expect("malformed repo overlay selecting a remote env must halt");
        assert_eq!(parse.placement, "provider");
        assert_eq!(
            classify_halt(&parse.placement, &parse.reason),
            HaltClass::RepoOverlay
        );
        let parse_remedy =
            remedy_text_for(HaltClass::RepoOverlay, &parse.env_name, &parse.reason);
        assert!(parse_remedy.contains("fix the repo overlay"), "{parse_remedy}");
        assert!(
            !parse_remedy.contains("check the provider token")
                && !parse_remedy.contains("top up the provider account")
                && !parse_remedy.contains("thegn env create")
                && !parse_remedy.contains("install mosh-server"),
            "{parse_remedy}"
        );
    }

    #[test]
    fn mosh_install_hint_only_applies_to_remote_halts() {
        let reason = "mosh-server: command not found on the remote host";
        for class in [
            HaltClass::ProviderAuth,
            HaltClass::ProviderFunds,
            HaltClass::Unprovisioned,
            HaltClass::LocalRuntime,
            HaltClass::UndefinedEnv,
            HaltClass::RepoOverlay,
        ] {
            let text = remedy_text_for(class, "box", reason);
            assert!(!text.contains("apt-get install mosh"), "{class:?}: {text}");
        }
        let remote = remedy_text_for(HaltClass::Remote, "box", reason);
        assert!(remote.contains("apt-get install mosh"), "{remote}");
    }

    #[test]
    fn classify_halt_table() {
        use HaltClass::{LocalRuntime, ProviderAuth, ProviderFunds, Remote, Unprovisioned};
        let cases = [
            ("provider:sprites", "INSUFFICIENT_FUNDS", ProviderFunds),
            ("provider:sprites", "available: $0.00", ProviderFunds),
            ("provider:sprites", "Account Balance too low", ProviderFunds),
            ("provider:sprites", "API Token missing", ProviderAuth),
            ("provider:sprites", "HTTP 401", ProviderAuth),
            ("provider:sprites", "got 403", ProviderAuth),
            ("provider:sprites", "Unauthorized", ProviderAuth),
            ("provider:sprites", "FORBIDDEN", ProviderAuth),
            (
                "provider:sprites",
                "has never been provisioned",
                Unprovisioned,
            ),
            ("provider:sprites", "provisioning failed", Unprovisioned),
            ("provider:sprites", "timeout", Remote),
            ("PROVIDER:fly", "timeout", Remote),
            ("ssh", "refused", Remote),
            ("k8s", "refused", Remote),
            ("local", "no runtime", LocalRuntime),
            ("env box", "no runtime", LocalRuntime),
            ("sprites:sb-1", "INSUFFICIENT_FUNDS", ProviderFunds),
            ("fly:app-1", "HTTP 401", ProviderAuth),
            ("machine0:m1", "timeout", Remote),
            (
                "provider",
                "the sandbox is not provisioned yet",
                Unprovisioned,
            ),
            ("ssh:box.example", "refused", Remote),
            ("mosh:box.example", "refused", Remote),
            ("k8s:ns/pod", "refused", Remote),
            ("/home/u/wt", "x", LocalRuntime),
            ("c:\\wt", "x", LocalRuntime),
        ];
        for (placement, reason, want) in cases {
            assert_eq!(
                classify_halt(placement, reason),
                want,
                "{placement} {reason}"
            );
        }
    }

    #[test]
    fn halt_resolution_opens_the_state_database_once_for_location_root_and_selection() {
        use std::cell::Cell;

        let opens = Cell::new(0);
        let cfg = thegn_core::config::Config::default();
        assert!(
            super::env_halt_reason_with(
                &cfg,
                "/wt/check",
                || {
                    opens.set(opens.get() + 1);
                    thegn_core::db::Db::open_memory()
                },
                true,
                |_| None,
            )
            .is_none()
        );
        assert_eq!(opens.get(), 1);
    }

    #[test]
    fn provider_funds_halt_display_has_no_container_runtime() {
        let text = halt("sprites:sb-1", "INSUFFICIENT_FUNDS", false).to_string();
        assert!(!text.contains("container runtime"), "{text}");
        assert!(text.contains("top up the provider account"));
        assert!(!text.contains("backend = \"none\""));
    }

    #[test]
    fn missing_token_setting_stays_auth_even_when_env_name_contains_balance() {
        let reason = missing_token_reason("balance", "custom", "");
        let class = classify_halt("custom:instance", &reason);
        assert_eq!(class, HaltClass::ProviderAuth);
        let remedy = remedy_text_for(class, "balance", &reason);
        assert!(remedy.contains("check the provider token"), "{remedy}");
        assert!(!remedy.contains("top up the provider account"), "{remedy}");
    }

    #[test]
    fn local_halt_display_keeps_legacy_text() {
        let text = halt("local", "no runtime", false).to_string();
        assert_eq!(
            text,
            "environment 'box' (local) could not be brought up: no runtime — thegn will not \
             silently fall back to the host. Fix the env, retry, explicitly select host execution (`backend = \"none\"`, disable sandboxing, \
             set `isolation_floor = \"off\"`, or choose \"run on host\"), \
             or install/start a container runtime (`thegn doctor` shows which) ([sandbox] or \
             [env.box]) to allow it."
        );
    }

    #[test]
    fn undefined_env_halt_names_the_env_fix_not_a_container_runtime() {
        // Regression: a selection naming a missing `[env.<name>]` (placement
        // label `env <name>`) was classed as a local-runtime halt, so the modal
        // told the user to install a container runtime.
        let reason = unresolved_env_reason("box");
        for ask in [false, true] {
            let text = halt("env box", &reason, ask).to_string();
            assert!(!text.contains("container runtime"), "{text}");
            assert!(text.contains("thegn env create box"), "{text}");
        }
    }

    #[test]
    fn remedy_text_names_env() {
        assert!(remedy_text(HaltClass::Remote, "box").contains("`thegn env test box`"));
        assert!(remedy_text(HaltClass::Unprovisioned, "box").contains("thegn env up"));
    }

    #[test]
    fn unreadable_selection_is_a_typed_halt_even_for_local_worktrees() {
        let error = anyhow::anyhow!("database is locked");
        let halt = unreadable_selection_halt("/wt/a", &error);
        assert!(
            halt.reason
                .contains("thegn cannot read this worktree's isolation setting")
        );
        assert!(halt.reason.contains("thegn doctor"));
    }

    #[test]
    fn unreadable_selection_halt_names_the_read_error() {
        let halt = unreadable_selection_halt("/wt/a tree", &anyhow::anyhow!("database is locked"));

        assert!(halt.reason.contains("database is locked"));
        // The recovery route is the pin-clear command (the `set standard`
        // downgrade is the sealed-refusal hint, not this one).
        assert!(
            halt.reason
                .contains("thegn sandbox profile clear --worktree '/wt/a tree'")
        );
        assert!(!halt.ask);
    }

    #[test]
    fn mosh_server_missing_gets_an_install_hint() {
        let reason = "mosh-server: command not found on the remote host";
        let text = super::remedy_text_for(HaltClass::Remote, "box", reason);
        assert!(text.contains("apt-get install mosh"), "{text}");
        assert!(text.contains("`thegn env test box`"), "{text}");
        assert!(super::mosh_server_hint("connection refused").is_none());
        assert_eq!(
            super::remedy_text_for(HaltClass::Remote, "box", "timeout"),
            remedy_text(HaltClass::Remote, "box")
        );
    }

    #[test]
    fn cloud_worker_clamp_reaches_selected_env_diagnostic() {
        crate::channel_state::record_clamped(&[thegn_core::channel::Feature::CloudWorkers]);
        let stable = unresolved_env_reason("worker");
        assert!(stable.contains("stable channel"));
        assert!(stable.contains("THEGN_CHANNEL=dev"));
        assert!(stable.contains("Kubernetes"));
        assert!(stable.contains("agent-only cloud workers"));
        assert!(stable.contains("dev-channel only"));
        assert!(!stable.contains("beta"));
        assert_eq!(
            stable,
            "env 'worker' is not available on the stable channel: Kubernetes ([env.worker] placement = \"k8s\"), cloud-provider environments other than Sprites and Vercel, and agent-only cloud workers are dev-channel only, so thegn dropped it (ssh and mosh environments are stable; to use this one set THEGN_CHANNEL=dev), or [env.worker] is missing; its selection was dropped"
        );
    }
}
