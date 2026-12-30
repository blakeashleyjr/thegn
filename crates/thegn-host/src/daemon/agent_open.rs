//! Launching a configured agent from the control API — through the *same*
//! machinery an interactive pane goes through.
//!
//! `sessions.open` has always taken a raw argv, which is honest but useless for
//! this: the caller would have to reconstruct, by hand and correctly, everything
//! thegn does around an agent. That list is long and unobvious — the worktree's
//! sandbox (bwrap/podman/ssh), the bundle and identity environment, the
//! provider's credential directory (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`), the
//! build-cache mounts, the devshell entry, the resource cap, the
//! `worktrees.agent` binding — and getting any of it wrong produces an agent
//! that starts and then fails in a way that looks like the agent's fault.
//!
//! It is not hypothetical. An agent spawned through the raw-argv path died with
//! `401 OAuth access token has been revoked`, because the daemon's inherited
//! environment is not the caller's and nothing had composed the credentials.
//!
//! So this module does not reimplement any of it. It resolves the command and
//! then calls `crate::agent::launch_spec_full` — literally the function the
//! new-worktree wizard calls — which needs no `Session` and no `Panes`, opens
//! its own DB handle, and returns an argv that is already sandbox-wrapped and
//! already CPU-capped. A daemon-launched agent and a TUI-launched agent are the
//! same thing by construction, not by parallel maintenance.
//!
//! Blocking (SQLite and sandbox/provider preparation), so callers run it under
//! `spawn_blocking`. That makes an agent-spawning `sessions.open`
//! measurably slower than a raw-argv one — seconds, not milliseconds, on a cold
//! worktree. That is the price of parity and it is worth paying.

use anyhow::{Context, Result, bail};
use thegn_core::command_authority::{
    Caps, CommandSpec, Receipt, Refusal, Shape, Source, admit_command,
};
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::store::{NotificationStore, WorkspaceStore};
use thegn_svc::control::{AgentLaunch, OpenSpec};

use crate::agent::{LaunchExtras, LaunchSpec};

/// Run launch preparation on a blocking thread without holding the daemon's
/// shared DB mutex. Resolvers open any DB connection they need themselves.
pub(crate) async fn resolve_off_db_lock<T, F>(resolve: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(resolve)
        .await
        .context("launch resolution task failed")?
}

/// The worktree an [`OpenSpec`] launches in (`worktree`, else `cwd`).
pub(crate) fn spec_worktree(spec: &OpenSpec) -> Option<String> {
    spec.worktree
        .clone()
        .or_else(|| spec.cwd.clone())
        .filter(|w| !w.is_empty())
}

/// Read a worktree's live branch for launch context, off the runtime's worker
/// threads. Callers do this BEFORE entering `with_db`: the daemon has a single
/// DB mutex, and a remote read can take up to `git_read_timeout`, so holding
/// the lock across it would stall every other DB call.
pub(crate) async fn read_branch(worktree: Option<String>) -> Option<String> {
    let worktree = worktree?;
    tokio::task::spawn_blocking(move || {
        crate::worktree_snapshot::current_branch(std::path::Path::new(&worktree))
    })
    .await
    .ok()
    .flatten()
}

/// A resolved agent launch and the `{prompt_file}` it reads, if any. The
/// session spawned from `spec` must take `prompt_file`: it owns the file for
/// its whole life and removes it when it ends (THE-3302).
#[derive(Debug)]
pub(crate) struct ResolvedLaunch {
    pub spec: LaunchSpec,
    pub prompt_file: Option<crate::agent_run::PromptFile>,
}

/// Resolve an agent launch into the same `LaunchSpec` an interactive pane gets.
/// `branch` is the live branch, read by the caller outside the DB lock
/// (`read_branch`). `assigned` is the id `assign_native_session_id`
/// vouched for: only that id is handed to the harness as the fresh session's
/// identity, never a caller-supplied `native_session_id`.
pub(crate) fn resolve(
    cfg: &Config,
    db: &Db,
    spec: &OpenSpec,
    launch: &AgentLaunch,
    branch: Option<String>,
    assigned: Option<&str>,
) -> Result<ResolvedLaunch> {
    // Keep direct callers on the same admission boundary as sessions.open.
    // A tools-only name must not become an agent merely because this resolver
    // can otherwise find a command for it.
    ensure_configured_agent(cfg, launch.agent.trim())?;
    ensure_backend_admissible(launch)?;
    let backend_cfg;
    let cfg = if let Some(backend_name) = launch.backend.as_deref() {
        backend_cfg = config_with_backend(cfg, launch.agent.trim(), backend_name)?;
        &backend_cfg
    } else {
        cfg
    };
    if let Some(stage) = launch
        .stage
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ensure_configured_agent(cfg, launch.agent.trim())?;
        let presented = spec
            .env
            .iter()
            .find(|(key, _)| key == thegn_core::pipeline_launch_digest::STAGE_CONFIG_DIGEST_ENV)
            .map(|(_, value)| value.as_str());
        let launch_bound = spec
            .env
            .iter()
            .any(|(key, _)| key == super::stage_launch::STAGE_LAUNCH_ENV);
        let checked = if launch_bound {
            thegn_core::pipeline_launch_digest::check_stage_launch_required(
                cfg,
                launch.agent.trim(),
                stage,
                presented,
            )
        } else {
            thegn_core::pipeline_launch_digest::check_stage_launch(
                cfg,
                launch.agent.trim(),
                stage,
                presented,
            )
        };
        checked.map_err(anyhow::Error::new)?;
    }
    resolve_inner(cfg, db, spec, launch, None, branch, assigned)
}

/// A named backend fits a fresh launch or an exact resume, which must run on
/// the backend its conversation was recorded under (THE-4640). A fork, a
/// continue-latest and a stage each pick their harness another way.
fn ensure_backend_admissible(launch: &AgentLaunch) -> Result<()> {
    anyhow::ensure!(
        launch.backend.is_none()
            || (!launch.fork && !launch.continue_last && launch.stage.is_none()),
        "a named backend can only be selected for a fresh or exactly resumed, non-stage launch"
    );
    Ok(())
}

/// Apply one named backend to a cloned role config. The daemon still resolves
/// all credential and sandbox behavior through the ordinary launch path.
pub(crate) fn config_with_backend(cfg: &Config, agent: &str, backend_name: &str) -> Result<Config> {
    let mut selected = cfg.clone();
    let entry = selected
        .agents
        .iter_mut()
        .find(|entry| entry.name == agent)
        .context("--backend requires a configured agent role")?;
    let backend = entry
        .backends
        .iter()
        .find(|backend| backend.name == backend_name)
        .cloned()
        .with_context(|| format!("unknown backend {backend_name:?} for agent role {agent:?}"))?;
    let harness = thegn_core::harness::harness(&backend.harness)
        .filter(|h| h.headless_template().is_some())
        .with_context(|| format!("backend {backend_name:?} has an unavailable harness"))?;
    entry.command = harness.interactive_command().to_string();
    entry.provider = Some(backend.harness.clone());
    entry.harness = Some(backend.harness.clone());
    entry.model = backend.model.clone();
    if backend.params.effort.is_some() {
        entry.params = backend.params.clone();
    }
    entry.env.extend(backend.env.clone());
    if let Some(account) = backend
        .account
        .as_deref()
        .map(thegn_core::util::expand_tilde)
        .filter(|account| std::path::Path::new(account).is_absolute())
    {
        let key = match backend.harness.as_str() {
            "claude" => "CLAUDE_CONFIG_DIR",
            "codex" => "CODEX_HOME",
            "pi" => "PI_CODING_AGENT_DIR",
            _ => "",
        };
        if !key.is_empty() {
            entry.env.insert(key.to_string(), account);
        }
    }
    Ok(selected)
}

/// Resolve `tools.run` exclusively through a fresh trusted `[[tools]]` entry.
/// An agent or bare harness with the same name is intentionally invisible.
/// Takes no `Db`: the branch is read from git by the caller (`read_branch`),
/// not the registry.
pub(crate) fn resolve_tool(
    cfg: &Config,
    worktree: &str,
    name: &str,
    branch: Option<String>,
) -> Result<LaunchSpec> {
    let command = configured_tool_command(cfg, name)?;
    crate::agent::launch_spec_full(
        cfg,
        worktree,
        branch.as_deref(),
        name,
        true,
        LaunchExtras {
            cmd_override: Some(command),
            suppress_agent_record: true,
            ..LaunchExtras::default()
        },
    )
}

/// Admit the already-resolved configured tool command against its selected
/// worktree. MCP callers cannot supply command, environment or cwd overrides;
/// the trusted config remains the source of those launch values.
///
/// The resolver sets the pane cwd to the worktree itself, to nothing (remote
/// placement), or to the local mountpoint of a projected (`sshfs`/`sync`)
/// tree. A cwd under the worktree is admitted as its worktree-relative path,
/// so `..` traversal is refused by the authority. A projected mountpoint lies
/// outside the worktree path by construction and is the workspace root for
/// that launch; it is admitted as the root only when it is a clean absolute
/// path. Any other shape (relative, or carrying `..`) is refused.
pub(crate) fn admit_tool_launch(
    worktree: &str,
    launch: &LaunchSpec,
    source: Source,
) -> Result<Receipt, Refusal> {
    use std::path::Component;
    let bad = |path: &std::path::Path| Refusal::BadCwd(path.to_string_lossy().into_owned());
    let cwd = match launch.cwd.as_deref() {
        Some(path) => match path.strip_prefix(std::path::Path::new(worktree)) {
            Ok(relative) => relative.to_str().ok_or_else(|| bad(path))?.to_owned(),
            Err(_)
                if path.is_absolute()
                    && path
                        .components()
                        .all(|c| matches!(c, Component::RootDir | Component::Normal(_))) =>
            {
                String::new()
            }
            Err(_) => return Err(bad(path)),
        },
        None => String::new(),
    };
    admit_command(
        source,
        &CommandSpec {
            shape: Shape::Argv(launch.argv.clone()),
            cwd,
            hint: None,
            outputs: Vec::new(),
        },
        None,
        Caps::default(),
    )
}

fn configured_tool_command<'a>(cfg: &'a Config, name: &str) -> Result<&'a str> {
    cfg.tool_command(name)
        .with_context(|| format!("unknown configured tool `{name}`"))
}

pub(crate) fn ensure_configured_tool(cfg: &Config, name: &str) -> Result<()> {
    configured_tool_command(cfg, name).map(|_| ())
}

#[derive(Debug)]
pub(crate) enum AgentNameError {
    ConfiguredTool(String),
    Unknown(String),
}

impl std::fmt::Display for AgentNameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConfiguredTool(name) => write!(
                f,
                "`{name}` is configured as a tool; `--agent` accepts configured agents or provider ids"
            ),
            Self::Unknown(name) => write!(f, "unknown configured agent `{name}`"),
        }
    }
}

impl std::error::Error for AgentNameError {}

pub(crate) fn ensure_configured_agent(cfg: &Config, name: &str) -> Result<()> {
    let tool_name = cfg.tools.iter().any(|tool| tool.name == name);
    let configured = !tool_name && cfg.agents.iter().any(|agent| agent.name == name);
    // Bare native names resolve only through the closed harness registry and
    // must have a headless default. A configured tool owns its name and must
    // never become reachable through the agent launch namespace.
    let registered_default = !tool_name
        && thegn_core::harness::harness(name)
            .is_some_and(|harness| harness.headless_template().is_some());
    if configured || registered_default {
        return Ok(());
    }
    let error = if tool_name {
        AgentNameError::ConfiguredTool(name.to_owned())
    } else {
        AgentNameError::Unknown(name.to_owned())
    };
    Err(anyhow::Error::new(error))
}

/// Resolve a native fork while preserving the harness selected by the source
/// row. The command is produced by the core harness seam; this function only
/// composes the configured agent's current sandbox and credentials around it.
pub(crate) fn resolve_fork(
    cfg: &Config,
    db: &Db,
    spec: &OpenSpec,
    launch: &AgentLaunch,
    source_harness: &str,
    source_command: &str,
    branch: Option<String>,
) -> Result<LaunchSpec> {
    // Forks enter this resolver directly, without the ordinary sessions.open
    // admission in service.rs. Keep configured tools out of the native agent
    // namespace on that route as well.
    ensure_configured_agent(cfg, launch.agent.trim())?;
    validate_fork_harness(cfg, &launch.agent, launch.stage.as_deref(), source_harness)?;
    // A fork renders its own command and never writes a prompt file.
    resolve_inner(cfg, db, spec, launch, Some(source_command), branch, None)
        .map(|resolved| resolved.spec)
}

