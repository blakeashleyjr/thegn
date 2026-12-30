//! `thegn agent <action>` — coding-agent introspection over the harness seam.
//!
//! `list` is the compact "what will actually run" view — one line per
//! `[[agents]]`/`[[tools]]` entry and per pipeline stage with its effective
//! harness, model, env keys and permission count (the `agent.list`
//! capability). Written for agents to read: terse by default, `--json` for
//! scripts, no process launched and no secret value printed (env is keys only).
//! It also lists the recorded cloud sessions that still run or need a person
//! (THE-4593), read from the local worker ledger without a provider call.
//!
//! `sessions` lists the sessions each configured harness has recorded locally
//! (the `agent.sessions` capability): a bounded, read-on-demand filesystem scan
//! that never launches a harness, spends tokens, or reveals credential material.
//! It answers locally without a running daemon — the same read-on-demand shape
//! the MCP tool and the HTTP route serve.
//!
//! `run` spawns a headless agent into a worktree in one command and, with
//! `--wait`, blocks until it exits and prints its output tail (THE-2005; the
//! logic lives in [`super::agent_spawn`]).
//!
//! `result` is the read-only companion for a run started without `--wait`: it
//! reports the session's status and an output tail without waiting for exit.

use anyhow::Result;
use std::collections::HashSet;
use std::fmt::Write as _;
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::outln;

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Lifecycle-hook entry point written by `thegn mcp wire` into Claude's
    /// and Codex's settings: reports a finished turn (`stop`) or a request
    /// for you (`attention`) to the daemon over the control socket, so the
    /// sidebar dot and attention queue are exact. Always exits 0 and prints
    /// nothing: a hook must never disturb the agent.
    #[command(hide = true)]
    Hook {
        /// The agent kind calling the hook (`claude`, `codex`).
        agent: String,
        /// `stop` (turn finished) or `attention` (needs you); anything else
        /// is ignored.
        event: String,
        /// Trailing payload (Codex appends its event JSON here).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        payload: Vec<String>,
    },
    /// What each agent entry and pipeline stage actually launches as: harness,
    /// model, env keys, permission count (compact; `--json` for scripts). Also
    /// lists cloud sessions that still run or are orphaned, stale or
    /// uncollected.
    List {
        /// Emit a JSON object `{agents, stages, cloud_sessions}` instead of
        /// lines; `cloud_sessions` is null when the ledger cannot be read.
        #[arg(long)]
        json: bool,
    },
    /// Show configured backend headroom and provider reset times.
    Backends {
        /// Restrict output to one configured agent role.
        #[arg(long)]
        agent: Option<String>,
        /// Emit a JSON array instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// List discovered coding-agent sessions (harness, id, worktree, summary).
    Sessions {
        /// Only sessions whose recorded working dir is this worktree.
        #[arg(long)]
        worktree: Option<String>,
        /// Only sessions from this harness id (`claude`, `codex`, …).
        #[arg(long)]
        harness: Option<String>,
        /// Emit a JSON array instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Spawn a headless agent into a worktree in one command: the brief is
    /// resolved, the session opens headless and bound to the worktree (its
    /// env/sandbox; an unbound worktree is first pinned to `pipeline`), and
    /// with `--wait` the command blocks until the agent exits and prints the
    /// ANSI-stripped tail of its output (last 200 non-blank lines). Exit 0
    /// when the agent exits 0, 1 on any other exit code, 2 on `--timeout`
    /// (the session is left running).
    Run {
        /// An `[[agents]]`/`[[tools]]` name, or a provider id (`claude`,
        /// `codex`) when no entry is named that.
        #[arg(long, required_unless_present = "env")]
        agent: Option<String>,
        /// Pin a named backend configured on this role.
        #[arg(long)]
        backend: Option<String>,
        /// The worktree to launch into (path). The agent runs here.
        #[arg(long)]
        worktree: String,
        /// Run in this `[env.<name>]` (pins the worktree like `env set`).
        /// Without it, a worktree with no env selection is pinned to
        /// `pipeline`.
        #[arg(long, value_name = "ENV")]
        env: Option<String>,
        /// Read the task from this file (a template when `--var` is given).
        #[arg(long, required_unless_present = "prompt", conflicts_with = "prompt")]
        brief_file: Option<String>,
        /// The task, inline.
        #[arg(long)]
        prompt: Option<String>,
        /// Bind `KEY=VALUE` in `--brief-file` (repeatable).
        // clap skips `requires` when the required arg conflicts with a present
        // one (`--brief-file` conflicts with `--prompt`), so refuse the
        // `--prompt` pairing explicitly too.
        #[arg(
            long,
            value_name = "KEY=VALUE",
            requires = "brief_file",
            conflicts_with = "prompt"
        )]
        var: Vec<String>,
        /// Track the run in the dispatch roster under this issue id
        /// (`linear:THE-2005`). Optional: ad-hoc runs have no issue.
        #[arg(long, value_name = "ISSUE")]
        track: Option<String>,
        /// Qualify the tracked roster identity with this configured tracker
        /// account.
        #[arg(long, requires = "track")]
        account: Option<String>,
        /// Abandon this issue's active dispatch row (any active status,
        /// queued, spawning, running, waiting or PR open, not only a live
        /// worker) and start the new run in the same transaction. The old
        /// worker session is not stopped, and a row bound to a Lead lease is
        /// refused. Needs `--track`.
        #[arg(long, requires = "track")]
        supersede: bool,
        /// Block until the agent exits, then print its output tail.
        #[arg(long)]
        wait: bool,
        /// After the agent exits, fetch the commits made in a provider
        /// sandbox back into the worktree branch (like `env pull`); adds
        /// `pull: {ok, ref, error}` to `--json`. Needs `--wait`.
        #[arg(long, requires = "wait")]
        pull: bool,
        /// Fly/machine0: leave the machine running after the agent exits
        /// (by default it is stopped, since it bills while started). Needs
        /// `--wait`.
        #[arg(long, requires = "wait")]
        keep_running: bool,
        /// Seconds `--wait` waits before giving up (exit 2; the session keeps
        /// running).
        #[arg(
            long,
            value_name = "SECS",
            requires = "wait",
            default_value_t = super::agent_spawn::DEFAULT_TIMEOUT_SECS
        )]
        timeout: u64,
        /// Emit JSON: `{session, row, env}`, or with `--wait`
        /// `{session, row, env, status, exit_code, output_tail, duration_ms}`
        /// (`env` is the env pinned by this run, or null).
        #[arg(long)]
        json: bool,
    },
    /// Report on an agent session without waiting: its status (`running`,
    /// `exited`, `unknown`) and the output tail, by dispatch row or session
    /// id. Exit 0 when the agent exited 0, 1 on another exit code, 3 while it
    /// is still running, 2 when the session is unknown or no daemon answers.
    /// `thegn dispatch wait --row` blocks instead.
    #[command(group(
        clap::ArgGroup::new("target").required(true).multiple(false).args(["row", "session"])
    ))]
    Result {
        /// The dispatch row whose session to report on.
        #[arg(long, conflicts_with = "session")]
        row: Option<i64>,
        /// The session id to report on.
        #[arg(long, conflicts_with = "row")]
        session: Option<String>,
        /// Emit JSON `{row, session, status, exit_code, output_tail, tail_note}`.
        #[arg(long)]
        json: bool,
    },
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::Hook {
            agent,
            event,
            payload,
        } => {
            hook(cfg, &agent, &event, &payload);
            Ok(())
        }
        Action::List { json } => list(cfg, json),
        Action::Backends { agent, json } => backends(cfg, agent.as_deref(), json),
        Action::Sessions {
            worktree,
            harness,
            json,
        } => sessions(cfg, worktree.as_deref(), harness.as_deref(), json),
        Action::Run {
            agent,
            backend,
            worktree,
            env,
            brief_file,
            prompt,
            var,
            track,
            account,
            supersede,
            wait,
            pull,
            keep_running,
            timeout,
            json,
        } if env.as_deref().is_some_and(|e| is_agent_only_env(cfg, e)) => {
            // THE-2878: an agent-only env runs a cloud worker; `agent run`
            // is a thin alias for `thegn worker spawn` there.
            let env = env.unwrap_or_default();
            if let Some(refusal) = thegn_core::worker_api::agent_run_alias_refusal(
                &env,
                agent.as_deref().unwrap_or("worker"),
                backend.as_deref(),
                keep_running,
            ) {
                anyhow::bail!("agent run: {refusal}");
            }
            if supersede {
                anyhow::bail!("agent run: --supersede does not apply to agent-only env {env}");
            }
            if pull {
                anyhow::bail!(
                    "agent run: --pull does not apply to agent-only env {env}; collect the \
                     worker's result with `thegn worker collect`"
                );
            }
            let prompt = crate::cmd::session_brief::resolve_brief(
                prompt.as_deref().unwrap_or(""),
                brief_file.as_deref(),
                &var,
            )?;
            let worktree = crate::cmd::resolve_worktree(Some(worktree))
                .to_string_lossy()
                .into_owned();
            super::worker::spawn(
                cfg,
                thegn_core::worker_api::WorkerSpawnRequest {
                    env,
                    worktree,
                    prompt,
                    issue_id: crate::cmd::session_track::qualify_track_account(track, account),
                    ..Default::default()
                },
                wait.then(|| std::time::Duration::from_secs(timeout)),
                json,
            )
        }
        Action::Run {
            agent,
            backend,
            worktree,
            env,
            brief_file,
            prompt,
            var,
            track,
            account,
            supersede,
            wait,
            pull,
            keep_running,
            timeout,
            json,
        } => super::agent_spawn::run(
            cfg,
            super::agent_spawn::RunArgs {
                agent: agent.unwrap_or_default(),
                backend,
                worktree,
                env,
                brief_file,
                prompt,
                vars: var,
                track: crate::cmd::session_track::qualify_track_account(track, account),
                supersede,
                wait,
                pull,
                keep_running,
                timeout_secs: timeout,
                json,
            },
        ),
        Action::Result { row, session, json } => {
            super::agent_spawn::result(cfg, super::agent_spawn::ResultArgs { row, session, json })
        }
    }
}

