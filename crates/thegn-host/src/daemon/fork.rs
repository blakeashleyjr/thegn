//! Daemon-side helpers for the sessions.fork operation.
//!
//! The service owns the orchestration and PTY spawn; this module keeps the
//! filesystem handoff and live-source conversion small and auditable. Recipes
//! never leave the live session table.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use futures::future::BoxFuture;
use thegn_core::control_wire::{EventFrame, MAX_FEED_SESSION_LEN};
use thegn_core::session_fork::{DaemonRecipe, ForkSource};
use thegn_core::store::IntentStore;
use thegn_svc::control::{ControlError, ControlResult, ForkSpec, OpenSpec, SessionInfo};
use tokio::sync::mpsc;

use super::service::{DaemonService, Lookup, SessionEntry};
use super::session::{LiveMeta, SessionActor, SessionMeta, SessionMsg};

pub(crate) fn source_geometry(live: &LiveMeta) -> (u16, u16) {
    (live.rows.max(1), live.cols.max(1))
}

/// The common daemon-owned spawn path for an opened or forked session. Keeping
/// PTY creation, actor registration, and teardown ownership here prevents fork
/// from growing a second subtly different version of the open path.
pub(crate) struct SpawnRequest {
    pub id: String,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub rows: u16,
    pub cols: u16,
    pub worktree: Option<String>,
    pub program: String,
    /// The caller resolved this launch through the configured agent registry.
    pub agent_launch: bool,
    pub recipe: Option<DaemonRecipe>,
    pub forked_from: Option<String>,
    /// The live session that opened this one, when it ran inside a session.
    pub parent_session: Option<String>,
    pub handoff: Option<HandoffOwner>,
    /// The launch's `{prompt_file}`: the session holds it for its whole life
    /// and removes it when it ends; a refused spawn drops (removes) it here.
    pub prompt_file: Option<crate::agent_run::PromptFile>,
    pub secret_env_file: Option<thegn_core::sandbox::SecretEnvFile>,
}

struct HandoffCleanupState {
    cancelled: bool,
    transferred: bool,
    path: Option<PathBuf>,
}

/// Owns a handoff until the session actor has been started. Cleanup runs on
/// Tokio's blocking pool, including when the request future is cancelled.
pub(crate) struct HandoffOwner {
    state: Arc<Mutex<HandoffCleanupState>>,
}

impl HandoffOwner {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(HandoffCleanupState {
                cancelled: false,
                transferred: false,
                path: None,
            })),
        }
    }

    fn publish(state: &Arc<Mutex<HandoffCleanupState>>, path: PathBuf) -> bool {
        let mut state = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.path = Some(path.clone());
        if state.cancelled {
            let _ = std::fs::remove_file(path);
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn owning(path: PathBuf) -> Self {
        let owner = Self::new();
        let _ = Self::publish(&owner.state, path);
        owner
    }

    fn path(&self) -> Option<PathBuf> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .path
            .clone()
    }

    fn transfer(&self) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .transferred = true;
    }
}

impl Drop for HandoffOwner {
    fn drop(&mut self) {
        let path = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.transferred {
                return;
            }
            state.cancelled = true;
            state.path.clone()
        };
        if let Some(path) = path {
            let _cleanup = tokio::task::spawn_blocking(move || {
                let _ = std::fs::remove_file(path);
            });
        }
    }
}

/// Adopt the private sandbox env-file `argv` names, for a launch composed on
/// this machine whose caller did not hand the file over explicitly. The session
/// deletes an adopted file when it ends, so an argv written on another machine
/// must never reach this.
pub(crate) fn adopt_argv_env_file(argv: &[String]) -> Option<thegn_core::sandbox::SecretEnvFile> {
    argv.iter().find_map(|arg| {
        arg.strip_prefix("EnvironmentFile=").and_then(|path| {
            thegn_core::sandbox::SecretEnvFile::adopt_private_path(PathBuf::from(path))
        })
    })
}