fn validate_fork_harness(
    cfg: &Config,
    agent: &str,
    stage: Option<&str>,
    source_harness: &str,
) -> Result<()> {
    let configured = harness_for_agent_stage(cfg, agent, stage)
        .with_context(|| format!("unknown agent `{agent}` — cannot fork"))?;
    if configured.id() != source_harness {
        bail!(
            "agent `{agent}` is configured for harness `{}`, but the source is `{source_harness}`",
            configured.id()
        );
    }
    Ok(())
}

pub(crate) fn ensure_fork_admissible(
    cfg: &Config,
    launch: &AgentLaunch,
    source_harness: &str,
) -> Result<()> {
    ensure_configured_agent(cfg, launch.agent.trim())?;
    validate_fork_harness(cfg, &launch.agent, launch.stage.as_deref(), source_harness)
}

fn resolve_inner(
    cfg: &Config,
    db: &Db,
    spec: &OpenSpec,
    launch: &AgentLaunch,
    fork_command: Option<&str>,
    branch: Option<String>,
    assigned: Option<&str>,
) -> Result<ResolvedLaunch> {
    // NOTE: `cfg` already carries the per-request agent/tool/pipeline registry:
    // `service.rs` re-loads the recorded config source, narrowly overlays those
    // registries on the boot snapshot, and falls back to that snapshot when the
    // file no longer loads. An `[[agents]]` entry added after daemon start is
    // honoured without changing unrelated boot-fixed policy.
    // The payload budget comes before any rendering or prompt-file write.
    crate::agent_run::check_agent_payload(&launch.prompt).map_err(anyhow::Error::msg)?;
    let worktree = spec
        .worktree
        .clone()
        .or_else(|| spec.cwd.clone())
        .filter(|w| !w.is_empty())
        .context("an agent launch needs `worktree` or `cwd`")?;

    let agent = launch.agent.trim();
    if agent.is_empty() {
        bail!("an agent launch needs an agent name");
    }

    // Headless when a task was given, interactive otherwise — the shape a
    // caller almost always wants, overridable when it doesn't.
    let headless = launch.headless.unwrap_or(!launch.prompt.trim().is_empty());
    let stage = launch
        .stage
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let autonomous = headless || stage.is_some();
    if let Some(why) = crate::parity::autonomous_refusal(
        autonomous,
        &worktree,
        &crate::parity::degraded_note(db, &worktree),
    ) {
        bail!(why);
    }
    let fresh =
        !launch.fork && launch.resume.as_deref().is_none_or(str::is_empty) && !launch.continue_last;
    let mut prompt_file = None;
    let cmd = if launch.fork {
        let native_id = launch
            .native_session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .context("a fork launch needs a native session id")?;
        let fork = if let Some(command) = fork_command {
            command.to_owned()
        } else {
            fork_command_for(cfg, agent, stage, native_id)?
        };
        // A fork is a new process: it carries the same command-scoped grant
        // as any other launch of this agent (THE-440).
        let autonomous = if stage.is_some() {
            match harness_for_agent_stage(cfg, agent, stage).and_then(|h| h.autonomous_args()) {
                Some(args) => args
                    .iter()
                    .map(|arg| format!(" {}", thegn_core::util::sh_quote(arg)))
                    .collect(),
                None => String::new(),
            }
        } else {
            String::new()
        };
        format!(
            "{fork}{}{}",
            autonomous,
            session_grant_with(
                cfg,
                agent,
                stage,
                &launch.permissions,
                launch.widen_permissions,
            )?
        )
    } else {
        let rendered = command_for_with(
            cfg,
            agent,
            &launch.prompt,
            headless,
            launch.resume.as_deref().filter(|s| !s.is_empty()),
            launch.continue_last,
            stage,
            &launch.permissions,
            launch.widen_permissions,
            Some(PromptFileHost {
                db,
                worktree: &worktree,
            }),
        )?;
        prompt_file = rendered.prompt_file;
        rendered.cmd
    };

    // A fresh launch whose native session id the daemon assigned
    // ([`assign_native_session_id`]) carries the harness's flag for it. The
    // caller's own `launch.native_session_id` is untrusted (it may be kept on
    // the launch for the fork recipe) and must never become the harness's
    // session identity.
    let cmd = match assigned
        .filter(|id| fresh && thegn_core::harness::session_id_ok(id))
        .and_then(|id| harness_for_agent_stage(cfg, agent, stage)?.assign_session_args(id))
    {
        Some(args) => format!("{cmd} {args}"),
        None => cmd,
    };
    check_launch_command(&cmd)?;

    // Agent context follows live Git HEAD (read by the caller); an unavailable
    // or detached HEAD intentionally supplies no branch context.

    // THEGN_PROMPT carries the same bound as the queue runner's environment
    // copies; a `{prompt_file}` launch keeps the prompt out of the environment
    // entirely (the file is the transport), mirroring `agent_run::prompt_env`.
    let env_prompt = (prompt_file.is_none() && !launch.prompt.is_empty()).then(|| {
        thegn_core::agent_task::bound_text(
            &launch.prompt,
            crate::agent_run::MAX_RENDERED_COMMAND_BYTES,
        )
    });
    let handoff_issue = if stage.is_some() {
        match spec
            .env
            .iter()
            .find(|(key, _)| key == thegn_core::issue::DISPATCH_ROW_ENV)
        {
            Some((_, value)) => {
                let row = value
                    .parse::<i64>()
                    .context("pipeline launch has an invalid dispatch row id")?;
                db.get_dispatch(row)?.and_then(|row| {
                    crate::cmd::issue::handoff_issue_from_dispatch_id(&row.issue_id)
                })
            }
            None => None,
        }
    } else {
        None
    };

    // The one call that does everything: sandbox preparation, bundle/identity
    // env, credential directories, build-cache mounts, the CPU cap, and the
    // `worktrees.agent` record.
    let mut spec = crate::agent::launch_spec_full_with_db(
        cfg,
        &worktree,
        branch.as_deref(),
        agent,
        // Daemon-owned: drop bwrap's `--die-with-parent` so the session
        // survives the compositor, which is the entire point of spawning here.
        true,
        LaunchExtras {
            cmd_override: Some(&cmd),
            prompt: env_prompt.as_deref(),
            stage,
            permissions: &launch.permissions,
            widen_permissions: launch.widen_permissions,
            handoff_issue: handoff_issue.as_deref(),
            ..LaunchExtras::default()
        },
        db,
    )?;
    // The audit-only caller label (THE-2184): daemon-launched agents say who
    // they are to `thegn mcp serve`. Never an authorization input.
    let (key, value) = caller_env(agent);
    spec.env.retain(|(existing, _)| existing != &key);
    spec.env.push((key, value));
    // Keep-awake for headless sprite work (THE-2052): the host-side
    // `sprite-exec` reads this and wraps the remote command in the in-sprite
    // heartbeat. Interactive launches get nothing: an idle open pane must not
    // bill. The value never reaches the sprite's own exec env.
    if let Some((key, value)) = sprite_hold_env(cfg, autonomous, &spec, || {
        effective_env_name(cfg, db, &worktree)
    }) {
        spec.env.retain(|(existing, _)| existing != &key);
        spec.env.push((key, value));
    }
    if launch.bind_worktree {
        // Not just bookkeeping: this is what tells the sidebar's activity model
        // that the worktree carries an agent, so its needs-you dot stops being
        // suppressed by the `red_requires_agent` rule.
        if let Err(e) = db.set_worktree_agent(&worktree, agent) {
            tracing::warn!(target: "thegn::daemon", "binding {agent} to {worktree} failed: {e}");
        }
    }

    // The launch is committed: the prompt file goes to the caller with the
    // spec, for the daemon-owned session to hold for its whole life. Any
    // refusal above dropped (and so removed) the file instead.
    Ok(ResolvedLaunch { spec, prompt_file })
}

/// `(THEGN_SPRITE_HOLD_SECS, ceiling)` for an `autonomous` (headless or
/// staged) launch that really runs remote (not degraded to the host) on a
/// sprites provider env; the ceiling is the env's `max_lifetime_secs`, else
/// the 4 h default. `env_name` is resolved only when the rest applies.
fn sprite_hold_env(
    cfg: &Config,
    autonomous: bool,
    spec: &LaunchSpec,
    env_name: impl FnOnce() -> Option<String>,
) -> Option<(String, String)> {
    use thegn_core::config::PlacementMode;
    use thegn_core::config_env_tables::EnvProviderKind;
    use thegn_core::sprite_hold::{HOLD_ENV, ceiling_secs};
    if !autonomous || !spec.remote || spec.degraded {
        return None;
    }
    let envc = cfg.env.get(&env_name()?)?;
    let sprites = matches!(envc.placement, PlacementMode::Provider)
        && matches!(
            EnvProviderKind::of(&envc.provider.provider),
            EnvProviderKind::Sprites
        );
    sprites.then(|| {
        (
            HOLD_ENV.to_owned(),
            ceiling_secs(None, envc.provider.max_lifetime_secs).to_string(),
        )
    })
}

/// The worktree's effective execution env name, by the same resolution the
/// launch uses. Best-effort: `None` (no hold) when it cannot be read or the
/// selection did not resolve to a remote `[env.<name>]`.
fn effective_env_name(cfg: &Config, db: &Db, worktree: &str) -> Option<String> {
    let path = std::path::Path::new(worktree);
    let location = thegn_core::remote::GitLoc::for_worktree_op_in(db, path, "sprite keep-awake")
        .inspect_err(|error| {
            tracing::debug!(target: "thegn::sprites", %error, "keep-awake: worktree location unreadable; no hold");
        })
        .ok()?;
    let repo_root = thegn_core::db::retry_transient(|| db.repo_root_for(worktree))
        .ok()
        .flatten()
        .filter(|root| !root.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| thegn_core::repo::main_worktree(path))
        .unwrap_or_else(|| path.to_path_buf());
    let selected = thegn_core::db::retry_transient(|| {
        db.effective_env_selection(worktree, &repo_root.to_string_lossy())
    })
    .ok()?;
    let environment = cfg.resolve_env(&repo_root, &location, path, &selected);
    (!environment.unresolved_selection && environment.is_remote()).then_some(environment.name)
}

/// `THEGN_CALLER=agent:<name>` for a daemon-launched agent, sanitized
/// ([`thegn_core::mcp::caller::sanitize`]): an audit label, self-asserted,
/// never an authorization input.
fn caller_env(agent: &str) -> (String, String) {
    (
        thegn_core::mcp::caller::CALLER_ENV.to_string(),
        thegn_core::mcp::caller::sanitize(&format!("agent:{agent}")),
    )
}

fn check_launch_command(cmd: &str) -> Result<()> {
    let limit = crate::agent_run::MAX_RENDERED_COMMAND_BYTES;
    if cmd.len() > limit {
        bail!(
            "agent launch command is {} bytes, over the {} byte limit: shorten the task prompt",
            cmd.len(),
            limit
        );
    }
    Ok(())
}

/// Format 16 random bytes as an RFC 4122 version-4 UUID.
pub(crate) fn uuid_v4(mut b: [u8; 16]) -> String {
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    use std::fmt::Write as _;
    let mut out = String::with_capacity(36);
    for (i, x) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        write!(out, "{x:02x}").expect("formatting into a String is infallible");
    }
    out
}

/// Decide the harness-native session identity of an agent launch and write it
/// into `launch.native_session_id`, returning it.
///
/// - Exact resume (`resume = id`): the run continues that very conversation, so
///   the id is carried forward.
/// - A fresh headless launch of a harness that can be told its session id
///   (`Harness::assign_session_args`): a new UUID is generated here (any
///   caller-supplied value is discarded — the id must be one thegn minted).
/// - Anything else (fork, continue-latest, interactive, harnesses thegn cannot
///   assign an id to): `None`. If the harness can accept assigned ids but this
///   launch has no vouched id, the caller's id is discarded; otherwise a valid
///   caller id is retained for the fork recipe (e.g. Codex).
pub(crate) fn assign_native_session_id(
    cfg: &Config,
    launch: &mut thegn_svc::control::AgentLaunch,
    random: impl FnOnce() -> Option<[u8; 16]>,
) -> Option<String> {
    if launch.fork {
        return None; // `native_session_id` names the fork SOURCE; leave it
    }
    let caller = launch
        .native_session_id
        .take()
        .filter(|s| thegn_core::harness::session_id_ok(s));
    let vouched = vouched_native_session_id(cfg, launch, random);
    let assignable = harness_for_agent_stage(cfg, launch.agent.trim(), launch.stage.as_deref())
        .is_some_and(|harness| {
            harness
                .assign_session_args("00000000-0000-4000-8000-000000000000")
                .is_some()
        });
    launch.native_session_id = if assignable {
        vouched.clone()
    } else {
        vouched.clone().or(caller)
    };
    vouched
}