/// Whether `[env.<name>]` is an agent-only (cloud worker) environment.
fn is_agent_only_env(cfg: &Config, env: &str) -> bool {
    cfg.env
        .get(env.trim())
        .is_some_and(|e| e.placement == thegn_core::config::PlacementMode::AgentOnly)
}

#[derive(serde::Serialize)]
struct BackendStatusRow {
    agent: String,
    backend: String,
    harness: String,
    model: Option<String>,
    headroom: String,
    resets_at: Option<i64>,
}

fn backend_status_rows(cfg: &Config, agent_filter: Option<&str>) -> Vec<BackendStatusRow> {
    use std::path::PathBuf;

    // `gather` owns the credential discovery and provider-specific reads. It
    // runs synchronously here on the CLI thread, never on the host event loop.
    let configured_homes = cfg
        .agents
        .iter()
        .filter(|entry| agent_filter.is_none_or(|name| name == entry.name))
        .flat_map(|entry| entry.backends.iter())
        .filter_map(|backend| {
            let identity = backend.account.as_deref()?;
            let path = PathBuf::from(thegn_core::util::expand_tilde(identity));
            (path.is_absolute()).then_some(thegn_core::usage::HomeCandidate {
                provider: backend.harness.clone(),
                dir: path,
                origin: thegn_core::usage::HomeOrigin::Configured,
                label: Some(backend.name.clone()),
                enabled: true,
            })
        })
        .collect::<Vec<_>>();
    let accounts = thegn_svc::usage::gather_with(&cfg.usage, &configured_homes);
    let cooldowns = cfg
        .agents
        .iter()
        .filter(|entry| agent_filter.is_none_or(|name| name == entry.name))
        .flat_map(|entry| {
            entry.backends.iter().filter_map(|backend| {
                backend_cooldown_until(&entry.name, backend)
                    .ok()
                    .flatten()
                    .map(|reset| ((entry.name.clone(), backend.name.clone()), reset))
            })
        })
        .collect::<std::collections::HashMap<_, _>>();
    backend_status_rows_for_accounts(cfg, agent_filter, &accounts, &cooldowns)
}