/// Apply this server's CPU cap to a raw argv, off the runtime threads.
/// `already_capped` is only ever true for a launch composed on this machine:
/// the transport clears it for every other caller.
pub(crate) async fn cap_raw_argv(
    argv: Vec<String>,
    already_capped: bool,
    remote_composed: bool,
    env: Vec<(String, String)>,
) -> ControlResult<Vec<String>> {
    tokio::task::spawn_blocking(move || {
        if remote_composed && !already_capped {
            thegn_core::sandbox_cpucap::wrap_remote_control_argv(argv)
        } else {
            thegn_core::sandbox_cpucap::wrap_control_argv_reporting_for_env(
                argv,
                already_capped,
                &env,
            )
            .0
        }
    })
    .await
    .map_err(|error| ControlError::Internal(anyhow::Error::new(error)))
}

/// Every argv handed to a PTY, by session id, so a test can see what launch
/// preparation produced.
#[cfg(test)]
static SPAWNED_ARGV: Mutex<Vec<(String, Vec<String>)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn spawned_argv(id: &str) -> Option<Vec<String>> {
    SPAWNED_ARGV
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .find(|(session, _)| session == id)
        .map(|(_, argv)| argv.clone())
}

pub(crate) async fn spawn_session(
    service: &DaemonService,
    request: SpawnRequest,
) -> ControlResult<SessionInfo> {
    if !service.accepting.load(std::sync::atomic::Ordering::Acquire) {
        return Err(ControlError::Conflict("daemon is shutting down".into()));
    }
    if request.argv.is_empty() {
        return Err(ControlError::Conflict("empty argv".into()));
    }
    // Every pane frame carries the session id in a header whose length prefix
    // is a `u16`; bound ids here, at creation, so no session can exist whose
    // snapshots and deltas the wire cannot represent.
    if request.id.is_empty() || request.id.len() > MAX_FEED_SESSION_LEN {
        // Dropping `request` drops its HandoffOwner, which removes the file.
        return Err(ControlError::InvalidArgument(format!(
            "session id must be 1..={MAX_FEED_SESSION_LEN} bytes"
        )));
    }
    let (pane_tx, pane_rx) = mpsc::channel(256);
    let cwd = request.cwd.as_ref().map(std::path::PathBuf::from);
    #[cfg(test)]
    SPAWNED_ARGV
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((request.id.clone(), request.argv.clone()));
    let pty = crate::pane_pty::open_pty(
        0,
        &request.argv,
        cwd.as_deref(),
        &request.env,
        request.rows,
        request.cols,
        pane_tx,
        None,
        None,
        request.secret_env_file,
    )
    .map_err(ControlError::Internal)?;
    let meta = SessionMeta {
        id: request.id.clone(),
        worktree: request.worktree.clone(),
        program: request.program,
        agent_launch: request.agent_launch,
        cwd: request.cwd,
        created_at_ms: super::now_ms(),
        pid: pty.pid,
        forked_from: request.forked_from,
        parent_session: request.parent_session,
    };
    super::pty_diagnostics::record(&service.daemon_id, &request.id, pty.pid, "running", None);
    // Capture the pid before `pty` moves into the actor below: the
    // shutdown-refusal diagnostic still needs to name the child. Diagnostics
    // only — nothing derives a signal target from a recorded pid.
    let pty_pid = pty.pid;
    let process_owner = pty.process.clone();
    let live = Arc::new(Mutex::new(LiveMeta {
        rows: request.rows,
        cols: request.cols,
        ..Default::default()
    }));
    let (msg_tx, msg_rx) = mpsc::channel(64);
    let actor = SessionActor::new(
        meta.clone(),
        live.clone(),
        pty,
        request.rows,
        request.cols,
        service.events.clone(),
        service.idle_tx.clone(),
        service.sessions.clone(),
        service.tombs.clone(),
        service.db.clone(),
        service.config.clone(),
        request.handoff.as_ref().and_then(HandoffOwner::path),
        service.daemon_id.clone(),
    )
    .with_prompt_file(request.prompt_file);
    let info = {
        let live = live.lock().expect("live meta lock");
        meta.info(&live, None)
    };
    // Insert before spawning: actor teardown removes its own entry, so an
    // instantly-exiting child must never race registration and leave a phantom.
    // Hold the registry lock until both the session and its join receipt exist;
    // shutdown takes the same lock before snapshotting either collection.
    let mut actor_tasks = service.actor_tasks.lock().await;
    let mut sessions = service.sessions.lock().await;
    if !service.accepting.load(std::sync::atomic::Ordering::Acquire) {
        drop(sessions);
        if process_owner
            .terminate_and_reap_off_runtime()
            .await
            .is_none()
        {
            tracing::warn!(session_id = %request.id, "refused PTY child was not reaped");
        }
        // Dropping `request` (its HandoffOwner) removes the handoff off the
        // runtime; release the registry lock before reporting.
        drop(actor_tasks);
        super::pty_diagnostics::record(
            &service.daemon_id,
            &request.id,
            pty_pid,
            "open_refused_during_shutdown",
            Some("process_owner_dropped_and_reaped"),
        );
        return Err(ControlError::Conflict("daemon is shutting down".into()));
    }
    sessions.insert(
        request.id,
        SessionEntry {
            msg_tx,
            exit_result: Arc::new(std::sync::Mutex::new(None)),
            meta,
            live,
            recipe: request.recipe,
            process: Some(process_owner),
            // Marked by the confined open once every Lead check passed.
            lead_opener: None,
            draft: Default::default(),
        },
    );
    // Still under both registration locks, so idle-exit's fenced recheck
    // (which takes the same locks) sees either this bump or the live entry.
    service
        .session_opens
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    drop(sessions);
    actor_tasks.retain(|task| !task.is_finished());
    let task = tokio::spawn(actor.run(pane_rx, msg_rx));
    actor_tasks.push(task);
    drop(actor_tasks);
    if let Some(handoff) = &request.handoff {
        handoff.transfer();
    }
    service.emit(EventFrame::Sessions);
    Ok(info)
}

