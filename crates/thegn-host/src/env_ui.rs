//! Display snapshots for the System ▸ Environments panel section — one row per
//! configured `[env.<name>]` with its placement kind, region/size, and (for
//! managed-provider envs) whether a token resolves. Pure over the config +
//! secret backend; built off-loop by hydration into `model.panel.environments`
//! (mirroring `host_ui::host_snapshots` → `model.panel.hosts`), so the render
//! path just reads the precomputed list.

use std::fmt::Write as _;
use thegn_core::config::{Config, EnvProviderConfig, PlacementMode};

/// Build environment snapshots together with the checked worktree selection.
/// A failed selection read is shown as unavailable rather than guessing that
/// the default `local` environment is bound.
pub(crate) fn env_panel(
    cfg: &Config,
    selection: impl FnOnce() -> anyhow::Result<Option<String>>,
) -> (Vec<EnvSnapshot>, Option<String>) {
    if cfg.env.is_empty() {
        return (Vec::new(), None);
    }
    match selection() {
        Ok(bound) => (env_snapshots(cfg, bound.as_deref()), None),
        Err(error) => {
            let message = format!("{error:#}");
            tracing::debug!(target: "thegn::env", error = %message, "environment selection is unreadable");
            (env_snapshots(cfg, None), Some(message))
        }
    }
}

/// One environment as shown in the panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvSnapshot {
    pub name: String,
    /// The provider name for a `provider` placement (`fly`/`hetzner`/…), else the
    /// placement kind (`local`/`ssh`/`k8s`).
    pub kind: String,
    /// The raw placement kind (`local`/`ssh`/`k8s`/`provider`).
    pub placement: String,
    pub region: String,
    pub size: String,
    /// Whether this is the worktree's effective environment (including inherited defaults).
    pub bound: bool,
    /// `Some(true/false)` whether a token resolves for a provider env; `None` for
    /// non-provider placements (which need no token).
    pub token: Option<bool>,
    /// The bound vercel sandbox holds results not yet pulled back (set by hydration).
    pub unpulled: bool,
    /// The last copy of local changes into the bound sandbox failed (set by hydration).
    pub uncopied: bool,
    /// Sanitized-at-render config details. Never contains secret values or identity paths.
    pub detail: Vec<(String, String)>,
}