fn backend_status_rows_for_accounts(
    cfg: &Config,
    agent_filter: Option<&str>,
    accounts: &[thegn_core::usage::AccountUsage],
    cooldowns: &std::collections::HashMap<(String, String), i64>,
) -> Vec<BackendStatusRow> {
    use thegn_core::usage::{BackendHeadroom, backend_headroom};
    cfg.agents
        .iter()
        .filter(|entry| agent_filter.is_none_or(|name| name == entry.name))
        .flat_map(|entry| {
            entry.backends.iter().map(|backend| {
                let headroom = backend_headroom(backend, accounts);
                let reset = accounts
                    .iter()
                    .filter(|account| {
                        account.provider == backend.harness
                            && backend.account.as_deref().is_none_or(|identity| {
                                let identity = thegn_core::util::expand_tilde(identity);
                                account.key == identity
                                    || account.home.as_ref().is_some_and(|home| {
                                        home.to_string_lossy().as_ref() == identity
                                    })
                            })
                    })
                    .flat_map(|account| account.windows.iter().filter_map(|w| w.resets_at))
                    .filter(|reset| *reset > thegn_core::util::now_ms() / 1000)
                    .min();
                let cooldown = cooldowns
                    .get(&(entry.name.clone(), backend.name.clone()))
                    .copied()
                    .filter(|reset| *reset > thegn_core::util::now_ms() / 1000);
                BackendStatusRow {
                    agent: entry.name.clone(),
                    backend: backend.name.clone(),
                    harness: backend.harness.clone(),
                    model: backend.model.clone(),
                    headroom: if cooldown.is_some() {
                        "cooldown".to_string()
                    } else {
                        match headroom {
                            BackendHeadroom::Available => "available",
                            BackendHeadroom::Exhausted => "exhausted",
                            BackendHeadroom::Unknown => "unknown",
                        }
                        .to_string()
                    },
                    resets_at: cooldown.or(reset),
                }
            })
        })
        .collect()
}

/// Resolve `agent run`'s selected backend from one fresh per-account snapshot.
/// Runs on the caller's blocking pool because usage gathering may read files
/// and make bounded provider requests.
pub(crate) fn choose_backend(
    cfg: &Config,
    agent: &str,
    pinned: Option<&str>,
) -> Result<Option<String>> {
    choose_backend_excluding(cfg, agent, pinned, &[])
}

/// Choose the first non-excluded, non-cooling backend with known headroom, then
/// the first remaining unknown backend. The unknown fallback is initial-only.
pub(crate) fn choose_backend_excluding(
    cfg: &Config,
    agent: &str,
    pinned: Option<&str>,
    excluded: &[String],
) -> Result<Option<String>> {
    choose_backend_with_policy(cfg, agent, pinned, excluded, true, false)
}

pub(crate) fn choose_backend_for_retry_excluding(
    cfg: &Config,
    agent: &str,
    excluded: &[String],
) -> Result<Option<String>> {
    choose_backend_with_policy(cfg, agent, None, excluded, false, true)
}