/// Orchestrate the control-plane fork. The service implementation is only a
/// boundary; source resolution, history handoff, launch resolution, and
/// lineage persistence all live with the daemon fork code.
pub(crate) fn run<'a>(
    service: &'a DaemonService,
    spec: ForkSpec,
) -> BoxFuture<'a, ControlResult<SessionInfo>> {
    run_with_writer(service, spec, selected_handoff_writer())
}

fn run_with_writer<'a>(
    service: &'a DaemonService,
    spec: ForkSpec,
    write_handoff: fn(&str, &str) -> Result<PathBuf>,
) -> BoxFuture<'a, ControlResult<SessionInfo>> {
    Box::pin(async move {
        if let Some(agent) = spec.agent.as_deref() {
            thegn_core::identity::validate_path_identity_name(agent, "agent name", false)
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            thegn_core::identity::validate_path_identity_name(agent.trim(), "agent name", false)
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
        }
        let (source, source_tx, source_geometry) = if let Some(harness) = spec.harness.clone() {
            (
                thegn_core::session_fork::ForkSource::HarnessSession {
                    harness,
                    id: spec.session.clone(),
                    agent: spec.agent.clone(),
                    worktree: spec.worktree.clone(),
                },
                None,
                (24, 80),
            )
        } else {
            match service.lookup(&spec.session).await {
                Lookup::Live(tx) => {
                    let sessions = service.sessions.lock().await;
                    let entry = sessions
                        .get(&spec.session)
                        .ok_or_else(|| DaemonService::not_found(&spec.session))?;
                    let source = source(entry).ok_or_else(|| {
                        ControlError::Conflict(format!(
                            "session {} has no retained fork recipe",
                            spec.session
                        ))
                    })?;
                    let live = entry.live.lock().expect("live meta lock");
                    let geometry = source_geometry(&live);
                    (source, Some(tx), geometry)
                }
                Lookup::Dead(_) => {
                    return Err(ControlError::Conflict(format!(
                        "session {} has exited; use sessions.open for a cold start",
                        spec.session
                    )));
                }
                Lookup::Unknown => return Err(DaemonService::not_found(&spec.session)),
            }
        };
        let remote_composed = matches!(
            &source,
            ForkSource::DaemonSession {
                recipe: DaemonRecipe::Raw(recipe),
                ..
            } if recipe.remote_composed
        );
        let options = thegn_core::session_fork::ForkOptions {
            cwd: spec.cwd.clone(),
            worktree: spec.worktree.clone(),
            scrollback: spec.scrollback,
            adopt: spec.adopt,
            placement: if spec.tab {
                thegn_core::session_fork::ForkPlacement::NewTab
            } else {
                thegn_core::session_fork::ForkPlacement::Sibling
            },
        };
        let plan = thegn_core::session_fork::ForkRequest { source, options }
            .plan()
            .map_err(|error| ControlError::Conflict(error.to_string()))?;
        let history = if spec.scrollback {
            if let Some(tx) = source_tx {
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                tx.send(SessionMsg::HistoryTail { reply: reply_tx })
                    .await
                    .map_err(|_| DaemonService::not_found(&spec.session))?;
                Some(
                    reply_rx
                        .await
                        .map_err(|_| DaemonService::not_found(&spec.session))?,
                )
            } else {
                None
            }
        } else {
            None
        };
        let child_id = super::service::fresh_id();
        let (argv, cwd, env, worktree, program, recipe, resolved_secret_env_file) = match &plan {
            thegn_core::session_fork::ForkPlan::Raw {
                argv,
                cwd,
                env,
                worktree,
                ..
            } => {
                let recipe_argv = argv.clone();
                let argv = cap_raw_argv(argv.clone(), false, remote_composed, env.clone()).await?;
                (
                    argv,
                    cwd.clone(),
                    env.clone(),
                    worktree.clone(),
                    crate::pane::program_name(&recipe_argv),
                    DaemonRecipe::Raw(thegn_core::session_fork::RawLaunchRecipe {
                        argv: recipe_argv,
                        cwd: cwd.clone(),
                        env: env.clone(),
                        worktree: worktree.clone(),
                        remote_composed,
                    }),
                    None,
                )
            }
            thegn_core::session_fork::ForkPlan::Harness {
                harness,
                native_session_id,
                agent,
                cwd,
                worktree,
                command,
                ..
            } => {
                let agent = agent.clone().unwrap_or_else(|| harness.clone());
                let open = OpenSpec {
                    argv: Vec::new(),
                    cwd: cwd.clone(),
                    env: Vec::new(),
                    rows: source_geometry.0,
                    cols: source_geometry.1,
                    worktree: worktree.clone(),
                    agent: Some(thegn_svc::control::AgentLaunch {
                        agent: agent.clone(),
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
                        native_session_id: Some(native_session_id.clone()),
                    }),
                    adopt: false,
                    already_capped: false,
                    automation_origin: None,
                    pane_request_id: None,
                    secret_env_file_path: None,
                    program: None,
                    parent_session: None,
                    remote_composed: false,
                };
                let snapshot = service.config.clone();
                let launch = open.agent.as_ref().expect("fork agent").clone();
                let source_harness = harness.clone();
                let source_command = command.clone();
                let fork_branch =
                    super::agent_open::read_branch(super::agent_open::spec_worktree(&open)).await;
                let _admission_guard = service.launch_admission.lock().await;
                let cfg = super::agent_open::resolve_off_db_lock(move || {
                    let fresh = crate::config_source::fresh(&snapshot)
                        .map_err(|error| anyhow::anyhow!("configuration refused: {error}"))?;
                    Ok(fresh.unwrap_or_else(|| (*snapshot).clone()))
                })
                .await
                .map_err(|error| ControlError::Conflict(error.to_string()))?;
                super::agent_open::ensure_fork_admissible(&cfg, &launch, &source_harness)
                    .map_err(|error| ControlError::Conflict(error.to_string()))?;
                drop(_admission_guard);
                let target = super::agent_open::spec_worktree(&open).unwrap_or_default();
                let _preparation_guard = service.launch_preparations.enter(target).await;
                let resolved = super::agent_open::resolve_off_db_lock(move || {
                    let db = thegn_core::db::Db::open()?;
                    super::agent_open::resolve_fork(
                        &cfg,
                        &db,
                        &open,
                        &launch,
                        &source_harness,
                        &source_command,
                        fork_branch,
                    )
                })
                .await
                .map_err(|error| ControlError::Conflict(error.to_string()))?;
                let cwd = resolved
                    .cwd
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned());
                (
                    resolved.argv,
                    cwd.clone(),
                    resolved.env,
                    worktree.clone(),
                    agent.clone(),
                    DaemonRecipe::Agent {
                        harness: harness.clone(),
                        native_session_id: None,
                        agent: Some(agent),
                        cwd: cwd.clone(),
                        worktree: worktree.clone(),
                    },
                    resolved.secret_env_file,
                )
            }
        };
        // Resolve the complete launch before creating a handoff file. If a
        // fresh-config/provider lookup rejects a native fork, no orphaned
        // context file should remain in the state directory.
        let handoff = match history.filter(|text| !text.is_empty()) {
            Some(text) => Some(
                persist_handoff(child_id.clone(), text, write_handoff)
                    .await
                    .map_err(ControlError::Internal)?,
            ),
            None => None,
        };
        let handoff_s = handoff
            .as_ref()
            .map(|(path, _owner)| path.to_string_lossy().into_owned());
        let mut env = thegn_core::session_fork::compose_identity_env(
            &env,
            &child_id,
            &service.endpoint(),
            plan.lineage(),
            handoff_s.as_deref(),
        );
        let secret_env_file = match resolved_secret_env_file {
            None if !remote_composed => adopt_argv_env_file(&argv),
            owned => owned,
        };
        // No bound endpoint (an in-process host before its socket is up):
        // export nothing rather than an empty path, as `open` does.
        env.retain(|(key, value)| key != "THEGN_CONTROL_SOCKET" || !value.is_empty());
        let info = spawn_session(
            service,
            SpawnRequest {
                id: child_id.clone(),
                argv,
                cwd,
                env,
                rows: source_geometry.0,
                cols: source_geometry.1,
                worktree: worktree.clone(),
                program,
                agent_launch: matches!(&recipe, DaemonRecipe::Agent { .. }),
                recipe: Some(recipe),
                forked_from: Some(plan.lineage().to_string()),
                parent_session: None,
                handoff: handoff.map(|(_path, owner)| owner),
                prompt_file: None,
                secret_env_file,
            },
        )
        .await?;
        if spec.adopt {
            let payload = thegn_core::models::AdoptIntent {
                session: child_id.clone(),
                worktree,
                focus: false,
                tab: spec.tab,
            };
            if let Err(error) = service
                .with_db(move |db| {
                    db.put_intent("adopt_session", &serde_json::to_string(&payload)?)?;
                    Ok(())
                })
                .await
            {
                tracing::warn!(target: "thegn::daemon", "adopt intent for {child_id} failed: {error}");
            }
        }
        let record = thegn_core::session_fork::ForkRecord::from_plan(
            &child_id,
            &plan,
            super::now_ms() / 1000,
        );
        let persisted = service
            .with_db(move |db| {
                use thegn_core::store::SessionForkStore;
                db.put_session_fork(&record)
            })
            .await;
        report_fork_record(&child_id, persisted);
        Ok(info)
    })
}