/// Build the display list for every configured env (sorted by name). Cheap: a
/// map walk + one secret probe per provider env.
pub fn env_snapshots(cfg: &Config, bound: Option<&str>) -> Vec<EnvSnapshot> {
    let mut v: Vec<EnvSnapshot> = cfg
        .env
        .iter()
        .map(|(name, e)| {
            let placement = e.placement.as_str().to_string();
            let is_provider = e.placement == PlacementMode::Provider;
            let kind = if is_provider {
                let p = e.provider.provider.trim();
                if p.is_empty() {
                    "provider".to_string()
                } else {
                    p.to_string()
                }
            } else {
                placement.clone()
            };
            let token = is_provider.then(|| {
                let key = effective_token_env(&e.provider);
                // Presence-memoized: this runs per provider env per hydration.
                !key.is_empty() && crate::secret::resolve_present_cached(&key)
            });
            let mut detail = Vec::new();
            let mode = e
                .placement_mode
                .map(|mode| format!(" ({mode})"))
                .unwrap_or_else(String::new);
            push_detail(
                &mut detail,
                "placement",
                format!("{}{mode}", e.placement.as_str()),
            );
            if is_provider {
                push_detail(&mut detail, "provider", kind.clone());
            }
            let health = match (is_provider, token) {
                (true, Some(false)) => "needs a token before it can start sandboxes".to_string(),
                (true, _) => "token present".to_string(),
                (false, _) => "no live check for this placement".to_string(),
            };
            push_detail(&mut detail, "health", health);
            push_detail(
                &mut detail,
                "last check",
                if is_provider {
                    "not recorded · press t to test the token".to_string()
                } else {
                    "not applicable".to_string()
                },
            );
            push_detail(
                &mut detail,
                "used for",
                if bound == Some(name.as_str()) {
                    "this worktree and its jobs".to_string()
                } else {
                    "not bound to this worktree · enter to use it here".to_string()
                },
            );
            push_detail(&mut detail, "host", e.host.clone());
            let target = match e.placement {
                PlacementMode::Ssh => {
                    let mut target = e.ssh.host.clone();
                    if !target.is_empty() && e.ssh.port != 22 {
                        write!(target, ":{}", e.ssh.port).expect("writing to String cannot fail");
                    }
                    if !e.ssh.jump_host.is_empty() {
                        target.push_str(if target.is_empty() { "" } else { " via " });
                        target.push_str(&e.ssh.jump_host);
                    }
                    target
                }
                PlacementMode::K8s => [
                    e.k8s.context.as_str(),
                    e.k8s.namespace.as_str(),
                    e.k8s.pod.as_str(),
                ]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("/"),
                PlacementMode::Provider => {
                    let mut target = [
                        e.provider.provider.as_str(),
                        e.provider.region.as_str(),
                        e.provider.size.as_str(),
                    ]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                    if !e.provider.template.is_empty() {
                        target.push_str(if target.is_empty() { "" } else { " " });
                        target.push_str("template ");
                        target.push_str(&e.provider.template);
                    }
                    target
                }
                PlacementMode::AgentOnly => format!("worker provider {}", e.provider.provider),
                PlacementMode::Local => String::new(),
            };
            push_detail(&mut detail, "target", target);
            push_detail(&mut detail, "data", e.data.as_str().to_string());
            let overlay = [
                e.sandbox.backend.map(|value| value.as_str().to_string()),
                e.sandbox.image.clone(),
                e.sandbox.profile.map(|value| value.as_str().to_string()),
            ]
            .into_iter()
            .flatten()
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
            push_detail(&mut detail, "sandbox", overlay);
            push_detail(
                &mut detail,
                "failover",
                e.failover
                    .map(|value| value.as_str().to_string())
                    .unwrap_or_else(|| "inherit · follows the default failover".to_string()),
            );
            let key = effective_token_env(&e.provider);
            if is_provider && !key.is_empty() {
                push_detail(
                    &mut detail,
                    "token",
                    format!(
                        "{} · {key}",
                        if token == Some(true) {
                            "present"
                        } else {
                            "missing"
                        }
                    ),
                );
            }
            if is_provider && e.provider.provider.trim() == "vercel" {
                let disclosure =
                    thegn_core::vercel::creds::disclosure(e.provider.model_credentials);
                push_detail(
                    &mut detail,
                    "credentials",
                    format!("{} · sends: {}", disclosure.mode, disclosure.leaves_machine),
                );
            } else if is_provider && e.provider.provider.trim() == "sprites" {
                if !e.provider.model_credentials_is_explicit() {
                    push_detail(
                        &mut detail,
                        "credentials",
                        format!(
                            "unset · asks once per project at the first launch; set model_credentials = \"upload\" or \"none\" in [env.{name}.provider]"
                        ),
                    );
                } else {
                    let mode = e.provider.model_credentials;
                    push_detail(
                        &mut detail,
                        "credentials",
                        format!(
                            "{} · sends: {}",
                            mode,
                            thegn_core::provider_credentials::sprites_disclosure(mode)
                        ),
                    );
                }
            }
            EnvSnapshot {
                name: name.clone(),
                kind,
                placement,
                region: e.provider.region.clone(),
                size: e.provider.size.clone(),
                bound: bound == Some(name.as_str()),
                token,
                unpulled: false,
                uncopied: false,
                detail,
            }
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

/// Flag the bound vercel env whose sandbox holds unpulled results. Runs in the
/// hydration producer (off-loop: it reads the worktree binding and a marker file).
pub(crate) fn mark_unpulled(envs: &mut [EnvSnapshot], cfg: &Config, worktree: &str) {
    for env in envs.iter_mut().filter(|e| e.bound && e.kind == "vercel") {
        if crate::vercel_pull_marker::is_marked_for_worktree(cfg, worktree, &env.name) {
            env.unpulled = true;
            push_detail(
                &mut env.detail,
                "results",
                "not pulled (p to pull)".to_string(),
            );
        }
    }
}

/// Flag the bound provider env whose sandbox is missing local commits and edits.
/// Runs in the hydration producer (off-loop: it reads the state DB).
pub(crate) fn mark_uncopied(envs: &mut [EnvSnapshot], db: &thegn_core::db::Db, worktree: &str) {
    for env in envs
        .iter_mut()
        .filter(|e| e.bound && e.placement == "provider")
    {
        if let Some(message) = crate::parity::uncopied_message(db, worktree) {
            env.uncopied = true;
            push_detail(&mut env.detail, "local changes", message);
        }
    }
}

/// `p` applies when the selected or the bound env is a vercel env with unpulled results.
pub(crate) fn pull_available(envs: &[EnvSnapshot], cursor: usize) -> bool {
    let is_pending = |e: &EnvSnapshot| e.kind == "vercel" && e.unpulled;
    envs.get(cursor).is_some_and(is_pending) || envs.iter().any(|e| e.bound && is_pending(e))
}

fn push_detail(detail: &mut Vec<(String, String)>, label: &str, value: String) {
    if !value.is_empty() {
        detail.push((label.to_string(), value));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BindDecision {
    NoWorktree,
    AlreadyBound,
    Bind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BindAction {
    Confirm {
        name: String,
        from: String,
        to: String,
    },
    Bind {
        name: String,
        worktree: String,
    },
    Status(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfirmBindDecision {
    Bind { worktree: String, name: String },
    Status(String),
}

pub(crate) fn placement_change(
    envs: &[EnvSnapshot],
    target: &EnvSnapshot,
) -> Option<(String, String)> {
    let from = envs
        .iter()
        .find(|env| env.bound)
        .map_or("local", |env| env.placement.as_str());
    (from != target.placement).then(|| (from.to_string(), target.placement.clone()))
}

pub(crate) fn bind_action(
    envs: &[EnvSnapshot],
    cursor: usize,
    worktree: &str,
    selection_error: Option<&str>,
) -> BindAction {
    let Some(env) = envs.get(cursor) else {
        return BindAction::Status("no environment selected".to_string());
    };
    if worktree.trim().is_empty() {
        return BindAction::Status("no active worktree to bind (open one first)".to_string());
    }
    if selection_error.is_some() {
        return BindAction::Status("cannot bind env: this worktree's environment selection could not be read; retry once the state database is readable".to_string());
    }
    match bind_decision(env, worktree) {
        BindDecision::NoWorktree => {
            BindAction::Status("no active worktree to bind (open one first)".to_string())
        }
        BindDecision::AlreadyBound => BindAction::Status(already_bound_status(env)),
        BindDecision::Bind => match placement_change(envs, env) {
            Some((from, to)) => BindAction::Confirm {
                name: env.name.clone(),
                from,
                to,
            },
            None => BindAction::Bind {
                name: env.name.clone(),
                worktree: worktree.to_string(),
            },
        },
    }
}

pub(crate) fn bind_decision(env: &EnvSnapshot, worktree: &str) -> BindDecision {
    if worktree.trim().is_empty() {
        BindDecision::NoWorktree
    } else if env.bound {
        BindDecision::AlreadyBound
    } else {
        BindDecision::Bind
    }
}

fn already_bound_status(env: &EnvSnapshot) -> String {
    format!(
        "env '{}' is already this worktree's effective env",
        env.name
    )
}

pub(crate) fn spawn_bind(
    worktree: String,
    name: String,
    refresh_tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: termwiz::terminal::TerminalWaker,
) {
    let toast = refresh_tx.clone();
    let refresh = refresh_tx;
    drop(tokio::task::spawn_blocking(move || {
        use thegn_core::notification::Priority;
        let (message, priority) = match thegn_core::db::Db::open() {
            Ok(db) => bind_env_blocking(&db, &worktree, &name),
            Err(error) => (format!("bind failed: {error}"), Priority::Alert),
        };
        if let Err(error) = toast.send(crate::hydrate::RefreshKind::Toast { message, priority }) {
            tracing::debug!(target: "thegn::env", %error, "bind toast consumer is gone");
        }
        if let Err(error) = refresh.send(crate::hydrate::RefreshKind::Model) {
            tracing::debug!(target: "thegn::env", %error, "bind model refresh consumer is gone");
        }
        if let Err(error) = waker.wake() {
            tracing::debug!(target: "thegn::env", %error, "bind wake failed");
        }
    }));
}

/// Run `thegn env pull --worktree <worktree>` as a waited-on child (explicit
/// user key, so it may resume the sandbox), then toast the outcome and refresh.
fn spawn_pull(
    worktree: String,
    refresh_tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: termwiz::terminal::TerminalWaker,
) {
    thegn_core::thread_name::spawn_named("thegn-vx-pull", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility); // Utility: user-requested pull.
        use thegn_core::notification::Priority;
        let (message, priority) = match run_pull_child(&worktree) {
            Ok(()) => ("pulled".to_string(), Priority::Info),
            Err(error) => (error, Priority::Alert),
        };
        let _ = refresh_tx.send(crate::hydrate::RefreshKind::Toast { message, priority }); // best-effort: the consumer may be gone
        let _ = refresh_tx.send(crate::hydrate::RefreshKind::Model); // best-effort: as above
        let _ = waker.wake(); // best-effort: waker pulse
    });
}

#[expect(clippy::disallowed_methods)]
fn run_pull_child(worktree: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("pull failed: {e}"))?;
    let out = std::process::Command::new(exe)
        .args(pull_child_args(worktree))
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("pull failed: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    Err(pull_failure_message(
        &out.status.to_string(),
        &String::from_utf8_lossy(&out.stderr),
    ))
}

/// The `thegn env pull` argv for `worktree`: the `--worktree=` flag (the bare
/// positional is a hidden deprecated spelling, and a value starting with `-`
/// would parse as a flag there).
fn pull_child_args(worktree: &str) -> [String; 3] {
    [
        "env".to_string(),
        "pull".to_string(),
        format!("--worktree={worktree}"),
    ]
}

/// The toast for a failed pull child: its last non-empty stderr line, else its
/// exit status (a child killed by a signal, or one that failed silently, must
/// not produce a bare `pull failed:`).
fn pull_failure_message(status: &str, stderr: &str) -> String {
    match stderr.lines().rev().map(str::trim).find(|l| !l.is_empty()) {
        Some(tail) => format!("pull failed: {tail}"),
        None => format!("pull failed: thegn env pull exited with {status}"),
    }
}

pub(crate) fn confirm_bind(
    arg: &str,
    envs: &[EnvSnapshot],
    active_worktree: &str,
    refresh_tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: termwiz::terminal::TerminalWaker,
) -> String {
    match confirm_bind_decision(arg, envs, active_worktree) {
        ConfirmBindDecision::Status(status) => status,
        ConfirmBindDecision::Bind { worktree, name } => {
            spawn_bind(worktree, name.clone(), refresh_tx, waker);
            format!("binding env '{name}'…")
        }
    }
}

fn confirm_bind_decision(
    arg: &str,
    envs: &[EnvSnapshot],
    active_worktree: &str,
) -> ConfirmBindDecision {
    let (worktree, name) = match arg.split_once('\u{1f}') {
        Some((worktree, name))
            if !worktree.is_empty() && !name.is_empty() && !name.contains('\u{1f}') =>
        {
            (worktree, name)
        }
        _ => {
            return ConfirmBindDecision::Status(
                "cannot bind env: invalid confirmation".to_string(),
            );
        }
    };
    if worktree != active_worktree {
        return ConfirmBindDecision::Status("cannot bind env: active worktree changed".to_string());
    }
    let Some(env) = envs.iter().find(|env| env.name == name) else {
        return ConfirmBindDecision::Status(format!(
            "cannot bind env '{name}': it is no longer configured"
        ));
    };
    if env.bound {
        return ConfirmBindDecision::Status(already_bound_status(env));
    }
    ConfirmBindDecision::Bind {
        worktree: worktree.to_string(),
        name: name.to_string(),
    }
}

pub(crate) fn bind_env_blocking(
    db: &thegn_core::db::Db,
    worktree: &str,
    env: &str,
) -> (String, thegn_core::notification::Priority) {
    use thegn_core::notification::Priority;
    use thegn_core::store::WorkspaceStore;

    match db.set_worktree_env(worktree, env) {
        Ok(()) => (
            format!("bound env '{env}' to this worktree"),
            Priority::Info,
        ),
        Err(error) => (format!("bind failed: {error}"), Priority::Alert),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TestDecision {
    NotProvider(String),
    /// The panel row outlived its `[env.<name>]` table (removed, or config
    /// reloaded before hydration refreshed the snapshot): nothing to test.
    Vanished(String),
    Provider,
}

pub(crate) fn test_decision(env: &EnvSnapshot, cfg: &Config) -> TestDecision {
    if env.placement == "provider" {
        if cfg.env.contains_key(&env.name) {
            TestDecision::Provider
        } else {
            TestDecision::Vanished(format!("env '{}' is no longer configured", env.name))
        }
    } else {
        TestDecision::NotProvider(format!(
            "env '{}' is a {} env — `t` tests provider tokens only",
            env.name, env.placement
        ))
    }
}

/// The SecretRef (or bare env-var name) a provider env's token resolves from:
/// the explicit `api_key_env`, else the provider's built-in default. The single
/// source of truth for the per-provider default token var (also consulted by
/// `env_halt_reason` so its halt modal names the RIGHT var — a machine0 env must
/// report `MACHINE0_API_KEY`, not the old hardcoded `SPRITES_TOKEN`).
pub(crate) fn effective_token_env(pc: &EnvProviderConfig) -> String {
    let k = pc.api_key_env.trim();
    if !k.is_empty() {
        return k.to_string();
    }
    match pc.provider.trim() {
        "sprites" => "SPRITES_TOKEN".to_string(),
        "fly" => "FLY_API_TOKEN".to_string(),
        "machine0" => "MACHINE0_API_KEY".to_string(),
        "vercel" => "VERCEL_TOKEN".to_string(),
        p => thegn_svc::vps::VpsKind::parse(p)
            .map(|k| k.token_env_default().to_string())
            .unwrap_or_default(),
    }
}

/// The CONFIRMED env removal (the `env-remove` menu tag): delete the global
/// `[env.<name>]` table from config.toml and forget the token thegn stored for
/// it (keyring + secrets file) only when that removed table's `api_key_env`
/// names a credential this env owns and no surviving config field still
/// references it. Returns the user-facing toast.
pub(crate) fn remove_env_confirmed(
    name: &str,
    refresh_tx: &tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
) -> String {
    let path = Config::path();
    let status = remove_env_confirmed_with(
        name,
        |name| {
            thegn_core::config_write::remove_env_with_token_ref(&path, name)
                .map_err(|error| error.to_string())
        },
        || Config::try_load_reference_views(&thegn_core::config::ProcessEnv, None),
        crate::secret::forget_with_report,
    );
    let _ = refresh_tx.send(crate::hydrate::RefreshKind::Model); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
    status
}

fn remove_env_confirmed_with(
    name: &str,
    remove_config: impl FnOnce(&str) -> Result<Option<String>, String>,
    surviving_config: impl FnOnce() -> Result<Vec<Config>, String>,
    forget_secret: impl FnOnce(&str) -> crate::secret::ForgetReport,
) -> String {
    let token_ref = match remove_config(name) {
        Ok(token_ref) => token_ref,
        Err(error) => return format!("remove failed: {error}"),
    };
    match forget_removed_env_token(name, token_ref, surviving_config, forget_secret) {
        Ok(status) | Err(status) => status,
    }
}

/// After the global `[env.<name>]` table is removed, forget the token thegn
/// stored for it: only when this env owns the account `token_ref` names and no
/// surviving config field references it. `Err` carries the status, with its
/// retry command, when the stored token may remain.
pub(crate) fn forget_removed_env_token(
    name: &str,
    token_ref: Option<String>,
    surviving_config: impl FnOnce() -> Result<Vec<Config>, String>,
    forget_secret: impl FnOnce(&str) -> crate::secret::ForgetReport,
) -> Result<String, String> {
    // No token reference in the removed global table (or a non-provider env):
    // there is nothing thegn stored for this env to forget.
    let Some(token_ref) = token_ref else {
        return Ok(format!("removed env '{name}'"));
    };
    let account = match surviving_config() {
        // Every view (the global file alone, and merged with the active
        // profile) must leave the account unreferenced.
        Ok(views) => views
            .iter()
            .map(|cfg| crate::secret::env_token_account_for_removal(name, &token_ref, cfg))
            .collect::<Option<Vec<_>>>()
            .and_then(|accounts| accounts.into_iter().next()),
        Err(error) => {
            tracing::warn!(
                target: "thegn::env",
                %error,
                "could not read surviving config; preserving env token"
            );
            // Only an account this env owns needs cleanup; report it as
            // unverified rather than as a clean removal.
            return if crate::secret::env_token_account(name, &token_ref).is_some() {
                Err(format!(
                    "the stored token was kept because surviving config could not be read \
                     ({error}); verify nothing else references it before removing it"
                ))
            } else {
                Ok(format!("removed env '{name}'"))
            };
        }
    };
    match account {
        Some(account) => removed_env_status(name, &account, &forget_secret(&account)),
        // The token comes from a variable, a user file, a literal, a shared
        // account, or a credential thegn did not create for this env: leave it
        // alone.
        None => Ok(format!("removed env '{name}'")),
    }
}

/// The status line for a removed env, given how its stored token's removal went:
/// `Err` when the token may remain.
fn removed_env_status(
    name: &str,
    account: &str,
    report: &crate::secret::ForgetReport,
) -> Result<String, String> {
    use crate::secret::{ForgetFileOutcome, ForgetKeyringOutcome};
    let mut has_problems = false;
    match &report.keyring {
        ForgetKeyringOutcome::Removed => {}
        ForgetKeyringOutcome::Failed(error) => {
            tracing::warn!(target: "thegn::secret", %error, "keyring secret removal failed");
            has_problems = true;
        }
        ForgetKeyringOutcome::OutcomeUnknown => {
            tracing::warn!(target: "thegn::secret", "keyring secret removal outcome is unknown");
            has_problems = true;
        }
    }
    if let ForgetFileOutcome::Failed(error) = &report.file {
        tracing::warn!(target: "thegn::secret", %error, "refused file-backed secret removal");
        has_problems = true;
    }
    if !has_problems {
        Ok(format!("removed env '{name}' (token forgotten)"))
    } else {
        Err(format!(
            "secret may remain; retry: thegn secret rm -- {}",
            shell_quote(account)
        ))
    }
}

/// Quote one secret account as a POSIX shell argument for the suggested retry command.
fn shell_quote(name: &str) -> String {
    format!("'{}'", name.replace('\'', "'\\''"))
}

/// Handle an action key on the `Environments` panel row at `cursor`:
/// - **Enter** — bind this env to the active worktree off-loop.
/// - **x** — CONFIRM, then remove the global `[env.<name>]` from config and
///   forget its stored token only when thegn created it for this env and no
///   surviving config field references it. The confirm is non-negotiable:
///   removal may delete a provider credential, which one stray keystroke must
///   not do.
/// - **t** — test provider envs off-loop (a `list()` call); the outcome
///   pops as a toast where the user is looking (and is logged to System ▸
///   Logs; blocking the render loop is not acceptable).
///
/// Returns `true` when the key was consumed. `n` (add) is handled by the loop
/// (it owns the wizard modal).
#[allow(clippy::too_many_arguments)]
pub fn panel_key(
    key: &termwiz::input::KeyCode,
    cursor: usize,
    model: &mut crate::chrome::FrameModel,
    cfg: &Config,
    worktree: &str,
    refresh_tx: &tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: &termwiz::terminal::TerminalWaker,
    wizard: &mut Option<crate::env_wizard::EnvWizard>,
    active_menu: &mut Option<crate::menu::MenuOverlay>,
) -> bool {
    use termwiz::input::KeyCode;
    // `n` opens the Add-environment wizard (no cursor row needed).
    if matches!(key, KeyCode::Char('n')) {
        *wizard = Some(crate::env_wizard::EnvWizard::new(cfg));
        return true;
    }
    let Some(env) = model.panel.environments.get(cursor).cloned() else {
        return false;
    };
    match key {
        KeyCode::Enter => {
            match bind_action(
                &model.panel.environments,
                cursor,
                worktree,
                model.panel.environments_error.as_deref(),
            ) {
                BindAction::Status(status) => model.status = status,
                BindAction::Bind { name, worktree } => {
                    model.status = format!("binding env '{name}'…");
                    spawn_bind(worktree, name, refresh_tx.clone(), waker.clone());
                }
                BindAction::Confirm { name, from, to } => {
                    *active_menu = Some(crate::menu::confirm_menu(
                        format!("bind env '{name}'?"),
                        format!(
                            "Moves this worktree's new panes from {from} to {to} placement. Running panes stay where they are."
                        ),
                        "env-bind",
                        format!("{worktree}\u{1f}{name}"),
                        false,
                    ));
                }
            };
            true
        }
        KeyCode::Char('x') => {
            *active_menu = Some(crate::menu::confirm_menu(
                format!("remove env '{}'?", env.name),
                "Deletes the global [env.*] table from config.toml. Forgets its \
                 stored provider token only when thegn created it for this env \
                 and no other config field still references that account; \
                 variable, user-file, literal and shared credentials are kept. \
                 Worktrees bound to this env fall back per their failover \
                 setting."
                    .to_string(),
                "env-remove",
                env.name.clone(),
                true,
            ));
            true
        }
        KeyCode::Char('p') => {
            if !pull_available(&model.panel.environments, cursor) {
                return false;
            }
            model.status = "pulling results…".to_string();
            spawn_pull(worktree.to_string(), refresh_tx.clone(), waker.clone());
            true
        }
        KeyCode::Char('t') => {
            let Some(pc) = env_test_provider(&env, cfg, &mut model.status) else {
                return true;
            };
            model.status = format!("testing env '{}'…", env.name);
            let name = env.name.clone();
            let toast = refresh_tx.clone();
            let wk = waker.clone();
            // Off-loop: a provider `list()` can take seconds; never block the frame.
            thegn_core::thread_name::spawn_named("thegn-env-test", move || {
                crate::platform::qos::set_self(crate::platform::qos::Qos::Utility); // Utility: user-requested provider reachability test.
                use thegn_core::notification::Priority;
                // The outcome pops as a toast where the user is looking; the
                // log line stays for history (System ▸ Logs).
                let (message, priority) =
                    match crate::provider_factory::provider_for_named(&pc, &name) {
                        Some(p) => {
                            match crate::agent::block_on_provider(|| async { p.list().await }) {
                                Ok(list) => {
                                    let m = format!(
                                        "env {name}: reachable — {} managed sandbox(es)",
                                        list.len()
                                    );
                                    thegn_core::msg::info(&m);
                                    (m, Priority::Info)
                                }
                                Err(e) => {
                                    let m = format!("env {name}: test failed: {e}");
                                    thegn_core::msg::warn(&m);
                                    (m, Priority::Alert)
                                }
                            }
                        }
                        None => {
                            let m = format!("env {name}: no API provider (or token unresolved)");
                            thegn_core::msg::warn(&m);
                            (m, Priority::Alert)
                        }
                    };
                let _ = toast.send(crate::hydrate::RefreshKind::Toast { message, priority }); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                let _ = wk.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
            });
            true
        }
        _ => false,
    }
}

/// Resolve the provider for the panel's `t` handler. Non-provider and stale
/// rows update status synchronously and must never leave a pending test label.
fn env_test_provider(
    env: &EnvSnapshot,
    cfg: &Config,
    status: &mut String,
) -> Option<EnvProviderConfig> {
    match (test_decision(env, cfg), cfg.env.get(&env.name)) {
        (TestDecision::Provider, Some(envc)) => Some(envc.provider.clone()),
        (TestDecision::NotProvider(message) | TestDecision::Vanished(message), _) => {
            *status = message;
            None
        }
        (TestDecision::Provider, None) => {
            *status = format!("env '{}' is no longer configured", env.name);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider_env(
        provider: &str,
        api_key_env: &str,
        region: &str,
    ) -> thegn_core::config::EnvConfig {
        thegn_core::config::EnvConfig {
            placement: PlacementMode::Provider,
            provider: EnvProviderConfig {
                api_version: None,
                provider: provider.into(),
                api_key_env: api_key_env.into(),
                region: region.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn snapshot(name: &str, placement: &str, bound: bool) -> EnvSnapshot {
        EnvSnapshot {
            name: name.to_string(),
            kind: placement.to_string(),
            placement: placement.to_string(),
            region: String::new(),
            size: String::new(),
            bound,
            token: None,
            unpulled: false,
            uncopied: false,
            detail: Vec::new(),
        }
    }

    #[test]
    fn placement_change_detects_local_to_provider_and_ignores_same_placement() {
        let provider = snapshot("provider", "provider", false);
        assert_eq!(
            placement_change(&[], &provider),
            Some(("local".into(), "provider".into()))
        );
        let envs = [
            snapshot("bound", "local", true),
            snapshot("local", "local", false),
        ];
        assert_eq!(placement_change(&envs, &envs[1]), None);
    }

    #[test]
    fn enter_on_placement_changing_env_opens_bind_confirm() {
        let envs = [
            snapshot("a", "local", true),
            snapshot("b", "provider", false),
        ];
        assert_eq!(
            bind_action(&envs, 1, "/worktree", None),
            BindAction::Confirm {
                name: "b".into(),
                from: "local".into(),
                to: "provider".into(),
            }
        );
    }

    #[test]
    fn env_panel_reports_an_unreadable_selection_and_marks_nothing_bound() {
        let mut cfg = Config::default();
        cfg.env
            .insert("a".into(), thegn_core::config::EnvConfig::default());
        cfg.env.insert("b".into(), provider_env("fly", "", ""));

        let (snapshots, error) = env_panel(&cfg, || Err(anyhow::anyhow!("database is locked")));

        assert!(snapshots.iter().all(|snapshot| !snapshot.bound));
        assert!(
            snapshots
                .iter()
                .all(|snapshot| !snapshot.detail.iter().any(|(key, _)| key == "bound"))
        );
        assert!(error.is_some_and(|message| message.contains("database is locked")));
    }

    #[test]
    fn env_panel_does_not_read_the_selection_without_envs() {
        assert_eq!(
            env_panel(&Config::default(), || panic!("must not read")),
            (Vec::new(), None)
        );
    }

    #[test]
    fn env_panel_marks_the_bound_env_when_the_read_succeeds() {
        let mut cfg = Config::default();
        cfg.env
            .insert("a".into(), thegn_core::config::EnvConfig::default());
        cfg.env.insert("b".into(), provider_env("fly", "", ""));

        let (snapshots, error) = env_panel(&cfg, || Ok(Some("b".into())));

        assert_eq!(error, None);
        assert!(!snapshots[0].bound);
        assert!(snapshots[1].bound);
    }

    #[test]
    fn enter_refuses_to_rebind_while_the_selection_is_unreadable() {
        let envs = [
            snapshot("a", "local", false),
            snapshot("b", "provider", false),
        ];

        assert!(matches!(
            bind_action(&envs, 1, "/worktree", Some("database is locked")),
            BindAction::Status(status) if status.contains("could not be read")
        ));
        assert!(matches!(
            bind_action(&envs, 1, "/worktree", None),
            BindAction::Confirm { .. }
        ));
        assert!(matches!(
            bind_action(&envs, 1, "", Some("database is locked")),
            BindAction::Status(status) if status.contains("no active worktree")
        ));
    }

    #[test]
    fn confirm_bind_refuses_a_vanished_env_or_switched_worktree() {
        let envs = [snapshot("a", "local", false)];
        assert!(matches!(
            confirm_bind_decision("/worktree\u{1f}gone", &envs, "/worktree"),
            ConfirmBindDecision::Status(message) if message.contains("no longer configured")
        ));
        assert!(matches!(
            confirm_bind_decision("/old\u{1f}a", &envs, "/new"),
            ConfirmBindDecision::Status(message) if message.contains("worktree changed")
        ));
    }

    #[test]
    fn snapshots_sorted_and_classify_kind_and_token() {
        let mut cfg = Config::default();
        // A provider env with a token env var set (present).
        // SAFETY: single-threaded test, unique name.
        unsafe { std::env::set_var("TG_ENVUI_TOK", "x") };
        cfg.env
            .insert("z-fly".into(), provider_env("fly", "TG_ENVUI_TOK", "iad"));
        // A local env (no token concept).
        cfg.env
            .insert("a-local".into(), thegn_core::config::EnvConfig::default());

        let snaps = env_snapshots(&cfg, None);
        // Sorted by name.
        assert_eq!(snaps[0].name, "a-local");
        assert_eq!(snaps[0].placement, "local");
        assert_eq!(snaps[0].token, None, "local needs no token");
        assert_eq!(snaps[1].name, "z-fly");
        assert_eq!(snaps[1].kind, "fly");
        assert_eq!(snaps[1].region, "iad");
        assert_eq!(snaps[1].token, Some(true), "token env var is set");
        // SAFETY: single-threaded test, unique name.
        unsafe { std::env::remove_var("TG_ENVUI_TOK") };
    }

    #[test]
    fn provider_env_without_token_reports_false() {
        let mut cfg = Config::default();
        // api_key_env points at an unset var → token missing.
        cfg.env.insert(
            "h".into(),
            provider_env("hetzner", "TG_ENVUI_DEFINITELY_UNSET", ""),
        );
        assert_eq!(env_snapshots(&cfg, None)[0].token, Some(false));
    }

    #[test]
    fn snapshots_mark_the_bound_env() {
        let mut cfg = Config::default();
        cfg.env.insert(
            "a".into(),
            thegn_core::config::EnvConfig {
                placement: PlacementMode::Local,
                ..Default::default()
            },
        );
        cfg.env.insert("b".into(), provider_env("fly", "", ""));

        let snaps = env_snapshots(&cfg, Some("b"));
        assert!(!snaps[0].bound);
        assert!(snaps[1].bound);
    }

    #[test]
    fn env_snapshot_detail_names_target_and_token_env_never_the_value() {
        let mut cfg = Config::default();
        cfg.env.insert(
            "ssh".into(),
            thegn_core::config::EnvConfig {
                placement: PlacementMode::Ssh,
                ssh: thegn_core::config::EnvSshConfig {
                    host: "box".into(),
                    port: 2222,
                    jump_host: "bastion".into(),
                    identity: "/home/u/.ssh/id_x".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        cfg.env.insert(
            "provider".into(),
            provider_env("fly", "THEGN_ENV_DETAIL_TEST_TOKEN_810", "west"),
        );
        cfg.env.insert("local".into(), Default::default());

        let snapshots = env_snapshots(&cfg, None);
        let ssh = snapshots.iter().find(|env| env.name == "ssh").unwrap();
        assert!(
            ssh.detail
                .iter()
                .any(|row| row == &("target".into(), "box:2222 via bastion".into()))
        );
        let provider = snapshots.iter().find(|env| env.name == "provider").unwrap();
        let token = provider
            .detail
            .iter()
            .find(|(label, _)| label == "token")
            .unwrap();
        assert!(matches!(
            token.1.as_str(),
            "missing · THEGN_ENV_DETAIL_TEST_TOKEN_810"
                | "present · THEGN_ENV_DETAIL_TEST_TOKEN_810"
        ));
        assert!(
            !ssh.detail
                .iter()
                .any(|(_, value)| value.contains("/home/u/.ssh/id_x"))
        );
        let local = snapshots.iter().find(|env| env.name == "local").unwrap();
        assert!(!local.detail.iter().any(|(label, _)| label == "target"));
    }

    #[test]
    fn env_snapshot_detail_expands_provider_health_usage_and_failover() {
        let mut cfg = Config::default();
        cfg.env.insert(
            "sp".into(),
            provider_env("sprites", "THEGN_ENV_DETAIL_TEST_TOKEN_2747", ""),
        );
        cfg.env.insert("local".into(), Default::default());

        let snapshots = env_snapshots(&cfg, Some("sp"));
        let value = |env: &EnvSnapshot, label: &str| {
            env.detail
                .iter()
                .find(|(key, _)| key == label)
                .map(|(_, value)| value.clone())
        };
        let sp = snapshots.iter().find(|env| env.name == "sp").unwrap();
        assert_eq!(value(sp, "provider").as_deref(), Some("sprites"));
        assert!(matches!(
            value(sp, "health").as_deref(),
            Some("token present" | "needs a token before it can start sandboxes")
        ));
        assert!(value(sp, "last check").is_some_and(|v| v.contains("press t")));
        assert_eq!(
            value(sp, "used for").as_deref(),
            Some("this worktree and its jobs")
        );
        assert!(value(sp, "failover").is_some_and(|v| v.starts_with("inherit · ")));
        assert!(value(sp, "credentials").is_some());
        assert!(
            value(sp, "bound").is_none(),
            "bound is folded into used for"
        );

        let local = snapshots.iter().find(|env| env.name == "local").unwrap();
        assert!(value(local, "provider").is_none());
        assert_eq!(
            value(local, "health").as_deref(),
            Some("no live check for this placement")
        );
        assert!(value(local, "used for").is_some_and(|v| v.starts_with("not bound")));
    }

    #[test]
    fn bind_decision_skips_the_already_bound_env() {
        let env = EnvSnapshot {
            name: "dev".into(),
            kind: "local".into(),
            placement: "local".into(),
            region: String::new(),
            size: String::new(),
            bound: true,
            token: None,
            unpulled: false,
            uncopied: false,
            detail: Vec::new(),
        };
        assert_eq!(bind_decision(&env, "/wt"), BindDecision::AlreadyBound);
        assert_eq!(bind_decision(&env, ""), BindDecision::NoWorktree);
    }

    #[test]
    fn already_bound_status_describes_the_effective_env() {
        let env = EnvSnapshot {
            name: "dev".into(),
            kind: "local".into(),
            placement: "local".into(),
            region: String::new(),
            size: String::new(),
            bound: true,
            token: None,
            unpulled: false,
            uncopied: false,
            detail: Vec::new(),
        };

        assert_eq!(
            already_bound_status(&env),
            "env 'dev' is already this worktree's effective env"
        );
    }

    #[test]
    fn bind_env_blocking_writes_the_pin() {
        use thegn_core::store::WorkspaceStore;
        let db = thegn_core::db::Db::open_memory().unwrap();

        let (status, priority) = bind_env_blocking(&db, "/wt/x", "dev");
        assert!(status.contains("bound env 'dev'"));
        assert_eq!(priority, thegn_core::notification::Priority::Info);
        assert_eq!(db.worktree_env("/wt/x").unwrap().as_deref(), Some("dev"));
    }

    #[test]
    fn removed_env_status_reports_a_token_that_was_not_forgotten() {
        // Regression: the status always claimed "(token forgotten)", even when
        // the keyring or secrets-file removal failed or timed out.
        use crate::secret::{ForgetFileOutcome, ForgetKeyringOutcome, ForgetReport};
        let ok = ForgetReport {
            keyring: ForgetKeyringOutcome::Removed,
            file: ForgetFileOutcome::Absent,
        };
        assert_eq!(
            removed_env_status("fly", "fly", &ok),
            Ok("removed env 'fly' (token forgotten)".to_string())
        );
        for report in [
            ForgetReport {
                keyring: ForgetKeyringOutcome::Failed("locked".into()),
                file: ForgetFileOutcome::Removed,
            },
            ForgetReport {
                keyring: ForgetKeyringOutcome::OutcomeUnknown,
                file: ForgetFileOutcome::Absent,
            },
            ForgetReport {
                keyring: ForgetKeyringOutcome::Removed,
                file: ForgetFileOutcome::Failed("denied".into()),
            },
        ] {
            let status = remove_env_confirmed_with(
                "fly",
                |_| Ok(Some("keyring:fly".into())),
                || Ok(vec![Config::default()]),
                |_| report,
            );
            assert!(status.starts_with("secret may remain; retry:"), "{status}");
            assert!(!status.contains("token forgotten"), "{status}");
            assert!(status.contains("thegn secret rm -- 'fly'"), "{status}");
        }
        let report = ForgetReport {
            keyring: ForgetKeyringOutcome::OutcomeUnknown,
            file: ForgetFileOutcome::Absent,
        };
        let visible = remove_env_confirmed_with(
            "team dev",
            |_| Ok(Some("keyring:team dev".into())),
            || Ok(vec![Config::default()]),
            |_| report,
        );
        assert_eq!(
            visible,
            "secret may remain; retry: thegn secret rm -- 'team dev'"
        );
        assert!(
            visible.chars().count() <= 60,
            "toast is fully visible: {visible}"
        );
    }

    #[test]
    fn remove_forgets_the_account_the_env_token_ref_names_not_the_env_name() {
        // Regression: `x` forgot the secret account named after the env, while
        // `thegn env create` stores the token under a per-attempt account the
        // env's `api_key_env` names, so the token stayed and the toast lied.
        use crate::secret::{ForgetFileOutcome, ForgetKeyringOutcome, ForgetReport};
        use std::cell::RefCell;
        let account = format!("{}1-2-3", crate::secret::ENV_CREATE_ACCOUNT_PREFIX);
        let resolved = crate::secret::env_token_account("fly", &format!("keyring:{account}"));
        assert_eq!(resolved.as_deref(), Some(account.as_str()));
        let forgotten = RefCell::new(Vec::new());
        let status = remove_env_confirmed_with(
            "fly",
            |_| Ok(Some(format!("keyring:{account}"))),
            || Ok(vec![Config::default()]),
            |name| {
                forgotten.borrow_mut().push(name.to_string());
                ForgetReport {
                    keyring: ForgetKeyringOutcome::Removed,
                    file: ForgetFileOutcome::Absent,
                }
            },
        );
        assert_eq!(status, "removed env 'fly' (token forgotten)");
        assert_eq!(forgotten.borrow().as_slice(), [account]);

        // A token read from a variable is not thegn's to forget, and nothing
        // stored under the env's name is touched either.
        let status = remove_env_confirmed_with(
            "fly",
            |_| Ok(Some("FLY_API_TOKEN".into())),
            || Ok(vec![Config::default()]),
            |name| panic!("must not forget {name}"),
        );
        assert_eq!(status, "removed env 'fly'");
    }

    #[test]
    fn remove_forgets_the_reference_from_the_removed_generation() {
        // Regression: cleanup must use the token ref read from the config
        // generation actually removed, not a value cached before the worker ran.
        use crate::secret::{ForgetFileOutcome, ForgetKeyringOutcome, ForgetReport};
        let rotated = format!("{}9-9-9", crate::secret::ENV_CREATE_ACCOUNT_PREFIX);
        let forgotten = std::cell::RefCell::new(Vec::new());
        let status = remove_env_confirmed_with(
            "fly",
            |_| Ok(Some(format!("keyring:{rotated}"))),
            || Ok(vec![Config::default()]),
            |name| {
                forgotten.borrow_mut().push(name.to_string());
                ForgetReport {
                    keyring: ForgetKeyringOutcome::Removed,
                    file: ForgetFileOutcome::Absent,
                }
            },
        );
        assert_eq!(status, "removed env 'fly' (token forgotten)");
        assert_eq!(forgotten.borrow().as_slice(), [rotated]);
    }

    #[test]
    fn remove_skips_cleanup_when_the_global_table_is_missing() {
        // A profile-only env has no global table to remove; removing it must
        // fail and leave its credential alone.
        let status = remove_env_confirmed_with(
            "fly",
            |_| Err("no [env.fly] table in the global config".into()),
            || Ok(vec![Config::default()]),
            |name| panic!("must not forget {name}"),
        );
        assert_eq!(
            status,
            "remove failed: no [env.fly] table in the global config"
        );
    }

    #[test]
    fn remove_keeps_an_account_a_surviving_env_still_references() {
        // Removing one of two envs that share an account must not delete the
        // credential the surviving env still needs.
        let account = format!("{}1-2-3", crate::secret::ENV_CREATE_ACCOUNT_PREFIX);
        let mut surviving = Config::default();
        surviving.env.insert(
            "fly".into(),
            provider_env("fly", &format!("keyring:{account}"), ""),
        );
        let status = remove_env_confirmed_with(
            "fly-staging",
            |_| Ok(Some("keyring:thegn-env-create-1-2-3".into())),
            || Ok(vec![surviving]),
            |name| panic!("must not forget shared {name}"),
        );
        assert_eq!(status, "removed env 'fly-staging'");
    }

    #[test]
    fn test_decision_only_offers_provider_tests() {
        let mut cfg = Config::default();
        cfg.env.insert(
            "local".into(),
            thegn_core::config::EnvConfig {
                placement: PlacementMode::Local,
                ..Default::default()
            },
        );
        cfg.env
            .insert("provider".into(), provider_env("fly", "", ""));
        let snaps = env_snapshots(&cfg, None);
        let local = snaps.iter().find(|env| env.name == "local").unwrap();
        let provider = snaps.iter().find(|env| env.name == "provider").unwrap();

        assert!(matches!(
            test_decision(local, &cfg),
            TestDecision::NotProvider(message) if message.contains("provider tokens only")
        ));
        assert_eq!(test_decision(provider, &cfg), TestDecision::Provider);
    }

    #[test]
    fn test_key_reports_an_env_that_left_the_config() {
        // THE-3459: the panel snapshot can still list an env whose `[env.<name>]`
        // table is gone; `t` used to set "testing env…" and spawn a thread that
        // returned silently, leaving that status forever.
        let mut cfg = Config::default();
        cfg.env.insert("gone".into(), provider_env("fly", "", ""));
        let snaps = env_snapshots(&cfg, None);
        let gone = snaps.iter().find(|env| env.name == "gone").unwrap();
        cfg.env.remove("gone");
        let mut status = "testing env 'gone'…".to_string();
        let consumed = env_test_provider(gone, &cfg, &mut status).is_none();
        assert!(consumed, "the `t` action is consumed for a vanished row");
        assert_eq!(status, "env 'gone' is no longer configured");
    }

    #[test]
    fn pull_key_needs_a_marked_vercel_env() {
        let mut v = snapshot("vx", "provider", true);
        v.kind = "vercel".into();
        assert!(!pull_available(std::slice::from_ref(&v), 0));
        v.unpulled = true;
        assert!(pull_available(std::slice::from_ref(&v), 0));
        // A marked bound env counts even when another row is selected.
        let other = snapshot("o", "provider", false);
        assert!(pull_available(&[other.clone(), v.clone()], 0));
        // Marked but not vercel: never.
        v.kind = "fly".into();
        assert!(!pull_available(&[v], 0));
    }

    #[test]
    fn pull_failure_names_the_exit_status_when_stderr_is_empty() {
        // Regression: a pull child that died without stderr (signal, silent
        // failure) toasted a bare "pull failed: " with no reason.
        assert_eq!(
            pull_failure_message("signal: 9 (SIGKILL)", ""),
            "pull failed: thegn env pull exited with signal: 9 (SIGKILL)"
        );
        assert_eq!(
            pull_failure_message("exit status: 1", " \n\t\n"),
            "pull failed: thegn env pull exited with exit status: 1"
        );
        assert_eq!(
            pull_failure_message("exit status: 1", "warning: x\n  sandbox gone  \n\n"),
            "pull failed: sandbox gone"
        );
    }

    #[test]
    fn pull_child_targets_the_worktree_with_the_flag() {
        use clap::Parser as _;
        let args = pull_child_args("-odd/wt");
        assert_eq!(args[2], "--worktree=-odd/wt");
        let cli = crate::Cli::try_parse_from(
            std::iter::once("thegn".to_string()).chain(args.iter().cloned()),
        )
        .unwrap_or_else(|error| panic!("pull argv must parse: {error}"));
        match cli.command {
            Some(crate::Command::Env {
                action: crate::cmd::env::Action::Pull { target },
            }) => assert_eq!(target.get().as_deref(), Some("-odd/wt")),
            _ => panic!("expected env pull"),
        }
    }

    #[test]
    fn vercel_snapshot_detail_names_the_credentials_mode() {
        let mut cfg = Config::default();
        cfg.env
            .insert("vx".into(), provider_env("vercel", "VERCEL_TOKEN", ""));
        let snaps = env_snapshots(&cfg, None);
        let creds = snaps[0]
            .detail
            .iter()
            .find(|(l, _)| l == "credentials")
            .expect("credentials row");
        assert!(creds.1.starts_with("none"), "{creds:?}");
        assert!(creds.1.contains("sends:"));
    }

    #[test]
    fn sprites_snapshot_detail_discloses_model_credentials() {
        let mut cfg = Config::default();
        cfg.env
            .insert("sp".into(), provider_env("sprites", "SPRITES_TOKEN", ""));
        let snaps = env_snapshots(&cfg, None);
        let creds = snaps[0]
            .detail
            .iter()
            .find(|(label, _)| label == "credentials")
            .expect("credentials row");
        assert!(creds.1.starts_with("unset"), "{creds:?}");
        assert!(creds.1.contains("asks once per project"), "{creds:?}");

        let sp = cfg.env.get_mut("sp").expect("sp env");
        sp.provider.model_credentials = thegn_core::config::ModelCredentials::Upload;
        sp.provider.mark_model_credentials_explicit();
        let snaps = env_snapshots(&cfg, None);
        let creds = snaps[0]
            .detail
            .iter()
            .find(|(label, _)| label == "credentials")
            .expect("credentials row");
        assert!(creds.1.starts_with("upload"), "{creds:?}");
        assert!(creds.1.contains("agent login files"), "{creds:?}");
    }

    #[test]
    fn a_failed_local_copy_flags_only_the_bound_provider_env() {
        use thegn_core::store::WorkspaceStore as _;
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.set_ui_state("parity_degraded", "/wt", "upload failed")
            .unwrap();
        let mut envs = vec![
            snapshot("bound", "provider", true),
            snapshot("other", "provider", false),
            snapshot("local", "local", true),
        ];
        mark_uncopied(&mut envs, &db, "/elsewhere");
        assert!(envs.iter().all(|env| !env.uncopied));
        mark_uncopied(&mut envs, &db, "/wt");
        assert_eq!(
            envs.iter().map(|env| env.uncopied).collect::<Vec<_>>(),
            [true, false, false]
        );
        assert_eq!(
            envs[0].detail,
            [(
                "local changes".to_string(),
                "local changes were not copied: upload failed".to_string()
            )]
        );
    }
}