fn choose_backend_with_policy(
    cfg: &Config,
    agent: &str,
    pinned: Option<&str>,
    excluded: &[String],
    allow_unknown: bool,
    no_candidate_is_none: bool,
) -> Result<Option<String>> {
    let Some(role) = cfg.agents.iter().find(|entry| entry.name == agent) else {
        anyhow::ensure!(
            pinned.is_none(),
            "--backend requires a configured agent role"
        );
        return Ok(None);
    };
    if role.backends.is_empty() {
        anyhow::ensure!(
            pinned.is_none(),
            "agent role {agent:?} has no configured backends"
        );
        return Ok(None);
    }
    if let Some(name) = pinned {
        anyhow::ensure!(
            role.backends.iter().any(|backend| backend.name == name),
            "unknown backend {name:?} for agent role {agent:?}"
        );
        return Ok(Some(name.to_string()));
    }
    let configured_homes = role
        .backends
        .iter()
        .filter_map(|backend| {
            let identity = backend.account.as_deref()?;
            let path = std::path::PathBuf::from(thegn_core::util::expand_tilde(identity));
            path.is_absolute()
                .then_some(thegn_core::usage::HomeCandidate {
                    provider: backend.harness.clone(),
                    dir: path,
                    origin: thegn_core::usage::HomeOrigin::Configured,
                    label: Some(backend.name.clone()),
                    enabled: true,
                })
        })
        .collect::<Vec<_>>();
    let accounts = thegn_svc::usage::gather_with(&cfg.usage, &configured_homes);
    let cooling = role
        .backends
        .iter()
        .filter_map(|backend| {
            backend_cooldown_until(agent, backend)
                .ok()
                .flatten()
                .filter(|reset| *reset > thegn_core::util::now_ms() / 1000)
                .map(|_| backend.name.clone())
        })
        .collect::<Vec<_>>();
    let excluded = excluded.iter().cloned().chain(cooling).collect::<Vec<_>>();
    let selected = if allow_unknown {
        automatic_backend_for_accounts(&role.backends, &accounts, &excluded)
    } else {
        automatic_backend_for_retry(&role.backends, &accounts, &excluded)
    };
    let refusal = if allow_unknown {
        "no eligible backend remains: exhausted backends and backends cooling down or already attempted are skipped"
    } else {
        "no distinct untried backend has known headroom: unknown, exhausted, cooling, and attempted backends are skipped"
    };
    match selected {
        Some(backend) => Ok(Some(backend.name.clone())),
        None if no_candidate_is_none => Ok(None),
        None => anyhow::bail!("agent role {agent:?} {refusal}; pin one with --backend to override"),
    }
}

fn automatic_backend_for_accounts<'a>(
    backends: &'a [thegn_core::config::AgentBackend],
    accounts: &[thegn_core::usage::AccountUsage],
    excluded: &[String],
) -> Option<&'a thegn_core::config::AgentBackend> {
    use thegn_core::usage::{BackendHeadroom, backend_headroom};

    thegn_core::usage::select_backend_excluding(backends, accounts, excluded).or_else(|| {
        backends.iter().find(|backend| {
            !excluded.iter().any(|name| name == &backend.name)
                && backend_headroom(backend, accounts) == BackendHeadroom::Unknown
        })
    })
}

pub(crate) fn automatic_backend_for_retry<'a>(
    backends: &'a [thegn_core::config::AgentBackend],
    accounts: &[thegn_core::usage::AccountUsage],
    excluded: &[String],
) -> Option<&'a thegn_core::config::AgentBackend> {
    thegn_core::usage::select_backend_excluding(backends, accounts, excluded)
}

const BACKEND_COOLDOWN_SCOPE: &str = "agent-backend-quota";

fn backend_cooldown_key(agent: &str, backend: &thegn_core::config::AgentBackend) -> String {
    let account = backend
        .account
        .as_deref()
        .map(thegn_core::util::expand_tilde)
        .unwrap_or_else(|| backend.name.clone());
    format!("{agent}:{}:{account}", backend.harness)
}

fn backend_cooldown_until(
    agent: &str,
    backend: &thegn_core::config::AgentBackend,
) -> Result<Option<i64>> {
    let db = Db::open()?;
    backend_cooldown_until_in(&db, agent, backend)
}

fn backend_cooldown_until_in(
    db: &Db,
    agent: &str,
    backend: &thegn_core::config::AgentBackend,
) -> Result<Option<i64>> {
    use thegn_core::store::WorkspaceStore;
    let key = backend_cooldown_key(agent, backend);
    let Some(value) = db.get_ui_state(BACKEND_COOLDOWN_SCOPE, &key)? else {
        return Ok(None);
    };
    #[expect(
        clippy::manual_ok_err,
        reason = "the ignored-result ratchet rejects a bare `.ok()` here"
    )]
    let reset = match value.parse::<i64>() {
        Ok(reset) => Some(reset),
        Err(_) => None,
    };
    if reset.is_none_or(|reset| reset <= thegn_core::util::now_ms() / 1000) {
        db.del_ui_state(BACKEND_COOLDOWN_SCOPE, &key)?;
        return Ok(None);
    }
    Ok(reset)
}

pub(crate) fn remember_quota_reset(
    cfg: &Config,
    agent: &str,
    backend_name: &str,
) -> Result<Option<i64>> {
    use thegn_core::store::WorkspaceStore;
    let Some(role) = cfg.agents.iter().find(|entry| entry.name == agent) else {
        return Ok(None);
    };
    let Some(backend) = role
        .backends
        .iter()
        .find(|backend| backend.name == backend_name)
    else {
        return Ok(None);
    };
    let configured_homes = role
        .backends
        .iter()
        .filter_map(|backend| {
            let identity = backend.account.as_deref()?;
            let path = std::path::PathBuf::from(thegn_core::util::expand_tilde(identity));
            path.is_absolute()
                .then_some(thegn_core::usage::HomeCandidate {
                    provider: backend.harness.clone(),
                    dir: path,
                    origin: thegn_core::usage::HomeOrigin::Configured,
                    label: Some(backend.name.clone()),
                    enabled: true,
                })
        })
        .collect::<Vec<_>>();
    let accounts = thegn_svc::usage::gather_with(&cfg.usage, &configured_homes);
    let identity = backend
        .account
        .as_deref()
        .map(thegn_core::util::expand_tilde);
    let reset = accounts
        .iter()
        .filter(|account| {
            account.provider == backend.harness
                && identity.as_deref().is_none_or(|identity| {
                    account.key == identity
                        || account
                            .home
                            .as_ref()
                            .is_some_and(|home| home.to_string_lossy().as_ref() == identity)
                })
        })
        .flat_map(|account| account.windows.iter().filter_map(|window| window.resets_at))
        .filter(|reset| *reset > thegn_core::util::now_ms() / 1000)
        .min();
    if let Some(reset) = reset {
        let db = Db::open()?;
        db.set_ui_state(
            BACKEND_COOLDOWN_SCOPE,
            &backend_cooldown_key(agent, backend),
            &reset.to_string(),
        )?;
    }
    Ok(reset)
}