#[cfg(test)]
type HandoffWriter = fn(&str, &str) -> Result<PathBuf>;

#[cfg(test)]
static TEST_HANDOFF_WRITER: Mutex<Option<HandoffWriter>> = Mutex::new(None);

#[cfg(test)]
pub(crate) fn set_test_handoff_writer(writer: Option<fn(&str, &str) -> Result<PathBuf>>) {
    *TEST_HANDOFF_WRITER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = writer;
}

#[cfg(test)]
fn selected_handoff_writer() -> fn(&str, &str) -> Result<PathBuf> {
    TEST_HANDOFF_WRITER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .unwrap_or(write_handoff)
}

#[cfg(not(test))]
fn selected_handoff_writer() -> fn(&str, &str) -> Result<PathBuf> {
    write_handoff
}

/// Convert a live entry into the pure core source. The entry may be a test or
/// legacy stub without a retained recipe; such a session cannot honestly be
/// forked.
pub(crate) fn source(entry: &SessionEntry) -> Option<ForkSource> {
    Some(ForkSource::DaemonSession {
        id: entry.meta.id.clone(),
        recipe: entry.recipe.clone()?,
    })
}

/// Owner-only handoff path for an optional bounded scrollback context.
pub(crate) fn handoff_path(child_id: &str) -> PathBuf {
    thegn_core::util::xdg_state_home()
        .join("thegn")
        .join("forks")
        .join(format!("{child_id}.txt"))
}