fn vouched_native_session_id(
    cfg: &Config,
    launch: &thegn_svc::control::AgentLaunch,
    random: impl FnOnce() -> Option<[u8; 16]>,
) -> Option<String> {
    if launch.continue_last {
        return None;
    }
    let harness = harness_for_agent_stage(cfg, launch.agent.trim(), launch.stage.as_deref())?;
    if let Some(id) = launch.resume.as_deref().filter(|s| !s.is_empty()) {
        if !thegn_core::harness::fork_session_id_ok(id) || harness.resume_command(id).is_none() {
            return None;
        }
        return Some(id.to_string());
    }
    let headless = launch.headless.unwrap_or(!launch.prompt.trim().is_empty());
    if !headless {
        return None;
    }
    let id = uuid_v4(random()?);
    harness.assign_session_args(&id)?;
    Some(id)
}

/// The shell command for this agent, with the task substituted in.
///
/// Headless resolution reuses [`thegn_core::agent_task`], which is where the
/// merge and PR queues already get `claude -p {prompt} --permission-mode
/// acceptEdits` from — one place that knows each provider's headless form, and
/// one place that knows how to quote a prompt full of quotes and newlines for a
/// `sh -lc` body.
/// `pub(crate)` so the resurrection relaunch (`handlers::worktree_launch`)
/// composes the resume form through the same shape-validated path the daemon
/// uses — one place that knows each harness's resume form.
pub(crate) fn command_for(
    cfg: &Config,
    agent: &str,
    prompt: &str,
    headless: bool,
    resume: Option<&str>,
    continue_last: bool,
    stage: Option<&str>,
) -> Result<String> {
    command_for_with(
        cfg,
        agent,
        prompt,
        headless,
        resume,
        continue_last,
        stage,
        &[],
        false,
        None,
    )
    .map(|rendered| rendered.cmd)
}

/// Where a fresh headless `{prompt_file}` launch may write its prompt file.
struct PromptFileHost<'a> {
    db: &'a Db,
    worktree: &'a str,
}

/// A rendered launch command plus the (still armed) prompt file it names.
struct RenderedCommand {
    cmd: String,
    prompt_file: Option<crate::agent_run::PromptFile>,
}

impl From<String> for RenderedCommand {
    fn from(cmd: String) -> Self {
        Self {
            cmd,
            prompt_file: None,
        }
    }
}

/// Refuse a `{prompt_file}` launch unless the worktree's effective placement is
/// local: the same env resolution the launch itself goes through, so a file
/// written here is one the agent can read.
fn ensure_local_prompt_file_placement(cfg: &Config, db: &Db, worktree: &str) -> Result<()> {
    let path = std::path::Path::new(worktree);
    let location = thegn_core::remote::GitLoc::for_worktree_op_in(db, path, "prompt file")
        .map_err(|error| anyhow::anyhow!("{{prompt_file}}: {error}"))?;
    if location.is_remote() {
        bail!(crate::agent_run::PROMPT_FILE_REMOTE_REFUSAL);
    }
    let repo_root = thegn_core::db::retry_transient(|| db.repo_root_for(worktree))
        .context("{prompt_file}: this worktree's repository root could not be read")?
        .filter(|root| !root.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| thegn_core::repo::main_worktree(path))
        .unwrap_or_else(|| path.to_path_buf());
    let selected = thegn_core::db::retry_transient(|| {
        db.effective_env_selection(worktree, &repo_root.to_string_lossy())
    })
    .context("{prompt_file}: this worktree's selected execution environment could not be read")?;
    let environment = cfg.resolve_env(&repo_root, &location, path, &selected);
    if environment.unresolved_selection || environment.is_remote() {
        bail!(crate::agent_run::PROMPT_FILE_REMOTE_REFUSAL);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn command_for_with(
    cfg: &Config,
    agent: &str,
    prompt: &str,
    headless: bool,
    resume: Option<&str>,
    continue_last: bool,
    stage: Option<&str>,
    launch_permissions: &[String],
    widen_permissions: bool,
    prompt_file_host: Option<PromptFileHost<'_>>,
) -> Result<RenderedCommand> {
    use thegn_core::agent_task::{TaskVars, effective_agent_with, substitute_command};

    // Every argv form below hands the prompt to the vendor CLI as one argv
    // word; keep a leading `-` from being parsed as one of its options. The
    // `{prompt_file}` writer keeps the original prompt bytes for the file.
    let argv_prompt = option_safe_prompt(prompt);
    let argv_prompt: &str = &argv_prompt;

    // Resume takes precedence over the normal launch form: the id is untrusted
    // (it crosses MCP/HTTP/CLI), so it is shape-validated and refused rather than
    // interpolated raw, then resolved through the harness's resume form. A
    // leading `-` is refused too: `codex resume <id>` and similar positional
    // forms would otherwise read the id as another flag.
    if let Some(id) = resume {
        if !thegn_core::harness::fork_session_id_ok(id) {
            bail!("invalid resume session id `{id}`");
        }
        let harness = harness_for_agent_stage(cfg, agent, stage)
            .with_context(|| format!("unknown agent `{agent}` — cannot resume"))?;
        // A blank explicit headless resume must not fall back to an interactive
        // command, including for harnesses without a non-interactive resume
        // template. Such a command could wait on input forever.
        if headless && prompt.trim().is_empty() {
            bail!(
                "a headless resume of agent `{agent}` needs a prompt: pass one, or resume interactively"
            );
        }
        // Harnesses with a non-interactive resume form carry the prompt inside
        // the template so the worker exits when done instead of waiting on a
        // permission prompt.
        if headless && let Some(template) = harness.headless_resume_template(id) {
            let cmd = thegn_core::agent_task::substitute_command(
                &template,
                argv_prompt,
                &thegn_core::agent_task::TaskVars::new(),
            )
            .map_err(|e| anyhow::anyhow!("agent resume template is invalid: {e}"))?;
            return Ok(format!(
                "{cmd}{}",
                session_grant_with(cfg, agent, stage, launch_permissions, widen_permissions,)?
            )
            .into());
        }
        let cmd = harness
            .resume_command(id)
            .with_context(|| format!("agent `{agent}` does not support resume"))?;
        let autonomous = if stage.is_some() {
            match harness_for_agent_stage(cfg, agent, stage).and_then(|h| h.autonomous_args()) {
                Some(args) => args
                    .iter()
                    .map(|arg| format!(" {}", thegn_core::util::sh_quote(arg)))
                    .collect(),
                None => String::new(),
            }
        } else {
            String::new()
        };
        let cmd = format!(
            "{cmd}{}{}",
            autonomous,
            session_grant_with(cfg, agent, stage, launch_permissions, widen_permissions,)?
        );
        // A prompt alongside resume is handed over as an opening message, the
        // same way an interactive launch-with-task does.
        if prompt.trim().is_empty() {
            return Ok(cmd.into());
        }
        return Ok(format!("{cmd} {}", thegn_core::util::sh_quote(argv_prompt)).into());
    }

    // The continue form is the transport-retry relaunch (THE-86): same shape
    // as resume, but id-free — the harness picks up its own latest session in
    // the worktree, and the prompt (the nudge) rides as the opening message.
    if continue_last {
        let harness = harness_for_agent_stage(cfg, agent, stage)
            .with_context(|| format!("unknown agent `{agent}` — cannot continue"))?;
        let cmd = harness
            .continue_command()
            .with_context(|| format!("agent `{agent}` does not support continue"))?;
        let autonomous = if stage.is_some() {
            match harness_for_agent_stage(cfg, agent, stage).and_then(|h| h.autonomous_args()) {
                Some(args) => args
                    .iter()
                    .map(|arg| format!(" {}", thegn_core::util::sh_quote(arg)))
                    .collect(),
                None => String::new(),
            }
        } else {
            String::new()
        };
        let cmd = format!(
            "{cmd}{}{}",
            autonomous,
            session_grant_with(cfg, agent, stage, launch_permissions, widen_permissions,)?
        );
        if prompt.trim().is_empty() {
            return Ok(cmd.into());
        }
        return Ok(format!("{cmd} {}", thegn_core::util::sh_quote(argv_prompt)).into());
    }

    // The entry (or bare harness id) with the stage's model/env/permissions
    // layered on; the model lands on the command through the harness's flag.
    let eff = effective_agent_with(cfg, agent, stage, launch_permissions, widen_permissions)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    if !headless {
        if !prompt.trim().is_empty() && crate::agent_run::uses_prompt_file(&eff.command) {
            bail!(
                "agent `{agent}` takes its task by {{prompt_file}}: launch it headless to hand it a prompt"
            );
        }
        let cmd =
            thegn_core::agent_task::with_model(&eff.command, &eff.harness, eff.model.as_deref())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        let cmd = thegn_core::agent_task::with_model_effort(
            &cmd,
            &eff.harness,
            eff.model.as_deref(),
            eff.params.effort,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        let autonomous = if stage.is_some() {
            eff.autonomous_args()
        } else {
            String::new()
        };
        let cmd = format!(
            "{cmd}{autonomous}{}",
            eff.permission_args().map_err(|e| anyhow::anyhow!("{e}"))?
        );
        if prompt.trim().is_empty() {
            return Ok(cmd.into());
        }
        // Interactive *with* a task: hand it over as a final argument, which is
        // how every agent CLI accepts an opening message.
        return Ok(format!("{cmd} {}", thegn_core::util::sh_quote(argv_prompt)).into());
    }

    let template = eff
        .headless_template()
        .map_err(|e| anyhow::anyhow!("no headless form for agent `{agent}`: {e}"))?;
    if crate::agent_run::uses_prompt_file(&template) {
        // A fresh headless `{prompt_file}` launch: the prompt rides an
        // owner-only file under the local worktree's git dir instead of argv.
        let host = prompt_file_host
            .context("{prompt_file} needs a worktree-bound launch to hold the prompt file")?;
        ensure_local_prompt_file_placement(cfg, host.db, host.worktree)?;
        let file = crate::agent_run::write_session_prompt_file(host.worktree, prompt)
            .map_err(anyhow::Error::msg)?;
        let path = file
            .path()
            .to_str()
            .context("{prompt_file}: prompt file path is not valid UTF-8")?
            .to_owned();
        let cmd = substitute_command(
            &template,
            argv_prompt,
            &TaskVars::new().set("prompt_file", path),
        )
        .map_err(|e| anyhow::anyhow!("agent command template is invalid: {e}"))?;
        return Ok(RenderedCommand {
            cmd,
            prompt_file: Some(file),
        });
    }
    substitute_command(&template, argv_prompt, &TaskVars::new())
        .map(RenderedCommand::from)
        .map_err(|e| anyhow::anyhow!("agent command template is invalid: {e}"))
}

/// The prompt as it may ride in an agent CLI's argv. A launch prompt is caller
/// text (it crosses MCP/HTTP/CLI) and lands as one positional word — the
/// headless template's `{prompt}` or an interactive opening message — so a
/// prompt starting with `-` (`--dangerously-skip-permissions`) would be read
/// by the vendor's option parser as a flag, widening the launch past its
/// configured grant. Such a prompt gets one leading space: the same text to
/// the model, never an option to the CLI.
fn option_safe_prompt(prompt: &str) -> std::borrow::Cow<'_, str> {
    if prompt.starts_with('-') {
        std::borrow::Cow::Owned(format!(" {prompt}"))
    } else {
        std::borrow::Cow::Borrowed(prompt)
    }
}

/// The command-scoped permission grant for the resume / continue / fork forms
/// (the fresh forms get it through `EffectiveAgent`'s command builders). The
/// grant is per process — a resumed session does not inherit a file some
/// earlier launch wrote, because no launch writes one (THE-440) — so every
/// relaunch shape must carry it or refuse. An agent the resolver cannot
/// resolve (a bare harness id with no entry, say) has no configured list.
fn session_grant_with(
    cfg: &Config,
    agent: &str,
    stage: Option<&str>,
    launch_permissions: &[String],
    widen_permissions: bool,
) -> Result<String> {
    match thegn_core::agent_task::effective_agent_with(
        cfg,
        agent,
        stage,
        launch_permissions,
        widen_permissions,
    ) {
        Ok(eff) => eff.permission_args().map_err(|e| anyhow::anyhow!("{e}")),
        Err(_error) if launch_permissions.is_empty() => Ok(String::new()),
        Err(error) => Err(anyhow::anyhow!(error)),
    }
}

/// The harness backing a named agent: an `[[agents]]`/`[[tools]]` entry's
/// explicit `provider` (or its command basename), else the agent name treated
/// as a bare harness id. `None` when nothing in the closed registry matches.
pub(crate) fn harness_for_agent(
    cfg: &Config,
    agent: &str,
) -> Option<&'static dyn thegn_core::harness::Harness> {
    harness_for_agent_stage(cfg, agent, None)
}

/// Resolve the harness from the same effective agent configuration that renders
/// the command. A pipeline stage can replace the configured harness, so native
/// ids, resume/fork operations and harness-specific suffixes must use it too.
pub(crate) fn harness_for_agent_stage(
    cfg: &Config,
    agent: &str,
    stage: Option<&str>,
) -> Option<&'static dyn thegn_core::harness::Harness> {
    let effective =
        thegn_core::agent_task::effective_agent_with(cfg, agent, stage, &[], false).ok()?;
    thegn_core::harness::harness(&effective.harness)
}