fn backends(cfg: &Config, agent_filter: Option<&str>, json: bool) -> Result<()> {
    if let Some(agent) = agent_filter {
        anyhow::ensure!(
            cfg.agents.iter().any(|entry| entry.name == agent),
            "unknown agent role {agent:?}"
        );
    }
    let rows = backend_status_rows(cfg, agent_filter);
    if json {
        return super::emit_json(&rows);
    }
    if rows.is_empty() {
        outln!("no configured agent backends");
        return Ok(());
    }
    for row in rows {
        outln!(
            "{}  {}  {}  {}  resets_at:{}",
            row.agent,
            row.backend,
            row.harness,
            row.headroom,
            row.resets_at.map_or_else(|| "-".into(), |t| t.to_string())
        );
    }
    Ok(())
}

/// The notification a hook event becomes: `(title, urgency)`; `None` for an
/// event thegn does not report. `attention` is `alert` urgency, which the
/// daemon files as `agent_attention` (the blocked tier); a finished turn is
/// the normal `agent_done` notice.
pub(crate) fn hook_note(
    agent: &str,
    event: &str,
    message: &str,
) -> Option<(String, Option<&'static str>)> {
    match event {
        "stop" => Some((format!("{agent} finished its turn"), None)),
        "attention" => {
            let title = if message.is_empty() {
                format!("{agent} needs you")
            } else {
                format!("{agent}: {message}")
            };
            Some((title, Some("alert")))
        }
        "failure" if !message.is_empty() => Some((
            format!("{agent} provider failure: {message}"),
            Some("alert"),
        )),
        _ => None,
    }
}

/// The source ref a hook push carries. The explicit worktree field is
/// authoritative; the daemon parses this legacy encoding when it is absent.
pub(crate) fn hook_source(agent: &str, worktree: &str) -> String {
    format!("agent-hook:{agent}@{worktree}")
}

/// Pull `cwd` and `message` out of a hook's JSON payload (Claude: stdin).
pub(crate) fn hook_payload_fields(raw: &str) -> (Option<String>, String) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return (None, String::new());
    };
    let text = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    (text("cwd"), text("message").unwrap_or_default())
}

/// Best-effort: every failure (no daemon, bad payload) is swallowed.
fn hook(cfg: &Config, agent: &str, event: &str, payload: &[String]) {
    use std::io::{IsTerminal, Read};
    let mut raw = payload.last().cloned().unwrap_or_default();
    if raw.is_empty() && agent == "claude" && !std::io::stdin().is_terminal() {
        let mut buf = String::new();
        if let Err(error) = std::io::stdin().take(64 * 1024).read_to_string(&mut buf) {
            // A hook must never fail the agent: an unreadable payload is just empty.
            tracing::debug!(target: "thegn::agent", %error, "agent hook: payload read failed");
        }
        raw = buf;
    }
    let (cwd, message) = hook_payload_fields(&raw);
    let Some((title, urgency)) = hook_note(agent, event, &message) else {
        return;
    };
    let dir = cwd
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    let worktree = dir
        .as_deref()
        .map(|d| {
            thegn_core::repo::worktree_root_for_cwd(d)
                .unwrap_or_else(|| d.to_path_buf())
                .display()
                .to_string()
        })
        .unwrap_or_default();
    let note = thegn_svc::control::PushedNote {
        title,
        body: String::new(),
        urgency: urgency.map(str::to_string),
        source: Some(hook_source(agent, &worktree)),
        kind: None,
        worktree: Some(worktree),
        automation_origin: None,
    };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    if let Err(error) = rt.block_on(hook_push(cfg, &note)) {
        // Best-effort: a hook with no reachable daemon must not fail the agent.
        tracing::debug!(target: "thegn::agent", error = %format!("{error:#}"), "agent hook: push failed");
    }
}

async fn hook_push(cfg: &Config, note: &thegn_svc::control::PushedNote) -> Result<()> {
    let client = super::session::connect(cfg).await?;
    tokio::time::timeout(std::time::Duration::from_secs(3), client.notify_push(note))
        .await
        .map_err(|_| anyhow::anyhow!("daemon did not answer"))??;
    Ok(())
}

/// One resolved row of `agent list`: an entry (`stage = None`) or a stage.
#[derive(serde::Serialize)]
pub(crate) struct EffectiveRow {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    harness: String,
    model: Option<String>,
    env_keys: Vec<String>,
    permissions: usize,
    backends: Vec<BackendRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(serde::Serialize)]
struct BackendRow {
    name: String,
    harness: String,
    model: Option<String>,
    env_keys: Vec<String>,
}