/// Write a plain-text handoff before the child is spawned.
pub(crate) fn write_handoff(child_id: &str, text: &str) -> Result<PathBuf> {
    let path = handoff_path(child_id);
    #[cfg(test)]
    crate::daemon::support::refuse_real_state_write(&path, "fork handoff");
    let dir = path.parent().context("fork handoff has no parent")?;

    // Do not follow an attacker-controlled `forks` symlink. The final file is
    // opened with CREATE|EXCL as well, so a pre-existing file or symlink can
    // never be truncated by a scrollback handoff.
    if let Ok(metadata) = std::fs::symlink_metadata(dir)
        && (metadata.file_type().is_symlink() || !metadata.is_dir())
    {
        anyhow::bail!(
            "fork handoff directory is not a real directory: {}",
            dir.display()
        );
    }
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    thegn_core::fsperm::restrict_dir_to_owner(dir)
        .with_context(|| format!("restrict {}", dir.display()))?;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = match options.open(&path) {
        Ok(file) => file,
        Err(error) => {
            return Err(error).with_context(|| format!("create {}", path.display()));
        }
    };
    let result = (|| {
        use std::io::Write;
        file.write_all(text.as_bytes())
            .with_context(|| format!("write {}", path.display()))?;
        thegn_core::fsperm::restrict_to_owner(&path)
            .with_context(|| format!("restrict {}", path.display()))?;
        Ok::<(), anyhow::Error>(())
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

/// Run a handoff writer on the blocking pool. `write_handoff` creates the
/// state directory, chmods it and writes up to the history bound — on a slow
/// or networked state dir that would stall a daemon runtime worker if run
/// inline in the async `sessions.fork` handler.
async fn persist_handoff(
    child_id: String,
    text: String,
    write: fn(&str, &str) -> Result<PathBuf>,
) -> Result<(PathBuf, HandoffOwner)> {
    let owner = HandoffOwner::new();
    let writer_state = owner.state.clone();
    let path = tokio::task::spawn_blocking(move || {
        let path = write(&child_id, &text)?;
        if HandoffOwner::publish(&writer_state, path.clone()) {
            anyhow::bail!("fork handoff request was cancelled after writing");
        }
        Ok(path)
    })
    .await
    .map_err(|error| anyhow::anyhow!("fork handoff task join: {error}"))??;
    Ok((path, owner))
}

/// Log a failed lineage write: the fork itself already succeeded, so the
/// error must not fail the request, but losing the record silently would
/// leave `forked_from` history with no trace of why.
fn report_fork_record(child_id: &str, result: ControlResult<()>) {
    if let Err(error) = result {
        let cause = match &error {
            // The whole chain: rusqlite's root source is the bare SQLite code,
            // which drops the message carried one level up.
            ControlError::Internal(internal) => format!("{internal:#}"),
            other => other.to_string(),
        };
        tracing::warn!(target: "thegn::daemon", "fork lineage for {child_id} failed: {cause}");
    }
}

/// Best-effort lifecycle cleanup when the child exits.
pub(crate) fn cleanup_handoff(path: Option<&std::path::Path>) {
    if let Some(path) = path {
        let _ = std::fs::remove_file(path); // best-effort: fork context is disposable after child exit
    }
}

/// Return the harness recipe for a normal configured-agent open.
pub(crate) fn agent_recipe(
    cfg: &thegn_core::config::Config,
    launch: &thegn_svc::control::AgentLaunch,
    spec: &thegn_svc::control::OpenSpec,
) -> Option<DaemonRecipe> {
    let harness =
        super::agent_open::harness_for_agent_stage(cfg, &launch.agent, launch.stage.as_deref())?;
    Some(DaemonRecipe::Agent {
        harness: harness.id().to_string(),
        native_session_id: launch.native_session_id.clone(),
        agent: Some(launch.agent.clone()),
        cwd: spec.cwd.clone(),
        worktree: spec.worktree.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::{cleanup_handoff, handoff_path, persist_handoff, source_geometry, write_handoff};
    use crate::daemon::session::LiveMeta;

    #[test]
    fn handoff_path_is_scoped_to_the_forks_directory() {
        let path = handoff_path("child");
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("child.txt")
        );
        assert_eq!(
            path.parent()
                .and_then(|dir| dir.file_name())
                .and_then(|name| name.to_str()),
            Some("forks")
        );
    }

    #[test]
    fn cleanup_handoff_removes_a_disposable_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("handoff.txt");
        std::fs::write(&path, "context").expect("write handoff");
        cleanup_handoff(Some(&path));
        assert!(!path.exists());
    }

    #[test]
    fn handoff_never_overwrites_a_preexisting_file_link() {
        let state = crate::daemon::support::IsolatedState::new();
        let dir = state.state_home().join("thegn/forks");
        std::fs::create_dir_all(&dir).expect("fork directory");
        let target = state.root().join("outside.txt");
        std::fs::write(&target, "must remain unchanged").expect("target");
        std::fs::hard_link(&target, dir.join("child.txt")).expect("hard link");

        let error = write_handoff("child", "attacker-controlled context")
            .expect_err("existing link must be rejected");
        assert!(error.to_string().contains("create"));
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "must remain unchanged"
        );
    }

    #[test]
    fn source_geometry_uses_the_live_resized_dimensions() {
        let live = LiveMeta {
            rows: 41,
            cols: 137,
            ..Default::default()
        };
        assert_eq!(source_geometry(&live), (41, 137));
    }
    /// THE-3410: the handoff write runs off the async runtime. On a
    /// current-thread runtime an inline blocking write would starve the only
    /// worker, so a task it waits on could never run; on the blocking pool the
    /// task runs and the writer finishes.
    #[test]
    fn handoff_write_runs_off_the_async_runtime() {
        use std::sync::Mutex;
        static READY: Mutex<Option<std::sync::mpsc::Receiver<()>>> = Mutex::new(None);
        fn writer(_child: &str, _text: &str) -> anyhow::Result<std::path::PathBuf> {
            let ready = READY.lock().unwrap().take().expect("receiver");
            ready
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|_| anyhow::anyhow!("handoff write blocked the runtime worker"))?;
            Ok(std::path::PathBuf::from("handoff.txt"))
        }

        let (tx, rx) = std::sync::mpsc::channel();
        *READY.lock().unwrap() = Some(rx);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let path = runtime.block_on(async move {
            tokio::spawn(async move {
                let _ = tx.send(());
            });
            // Drop the owner inside the runtime: its cleanup uses spawn_blocking.
            persist_handoff("child".into(), "context".into(), writer)
                .await
                .map(|(path, _owner)| path)
        });
        assert_eq!(
            path.expect("handoff written"),
            std::path::PathBuf::from("handoff.txt")
        );
    }
}