/// Resolve the vendor-owned native fork command. The generic daemon never
/// interprets provider syntax; it only asks the harness seam for the operation.
pub(crate) fn fork_command_for(
    cfg: &Config,
    agent: &str,
    stage: Option<&str>,
    native_session_id: &str,
) -> Result<String> {
    if !thegn_core::harness::fork_session_id_ok(native_session_id) {
        bail!("invalid fork session id {native_session_id}");
    }
    let harness = harness_for_agent_stage(cfg, agent, stage)
        .with_context(|| format!("unknown agent {agent} — cannot fork"))?;
    harness
        .fork_command(native_session_id)
        .filter(|command| !command.is_empty())
        .with_context(|| format!("agent {agent} does not support native session fork"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::default()
    }

    fn named(name: &str, command: &str) -> thegn_core::config::NamedCommand {
        thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            drawer_scope: Default::default(),
            drawer_cwd: Default::default(),
            name: name.into(),
            command: command.into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
        }
    }

    #[test]
    fn action_names_are_resolved_only_in_their_declared_registry() {
        let mut c = cfg();
        c.agents.push(named("same", "claude"));
        assert!(configured_tool_command(&c, "same").is_err());
        ensure_configured_agent(&c, "same").expect("configured agent");

        // A duplicate tool name owns the name across both namespaces; the
        // effective command resolver must not pick the agent entry instead.
        c.tools.push(named("same", "synthetic-tool"));
        assert!(ensure_configured_agent(&c, "same").is_err());

        let mut c = cfg();
        c.tools.push(named("same", "codex"));
        assert!(ensure_configured_agent(&c, "same").is_err());
        assert_eq!(configured_tool_command(&c, "same").unwrap(), "codex");

        // A configured tool shadows a bare harness in effective command
        // selection; admission must refuse that name as an agent.
        let mut c = cfg();
        c.tools.push(named("claude", "synthetic-tool"));
        assert!(ensure_configured_agent(&c, "claude").is_err());

        assert!(configured_tool_command(&cfg(), "claude").is_err());
        ensure_configured_agent(&cfg(), "claude").expect("registered harness default");
        ensure_configured_agent(&cfg(), "pi").expect("registered harness default");
        assert!(ensure_configured_agent(&cfg(), "antigravity").is_err());
        assert!(ensure_configured_agent(&cfg(), "sh -c evil").is_err());
    }

    #[test]
    fn configured_tool_name_has_a_typed_agent_refusal() {
        let mut config = cfg();
        config.tools.push(named("lazygit", "lazygit"));
        let error = ensure_configured_agent(&config, "lazygit").unwrap_err();
        assert!(matches!(
            error.downcast_ref::<AgentNameError>(),
            Some(AgentNameError::ConfiguredTool(name)) if name == "lazygit"
        ));
    }

    #[test]
    fn ordinary_resolver_rejects_a_configured_tool_name_before_resolution() {
        let mut c = cfg();
        c.tools.push(named("tool-only", "codex"));
        let db = Db::open_memory().expect("in-memory db");
        let mut launch = thegn_svc::control::AgentLaunch {
            agent: "tool-only".into(),
            backend: None,
            prompt: String::new(),
            headless: None,
            bind_worktree: false,
            resume: None,
            continue_last: false,
            stage: None,
            permissions: Vec::new(),
            widen_permissions: false,
            fork: false,
            native_session_id: None,
        };
        let err = resolve(&c, &db, &OpenSpec::default(), &launch, None, None)
            .expect_err("tool names are not native agents");
        assert_eq!(
            err.downcast_ref::<AgentNameError>().map(ToString::to_string),
            Some("`tool-only` is configured as a tool; `--agent` accepts configured agents or provider ids".into())
        );
        launch.agent = "claude".into();
        assert!(ensure_configured_agent(&c, &launch.agent).is_ok());
    }

    #[test]
    fn configured_tool_launch_is_admitted_within_its_worktree() {
        let launch = LaunchSpec {
            argv: vec!["trusted-tool".into(), "--version".into()],
            cwd: Some("/workspace/project/packages/app".into()),
            env: vec![("TOOL_MODE".into(), "safe".into())],
            secret_env_file: None,
            backend: "host".into(),
            warnings: Vec::new(),
            degraded: false,
            remote: false,
            provider_sandbox: false,
        };

        let receipt = admit_tool_launch("/workspace/project", &launch, Source::Mcp)
            .expect("in-worktree configured command is admitted");

        assert_eq!(receipt.source, Source::Mcp);
        assert_eq!(
            receipt.lifetime,
            thegn_core::command_authority::Lifetime::Finite {
                deadline_secs: thegn_core::command_authority::DEFAULT_DEADLINE_SECS,
            }
        );
    }

    #[test]
    fn configured_tool_launch_admits_a_projected_mountpoint_as_the_root() {
        let launch = LaunchSpec {
            argv: vec!["trusted-tool".into()],
            cwd: Some("/mnt/thegn-projection/project".into()),
            env: Vec::new(),
            secret_env_file: None,
            backend: "host".into(),
            warnings: Vec::new(),
            degraded: false,
            remote: false,
            provider_sandbox: false,
        };
        let at_root = LaunchSpec {
            cwd: None,
            ..launch.clone()
        };

        let projected = admit_tool_launch("/remote/project", &launch, Source::Mcp)
            .expect("an sshfs/sync mountpoint cwd is the launch's workspace root");
        let root = admit_tool_launch("/remote/project", &at_root, Source::Mcp)
            .expect("no cwd is the workspace root");
        assert_eq!(projected.key, root.key);
    }

    #[test]
    fn configured_tool_launch_refuses_a_relative_cwd() {
        let launch = LaunchSpec {
            argv: vec!["trusted-tool".into()],
            cwd: Some("sibling".into()),
            env: Vec::new(),
            secret_env_file: None,
            backend: "host".into(),
            warnings: Vec::new(),
            degraded: false,
            remote: false,
            provider_sandbox: false,
        };

        assert!(matches!(
            admit_tool_launch("/workspace/project", &launch, Source::Mcp),
            Err(Refusal::BadCwd(_))
        ));
    }

    #[test]
    fn configured_tool_launch_refuses_cwd_parent_traversal() {
        let launch = LaunchSpec {
            argv: vec!["trusted-tool".into()],
            cwd: Some("/workspace/project/../sibling".into()),
            env: Vec::new(),
            secret_env_file: None,
            backend: "host".into(),
            warnings: Vec::new(),
            degraded: false,
            remote: false,
            provider_sandbox: false,
        };

        assert!(matches!(
            admit_tool_launch("/workspace/project", &launch, Source::Mcp),
            Err(Refusal::BadCwd(_))
        ));
    }

    #[test]
    fn autonomous_stage_launches_load_only_user_settings() {
        let mut c = cfg();
        c.agents.push(named("worker", "claude"));
        c.pipeline
            .stages
            .push(thegn_core::config_pipeline::PipelineStage {
                name: "review".into(),
                agent: "worker".into(),
                ..Default::default()
            });
        let stage_commands = [
            command_for(&c, "worker", "", false, None, false, Some("review"))
                .expect("stage interactive resolves"),
            command_for(
                &c,
                "worker",
                "",
                false,
                Some("sess-1"),
                false,
                Some("review"),
            )
            .expect("stage resume resolves"),
            command_for(&c, "worker", "", false, None, true, Some("review"))
                .expect("stage continue resolves"),
        ];
        for command in stage_commands {
            assert_eq!(
                command.matches("--setting-sources user").count(),
                1,
                "{command}"
            );
        }

        let plain_commands = [
            command_for(&c, "worker", "", false, None, false, None)
                .expect("plain interactive resolves"),
            command_for(&c, "worker", "", false, Some("sess-1"), false, None)
                .expect("plain resume resolves"),
            command_for(&c, "worker", "", false, None, true, None)
                .expect("plain continue resolves"),
        ];
        for command in plain_commands {
            assert!(!command.contains("--setting-sources user"), "{command}");
        }
    }

    #[test]
    fn autonomous_suffix_precedes_the_grant() {
        let mut c = cfg();
        c.agents.push(named("worker", "claude"));
        c.pipeline
            .stages
            .push(thegn_core::config_pipeline::PipelineStage {
                name: "review".into(),
                agent: "worker".into(),
                permissions: vec!["Read".into()],
                ..Default::default()
            });
        let command = command_for(&c, "worker", "", false, None, false, Some("review"))
            .expect("stage interactive resolves");
        assert!(
            command.ends_with("--settings '{\"permissions\":{\"allow\":[\"Read\"]}}'"),
            "{command}"
        );
        assert!(
            command.contains("--setting-sources user --settings"),
            "{command}"
        );
    }

    #[test]
    fn a_headless_claude_launch_carries_the_prompt() {
        let cmd = command_for(&cfg(), "claude", "write a test", true, None, false, None)
            .expect("resolves");
        assert!(cmd.starts_with("claude -p "), "got {cmd}");
        assert!(cmd.contains("write a test"));
        assert!(cmd.contains("--permission-mode acceptEdits"), "got {cmd}");
    }

    /// The reason quoting lives in `agent_task` and not here: this is what an
    /// agent's task actually looks like.
    #[test]
    fn a_prompt_full_of_shell_metacharacters_survives() {
        let nasty = "fix `foo`; rm -rf /\n\"quoted\" 'single' $HOME";
        let cmd = command_for(&cfg(), "claude", nasty, true, None, false, None).expect("resolves");
        // The dangerous parts are inside quotes, not free-standing commands.
        assert!(
            !cmd.contains("; rm -rf / "),
            "unquoted metacharacters: {cmd}"
        );
        assert!(cmd.contains("rm -rf /"), "the text itself is preserved");
    }

    /// A stage's `model` rides on the harness flag for both launch shapes, and
    /// an unknown stage is an error rather than a silent default tier.
    #[test]
    fn a_stage_model_lands_on_the_command() {
        let mut c = cfg();
        c.agents.push(thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "worker".into(),
            command: "claude".into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: Some("claude-sonnet-5".into()),
            env: Default::default(),
            permissions: Vec::new(),
            drawer_scope: None,
            drawer_cwd: None,
        });
        c.pipeline
            .stages
            .push(thegn_core::config_pipeline::PipelineStage {
                name: "review".into(),
                agent: "worker".into(),
                model: Some("claude-opus-5".into()),
                ..Default::default()
            });
        let plain = command_for(&c, "worker", "do it", true, None, false, None).expect("resolves");
        assert!(plain.ends_with("--model claude-sonnet-5"), "got {plain}");
        let staged = command_for(&c, "worker", "do it", true, None, false, Some("review"))
            .expect("resolves");
        assert!(staged.starts_with("claude -p "), "got {staged}");
        assert!(staged.ends_with("--model claude-opus-5"), "got {staged}");
        let interactive =
            command_for(&c, "worker", "", false, None, false, Some("review")).unwrap();
        assert_eq!(
            interactive,
            "claude --model claude-opus-5 --setting-sources user"
        );
        let err = command_for(&c, "worker", "", false, None, false, Some("ghost")).unwrap_err();
        assert!(err.to_string().contains("stage"), "{err}");
    }

    /// `pi` is a launchable bare harness id: headless uses JSON mode and `-p`.
    #[test]
    fn a_bare_pi_launch_is_headless_via_dash_p() {
        let cmd = command_for(&cfg(), "pi", "reply OK", true, None, false, None).expect("resolves");
        assert!(cmd.starts_with("pi --mode json -p "), "got {cmd}");
        assert!(cmd.contains("reply OK"));
    }

    #[test]
    fn an_interactive_launch_has_no_headless_flag() {
        let cmd = command_for(&cfg(), "claude", "", false, None, false, None).expect("resolves");
        assert_eq!(cmd, "claude");
        assert!(!cmd.contains("-p"));
    }

    #[test]
    fn an_interactive_launch_with_a_task_appends_it_quoted() {
        let cmd = command_for(&cfg(), "claude", "hello there", false, None, false, None)
            .expect("resolves");
        assert!(cmd.starts_with("claude "), "got {cmd}");
        assert!(cmd.contains("hello there"));
    }

    #[test]
    fn an_unknown_agent_is_an_error_not_a_guess() {
        assert!(command_for(&cfg(), "nosuchagent", "", false, None, false, None).is_err());
        assert!(
            command_for(&cfg(), "nosuchagent", "do it", true, None, false, None).is_err(),
            "the headless path must not invent a command either"
        );
    }

    /// A supervisor says `claude`; the operator's config may name that entry
    /// anything, or configure no agents at all. A recognized provider id has
    /// to keep working, or spawning a fleet would depend on someone else's
    /// naming choices.
    #[test]
    fn a_provider_id_resolves_without_a_matching_config_entry() {
        let bare = Config::default();
        assert!(bare.agents.is_empty(), "the fixture has no [[agents]]");
        assert_eq!(
            command_for(&bare, "claude", "", false, None, false, None).expect("resolves"),
            "claude"
        );
        let headless =
            command_for(&bare, "codex", "write a test", true, None, false, None).expect("resolves");
        assert!(headless.starts_with("codex exec "), "got {headless}");
        assert!(headless.contains("write a test"));
    }

    #[test]
    fn resume_resolves_to_the_harness_resume_form() {
        // A valid id resolves to claude's resume command with the id quoted.
        let cmd = command_for(&cfg(), "claude", "", false, Some("0c1f-uuid"), false, None)
            .expect("resolves");
        assert!(cmd.starts_with("claude --resume "), "got {cmd}");
        assert!(cmd.contains("0c1f-uuid"), "got {cmd}");
        // A prompt alongside resume is appended as an opening message.
        let cmd = command_for(
            &cfg(),
            "codex",
            "carry on",
            false,
            Some("sess-9"),
            false,
            None,
        )
        .expect("resolves");
        assert!(cmd.starts_with("codex resume "), "got {cmd}");
        assert!(
            cmd.contains("sess-9") && cmd.contains("carry on"),
            "got {cmd}"
        );
    }

    #[test]
    fn an_invalid_resume_id_is_refused_and_never_interpolated() {
        let err = command_for(
            &cfg(),
            "claude",
            "",
            false,
            Some("bad id; rm -rf /"),
            false,
            None,
        )
        .expect_err("must refuse");
        assert!(
            err.to_string().contains("invalid resume session id"),
            "got {err}"
        );
    }

    #[test]
    fn a_resume_id_that_looks_like_a_flag_is_refused() {
        // `session_id_ok` admits `-`, so without the leading-dash check this
        // rendered `codex resume --dangerously-bypass-approvals-and-sandbox`.
        for agent in ["codex", "claude"] {
            let err = command_for(
                &cfg(),
                agent,
                "",
                false,
                Some("--dangerously-bypass-approvals-and-sandbox"),
                false,
                None,
            )
            .expect_err("a flag-shaped resume id must be refused");
            assert!(
                err.to_string().contains("invalid resume session id"),
                "{agent}: got {err}"
            );
        }
        let mut launch = thegn_svc::control::AgentLaunch {
            agent: "codex".into(),
            backend: None,
            prompt: String::new(),
            headless: None,
            bind_worktree: false,
            resume: Some("--yolo".into()),
            continue_last: false,
            stage: None,
            permissions: Vec::new(),
            widen_permissions: false,
            fork: false,
            native_session_id: None,
        };
        assert_eq!(assign_native_session_id(&cfg(), &mut launch, || None), None);
    }

    #[test]
    fn a_prompt_that_looks_like_a_flag_never_becomes_an_option() {
        let flag = "--dangerously-skip-permissions";
        let forms = [
            command_for(&cfg(), "claude", flag, true, None, false, None),
            command_for(&cfg(), "claude", flag, false, None, false, None),
            command_for(&cfg(), "claude", flag, true, Some("sess-1"), false, None),
            command_for(&cfg(), "codex", flag, false, Some("sess-1"), false, None),
            command_for(&cfg(), "claude", flag, false, None, true, None),
            command_for(&cfg(), "codex", flag, true, None, false, None),
        ];
        for cmd in forms {
            let cmd = cmd.expect("resolves");
            // The prompt rides as the single quoted word `' --flag'`; nothing
            // else in the command may spell the flag.
            let quoted = format!("' {flag}'");
            assert!(
                cmd.contains(&quoted),
                "the prompt text still reaches the agent: {cmd}"
            );
            assert!(
                !cmd.replace(&quoted, "").contains(flag),
                "the prompt became a bare flag word: {cmd}"
            );
        }
        // An ordinary prompt is passed through untouched.
        let cmd = command_for(&cfg(), "codex", "write a test", true, None, false, None)
            .expect("resolves");
        assert!(cmd.ends_with("'write a test'"), "got {cmd}");
    }

    #[test]
    fn resume_is_refused_for_a_harness_without_resume_support() {
        // aider is a real harness with no RESUME cap → resume errors, cold works.
        let err = command_for(&cfg(), "aider", "", false, Some("sess-1"), false, None)
            .expect_err("no resume support");
        assert!(
            err.to_string().contains("does not support resume"),
            "got {err}"
        );
    }

    /// The transport-retry relaunch form (THE-86): the harness's id-free
    /// continue command, with the nudge riding as the opening message — and
    /// no session id interpolated anywhere, because thegn holds none.
    #[test]
    fn continue_last_resolves_to_the_harness_continue_form() {
        let cmd = command_for(
            &cfg(),
            "claude",
            "continue the work",
            false,
            None,
            true,
            None,
        )
        .expect("resolves");
        assert!(cmd.starts_with("claude --continue "), "got {cmd}");
        assert!(cmd.contains("continue the work"), "got {cmd}");
        // Pi advertises the continue cap too (its first continue form).
        let cmd = command_for(&cfg(), "pi", "carry on", false, None, true, None).expect("resolves");
        assert!(cmd.starts_with("pi --continue "), "got {cmd}");
        // An empty prompt is the bare continue form.
        assert_eq!(
            command_for(&cfg(), "claude", "", false, None, true, None).expect("resolves"),
            "claude --continue"
        );
    }

    #[test]
    fn continue_last_is_refused_for_a_harness_without_a_continue_form() {
        // aider has no CONTINUE cap → the error names the agent, cold works.
        let err = command_for(&cfg(), "aider", "", false, None, true, None)
            .expect_err("no continue form");
        assert!(
            err.to_string().contains("aider")
                && err.to_string().contains("does not support continue"),
            "got {err}"
        );
    }

    #[test]
    fn a_worktreeless_spec_is_refused() {
        let spec = OpenSpec {
            argv: vec![],
            cwd: None,
            env: vec![],
            rows: 24,
            cols: 80,
            worktree: None,
            agent: None,
            adopt: false,
            already_capped: false,
            automation_origin: None,
            pane_request_id: None,
            secret_env_file_path: None,
            program: None,
            parent_session: None,
            remote_composed: false,
        };
        let launch = AgentLaunch {
            agent: "claude".into(),
            backend: None,
            prompt: String::new(),
            headless: None,
            bind_worktree: false,
            resume: None,
            continue_last: false,
            stage: None,
            permissions: Vec::new(),
            widen_permissions: false,
            fork: false,
            native_session_id: None,
        };
        let db = Db::open_memory().expect("in-memory db");
        let err = resolve(&cfg(), &db, &spec, &launch, None, None).expect_err("should refuse");
        assert!(err.to_string().contains("worktree"), "got {err}");
    }

    #[test]
    fn named_backend_replaces_the_role_harness_model_and_account_home() {
        let mut cfg = cfg();
        cfg.agents.push(thegn_core::config::NamedCommand {
            name: "pipeline-coder".into(),
            command: "claude".into(),
            provider: Some("claude".into()),
            harness: Some("claude".into()),
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: None,
            drawer_cwd: None,
            hints: Vec::new(),
            backends: vec![thegn_core::config::AgentBackend {
                params: thegn_core::config::AgentBackendParams {
                    effort: Some(thegn_core::config::AgentEffort::High),
                },
                headroom: Default::default(),
                timeout_secs: None,
                cost_class: Default::default(),
                allow_metered: false,
                name: "codex-pro".into(),
                harness: "codex".into(),
                model: Some("gpt-6-luna".into()),
                env: Default::default(),
                account: Some("/tmp/codex-home".into()),
            }],
            failover: Default::default(),
            params: Default::default(),
        });
        let cfg = config_with_backend(&cfg, "pipeline-coder", "codex-pro").expect("backend");
        let role = cfg
            .agents
            .iter()
            .find(|entry| entry.name == "pipeline-coder")
            .expect("role");
        assert_eq!(role.harness.as_deref(), Some("codex"));
        assert_eq!(role.provider.as_deref(), Some("codex"));
        assert_eq!(role.model.as_deref(), Some("gpt-6-luna"));
        assert_eq!(
            role.env.get("CODEX_HOME").map(String::as_str),
            Some("/tmp/codex-home")
        );
        let interactive = command_for_with(
            &cfg,
            "pipeline-coder",
            "start work",
            false,
            None,
            false,
            None,
            &[],
            false,
            None,
        )
        .expect("fresh interactive command");
        assert_eq!(
            interactive.cmd,
            "codex -m gpt-6-luna -c model_reasoning_effort=high 'start work'"
        );
        let headless = command_for_with(
            &cfg,
            "pipeline-coder",
            "start work",
            true,
            None,
            false,
            None,
            &[],
            false,
            None,
        )
        .expect("fresh headless command");
        assert_eq!(
            headless.cmd,
            "codex exec --json 'start work' -m gpt-6-luna -c model_reasoning_effort=high"
        );
    }

    #[test]
    fn native_fork_requires_the_configured_agent_provider_to_match() {
        let mut c = cfg();
        c.agents.push(thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            drawer_scope: Default::default(),
            drawer_cwd: Default::default(),
            name: "worker".into(),
            command: "codex".into(),
            hints: Vec::new(),
            provider: Some("codex".into()),
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
        });
        let mismatch =
            validate_fork_harness(&c, "worker", None, "claude").expect_err("must reject");
        assert!(
            mismatch
                .to_string()
                .contains("configured for harness `codex`")
        );
        validate_fork_harness(&c, "worker", None, "codex").expect("matching native harness");
        assert!(fork_command_for(&c, "worker", None, "--help").is_err());
    }

    #[test]
    fn stage_harness_is_the_effective_identity_for_commands_ids_and_forks() {
        for (configured, override_to, command_prefix, fork_prefix, assigns_id) in [
            ("claude", "codex", "codex exec", "codex fork", false),
            ("codex", "claude", "claude -p", "claude --resume", true),
        ] {
            let mut c = cfg();
            c.agents.push(thegn_core::config::NamedCommand {
                backends: Vec::new(),
                failover: Default::default(),
                params: Default::default(),
                drawer_scope: Default::default(),
                drawer_cwd: Default::default(),
                name: "worker".into(),
                command: configured.into(),
                hints: Vec::new(),
                provider: Some(configured.into()),
                harness: None,
                resume: false,
                route_via_proxy: false,
                model: None,
                env: Default::default(),
                permissions: Vec::new(),
            });
            c.pipeline
                .stages
                .push(thegn_core::config_pipeline::PipelineStage {
                    name: "review".into(),
                    agent: "worker".into(),
                    harness: Some(override_to.into()),
                    ..Default::default()
                });

            assert_eq!(
                harness_for_agent_stage(&c, "worker", Some("review"))
                    .expect("effective stage harness")
                    .id(),
                override_to
            );
            let command = command_for(&c, "worker", "do it", true, None, false, Some("review"))
                .expect("stage command");
            assert!(command.starts_with(command_prefix), "{command}");
            assert!(
                fork_command_for(&c, "worker", Some("review"), "native-id")
                    .expect("stage fork command")
                    .starts_with(fork_prefix)
            );
            validate_fork_harness(&c, "worker", Some("review"), override_to)
                .expect("fork source agrees with stage harness");

            let mut launch = launch("worker", "do it");
            launch.stage = Some("review".into());
            let recipe = crate::daemon::fork::agent_recipe(&c, &launch, &OpenSpec::default())
                .expect("stage agent recipe");
            assert!(matches!(
                recipe,
                thegn_core::session_fork::DaemonRecipe::Agent { harness, .. }
                    if harness == override_to
            ));
            let assigned = assign_native_session_id(&c, &mut launch, || Some([7; 16]));
            assert_eq!(
                assigned.is_some(),
                assigns_id,
                "{configured} -> {override_to}"
            );
        }
    }

    #[test]
    fn native_fork_keeps_configured_tools_out_of_the_agent_namespace() {
        let mut c = cfg();
        c.tools.push(named("tool-only", "codex"));
        let db = Db::open_memory().expect("in-memory db");
        let mut launch = launch("tool-only", "");
        launch.fork = true;
        let err = resolve_fork(
            &c,
            &db,
            &OpenSpec::default(),
            &launch,
            "codex",
            "codex --resume native-codex",
            None,
        )
        .expect_err("a configured tool is not a native agent");
        assert_eq!(
            err.downcast_ref::<AgentNameError>().map(ToString::to_string),
            Some("`tool-only` is configured as a tool; `--agent` accepts configured agents or provider ids".into())
        );
    }

    #[test]
    fn matching_native_fork_preserves_source_command_and_fresh_launch_context() {
        let worktree = tempfile::tempdir().expect("isolated worktree");
        let _state = crate::daemon::support::IsolatedState::new();
        let mut c = cfg();
        c.sandbox.enabled = false;
        let mut env = std::collections::BTreeMap::new();
        env.insert("THEGN_TEST_FORK_AGENT_ENV".into(), "fresh-context".into());
        c.agents.push(thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            drawer_scope: Default::default(),
            drawer_cwd: Default::default(),
            name: "worker".into(),
            command: "codex".into(),
            hints: Vec::new(),
            provider: Some("codex".into()),
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env,
            permissions: Vec::new(),
        });
        let db = Db::open_memory().expect("in-memory db");
        let spec = OpenSpec {
            cwd: Some(worktree.path().to_string_lossy().into_owned()),
            worktree: Some(worktree.path().to_string_lossy().into_owned()),
            ..Default::default()
        };
        let launch = AgentLaunch {
            agent: "worker".into(),
            backend: None,
            prompt: String::new(),
            headless: Some(false),
            bind_worktree: false,
            resume: None,
            continue_last: false,
            stage: None,
            permissions: Vec::new(),
            widen_permissions: false,
            fork: true,
            native_session_id: Some("native-codex".into()),
        };
        let source_command = "source-harness-command --native native-codex";
        let resolved = resolve_fork(&c, &db, &spec, &launch, "codex", source_command, None)
            .expect("matching provider resolves");

        assert!(
            resolved.argv.iter().any(|arg| arg.contains(source_command)),
            "the source harness command must survive launch composition: {:?}",
            resolved.argv
        );
        assert!(
            resolved
                .env
                .iter()
                .any(|(key, value)| key == "THEGN_TEST_FORK_AGENT_ENV" && value == "fresh-context"),
            "configured launch context must still be composed: {:?}",
            resolved.env
        );
    }

    fn launch(agent: &str, prompt: &str) -> thegn_svc::control::AgentLaunch {
        thegn_svc::control::AgentLaunch {
            agent: agent.into(),
            backend: None,
            prompt: prompt.into(),
            headless: None,
            bind_worktree: false,
            resume: None,
            continue_last: false,
            stage: None,
            permissions: Vec::new(),
            widen_permissions: false,
            fork: false,
            native_session_id: Some("caller-supplied".into()),
        }
    }

    #[test]
    fn daemon_launched_agents_carry_a_sanitized_caller_label() {
        assert_eq!(
            super::caller_env("pipeline-coder"),
            (
                "THEGN_CALLER".to_string(),
                "agent:pipeline-coder".to_string()
            )
        );
        assert_eq!(super::caller_env("bad name;rm").1, "invalid");
    }

    #[test]
    fn uuid_v4_has_the_version_and_variant_bits() {
        assert_eq!(uuid_v4([0xff; 16]), "ffffffff-ffff-4fff-bfff-ffffffffffff");
    }

    #[test]
    fn a_fresh_headless_claude_launch_gets_a_minted_native_id() {
        let mut l = launch("claude", "do it");
        let id = assign_native_session_id(&cfg(), &mut l, || Some([7; 16])).expect("assigned");
        assert_eq!(l.native_session_id.as_deref(), Some(id.as_str()));
        assert_ne!(id, "caller-supplied", "a caller value is never trusted");
        // No entropy: no caller value is retained as the identity of a new
        // Claude conversation.
        let mut l = launch("claude", "do it");
        assert_eq!(assign_native_session_id(&cfg(), &mut l, || None), None);
        assert_eq!(l.native_session_id, None);
    }

    #[test]
    fn claude_recipe_keeps_only_the_identity_used_for_the_launch() {
        let config = cfg();
        let spec = OpenSpec::default();

        let mut interactive = launch("claude", "");
        interactive.native_session_id = Some("00000000-0000-4000-8000-000000000001".into());
        assert_eq!(
            assign_native_session_id(&config, &mut interactive, || Some([7; 16])),
            None
        );
        let recipe = crate::daemon::fork::agent_recipe(&config, &interactive, &spec)
            .expect("interactive Claude recipe");
        assert!(matches!(
            recipe,
            thegn_core::session_fork::DaemonRecipe::Agent {
                native_session_id: None,
                ..
            }
        ));

        let mut headless_without_entropy = launch("claude", "do it");
        headless_without_entropy.native_session_id =
            Some("00000000-0000-4000-8000-000000000002".into());
        assert_eq!(
            assign_native_session_id(&config, &mut headless_without_entropy, || None),
            None
        );
        let recipe = crate::daemon::fork::agent_recipe(&config, &headless_without_entropy, &spec)
            .expect("headless Claude recipe");
        assert!(matches!(
            recipe,
            thegn_core::session_fork::DaemonRecipe::Agent {
                native_session_id: None,
                ..
            }
        ));

        let mut minted = launch("claude", "do it");
        let assigned = assign_native_session_id(&config, &mut minted, || Some([7; 16]))
            .expect("minted Claude id");
        let recipe = crate::daemon::fork::agent_recipe(&config, &minted, &spec)
            .expect("minted Claude recipe");
        assert!(matches!(
            recipe,
            thegn_core::session_fork::DaemonRecipe::Agent {
                native_session_id: Some(native_session_id),
                ..
            } if native_session_id == assigned
        ));
    }

    #[test]
    fn named_backend_controls_native_identity_and_retained_recipe() {
        let mut config = cfg();
        config.agents.push(thegn_core::config::NamedCommand {
            name: "worker".into(),
            command: "claude".into(),
            provider: Some("claude".into()),
            harness: Some("claude".into()),
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: None,
            drawer_cwd: None,
            hints: Vec::new(),
            backends: vec![thegn_core::config::AgentBackend {
                name: "codex-backend".into(),
                harness: "codex".into(),
                model: None,
                env: Default::default(),
                account: None,
                params: Default::default(),
                headroom: Default::default(),
                timeout_secs: None,
                cost_class: Default::default(),
                allow_metered: false,
            }],
            failover: Default::default(),
            params: Default::default(),
        });
        let mut codex_launch = launch("worker", "task");
        codex_launch.backend = Some("codex-backend".into());
        codex_launch.native_session_id = Some("native-codex".into());
        let codex_config =
            config_with_backend(&config, "worker", "codex-backend").expect("select Codex backend");
        assert_eq!(
            assign_native_session_id(&codex_config, &mut codex_launch, || Some([7; 16])),
            None
        );
        let recipe =
            crate::daemon::fork::agent_recipe(&codex_config, &codex_launch, &OpenSpec::default())
                .expect("Codex backend recipe");
        assert!(matches!(
            recipe,
            thegn_core::session_fork::DaemonRecipe::Agent {
                harness,
                native_session_id: Some(native_session_id),
                ..
            } if harness == "codex" && native_session_id == "native-codex"
        ));

        config.agents[0].command = "codex".into();
        config.agents[0].provider = Some("codex".into());
        config.agents[0].harness = Some("codex".into());
        config.agents[0].backends[0].harness = "claude".into();
        let mut claude_launch = launch("worker", "task");
        claude_launch.backend = Some("codex-backend".into());
        let claude_config =
            config_with_backend(&config, "worker", "codex-backend").expect("select Claude backend");
        let assigned =
            assign_native_session_id(&claude_config, &mut claude_launch, || Some([7; 16]))
                .expect("Claude backend gets a minted identity");
        let recipe =
            crate::daemon::fork::agent_recipe(&claude_config, &claude_launch, &OpenSpec::default())
                .expect("Claude backend recipe");
        assert!(matches!(
            recipe,
            thegn_core::session_fork::DaemonRecipe::Agent {
                harness,
                native_session_id: Some(native_session_id),
                ..
            } if harness == "claude" && native_session_id == assigned
        ));
    }

    #[test]
    fn a_named_backend_admits_an_exact_resume_but_no_stage_or_continue() {
        let mut l = launch("worker", "continue");
        l.backend = Some("claude-a".into());
        l.resume = Some("native-1".into());
        ensure_backend_admissible(&l).expect("an exact resume keeps its backend");
        l.stage = Some("code".into());
        assert!(ensure_backend_admissible(&l).is_err());
        l.stage = None;
        l.resume = None;
        l.continue_last = true;
        assert!(ensure_backend_admissible(&l).is_err());
    }

    #[test]
    fn launches_that_cannot_vouch_for_an_id_carry_none() {
        // Non-assignable harness, interactive launch, continue-latest.
        let mut l = launch("aider", "do it");
        assert_eq!(
            assign_native_session_id(&cfg(), &mut l, || Some([1; 16])),
            None
        );
        let mut l = launch("claude", "");
        assert_eq!(
            assign_native_session_id(&cfg(), &mut l, || Some([1; 16])),
            None
        );
        let mut l = launch("claude", "x");
        l.continue_last = true;
        assert_eq!(
            assign_native_session_id(&cfg(), &mut l, || Some([1; 16])),
            None
        );
        // A fork's field names its source and is left alone.
        let mut l = launch("claude", "x");
        l.fork = true;
        assert_eq!(
            assign_native_session_id(&cfg(), &mut l, || Some([1; 16])),
            None
        );
        assert_eq!(l.native_session_id.as_deref(), Some("caller-supplied"));
        // Exact resume carries the resumed id forward.
        let mut l = launch("claude", "nudge");
        l.resume = Some("sess-9".into());
        assert_eq!(
            assign_native_session_id(&cfg(), &mut l, || Some([1; 16])).as_deref(),
            Some("sess-9")
        );
    }

    /// An explicit headless resume with no prompt has nothing to put in the
    /// non-interactive template; it is refused rather than silently opening the
    /// interactive resume form, which would wait on input forever (THE-3409).
    #[test]
    fn headless_resume_without_a_prompt_is_refused_not_interactive() {
        for prompt in ["", "   \n"] {
            let err = command_for(&cfg(), "claude", prompt, true, Some("sess-1"), false, None)
                .expect_err("an empty headless resume must not resolve");
            assert!(
                err.to_string().contains("headless resume"),
                "names the refusal: {err}"
            );

            let err = command_for(&cfg(), "codex", prompt, true, Some("sess-1"), false, None)
                .expect_err("a blank headless resume without a template must not resolve");
            assert!(
                err.to_string().contains("headless resume"),
                "names the refusal: {err}"
            );
        }
        // The interactive resume with no prompt is still the plain resume form.
        let interactive = command_for(&cfg(), "claude", "", false, Some("sess-1"), false, None)
            .expect("resolves");
        assert!(
            interactive.starts_with("claude --resume "),
            "got {interactive}"
        );
        let interactive =
            command_for(&cfg(), "codex", "", false, Some("sess-1"), false, None).expect("resolves");
        assert_eq!(interactive, "codex resume sess-1");
    }

    /// A headless resume (the autonomous retry) is the non-interactive form
    /// with the cold launch's permission mode; an interactive resume is not.
    #[test]
    fn headless_resume_is_noninteractive_with_the_prompt_inside() {
        let cmd = command_for(
            &cfg(),
            "claude",
            "carry on",
            true,
            Some("sess-1"),
            false,
            None,
        )
        .expect("resolves");
        assert!(cmd.starts_with("claude -p "), "got {cmd}");
        assert!(cmd.contains("--resume sess-1"), "got {cmd}");
        assert!(cmd.contains("--permission-mode acceptEdits"), "got {cmd}");
        assert!(cmd.contains("carry on"), "got {cmd}");
        let interactive = command_for(
            &cfg(),
            "claude",
            "carry on",
            false,
            Some("sess-1"),
            false,
            None,
        )
        .expect("resolves");
        assert!(
            interactive.starts_with("claude --resume "),
            "got {interactive}"
        );
    }

    #[test]
    fn parity_degraded_worktree_refuses_headless_launch() {
        let db = Db::open_memory().expect("in-memory db");
        db.set_ui_state("parity_degraded", "/wt/p", "x")
            .expect("mark parity degraded");
        let mut config = cfg();
        config.agents.push(named("claude", "claude"));
        let spec = OpenSpec {
            worktree: Some("/wt/p".into()),
            ..OpenSpec::default()
        };
        let headless = AgentLaunch {
            agent: "claude".into(),
            backend: None,
            prompt: "do it".into(),
            headless: None,
            bind_worktree: false,
            resume: None,
            continue_last: false,
            stage: None,
            permissions: Vec::new(),
            widen_permissions: false,
            fork: false,
            native_session_id: None,
        };
        let err = resolve(&config, &db, &spec, &headless, None, None).expect_err("must refuse");
        assert!(err.to_string().contains("local parity"), "got {err}");

        let interactive = AgentLaunch {
            prompt: String::new(),
            headless: Some(false),
            ..headless
        };
        config.sandbox.enabled = false;
        let interactive_error = match resolve(&config, &db, &spec, &interactive, None, None) {
            Ok(_) => None,
            Err(error) => Some(error.to_string()),
        };
        assert!(
            interactive_error
                .as_deref()
                .is_none_or(|error| !error.contains("local parity")),
            "interactive open was refused for parity: {interactive_error:?}"
        );
    }

    #[test]
    fn stage_digest_mismatch_refuses_before_any_launch() {
        let db = Db::open_memory().expect("in-memory db");
        let mut claimed = cfg();
        claimed.agents.push(named("worker", "claude"));
        claimed
            .pipeline
            .stages
            .push(thegn_core::config_pipeline::PipelineStage {
                name: "review".into(),
                agent: "worker".into(),
                permissions: vec!["Read".into()],
                ..Default::default()
            });
        let digest =
            thegn_core::pipeline_launch_digest::stage_launch_digest(&claimed, "worker", "review")
                .expect("claimed digest");
        let mut current = claimed.clone();
        current.pipeline.stages[0].permissions.push("Bash".into());
        let spec = OpenSpec {
            env: vec![(
                thegn_core::pipeline_launch_digest::STAGE_CONFIG_DIGEST_ENV.into(),
                digest,
            )],
            ..OpenSpec::default()
        };
        let launch = AgentLaunch {
            stage: Some("review".into()),
            ..launch("worker", "rendered prompt")
        };
        let error = resolve(&current, &db, &spec, &launch, None, None).expect_err("drift refuses");
        assert!(
            error
                .to_string()
                .contains("changed between claim and launch"),
            "got {error}"
        );
    }

    #[test]
    fn stage_digest_unknown_agent_keeps_configured_agent_refusal() {
        let db = Db::open_memory().expect("in-memory db");
        let mut config = cfg();
        config
            .pipeline
            .stages
            .push(thegn_core::config_pipeline::PipelineStage {
                name: "review".into(),
                agent: "worker".into(),
                ..Default::default()
            });
        let spec = OpenSpec {
            env: vec![(
                thegn_core::pipeline_launch_digest::STAGE_CONFIG_DIGEST_ENV.into(),
                "0".repeat(64),
            )],
            ..OpenSpec::default()
        };
        let launch = AgentLaunch {
            stage: Some("review".into()),
            ..launch(
                "pipeline-smoke-agent-that-is-not-configured",
                "rendered prompt",
            )
        };
        let error =
            resolve(&config, &db, &spec, &launch, None, None).expect_err("unknown agent refuses");
        assert!(
            error
                .to_string()
                .contains("unknown configured agent `pipeline-smoke-agent-that-is-not-configured`")
        );
    }

    #[test]
    fn stage_digest_match_resolves() {
        let db = Db::open_memory().expect("in-memory db");
        let mut config = cfg();
        config.agents.push(named("worker", "claude"));
        config
            .pipeline
            .stages
            .push(thegn_core::config_pipeline::PipelineStage {
                name: "review".into(),
                agent: "worker".into(),
                ..Default::default()
            });
        let digest =
            thegn_core::pipeline_launch_digest::stage_launch_digest(&config, "worker", "review")
                .expect("digest");
        let spec = OpenSpec {
            env: vec![(
                thegn_core::pipeline_launch_digest::STAGE_CONFIG_DIGEST_ENV.into(),
                digest,
            )],
            ..OpenSpec::default()
        };
        let launch = AgentLaunch {
            stage: Some("review".into()),
            ..launch("worker", "rendered prompt")
        };
        if let Err(error) = resolve(&config, &db, &spec, &launch, None, None) {
            assert!(
                !error
                    .to_string()
                    .contains("changed between claim and launch"),
                "matching config was treated as drift: {error}"
            );
        }
    }

    #[test]
    fn stage_digest_launch_bound_open_without_digest_is_refused() {
        let worktree = tempfile::tempdir().expect("isolated worktree");
        let _state = crate::daemon::support::IsolatedState::new();
        let db = Db::open_memory().expect("in-memory db");
        let mut config = cfg();
        config.sandbox.enabled = false;
        config.agents.push(named("worker", "claude"));
        config
            .pipeline
            .stages
            .push(thegn_core::config_pipeline::PipelineStage {
                name: "review".into(),
                agent: "worker".into(),
                ..Default::default()
            });
        let spec = OpenSpec {
            worktree: Some(worktree.path().to_string_lossy().into_owned()),
            env: vec![(
                super::super::stage_launch::STAGE_LAUNCH_ENV.into(),
                "a".repeat(32),
            )],
            ..OpenSpec::default()
        };
        let launch = AgentLaunch {
            stage: Some("review".into()),
            ..launch("worker", "rendered prompt")
        };
        let error =
            resolve(&config, &db, &spec, &launch, None, None).expect_err("digest is required");
        assert!(
            error.to_string().contains("no stage configuration digest"),
            "got {error}"
        );
    }

    #[test]
    fn stage_digest_plain_layered_open_without_launch_id_still_resolves() {
        let worktree = tempfile::tempdir().expect("isolated worktree");
        let _state = crate::daemon::support::IsolatedState::new();
        let db = Db::open_memory().expect("in-memory db");
        let mut config = cfg();
        config.sandbox.enabled = false;
        config.agents.push(named("worker", "claude"));
        config
            .pipeline
            .stages
            .push(thegn_core::config_pipeline::PipelineStage {
                name: "review".into(),
                agent: "worker".into(),
                ..Default::default()
            });
        let launch = AgentLaunch {
            stage: Some("review".into()),
            ..launch("worker", "rendered prompt")
        };
        let spec = OpenSpec {
            worktree: Some(worktree.path().to_string_lossy().into_owned()),
            ..OpenSpec::default()
        };
        if let Err(error) = resolve(&config, &db, &spec, &launch, None, None) {
            assert!(
                !error.to_string().contains("no stage configuration digest")
                    && !error
                        .to_string()
                        .contains("changed between claim and launch"),
                "{error}"
            );
        }
    }

    #[test]
    fn launch_command_over_the_limit_is_refused_before_launch() {
        let worktree = tempfile::tempdir().expect("isolated worktree");
        let _state = crate::daemon::support::IsolatedState::new();
        let db = Db::open_memory().expect("in-memory db");
        let worktree_path = worktree.path().to_string_lossy().into_owned();
        db.put_workspace(&worktree_path, "test", "dir")
            .expect("register workspace");
        db.put_worktree(
            "test/main",
            &worktree_path,
            &worktree_path,
            "main",
            None,
            None,
        )
        .expect("register worktree");
        let config = Config {
            sandbox: thegn_core::config::SandboxConfig {
                enabled: false,
                ..Default::default()
            },
            ..cfg()
        };
        let spec = OpenSpec {
            cwd: Some(worktree_path.clone()),
            worktree: Some(worktree_path.clone()),
            ..OpenSpec::default()
        };
        let launch = AgentLaunch {
            agent: "claude".into(),
            backend: None,
            prompt: "x".repeat(200 * 1024),
            headless: Some(true),
            bind_worktree: true,
            resume: None,
            continue_last: false,
            stage: None,
            permissions: Vec::new(),
            widen_permissions: false,
            fork: false,
            native_session_id: None,
        };

        let error = match resolve(&config, &db, &spec, &launch, None, None) {
            Ok(_) => panic!("oversized launch command must be refused"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(message.contains("byte limit"), "got {message}");
        let rendered = command_for(&config, "claude", &launch.prompt, true, None, false, None)
            .expect("oversized prompt renders");
        assert!(
            message.contains(&format!(
                "{} bytes, over the {} byte limit",
                rendered.len(),
                crate::agent_run::MAX_RENDERED_COMMAND_BYTES
            )),
            "error must report rendered and permitted byte sizes: {message}"
        );
        assert_eq!(
            db.worktree_agent(&worktree_path)
                .expect("worktree agent read"),
            None
        );
    }

    #[test]
    fn launch_command_limit_table() {
        let limit = crate::agent_run::MAX_RENDERED_COMMAND_BYTES;
        assert!(check_launch_command(&"x".repeat(limit - 1)).is_ok());
        assert!(check_launch_command(&"x".repeat(limit)).is_ok());
        assert!(check_launch_command(&"x".repeat(limit + 1)).is_err());

        let config = cfg();
        let prompt = "x".repeat(200 * 1024);
        let forms = [
            ("headless", true, None, false),
            ("interactive", false, None, false),
            ("resume", true, Some("sess-1"), false),
            ("continue", true, None, true),
        ];
        for (form, headless, resume, continue_last) in forms {
            let command = command_for(
                &config,
                "claude",
                &prompt,
                headless,
                resume,
                continue_last,
                None,
            )
            .unwrap_or_else(|error| panic!("{form} command should render: {error}"));
            assert!(
                check_launch_command(&command).is_err(),
                "{form} command must exceed the limit"
            );
        }
    }

    #[test]
    fn launch_command_with_a_small_prompt_still_resolves() {
        let worktree = tempfile::tempdir().expect("isolated worktree");
        let _state = crate::daemon::support::IsolatedState::new();
        let db = Db::open_memory().expect("in-memory db");
        let worktree_path = worktree.path().to_string_lossy().into_owned();
        db.put_workspace(&worktree_path, "test", "dir")
            .expect("register workspace");
        db.put_worktree(
            "test/main",
            &worktree_path,
            &worktree_path,
            "main",
            None,
            None,
        )
        .expect("register worktree");
        let config = Config {
            sandbox: thegn_core::config::SandboxConfig {
                enabled: false,
                ..Default::default()
            },
            ..cfg()
        };
        let spec = OpenSpec {
            cwd: Some(worktree_path.clone()),
            worktree: Some(worktree_path.clone()),
            ..OpenSpec::default()
        };
        let launch = AgentLaunch {
            agent: "claude".into(),
            backend: None,
            prompt: "x".repeat(4 * 1024),
            headless: Some(true),
            bind_worktree: true,
            resume: None,
            continue_last: false,
            stage: None,
            permissions: Vec::new(),
            widen_permissions: false,
            fork: false,
            native_session_id: None,
        };

        let resolved =
            resolve(&config, &db, &spec, &launch, None, None).expect("small prompt resolves");
        assert!(resolved.prompt_file.is_none());
        assert!(
            resolved
                .spec
                .env
                .iter()
                .any(|(key, value)| key == "THEGN_PROMPT" && value == &launch.prompt),
            "the small prompt remains in the launch environment"
        );
        assert_eq!(
            db.worktree_agent(&worktree_path)
                .expect("worktree agent read")
                .as_deref(),
            Some("claude"),
            "the small prompt still binds the selected agent"
        );
    }

    /// Regression: a caller-supplied `native_session_id` on a launch the
    /// daemon did not vouch for (interactive, or no entropy) was appended as
    /// `--session-id <caller value>`, so claude was handed an id thegn never
    /// minted (and refuses to start on a non-UUID one). Only the assigned id
    /// may become the harness's session identity.
    #[test]
    fn only_the_assigned_native_id_reaches_the_harness() {
        let worktree = tempfile::tempdir().expect("isolated worktree");
        let _state = crate::daemon::support::IsolatedState::new();
        let db = Db::open_memory().expect("in-memory db");
        let worktree_path = worktree.path().to_string_lossy().into_owned();
        db.put_workspace(&worktree_path, "test", "dir")
            .expect("register workspace");
        db.put_worktree(
            "test/main",
            &worktree_path,
            &worktree_path,
            "main",
            None,
            None,
        )
        .expect("register worktree");
        let config = Config {
            sandbox: thegn_core::config::SandboxConfig {
                enabled: false,
                ..Default::default()
            },
            ..cfg()
        };
        let spec = OpenSpec {
            cwd: Some(worktree_path.clone()),
            worktree: Some(worktree_path.clone()),
            ..OpenSpec::default()
        };
        let joined = |resolved: &ResolvedLaunch| resolved.spec.argv.join(" ");

        // Interactive: nothing is vouched, and the caller's value must not
        // become either the command identity or the retained fork identity.
        let mut interactive = launch("claude", "");
        let assigned = assign_native_session_id(&config, &mut interactive, || Some([7; 16]));
        assert_eq!(assigned, None);
        assert_eq!(interactive.native_session_id, None);
        let resolved = resolve(&config, &db, &spec, &interactive, None, assigned.as_deref())
            .expect("interactive resolves");
        assert!(
            !joined(&resolved).contains("--session-id"),
            "{:?}",
            resolved.spec.argv
        );

        // Headless without entropy: still nothing vouched, still no flag.
        let mut headless = launch("claude", "do it");
        let assigned = assign_native_session_id(&config, &mut headless, || None);
        let resolved = resolve(&config, &db, &spec, &headless, None, assigned.as_deref())
            .expect("headless resolves");
        assert!(
            !joined(&resolved).contains("caller-supplied"),
            "{:?}",
            resolved.spec.argv
        );

        // Headless with entropy: the minted id is the session identity.
        let mut headless = launch("claude", "do it");
        let assigned =
            assign_native_session_id(&config, &mut headless, || Some([7; 16])).expect("minted");
        let resolved = resolve(&config, &db, &spec, &headless, None, Some(&assigned))
            .expect("headless resolves");
        assert!(
            joined(&resolved).contains(&format!("--session-id {assigned}")),
            "{:?}",
            resolved.spec.argv
        );
    }

    /// A real git worktree on a `tg/` branch (signing off) for prompt-file tests.
    #[expect(clippy::disallowed_methods, reason = "isolated Git fixture subprocess")]
    fn prompt_file_worktree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("isolated worktree");
        let steps: [&[&str]; 2] = [
            &["init", "-q", "-b", "tg/prompt-file"],
            &[
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=thegn",
                "-c",
                "user.email=thegn@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        ];
        for args in steps {
            let out = thegn_core::util::git_cmd(dir.path())
                .args(args)
                .output()
                .expect("git runs");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        dir
    }

    fn prompt_file_fixture(
        worktree: &std::path::Path,
        prompt: String,
    ) -> (Db, Config, OpenSpec, AgentLaunch) {
        let db = Db::open_memory().expect("in-memory db");
        let worktree_path = worktree.to_string_lossy().into_owned();
        db.put_workspace(&worktree_path, "test", "dir")
            .expect("register workspace");
        db.put_worktree(
            "test/tg/prompt-file",
            &worktree_path,
            &worktree_path,
            "tg/prompt-file",
            None,
            None,
        )
        .expect("register worktree");
        let mut config = Config {
            sandbox: thegn_core::config::SandboxConfig {
                enabled: false,
                ..Default::default()
            },
            ..cfg()
        };
        config
            .agents
            .push(named("filer", "filer-agent --prompt-file {prompt_file}"));
        let spec = OpenSpec {
            cwd: Some(worktree_path.clone()),
            worktree: Some(worktree_path),
            ..OpenSpec::default()
        };
        let launch = AgentLaunch {
            agent: "filer".into(),
            backend: None,
            prompt,
            headless: Some(true),
            bind_worktree: false,
            resume: None,
            continue_last: false,
            stage: None,
            permissions: Vec::new(),
            widen_permissions: false,
            fork: false,
            native_session_id: None,
        };
        (db, config, spec, launch)
    }

    fn prompt_files(worktree: &std::path::Path) -> Vec<std::path::PathBuf> {
        match std::fs::read_dir(worktree.join(".git/thegn-task")) {
            Ok(entries) => entries
                .map(|entry| entry.expect("task dir entry").path())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    #[test]
    fn headless_prompt_file_launch_persists_an_owner_only_file_and_no_env_copy() {
        let _state = crate::daemon::support::IsolatedState::new();
        let worktree = prompt_file_worktree();
        let prompt = "SECRET-PROMPT-THE-1986".to_string();
        let (db, config, spec, launch) = prompt_file_fixture(worktree.path(), prompt.clone());

        let result = resolve(&config, &db, &spec, &launch, None, None);
        if crate::agent_run::headless_unsupported().is_some() {
            let message = format!("{:#}", result.expect_err("no prompt file off unix"));
            assert!(message.contains("{prompt_file}"), "got {message}");
            assert!(prompt_files(worktree.path()).is_empty());
            return;
        }
        let resolved = result.expect("prompt-file launch resolves");
        let files = prompt_files(worktree.path());
        assert_eq!(files.len(), 1, "exactly one prompt file: {files:?}");
        let path = &files[0];
        assert_eq!(std::fs::read_to_string(path).expect("read prompt"), prompt);
        if let Some(mode) = thegn_core::fsperm::mode_bits(path).expect("prompt file mode") {
            assert_eq!(mode, 0o600, "prompt file must be owner-only");
        }
        let argv = resolved.spec.argv.join(" ");
        assert!(
            argv.contains(path.to_str().expect("utf-8 path")),
            "the command names the prompt file: {argv}"
        );
        assert!(
            !argv.contains(&prompt),
            "a prompt-file launch keeps the prompt out of argv: {argv}"
        );
        assert!(
            resolved
                .spec
                .env
                .iter()
                .all(|(key, _)| key != "THEGN_PROMPT"),
            "a prompt-file launch keeps the prompt out of the environment"
        );
        assert!(
            resolved
                .spec
                .env
                .iter()
                .all(|(_, value)| !value.contains(&prompt)),
            "no environment value carries the prompt"
        );
        // THE-3302: the file goes to the session with the spec, and lives
        // exactly as long as whoever holds it.
        let file = resolved
            .prompt_file
            .expect("the session receives the prompt file");
        assert_eq!(file.path(), path.as_path());
        drop(file);
        assert!(!path.exists(), "the session's end removes its prompt file");
    }

    #[test]
    fn headless_prompt_file_keeps_leading_dash_prompt_bytes_verbatim() {
        // A prompt transported in the file never appears as an argv word, so
        // it must not gain the argv option guard's leading space, even at the
        // exact payload-size boundary where one extra byte is refused.
        let _state = crate::daemon::support::IsolatedState::new();
        let prompts = [
            "- task".to_string(),
            format!(
                "-{}",
                "x".repeat(crate::agent_run::MAX_AGENT_PAYLOAD_BYTES - 1)
            ),
        ];
        for prompt in prompts {
            assert!(prompt.starts_with('-'));
            let worktree = prompt_file_worktree();
            let (db, config, spec, launch) = prompt_file_fixture(worktree.path(), prompt.clone());
            let result = resolve(&config, &db, &spec, &launch, None, None);
            if crate::agent_run::headless_unsupported().is_some() {
                assert!(result.is_err());
                assert!(prompt_files(worktree.path()).is_empty());
                continue;
            }
            let resolved = result.expect("prompt-file launch resolves");
            let files = prompt_files(worktree.path());
            assert_eq!(files.len(), 1, "exactly one prompt file: {files:?}");
            assert_eq!(
                std::fs::read_to_string(&files[0]).expect("read prompt"),
                prompt,
                "a {}-byte leading-dash prompt is written verbatim",
                prompt.len()
            );
            drop(resolved);
        }
    }

    #[test]
    fn oversized_payload_is_refused_before_any_prompt_file_write() {
        let _state = crate::daemon::support::IsolatedState::new();
        let worktree = prompt_file_worktree();
        let prompt = "x".repeat(2 * 1024 * 1024);
        let (db, config, spec, launch) = prompt_file_fixture(worktree.path(), prompt);

        let message = match resolve(&config, &db, &spec, &launch, None, None) {
            Ok(_) => panic!("a 2 MiB payload must be refused"),
            Err(error) => format!("{error:#}"),
        };
        assert!(
            message.contains(&format!(
                "{} bytes, over the {} byte payload limit",
                2 * 1024 * 1024,
                crate::agent_run::MAX_AGENT_PAYLOAD_BYTES
            )),
            "the refusal names both sizes: {message}"
        );
        assert!(
            prompt_files(worktree.path()).is_empty(),
            "no prompt file is written for a refused payload"
        );
    }

    #[test]
    fn prompt_file_template_without_a_worktree_host_is_refused() {
        let mut config = cfg();
        config
            .agents
            .push(named("filer", "filer-agent --prompt-file {prompt_file}"));
        let message = format!(
            "{:#}",
            command_for(&config, "filer", "do it", true, None, false, None)
                .expect_err("no host to hold the prompt file")
        );
        assert!(message.contains("{prompt_file}"), "got {message}");
    }

    #[test]
    fn interactive_prompt_to_a_prompt_file_template_is_refused() {
        let mut config = cfg();
        config
            .agents
            .push(named("filer", "filer-agent --prompt-file {prompt_file}"));
        let message = format!(
            "{:#}",
            command_for(&config, "filer", "do it", false, None, false, None)
                .expect_err("an interactive open cannot fill {prompt_file}")
        );
        assert!(message.contains("{prompt_file}"), "got {message}");
    }

    #[test]
    fn env_prompt_copy_is_bounded_like_the_queue_runner() {
        // A fork does not render the prompt into argv, so the THEGN_PROMPT
        // copy is the only place a large (under-budget) prompt lands.
        let worktree = tempfile::tempdir().expect("isolated worktree");
        let _state = crate::daemon::support::IsolatedState::new();
        let mut c = cfg();
        c.sandbox.enabled = false;
        c.agents.push(thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            provider: Some("codex".into()),
            ..named("worker", "codex")
        });
        let db = Db::open_memory().expect("in-memory db");
        let spec = OpenSpec {
            cwd: Some(worktree.path().to_string_lossy().into_owned()),
            worktree: Some(worktree.path().to_string_lossy().into_owned()),
            ..Default::default()
        };
        let limit = crate::agent_run::MAX_RENDERED_COMMAND_BYTES;
        let launch = AgentLaunch {
            agent: "worker".into(),
            backend: None,
            prompt: "y".repeat(limit * 3),
            headless: Some(false),
            bind_worktree: false,
            resume: None,
            continue_last: false,
            stage: None,
            permissions: Vec::new(),
            widen_permissions: false,
            fork: true,
            native_session_id: Some("native-codex".into()),
        };
        let resolved = resolve_fork(
            &c,
            &db,
            &spec,
            &launch,
            "codex",
            "source-harness-command --native native-codex",
            None,
        )
        .expect("fork resolves");
        let copy = resolved
            .env
            .iter()
            .find(|(key, _)| key == "THEGN_PROMPT")
            .map(|(_, value)| value)
            .expect("the prompt is still exported");
        assert!(
            copy.len() <= limit,
            "THEGN_PROMPT is bounded: {} > {limit}",
            copy.len()
        );
        assert!(copy.contains("task data omitted"));
    }

    fn hold_cfg() -> Config {
        use thegn_core::config::{EnvConfig, PlacementMode};
        let mut cfg = Config::default();
        let env = |placement, provider: &str, lifetime| {
            let mut env = EnvConfig {
                placement,
                ..EnvConfig::default()
            };
            env.provider.provider = provider.into();
            env.provider.max_lifetime_secs = lifetime;
            env
        };
        cfg.env
            .insert("spr".into(), env(PlacementMode::Provider, "sprites", 0));
        cfg.env.insert(
            "spr-1h".into(),
            env(PlacementMode::Provider, "sprites", 3600),
        );
        cfg.env
            .insert("vercel".into(), env(PlacementMode::Provider, "vercel", 0));
        cfg.env
            .insert("ssh".into(), env(PlacementMode::Ssh, "sprites", 0));
        cfg
    }

    fn launched(remote: bool, degraded: bool) -> LaunchSpec {
        LaunchSpec {
            argv: vec!["thegn".into(), "sprite-exec".into()],
            cwd: None,
            env: Vec::new(),
            secret_env_file: None,
            backend: "provider".into(),
            warnings: Vec::new(),
            degraded,
            remote,
            provider_sandbox: false,
        }
    }

    fn hold(env: &str, autonomous: bool, remote: bool, degraded: bool) -> Option<(String, String)> {
        sprite_hold_env(&hold_cfg(), autonomous, &launched(remote, degraded), || {
            Some(env.to_owned())
        })
    }

    #[test]
    fn headless_or_staged_sprite_launches_carry_the_hold_ceiling() {
        use thegn_core::sprite_hold::{HOLD_DEFAULT_CEILING_SECS, HOLD_ENV};
        assert_eq!(
            hold("spr", true, true, false),
            Some((HOLD_ENV.to_owned(), HOLD_DEFAULT_CEILING_SECS.to_string()))
        );
        assert_eq!(
            hold("spr-1h", true, true, false),
            Some((HOLD_ENV.to_owned(), "3600".to_owned()))
        );
    }

    #[test]
    fn interactive_degraded_or_non_sprite_launches_get_no_hold() {
        assert_eq!(hold("spr", false, true, false), None, "interactive");
        assert_eq!(hold("spr", true, false, false), None, "ran locally");
        assert_eq!(hold("spr", true, true, true), None, "degraded to the host");
        assert_eq!(hold("vercel", true, true, false), None, "not sprites");
        assert_eq!(
            hold("ssh", true, true, false),
            None,
            "not a provider placement"
        );
        assert_eq!(hold("missing", true, true, false), None, "unknown env");
        let none = sprite_hold_env(&hold_cfg(), true, &launched(true, false), || None);
        assert_eq!(none, None, "unresolvable env");
    }

    #[test]
    fn an_interactive_launch_never_resolves_the_env() {
        let resolved = std::cell::Cell::new(false);
        let out = sprite_hold_env(&hold_cfg(), false, &launched(true, false), || {
            resolved.set(true);
            Some("spr".to_owned())
        });
        assert_eq!(out, None);
        assert!(!resolved.get(), "the DB/env resolution must not run");
    }
}