/// Pure: the rows `agent list` prints, from config alone.
pub(crate) fn effective_rows(cfg: &Config) -> (Vec<EffectiveRow>, Vec<EffectiveRow>) {
    use thegn_core::agent_task::effective_agent;
    let row = |name: &str, agent: Option<&str>, stage: Option<&str>| {
        let target = agent.unwrap_or(name);
        let backends = cfg
            .agents
            .iter()
            .chain(cfg.tools.iter())
            .find(|entry| entry.name == target)
            .map(|entry| {
                entry
                    .backends
                    .iter()
                    .map(|backend| BackendRow {
                        name: backend.name.clone(),
                        harness: backend.harness.clone(),
                        model: backend.model.clone(),
                        env_keys: backend.env.keys().cloned().collect(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        match effective_agent(cfg, target, stage) {
            Ok(e) => EffectiveRow {
                name: name.to_string(),
                agent: agent.map(str::to_string),
                harness: e.harness,
                model: e.model,
                env_keys: e.env.keys().cloned().collect(),
                permissions: e.permissions.len(),
                backends,
                error: None,
            },
            Err(why) => EffectiveRow {
                name: name.to_string(),
                agent: agent.map(str::to_string),
                harness: String::new(),
                model: None,
                env_keys: Vec::new(),
                permissions: 0,
                backends,
                error: Some(why),
            },
        }
    };
    let agents = cfg
        .agents
        .iter()
        .chain(cfg.tools.iter())
        // The plain shell is not a harness launch; listing it is noise.
        .filter(|a| a.command != "__shell__")
        .map(|a| row(&a.name, None, None))
        .collect();
    let stages = cfg
        .pipeline
        .stages
        .iter()
        .filter_map(|s| {
            s.stage_name()
                .map(|n| row(n, Some(s.agent.trim()), Some(n)))
        })
        .collect();
    (agents, stages)
}

fn list(cfg: &Config, json: bool) -> Result<()> {
    let (agents, stages) = effective_rows(cfg);
    // The config rows stand on their own: an unreadable ledger is reported as
    // unavailable, never as "no sessions".
    let cloud = crate::worker_reaper::cloud_sessions(cfg);
    if json {
        if let Err(error) = &cloud {
            thegn_core::msg::warn(&format!("cloud sessions unavailable: {error:#}"));
        }
        return super::emit_json(&serde_json::json!({
            "agents": agents,
            "stages": stages,
            "cloud_sessions": cloud.ok(),
        }));
    }
    let line = |r: &EffectiveRow, via: &str| {
        if let Some(e) = &r.error {
            return format!("{}{via}  INVALID: {e}", r.name);
        }
        let mut s = format!(
            "{}{via}  {}  {}",
            r.name,
            r.harness,
            r.model.as_deref().unwrap_or("-")
        );
        if !r.env_keys.is_empty() {
            write!(s, "  env:{}", r.env_keys.join(",")).expect("writing to String cannot fail");
        }
        if r.permissions > 0 {
            write!(s, "  perms:{}", r.permissions).expect("writing to String cannot fail");
        }
        if !r.backends.is_empty() {
            let names = r
                .backends
                .iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>();
            write!(s, "  backends:{}", names.join(",")).expect("writing to String cannot fail");
        }
        s
    };
    if agents.is_empty() {
        outln!("no [[agents]] configured");
    }
    for r in &agents {
        outln!("{}", line(r, ""));
    }
    if !stages.is_empty() {
        outln!("stages:");
        for r in &stages {
            let via = r
                .agent
                .as_deref()
                .map(|a| format!(" ({a})"))
                .unwrap_or_default();
            outln!("  {}", line(r, &via));
        }
    }
    match cloud {
        Ok(sessions) if sessions.is_empty() => {}
        Ok(sessions) => {
            let now = thegn_core::util::now_ms();
            outln!("cloud sessions:");
            for session in &sessions {
                outln!("  {}", crate::worker_reaper::session_line(session, now));
            }
        }
        Err(error) => outln!("cloud sessions: unavailable ({error:#})"),
    }
    Ok(())
}

fn sessions(cfg: &Config, worktree: Option<&str>, harness: Option<&str>, json: bool) -> Result<()> {
    // The tracked-worktree set is only for the `unlinked` flag; a DB miss
    // degrades to "all unlinked" rather than failing the listing.
    let known: HashSet<String> = thegn_core::db::Db::open()
        .ok()
        .and_then(|db| {
            use thegn_core::store::WorkspaceStore;
            db.worktrees().ok()
        })
        .map(|rows| rows.into_iter().map(|r| r.worktree).collect())
        .unwrap_or_default();

    let filter = thegn_svc::sessions::SessionFilter { worktree, harness };
    let recs = thegn_svc::sessions::discover(cfg, &filter, &known);

    if json {
        // One emitter: a single JSON array of the discovered records.
        super::emit_json(&recs)?;
    } else if recs.is_empty() {
        outln!("no agent sessions discovered");
    } else {
        for r in &recs {
            let wt = r.worktree.as_deref().unwrap_or("-");
            let flag = if r.unlinked { " (unlinked)" } else { "" };
            outln!("{:<10}  {:<30}  {wt}{flag}  {}", r.harness, r.id, r.summary);
        }
    }
    Ok(())
}

#[cfg(test)]
mod hook_tests {
    use super::*;

    #[test]
    fn agent_run_accepts_account_qualified_tracking() {
        use clap::Parser as _;

        let cli = crate::Cli::try_parse_from([
            "thegn",
            "agent",
            "run",
            "--agent",
            "worker",
            "--worktree",
            "/tmp/worktree",
            "--prompt",
            "task",
            "--track",
            "linear:THE-1",
            "--account",
            "a",
        ])
        .expect("account-qualified track flags parse");
        assert!(cli.command.is_some());
    }

    #[test]
    fn stop_is_a_done_notice_and_attention_is_an_alert() {
        assert_eq!(
            hook_note("claude", "stop", "ignored"),
            Some(("claude finished its turn".to_string(), None))
        );
        assert_eq!(
            hook_note("claude", "attention", "Allow Bash?"),
            Some(("claude: Allow Bash?".to_string(), Some("alert")))
        );
        assert_eq!(
            hook_note("codex", "attention", ""),
            Some(("codex needs you".to_string(), Some("alert")))
        );
        assert_eq!(hook_note("claude", "working", ""), None);
        assert_eq!(
            hook_note("pi", "failure", "quota:openai"),
            Some((
                "pi provider failure: quota:openai".to_string(),
                Some("alert")
            ))
        );
    }

    #[test]
    fn payload_fields_read_cwd_and_message_and_tolerate_garbage() {
        let (cwd, msg) = hook_payload_fields(r#"{"cwd":"/w/a","message":"hi","x":1}"#);
        assert_eq!(cwd.as_deref(), Some("/w/a"));
        assert_eq!(msg, "hi");
        assert_eq!(hook_payload_fields("not json"), (None, String::new()));
        assert_eq!(hook_payload_fields(""), (None, String::new()));
    }

    #[test]
    fn source_carries_the_worktree_after_the_at() {
        assert_eq!(hook_source("claude", "/w/a"), "agent-hook:claude@/w/a");
    }

    #[test]
    fn backend_status_lists_ordered_headroom_without_exposing_account_paths() {
        let mut cfg = Config::default();
        let mut role = thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "coder".into(),
            command: "claude".into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: Default::default(),
            drawer_cwd: None,
        };
        role.backends = vec![
            thegn_core::config::AgentBackend {
                params: Default::default(),
                headroom: Default::default(),
                timeout_secs: None,
                cost_class: Default::default(),
                allow_metered: false,
                name: "claude-a".into(),
                harness: "claude".into(),
                model: None,
                env: Default::default(),
                account: Some("/accounts/a".into()),
            },
            thegn_core::config::AgentBackend {
                params: Default::default(),
                headroom: Default::default(),
                timeout_secs: None,
                cost_class: Default::default(),
                allow_metered: false,
                name: "codex".into(),
                harness: "codex".into(),
                model: Some("gpt-6-luna".into()),
                env: Default::default(),
                account: None,
            },
        ];
        cfg.agents.push(role);
        let claude_reset = thegn_core::util::now_ms() / 1000 + 10_000;
        let accounts = [
            thegn_core::usage::AccountUsage::ok(
                "claude",
                "Claude A",
                None,
                vec![thegn_core::usage::UsageWindow::new(
                    "weekly",
                    100.0,
                    Some(claude_reset),
                )],
            )
            .with_home("/accounts/a"),
            thegn_core::usage::AccountUsage::ok(
                "codex",
                "Codex",
                None,
                vec![thegn_core::usage::UsageWindow::new(
                    "weekly",
                    70.0,
                    Some(claude_reset + 1_000),
                )],
            ),
        ];
        let rows = backend_status_rows_for_accounts(
            &cfg,
            Some("coder"),
            &accounts,
            &std::collections::HashMap::new(),
        );
        let names = rows.iter().map(|r| r.backend.as_str()).collect::<Vec<_>>();
        assert_eq!(names, vec!["claude-a", "codex"]);
        assert_eq!(rows[0].headroom, "exhausted");
        assert_eq!(rows[0].resets_at, Some(claude_reset));
        assert_eq!(rows[1].headroom, "available");
        let json = serde_json::to_value(&rows).expect("serialize status rows");
        assert!(!json.to_string().contains("/accounts/a"));
    }

    #[test]
    fn backend_status_rows_ignore_expired_usage_window_resets() {
        let mut cfg = Config::default();
        let mut role = thegn_core::config::NamedCommand {
            backends: Vec::new(),
            name: "coder".into(),
            command: "claude".into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: Default::default(),
            drawer_cwd: None,
            failover: Default::default(),
            params: Default::default(),
        };
        role.backends = vec![thegn_core::config::AgentBackend {
            name: "claude".into(),
            harness: "claude".into(),
            model: None,
            env: Default::default(),
            account: None,
            params: Default::default(),
            headroom: Default::default(),
            timeout_secs: None,
            cost_class: Default::default(),
            allow_metered: false,
        }];
        cfg.agents.push(role);
        let now = thegn_core::util::now_ms() / 1000;
        let future = now + 3_600;
        let accounts = [thegn_core::usage::AccountUsage::ok(
            "claude",
            "Claude",
            None,
            vec![
                thegn_core::usage::UsageWindow::new("session", 100.0, Some(now - 60)),
                thegn_core::usage::UsageWindow::new("weekly", 100.0, Some(future)),
            ],
        )];

        let rows = backend_status_rows_for_accounts(
            &cfg,
            None,
            &accounts,
            &std::collections::HashMap::new(),
        );
        assert_eq!(rows[0].resets_at, Some(future));

        let expired_only = [thegn_core::usage::AccountUsage::ok(
            "claude",
            "Claude",
            None,
            vec![thegn_core::usage::UsageWindow::new(
                "session",
                100.0,
                Some(now - 60),
            )],
        )];
        let rows = backend_status_rows_for_accounts(
            &cfg,
            None,
            &expired_only,
            &std::collections::HashMap::new(),
        );
        assert_eq!(rows[0].resets_at, None);
    }

    #[test]
    fn automatic_backend_selection_prefers_known_headroom_then_unknown_order() {
        let backends = [
            thegn_core::config::AgentBackend {
                params: Default::default(),
                headroom: Default::default(),
                timeout_secs: None,
                cost_class: Default::default(),
                allow_metered: false,
                name: "first".into(),
                harness: "claude".into(),
                model: None,
                env: Default::default(),
                account: None,
            },
            thegn_core::config::AgentBackend {
                params: Default::default(),
                headroom: Default::default(),
                timeout_secs: None,
                cost_class: Default::default(),
                allow_metered: false,
                name: "second".into(),
                harness: "codex".into(),
                model: None,
                env: Default::default(),
                account: None,
            },
        ];

        let selected = automatic_backend_for_accounts(&backends, &[], &[]);

        assert_eq!(selected.map(|backend| backend.name.as_str()), Some("first"));

        let available = thegn_core::usage::AccountUsage::ok(
            "codex",
            "Codex",
            None,
            vec![thegn_core::usage::UsageWindow::new("weekly", 40.0, None)],
        );
        let selected = automatic_backend_for_accounts(&backends, &[available], &[]);

        assert_eq!(
            selected.map(|backend| backend.name.as_str()),
            Some("second")
        );
    }

    #[test]
    fn automatic_backend_selection_skips_exhausted_for_unknown_usage() {
        let backends = [
            thegn_core::config::AgentBackend {
                params: Default::default(),
                headroom: Default::default(),
                timeout_secs: None,
                cost_class: Default::default(),
                allow_metered: false,
                name: "exhausted".into(),
                harness: "claude".into(),
                model: None,
                env: Default::default(),
                account: None,
            },
            thegn_core::config::AgentBackend {
                params: Default::default(),
                headroom: Default::default(),
                timeout_secs: None,
                cost_class: Default::default(),
                allow_metered: false,
                name: "unknown".into(),
                harness: "codex".into(),
                model: None,
                env: Default::default(),
                account: None,
            },
        ];
        let accounts = [thegn_core::usage::AccountUsage::ok(
            "claude",
            "Claude",
            None,
            vec![thegn_core::usage::UsageWindow::new("weekly", 100.0, None)],
        )];

        let selected = automatic_backend_for_accounts(&backends, &accounts, &[]);

        assert_eq!(
            selected.map(|backend| backend.name.as_str()),
            Some("unknown")
        );
    }

    #[test]
    fn quota_retry_requires_known_headroom_and_skips_excluded_backends() {
        let backends = [
            thegn_core::config::AgentBackend {
                params: Default::default(),
                headroom: Default::default(),
                timeout_secs: None,
                cost_class: Default::default(),
                allow_metered: false,
                name: "attempted".into(),
                harness: "claude".into(),
                model: None,
                env: Default::default(),
                account: None,
            },
            thegn_core::config::AgentBackend {
                params: Default::default(),
                headroom: Default::default(),
                timeout_secs: None,
                cost_class: Default::default(),
                allow_metered: false,
                name: "unknown".into(),
                harness: "codex".into(),
                model: None,
                env: Default::default(),
                account: None,
            },
        ];
        let excluded = ["attempted".to_string()];
        assert!(automatic_backend_for_retry(&backends, &[], &excluded).is_none());

        let available = thegn_core::usage::AccountUsage::ok(
            "codex",
            "Codex",
            None,
            vec![thegn_core::usage::UsageWindow::new("weekly", 40.0, None)],
        );
        assert_eq!(
            automatic_backend_for_retry(&backends, std::slice::from_ref(&available), &excluded)
                .map(|backend| backend.name.as_str()),
            Some("unknown")
        );
        let cooling = ["attempted".to_string(), "unknown".to_string()];
        assert!(automatic_backend_for_retry(&backends, &[available], &cooling).is_none());
    }

    #[test]
    fn backend_quota_cooldown_persists_until_the_provider_reset() {
        use thegn_core::store::WorkspaceStore;

        let db = Db::open_memory().expect("in-memory db");
        let backend = thegn_core::config::AgentBackend {
            params: Default::default(),
            headroom: Default::default(),
            timeout_secs: None,
            cost_class: Default::default(),
            allow_metered: false,
            name: "claude-a".into(),
            harness: "claude".into(),
            model: None,
            env: Default::default(),
            account: Some("/accounts/a".into()),
        };
        let reset = thegn_core::util::now_ms() / 1000 + 60;
        db.set_ui_state(
            BACKEND_COOLDOWN_SCOPE,
            &backend_cooldown_key("coder", &backend),
            &reset.to_string(),
        )
        .expect("save provider reset");

        assert_eq!(
            backend_cooldown_until_in(&db, "coder", &backend).expect("read cooldown"),
            Some(reset)
        );
        db.set_ui_state(
            BACKEND_COOLDOWN_SCOPE,
            &backend_cooldown_key("coder", &backend),
            &(thegn_core::util::now_ms() / 1000 - 1).to_string(),
        )
        .expect("expire provider reset");
        assert_eq!(
            backend_cooldown_until_in(&db, "coder", &backend).expect("read expired cooldown"),
            None
        );
    }
}
