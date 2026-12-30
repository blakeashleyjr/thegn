//! Shared worktree create/destroy/session lifecycle orchestration.
//!
//! This module resolves the typed core policy and delegates process execution
//! to `crate::hook_run`. Physical git/provider operations remain at their
//! existing call sites; this seam owns hook ordering and failure semantics.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use thegn_core::config::Config;
use thegn_core::config_resolve::Approvals;
use thegn_core::db::Db;
use thegn_core::git_run::GitOutcome;
use thegn_core::hooks::{HookContext, HookEvent, HookExecutionMode, ResolvedHooks};
use thegn_core::store::{NotificationStore, RepoTrustStore, WorkspaceStore};

static NOTIFY_STATE: OnceLock<Arc<crate::notify::NotifyState>> = OnceLock::new();
static REFRESH_TX: OnceLock<tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>> =
    OnceLock::new();
static COMPLETIONS: OnceLock<Mutex<Vec<LifecycleCompletion>>> = OnceLock::new();

/// Completion delivered by an off-loop lifecycle worker. The loop owns all
/// session/model/DB reconciliation; workers only perform hooks and disk work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleCompletion {
    WorktreeDelete {
        group_name: String,
        path: String,
        success: bool,
        message: String,
    },
    WorkspaceDelete {
        repo_path: String,
        slug: String,
        path: String,
        success: bool,
        message: String,
    },
    WorkspaceDeleteFinished {
        repo_path: String,
        slug: String,
        failed_paths: Vec<String>,
    },
}

fn completions() -> &'static Mutex<Vec<LifecycleCompletion>> {
    COMPLETIONS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Install the event loop's existing refresh channel for lifecycle workers.
pub fn install_refresh(tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>) {
    let _ = REFRESH_TX.set(tx);
}

/// Deliver a typed background result to the compositor and pulse its existing
/// wake source. The producer is off-loop; a closed channel only means the
/// compositor has already gone away.
pub(crate) fn send_refresh(
    kind: crate::hydrate::RefreshKind,
    waker: Option<termwiz::terminal::TerminalWaker>,
) {
    if let Some(tx) = REFRESH_TX.get() {
        let _ = tx.send(kind); // best-effort: the consumer may be gone
    }
    if let Some(waker) = waker {
        let _ = waker.wake(); // best-effort: the compositor may be shutting down
    }
}

pub fn take_completions() -> Vec<LifecycleCompletion> {
    std::mem::take(&mut *completions().lock().expect("lifecycle mutex poisoned"))
}

/// What one drain of worker completions changed, and the workspace to land on
/// when it removed the active one.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AppliedCompletions {
    pub changed: bool,
    pub land_on: Option<String>,
    pub orphaned_daemon_sessions: Vec<String>,
}

/// Apply worker outcomes on the compositor loop. No hook, git, or filesystem
/// work occurs here; this only reconciles in-memory session, pane, model, and
/// focus state after a worker has proven that its requested removal completed.
pub fn apply_completions(
    session: &mut crate::session::Session,
    panes: &mut crate::panes::Panes,
    workspace_pool: &mut crate::workspace_pool::WorkspacePool,
    model: &mut crate::chrome::FrameModel,
    sb: &mut crate::run::SidebarState,
    group_indexed_state: &mut crate::handlers::tab_keys::GroupIndexedState<'_>,
) -> AppliedCompletions {
    apply_completion_batch(
        take_completions(),
        session,
        panes,
        workspace_pool,
        model,
        sb,
        Some(group_indexed_state),
    )
}

/// Apply a supplied batch of worker outcomes on the compositor loop. Keeping
/// this batch-taking core separate makes the seam testable without racing the
/// process-global completion queue.
fn apply_completion_batch(
    completions: Vec<LifecycleCompletion>,
    session: &mut crate::session::Session,
    panes: &mut crate::panes::Panes,
    workspace_pool: &mut crate::workspace_pool::WorkspacePool,
    model: &mut crate::chrome::FrameModel,
    sb: &mut crate::run::SidebarState,
    mut group_indexed_state: Option<&mut crate::handlers::tab_keys::GroupIndexedState<'_>>,
) -> AppliedCompletions {
    let mut changed = false;
    let mut emptied_active: Option<String> = None;
    let mut orphaned_daemon_sessions = Vec::new();
    let mut workspace_failures: std::collections::HashMap<(String, String), Vec<String>> =
        std::collections::HashMap::new();
    // One landing for the whole batch, planned while the rows still show every
    // worktree this batch removes (see `worktree_delete::Landing`).
    let removed: Vec<String> = completions
        .iter()
        .filter_map(|completion| match completion {
            LifecycleCompletion::WorktreeDelete {
                group_name,
                path,
                success: true,
                ..
            } => Some(
                session
                    .worktrees
                    .iter()
                    .find(|g| &g.name == group_name || &g.path == path)
                    .map_or_else(|| path.clone(), |g| g.path.clone()),
            ),
            _ => None,
        })
        .collect();
    let landing = crate::handlers::worktree_delete::Landing::plan(
        model,
        session,
        sb,
        &removed.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    for completion in completions {
        // Keep the physical-path ownership claim until the loop consumes the
        // worker result. Releasing it on the worker leaves a window where the
        // stale group is still actionable and can schedule the same teardown
        // (and its hooks) a second time.
        match &completion {
            LifecycleCompletion::WorktreeDelete { path, .. }
            | LifecycleCompletion::WorkspaceDelete { path, .. } => {
                release_destroy_path(Path::new(path));
            }
            LifecycleCompletion::WorkspaceDeleteFinished { .. } => {}
        }
        match completion {
            LifecycleCompletion::WorktreeDelete {
                group_name,
                path,
                success,
                message,
            } => {
                sb.deleting.remove(&path);
                if success {
                    let mut gone_path = None;
                    if let Some(gi) = session
                        .worktrees
                        .iter()
                        .position(|g| g.name == group_name || g.path == path)
                    {
                        let group_path = session.worktrees[gi].path.clone();
                        gone_path = Some(group_path.clone());
                        sb.deleting.remove(&group_path);
                        if crate::handlers::worktree_delete::remove_group(
                            session,
                            panes,
                            gi,
                            group_indexed_state.as_deref_mut(),
                        ) {
                            landing.land(session);
                        }
                        if !group_path.is_empty() {
                            crate::drawer_state::request_worktree_eviction(Path::new(&group_path));
                        }
                        model.status = format!("Deleted worktree {path}");
                    }
                    // The worker already forgot the registry row; drop the
                    // in-memory copy too, or the sidebar's registry union
                    // keeps a ghost row for it until the next hydration. Do
                    // this even when a concurrent reap removed the group.
                    model.sidebar_db_worktrees.retain(|w| {
                        w.path != path && gone_path.as_deref() != Some(w.path.as_str())
                    });
                    sb.note_deleted(&path);
                    if let Some(gone_path) = gone_path.as_deref() {
                        sb.note_deleted(gone_path);
                    }
                    // Also on a concurrent reap, so the cleared `deleting` marker is re-applied by the rebuild.
                    changed = true;
                } else {
                    model.status = format!("Worktree delete failed for {path}: {message}");
                    changed = true;
                }
            }
            LifecycleCompletion::WorkspaceDelete {
                repo_path,
                slug,
                path,
                success,
                message,
            } => {
                let key = (repo_path.clone(), slug.clone());
                if success {
                    orphaned_daemon_sessions.extend(workspace_pool.retain_removed_workspace_paths(
                        &slug,
                        std::slice::from_ref(&path),
                        panes,
                    ));
                    if let Some(gi) = session.worktrees.iter().position(|g| g.path == path) {
                        let gone = session.worktrees[gi].path.clone();
                        // Focus lands when the workspace finishes
                        // (`land_after_workspace_removed`), not per worktree.
                        crate::handlers::worktree_delete::remove_group(
                            session,
                            panes,
                            gi,
                            group_indexed_state.as_deref_mut(),
                        );
                        if !gone.is_empty() {
                            crate::drawer_state::request_worktree_eviction(Path::new(&gone));
                        }
                    }
                    // The worker already forgot this path's registry row. When
                    // a sibling fails the workspace (and its in-model rows) is
                    // kept, so drop this row here or the sidebar's registry
                    // union shows a ghost for a removed checkout.
                    model.sidebar_db_worktrees.retain(|w| w.path != path);
                    sb.note_deleted(&path);
                } else {
                    workspace_failures
                        .entry(key)
                        .or_default()
                        .push(format!("{path}: {message}"));
                }
                changed = true;
            }
            LifecycleCompletion::WorkspaceDeleteFinished {
                repo_path,
                slug,
                failed_paths,
            } => {
                if failed_paths.is_empty() {
                    crate::handlers::workspace_remove::remove_workspace_in_memory(
                        session,
                        panes,
                        &slug,
                        group_indexed_state.as_deref_mut(),
                    );
                    if session.id == repo_path {
                        crate::handlers::workspace_remove::land_after_workspace_removed(session);
                        if let Some(state) = group_indexed_state.as_deref_mut() {
                            state.clear();
                        }
                        emptied_active = Some(repo_path.clone());
                    }
                    crate::handlers::workspace_remove::forget_workspace_in_model(
                        model, &slug, &repo_path,
                    );
                    model.status = format!("Removed workspace '{slug}'");
                } else {
                    let details = workspace_failures
                        .remove(&(repo_path.clone(), slug.clone()))
                        .unwrap_or_default();
                    model.status = format!(
                        "Workspace '{slug}' kept; failed worktrees: {}",
                        if details.is_empty() {
                            failed_paths.join(", ")
                        } else {
                            details.join("; ")
                        }
                    );
                }
                changed = true;
            }
        }
    }
    let land_on = emptied_active.and_then(|repo| {
        crate::handlers::workspace_remove::landing_after_removal(
            true,
            session,
            &model.sidebar_workspaces,
            &repo,
        )
    });
    if changed {
        crate::run::refresh_tab_model(model, session, sb);
        landing.place_cursor(model, sb);
    }
    AppliedCompletions {
        changed,
        land_on,
        orphaned_daemon_sessions,
    }
}

#[cfg(test)]
fn apply_completions_from(
    completions: Vec<LifecycleCompletion>,
    session: &mut crate::session::Session,
    panes: &mut crate::panes::Panes,
    model: &mut crate::chrome::FrameModel,
    sb: &mut crate::run::SidebarState,
) -> bool {
    let mut workspace_pool = crate::workspace_pool::WorkspacePool::default();
    apply_completion_batch(
        completions,
        session,
        panes,
        &mut workspace_pool,
        model,
        sb,
        None,
    )
    .changed
}

fn complete(completion: LifecycleCompletion, waker: Option<termwiz::terminal::TerminalWaker>) {
    completions()
        .lock()
        .expect("lifecycle mutex poisoned")
        .push(completion);
    if let Some(tx) = REFRESH_TX.get() {
        let _ = tx.send(crate::hydrate::RefreshKind::Model);
    }
    if let Some(waker) = waker {
        let _ = waker.wake();
    }
}

/// Install the compositor's durable notification funnel for background hook
/// completions. Headless callers still receive `thegn_core::msg` output.
pub fn install_notify_state(state: Arc<crate::notify::NotifyState>) {
    let _ = NOTIFY_STATE.set(state);
}

/// Result of an event, including the first blocking failure if any.
#[derive(Debug, Clone)]
pub struct LifecycleReport {
    pub event: HookEvent,
    pub results: Vec<crate::hook_run::HookRunResult>,
    #[allow(dead_code)]
    pub pending: Vec<thegn_core::config_resolve::GatedRequest>,
    blocked_failure: bool,
    dispatch_error: Option<String>,
}

impl LifecycleReport {
    pub fn blocked(&self) -> bool {
        self.blocked_failure
    }

    pub fn message(&self) -> String {
        self.dispatch_error.clone().unwrap_or_else(|| {
            self.results
                .iter()
                .find(|result| !result.succeeded())
                .map(crate::hook_run::HookRunResult::summary)
                .unwrap_or_else(|| format!("{} hooks completed", self.event.as_str()))
        })
    }
}

/// Resolve hooks using the DB's persisted trust approvals. Repo hooks remain
/// absent while pending; the caller can surface `pending` through its normal
/// trust/notification UI.
pub fn resolve(cfg: &Config, repo_root: &Path, db: Option<&Db>) -> ResolvedHooks {
    resolve_with_approvals(cfg, repo_root, approvals_from_db(repo_root, db))
}

/// The persisted repo-trust approvals, or deny-all when there is no DB or the
/// read fails (fail closed). Lets a caller snapshot approvals under a short DB
/// lock and then run hooks without holding it.
pub fn approvals_from_db(repo_root: &Path, db: Option<&Db>) -> Approvals {
    db.and_then(|db| db.repo_trust_approved(&repo_root.to_string_lossy()).ok())
        .map(Approvals::from_canonical)
        .unwrap_or_else(Approvals::deny_all)
}

/// [`resolve`] against an already-fetched approval snapshot.
pub fn resolve_with_approvals(
    cfg: &Config,
    repo_root: &Path,
    approvals: Approvals,
) -> ResolvedHooks {
    let (repo_hooks, repo_prepare) = thegn_core::config::load_repo_hooks(repo_root)
        .unwrap_or_else(|| (thegn_core::config::HooksConfig::default(), Vec::new()));
    // THE-515: the one refusing selector — an ambiguous trusted overlay
    // contributes no hooks (fail closed: trusted hooks are extra execution).
    let overlay = cfg.workspace_overlay(repo_root);
    if let Some(refusal) = overlay.refusal() {
        // Visible without THEGN_LOG: the user's trusted hooks are being
        // skipped, which they must be told about.
        thegn_core::msg::warn(&format!(
            "{}: lifecycle hooks from the trusted overlay skipped — {refusal}",
            repo_root.display()
        ));
    }
    thegn_core::hooks::resolve(
        &cfg.hooks,
        overlay.overlay().map(|workspace| &workspace.hooks),
        Some(&repo_hooks),
        &cfg.sandbox.prepare,
        &repo_prepare,
        &approvals,
    )
}

/// Build the event environment and execute its hooks synchronously. This is
/// intended for CLI calls and existing background workers; compositor callers
/// should use [`spawn_event`].
pub fn run_event(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
    event: HookEvent,
    mode: HookExecutionMode,
) -> LifecycleReport {
    let db = Db::open().ok();
    run_event_with_db(
        cfg,
        repo_root,
        worktree,
        branch,
        workspace,
        event,
        mode,
        db.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_event_with_db(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
    event: HookEvent,
    mode: HookExecutionMode,
    db: Option<&Db>,
) -> LifecycleReport {
    run_event_with_approvals(
        cfg,
        repo_root,
        worktree,
        branch,
        workspace,
        event,
        mode,
        approvals_from_db(repo_root, db),
    )
}

/// [`run_event_with_db`] against a pre-fetched approval snapshot, so no DB
/// handle (or lock) is needed while the hooks run.
#[allow(clippy::too_many_arguments)]
pub fn run_event_with_approvals(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
    event: HookEvent,
    mode: HookExecutionMode,
    approvals: Approvals,
) -> LifecycleReport {
    let policy = resolve_with_approvals(cfg, repo_root, approvals);
    let specs = policy.entries(event).to_vec();
    let context = context(event, repo_root, worktree, branch, workspace);
    let cwd = cwd(event, repo_root, worktree);
    let results = crate::hook_run::run_all(&specs, &context, &cwd, mode);
    let blocked_failure = results
        .iter()
        .zip(specs.iter())
        .any(|(result, spec)| !result.succeeded() && spec.blocks_failure(mode));
    for result in &results {
        if !result.succeeded() {
            thegn_core::msg::warn(&format!("{}: {}", event.as_str(), result.summary()));
            report_failure(&context, result);
        } else if result.log_error.is_some() {
            report_log_failure(&context, result);
        }
    }
    if !policy.pending.is_empty() {
        thegn_core::msg::warn(&format!(
            "{} repo lifecycle hook request(s) await trust approval",
            policy.pending.len()
        ));
    }
    LifecycleReport {
        event,
        results,
        pending: policy.pending,
        blocked_failure,
        dispatch_error: None,
    }
}

fn spawn_failure_report(event: HookEvent, error: std::io::Error) -> LifecycleReport {
    LifecycleReport {
        event,
        results: Vec::new(),
        pending: Vec::new(),
        blocked_failure: true,
        dispatch_error: Some(format!(
            "failed to schedule {} lifecycle worker: {error}",
            event.as_str()
        )),
    }
}

/// Run post-create synchronously only when an entry explicitly requests
/// `wait=true`; otherwise leave the real worktree registered and schedule the
/// event without delaying the first pane.
#[allow(clippy::too_many_arguments)]
pub fn schedule_post_create(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
    db: Option<&Db>,
    waker: Option<termwiz::terminal::TerminalWaker>,
) -> Result<(), LifecycleReport> {
    schedule_post_create_with_approvals(
        cfg,
        repo_root,
        worktree,
        branch,
        workspace,
        approvals_from_db(repo_root, db),
        waker,
    )
}

/// [`schedule_post_create`] against a pre-fetched approval snapshot.
#[allow(clippy::too_many_arguments)]
pub fn schedule_post_create_with_approvals(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
    approvals: Approvals,
    waker: Option<termwiz::terminal::TerminalWaker>,
) -> Result<(), LifecycleReport> {
    if post_create_blocking_phase(cfg, repo_root, worktree, branch, workspace, approvals)? {
        return Ok(());
    }
    spawn_event(
        cfg.clone(),
        repo_root.to_path_buf(),
        worktree.to_path_buf(),
        branch.to_string(),
        workspace.to_string(),
        HookEvent::PostCreate,
        HookExecutionMode::User,
        waker,
    )
    .map_err(|error| spawn_failure_report(HookEvent::PostCreate, error))
}

/// The part of post-create that must finish before a worktree is registered:
/// the event runs synchronously only when an entry explicitly requests
/// `wait=true` (a blocking failure is returned as `Err`). Returns `Ok(true)`
/// when it ran, `Ok(false)` when nothing waits and the caller should
/// [`spawn_event`] the event after registering the worktree, so a background
/// hook never starts before its row exists.
#[allow(clippy::too_many_arguments)]
pub fn post_create_blocking_phase(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
    approvals: Approvals,
) -> Result<bool, LifecycleReport> {
    // A freshly created/registered worktree may reuse a once-removed path.
    forget_removed_worktree(worktree);
    let policy = resolve_with_approvals(cfg, repo_root, approvals.clone());
    let waits_for_pane = policy
        .entries(HookEvent::PostCreate)
        .iter()
        .any(|spec| spec.wait);
    if !waits_for_pane {
        return Ok(false);
    }
    let report = run_event_with_approvals(
        cfg,
        repo_root,
        worktree,
        branch,
        workspace,
        HookEvent::PostCreate,
        HookExecutionMode::User,
        approvals,
    );
    if report.blocked() {
        Err(report)
    } else {
        Ok(true)
    }
}

/// Schedule a non-blocking lifecycle event. The worker owns all process and
/// filesystem work and pulses the existing terminal wake source on completion.
#[allow(clippy::too_many_arguments)]
pub fn spawn_event(
    cfg: Config,
    repo_root: PathBuf,
    worktree: PathBuf,
    branch: String,
    workspace: String,
    event: HookEvent,
    mode: HookExecutionMode,
    waker: Option<termwiz::terminal::TerminalWaker>,
) -> std::io::Result<()> {
    spawn_event_with_completion(
        cfg, repo_root, worktree, branch, workspace, event, mode, waker, None,
    )
}

const fn hook_thread_name(event: HookEvent) -> &'static str {
    match event {
        HookEvent::PreCreate => "thegn-hk-precr",
        HookEvent::PostCreate => "thegn-hk-postcr",
        HookEvent::PreDestroy => "thegn-hk-predst",
        HookEvent::PostDestroy => "thegn-hk-pstdst",
        HookEvent::SessionStart => "thegn-hk-sstart",
        HookEvent::SessionEnd => "thegn-hk-send",
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_event_with_completion(
    cfg: Config,
    repo_root: PathBuf,
    worktree: PathBuf,
    branch: String,
    workspace: String,
    event: HookEvent,
    mode: HookExecutionMode,
    waker: Option<termwiz::terminal::TerminalWaker>,
    completion: Option<SessionEndGuard>,
) -> std::io::Result<()> {
    thegn_core::thread_name::try_spawn_named(hook_thread_name(event), move || {
        // Holding this guard for the entire worker makes destructive
        // teardown wait for all hook/report/waker work. It also releases
        // the in-flight claim if the worker unwinds.
        if let Some(guard) = completion.as_ref() {
            guard.started.store(true, Ordering::Release);
        }
        let _completion = completion;
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        let resolved_root = if matches!(event, HookEvent::SessionStart | HookEvent::SessionEnd) {
            thegn_core::repo::main_worktree(&worktree).unwrap_or(repo_root)
        } else {
            repo_root
        };
        let db = Db::open().ok();
        let policy = resolve(&cfg, &resolved_root, db.as_ref());
        let specs = policy.entries(event).to_vec();
        if !policy.pending.is_empty() {
            thegn_core::msg::warn(&format!(
                "{} repo lifecycle hook request(s) await trust approval",
                policy.pending.len()
            ));
        }
        let actual_branch = if branch.is_empty() && !specs.is_empty() {
            match head_branch(&worktree) {
                Ok(read) => read,
                Err(e) => {
                    thegn_core::msg::warn(&format!(
                        "lifecycle hooks skipped: could not read the worktree branch: {e}"
                    ));
                    if let Some(tx) = REFRESH_TX.get() {
                        let _ = tx.send(crate::hydrate::RefreshKind::Model);
                    }
                    if let Some(waker) = waker {
                        let _ = waker.wake();
                    }
                    return;
                }
            }
        } else {
            branch
        };
        let actual_workspace = if workspace.is_empty() {
            thegn_core::repo::repo_slug(&resolved_root)
        } else {
            workspace
        };
        if !specs.is_empty() {
            let context = context(
                event,
                &resolved_root,
                &worktree,
                &actual_branch,
                &actual_workspace,
            );
            let cwd = cwd(event, &resolved_root, &worktree);
            let results = crate::hook_run::run_all(&specs, &context, &cwd, mode);
            for result in &results {
                if !result.succeeded() {
                    thegn_core::msg::warn(&format!("{}: {}", event.as_str(), result.summary()));
                    report_failure(&context, result);
                } else if result.log_error.is_some() {
                    report_log_failure(&context, result);
                }
            }
        }
        // Hook completion is a model change even when no lifecycle
        // transaction completion is queued. Keep the compositor's
        // existing refresh funnel in sync with the completion pulse.
        if let Some(tx) = REFRESH_TX.get() {
            let _ = tx.send(crate::hydrate::RefreshKind::Model);
        }
        if let Some(waker) = waker {
            let _ = waker.wake();
        }
    })
    // Dropping a JoinHandle detaches the worker. Errors remain owned by the
    // caller instead of being mistaken for a successfully scheduled event.
    .map(drop)
}

/// Run one user/unattended destroy transaction off-loop and report its result.
/// The caller does not prune the live group until the completion says the disk
/// operation really succeeded.
pub fn spawn_worktree_destroy(
    worktree: PathBuf,
    group_name: String,
    session_id: String,
    keep_files: bool,
    mode: HookExecutionMode,
    waker: Option<termwiz::terminal::TerminalWaker>,
) -> std::io::Result<()> {
    let claimed_path = worktree.clone();
    let spawned = thegn_core::thread_name::try_spawn_named("thegn-wt-dstroy", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        let cfg = crate::config_startup::cleanup_config();
        let db = Db::open().ok();
        let (success, message) = match missing_local_worktree(db.as_ref(), &worktree) {
            Ok(true) => finish_missing_worktree_delete(db.as_ref(), &worktree, &session_id, None),
            Err(error) => (false, error),
            Ok(false) => match thegn_core::repo::main_worktree(&worktree) {
                Some(repo_root) => match head_branch(&worktree) {
                    Ok(branch) => {
                        let workspace = thegn_core::repo::repo_slug(&repo_root);
                        destroy_one(
                            &cfg,
                            &repo_root,
                            &worktree,
                            &branch,
                            &workspace,
                            keep_files,
                            false,
                            mode,
                            db.as_ref(),
                        )
                    }
                    Err(error) => match missing_local_worktree(db.as_ref(), &worktree) {
                        Ok(true) => finish_missing_worktree_delete(
                            db.as_ref(),
                            &worktree,
                            &session_id,
                            Some(&repo_root),
                        ),
                        Ok(false) => (
                            false,
                            format!(
                                "could not read the worktree branch: {error}; nothing was removed"
                            ),
                        ),
                        Err(error) => (false, error),
                    },
                },
                None => match missing_local_worktree(db.as_ref(), &worktree) {
                    Ok(true) => {
                        finish_missing_worktree_delete(db.as_ref(), &worktree, &session_id, None)
                    }
                    Ok(false) => (
                        false,
                        format!("could not resolve repository for {}", worktree.display()),
                    ),
                    Err(error) => (false, error),
                },
            },
        };
        if success && let Some(db) = db.as_ref() {
            crate::handlers::workspace_remove::forget_worktree_path_in_db(
                db,
                &session_id,
                &worktree.to_string_lossy(),
            );
        }
        complete(
            LifecycleCompletion::WorktreeDelete {
                group_name,
                path: worktree.to_string_lossy().into_owned(),
                success,
                message,
            },
            waker,
        );
    });
    release_destroy_claim_on_spawn_failure(&claimed_path, spawned.map(drop))
}

/// Why a worktree mutation that only works on this machine cannot run: the UI
/// is connected to a remote service, whose rows name paths on that server. The
/// same path may exist here and must not be touched. `None` when local.
///
/// Gates on the resolved selection, which also covers the
/// `THEGN_CONTROL_ADDR` alias; `FrameModel::view_remote` does not.
pub(crate) fn remote_connection_refusal(action: &str) -> Option<String> {
    crate::cmd::session::selected_control_addr()
        .is_some()
        .then(|| format!("{action} is not available on a remote connection"))
}

/// The status text for a failed remote delete. The service allows a removal
/// more time than the client waits, so a request timeout is not a failure of
/// the delete itself.
fn remote_delete_error(error: &crate::control_handle::HandleError) -> String {
    use thegn_svc::control::client::ControlBoundError;

    if let crate::control_handle::HandleError::Transport(cause) = error
        && matches!(
            cause.downcast_ref::<ControlBoundError>(),
            Some(ControlBoundError::RequestTimeout)
        )
    {
        return "no answer yet; the server may still be deleting it".to_string();
    }
    crate::merge_sweep::safe_display(&error.to_string())
}

/// Delete a worktree on the remote service this UI is connected to
/// (`worktrees.remove`). Nothing on this machine is read or removed: the
/// service owns the checkout, its hooks and its rows. The caller holds the
/// destroy claim, and the result arrives as the same completion a local
/// destroy reports.
pub(crate) fn spawn_remote_worktree_destroy(
    addr: thegn_svc::control::client::ControlAddr,
    worktree: String,
    group_name: String,
    force: bool,
    waker: Option<termwiz::terminal::TerminalWaker>,
) -> std::io::Result<()> {
    let claimed_path = PathBuf::from(&worktree);
    let spawned = tokio::runtime::Handle::try_current()
        .map_err(std::io::Error::other)
        .map(|runtime| {
            runtime.spawn(async move {
                let control = crate::control_handle::ControlHandle::socket(
                    thegn_svc::control::client::ControlClient::new(addr),
                    Arc::new(crate::control_handle::NoWake),
                );
                let removed = control
                    .worktree_remove(thegn_svc::control::WorktreeRemoveReq {
                        worktree: worktree.clone(),
                        delete_files: true,
                        force,
                    })
                    .await;
                let (success, message) = match removed {
                    Ok(_) => (true, "deleted on the remote server".to_string()),
                    Err(error) => (false, remote_delete_error(&error)),
                };
                complete(
                    LifecycleCompletion::WorktreeDelete {
                        group_name,
                        path: worktree,
                        success,
                        message,
                    },
                    waker,
                );
            });
        });
    release_destroy_claim_on_spawn_failure(&claimed_path, spawned)
}

/// Run each workspace path as an independent transaction. A failed path is
/// reported without preventing its siblings from completing.
pub fn spawn_workspace_destroy(
    cfg: Config,
    repo_root: PathBuf,
    slug: String,
    session_id: String,
    paths: Vec<String>,
    waker: Option<termwiz::terminal::TerminalWaker>,
) -> std::io::Result<()> {
    let runtime_handle = tokio::runtime::Handle::try_current().ok();
    thegn_core::thread_name::try_spawn_named("thegn-ws-dstroy", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        let db = Db::open();
        let registry_paths = match db.as_ref() {
            Ok(db) => crate::handlers::workspace_remove::workspace_worktree_dirs(
                db,
                &repo_root.to_string_lossy(),
            ),
            Err(error) => Err(format!("worktree registry unavailable: {error}")),
        };
        let (mut candidates, mut failed_paths) =
            workspace_destroy_candidates(paths, registry_paths);
        let db = db.ok();
        candidates.sort();
        candidates.dedup();
        let (paths, claim_failures) = claim_destroy_candidates(candidates);
        failed_paths.extend(claim_failures);
        for path in paths {
            match missing_local_worktree(db.as_ref(), Path::new(&path)) {
                Err(error) => {
                    failed_paths.push(format!("{path}: {error}"));
                    complete(
                        LifecycleCompletion::WorkspaceDelete {
                            repo_path: repo_root.to_string_lossy().into_owned(),
                            slug: slug.clone(),
                            path,
                            success: false,
                            message: error,
                        },
                        waker.clone(),
                    );
                    continue;
                }
                Ok(true) => {
                    let (success, message) = finish_missing_worktree_delete(
                        db.as_ref(),
                        Path::new(&path),
                        &session_id,
                        Some(&repo_root),
                    );
                    if !success {
                        failed_paths.push(format!("{path}: {message}"));
                    }
                    complete(
                        LifecycleCompletion::WorkspaceDelete {
                            repo_path: repo_root.to_string_lossy().into_owned(),
                            slug: slug.clone(),
                            path,
                            success,
                            message,
                        },
                        waker.clone(),
                    );
                    continue;
                }
                Ok(false) => {}
            }
            let branch = match head_branch(Path::new(&path)) {
                Ok(branch) => branch,
                Err(e) => {
                    let message = match missing_local_worktree(db.as_ref(), Path::new(&path)) {
                        Ok(true) => {
                            let (success, message) = finish_missing_worktree_delete(
                                db.as_ref(),
                                Path::new(&path),
                                &session_id,
                                Some(&repo_root),
                            );
                            if !success {
                                failed_paths.push(format!("{path}: {message}"));
                            }
                            complete(
                                LifecycleCompletion::WorkspaceDelete {
                                    repo_path: repo_root.to_string_lossy().into_owned(),
                                    slug: slug.clone(),
                                    path,
                                    success,
                                    message,
                                },
                                waker.clone(),
                            );
                            continue;
                        }
                        Ok(false) => format!("could not read the worktree branch: {e}"),
                        Err(error) => error,
                    };
                    failed_paths.push(format!("{path}: {message}"));
                    // The completion releases the claim taken for this path.
                    complete(
                        LifecycleCompletion::WorkspaceDelete {
                            repo_path: repo_root.to_string_lossy().into_owned(),
                            slug: slug.clone(),
                            path,
                            success: false,
                            message,
                        },
                        waker.clone(),
                    );
                    continue;
                }
            };
            let (success, message) = destroy_one(
                &cfg,
                &repo_root,
                Path::new(&path),
                &branch,
                &slug,
                false,
                false,
                HookExecutionMode::Force,
                db.as_ref(),
            );
            if !success {
                failed_paths.push(format!("{path}: {message}"));
            } else if let Some(db) = db.as_ref() {
                crate::handlers::workspace_remove::forget_worktree_path_in_db(
                    db,
                    &session_id,
                    &path,
                );
            }
            complete(
                LifecycleCompletion::WorkspaceDelete {
                    repo_path: repo_root.to_string_lossy().into_owned(),
                    slug: slug.clone(),
                    path,
                    success,
                    message,
                },
                waker.clone(),
            );
        }
        if failed_paths.is_empty()
            && let Some(db) = db.as_ref()
        {
            let orphaned_sids = crate::handlers::workspace_remove::forget_workspace_in_db(
                db,
                &session_id,
                &repo_root.to_string_lossy(),
                &slug,
            );
            crate::handlers::daemon_lifecycle::kill_orphaned_daemon_sessions_on(
                runtime_handle,
                cfg.daemon.clone(),
                orphaned_sids,
            );
        }
        complete(
            LifecycleCompletion::WorkspaceDeleteFinished {
                repo_path: repo_root.to_string_lossy().into_owned(),
                slug,
                failed_paths,
            },
            waker,
        );
    })
    .map(drop)
}

/// Read the worktree's branch. A detached HEAD (`symbolic-ref --quiet` exits 1)
/// is an empty branch; any other failure is returned rather than guessed.
fn head_branch(worktree: &Path) -> Result<String, GitOutcome> {
    classify_head_branch(thegn_core::util::git_out_result(
        worktree,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
    ))
}

fn missing_local_worktree(db: Option<&Db>, worktree: &Path) -> Result<bool, String> {
    missing_local_worktree_with(db, worktree, || worktree.try_exists())
}

fn missing_local_worktree_with(
    db: Option<&Db>,
    worktree: &Path,
    try_exists: impl FnOnce() -> std::io::Result<bool>,
) -> Result<bool, String> {
    let missing =
        !try_exists().map_err(|error| format!("could not check worktree directory: {error}"))?;
    if !missing {
        return Ok(false);
    }
    let location = destroy_location(db, worktree)?;
    if location.is_remote() {
        return Err(format!(
            "worktree {} is not a local checkout; nothing was removed",
            worktree.display()
        ));
    }
    Ok(true)
}

fn prune_missing_worktree_registration(
    db: Option<&Db>,
    worktree: &Path,
    known_repo_root: Option<&Path>,
) -> Result<(), String> {
    let db = db
        .ok_or_else(|| "worktree registry unavailable; cannot prune missing worktree".to_owned())?;
    let worktree_path = worktree.to_string_lossy();
    let location = destroy_location(Some(db), worktree)?;
    if location.is_remote() {
        return Err(format!(
            "worktree {} is not a local checkout; nothing was removed",
            worktree.display()
        ));
    }
    let row = db
        .worktree_record(&worktree_path)
        .map_err(|error| format!("could not resolve missing worktree repository: {error}"))?;
    if let Some(row) = row {
        let recorded = row.location.trim();
        if !recorded.is_empty() && recorded != "local" && !location.is_remote() {
            return Err(format!(
                "unrecognised worktree location recorded for {}; nothing was removed",
                worktree.display()
            ));
        }
        let repo_root = known_repo_root
            .map(Path::to_path_buf)
            .or_else(|| (!row.repo_root.is_empty()).then(|| PathBuf::from(row.repo_root)))
            .ok_or_else(|| {
                format!(
                    "could not resolve repository for missing worktree {}; Git registration was not pruned",
                    worktree.display()
                )
            })?;
        thegn_core::worktree::prune_registrations(&repo_root)?;
    } else if let Some(repo_root) = known_repo_root {
        thegn_core::worktree::prune_registrations(repo_root)?;
    }
    Ok(())
}

fn finish_missing_worktree_delete(
    db: Option<&Db>,
    worktree: &Path,
    session_id: &str,
    known_repo_root: Option<&Path>,
) -> (bool, String) {
    let stops = take_pane_stops(worktree);
    let (repo_root, owned_db) = if let Some(repo_root) = known_repo_root {
        (Some(repo_root.to_path_buf()), None)
    } else {
        let owned_db = if db.is_none() { Db::open().ok() } else { None };
        let active_db = db.or(owned_db.as_ref());
        let record = match active_db {
            Some(db) => match db.worktree_record(&worktree.to_string_lossy()) {
                Ok(record) => record,
                Err(error) => {
                    return (
                        false,
                        format!("could not resolve missing worktree repository: {error}"),
                    );
                }
            },
            None => None,
        };
        (
            record
                .and_then(|row| (!row.repo_root.is_empty()).then(|| PathBuf::from(row.repo_root))),
            owned_db,
        )
    };
    let active_db = db.or(owned_db.as_ref());
    match missing_local_worktree(active_db, worktree) {
        Ok(true) => {}
        Ok(false) => {
            return (
                false,
                "worktree directory reappeared during deletion".into(),
            );
        }
        Err(error) => return (false, error),
    }
    let workspace = repo_root
        .as_deref()
        .map(thegn_core::repo::repo_slug)
        .unwrap_or_default();
    if let Some(repo_root) = repo_root.as_deref() {
        end_session_before_destroy(
            &crate::config_startup::cleanup_config(),
            repo_root,
            worktree,
            "",
            &workspace,
            active_db,
        );
    } else {
        clear_missing_session_state(worktree);
    }
    let _ = stop_worktree_processes(worktree, stops);
    if let Err(error) = prune_missing_worktree_registration(active_db, worktree, known_repo_root) {
        return (
            false,
            format!("could not prune missing worktree registration: {error}"),
        );
    }
    note_worktree_removed(worktree);
    if let Some(db) = active_db {
        crate::handlers::workspace_remove::forget_worktree_path_in_db(
            db,
            session_id,
            &worktree.to_string_lossy(),
        );
    }
    (true, "worktree directory is already absent".into())
}

fn clear_missing_session_state(worktree: &Path) {
    let key = session_key(worktree);
    let ending = session_runtime()
        .lock()
        .expect("session runtime mutex poisoned")
        .ending
        .get(&key)
        .cloned()
        .unwrap_or_default();
    for event in ending {
        event.wait();
    }
    let mut runtime = session_runtime()
        .lock()
        .expect("session runtime mutex poisoned");
    runtime.latches.remove(&key);
    runtime.pending_ends.remove(&key);
}

fn classify_head_branch(read: Result<String, GitOutcome>) -> Result<String, GitOutcome> {
    match read {
        Err(GitOutcome::Exit { code: Some(1), .. }) => Ok(String::new()),
        other => other,
    }
}

fn release_destroy_claim_on_spawn_failure(
    path: &Path,
    spawned: std::io::Result<()>,
) -> std::io::Result<()> {
    if spawned.is_err() {
        release_destroy_path(path);
    }
    spawned
}

fn claim_destroy_candidates(candidates: Vec<String>) -> (Vec<String>, Vec<String>) {
    let mut claimed = Vec::with_capacity(candidates.len());
    let mut failed = Vec::new();
    for path in candidates {
        if try_claim_destroy_path(Path::new(&path)) {
            claimed.push(path);
        } else {
            // A workspace operation cannot treat an overlapping individual
            // deletion as success: that other worker may still fail. Keep the
            // workspace registered and let the user retry after it completes.
            failed.push(format!("{path}: already being deleted"));
        }
    }
    (claimed, failed)
}

fn workspace_destroy_candidates(
    live_paths: Vec<String>,
    registry_paths: Result<Vec<String>, String>,
) -> (Vec<String>, Vec<String>) {
    let mut candidates = live_paths;
    match registry_paths {
        Ok(paths) => {
            candidates.extend(paths);
            (candidates, Vec::new())
        }
        Err(error) => (
            candidates,
            vec![format!("could not enumerate registered worktrees: {error}")],
        ),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn destroy_one(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
    keep_files: bool,
    delete_branch: bool,
    mode: HookExecutionMode,
    db: Option<&Db>,
) -> (bool, String) {
    destroy_one_with_loss(
        cfg,
        repo_root,
        worktree,
        branch,
        workspace,
        keep_files,
        delete_branch,
        mode,
        accept_loss(mode),
        db,
    )
}

/// Remove a worktree with sandbox loss authorization independent of hook mode.
#[allow(clippy::too_many_arguments)]
pub(crate) fn destroy_one_with_loss(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
    keep_files: bool,
    delete_branch: bool,
    mode: HookExecutionMode,
    discard_sandbox: bool,
    db: Option<&Db>,
) -> (bool, String) {
    destroy_one_with_loss_policy(
        cfg,
        repo_root,
        worktree,
        branch,
        workspace,
        keep_files,
        delete_branch,
        mode,
        discard_sandbox,
        accept_loss(mode),
        false,
        db,
    )
}

/// `wt rm` opts into discarding a failed provider file-sync pull and, separately,
/// local checkout changes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn destroy_one_with_file_sync_discard(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
    keep_files: bool,
    delete_branch: bool,
    mode: HookExecutionMode,
    discard_sandbox: bool,
    discard_local_changes: bool,
    db: Option<&Db>,
) -> (bool, String) {
    destroy_one_with_loss_policy(
        cfg,
        repo_root,
        worktree,
        branch,
        workspace,
        keep_files,
        delete_branch,
        mode,
        discard_sandbox,
        discard_local_changes,
        discard_sandbox,
        db,
    )
}

#[allow(clippy::too_many_arguments)]
fn destroy_one_with_loss_policy(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
    keep_files: bool,
    delete_branch: bool,
    mode: HookExecutionMode,
    discard_sandbox: bool,
    discard_local_changes: bool,
    discard_file_sync: bool,
    db: Option<&Db>,
) -> (bool, String) {
    destroy_one_checked_with_loss(
        cfg,
        repo_root,
        worktree,
        branch,
        workspace,
        keep_files,
        delete_branch,
        mode,
        discard_sandbox,
        discard_local_changes,
        discard_file_sync,
        db,
        &|| Ok(()),
        None,
        None,
    )
}

/// Automatic collectors supply a fail-closed identity/cleanliness guard and
/// no-force remover. Explicit user deletion retains its original behavior.
#[allow(clippy::too_many_arguments)]
pub(crate) fn destroy_one_checked(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
    keep_files: bool,
    delete_branch: bool,
    mode: HookExecutionMode,
    db: Option<&Db>,
    guard: &dyn Fn() -> Result<(), String>,
    remove: Option<&dyn Fn() -> Result<(), String>>,
    automatic_teardown: Option<&dyn Fn() -> Result<(), String>>,
) -> (bool, String) {
    destroy_one_checked_with_loss(
        cfg,
        repo_root,
        worktree,
        branch,
        workspace,
        keep_files,
        delete_branch,
        mode,
        accept_loss(mode),
        accept_loss(mode),
        false,
        db,
        guard,
        remove,
        automatic_teardown,
    )
}

#[allow(clippy::too_many_arguments)]
fn destroy_one_checked_with_loss(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
    keep_files: bool,
    delete_branch: bool,
    mode: HookExecutionMode,
    discard_sandbox: bool,
    discard_local_changes: bool,
    discard_file_sync: bool,
    db: Option<&Db>,
    guard: &dyn Fn() -> Result<(), String>,
    remove: Option<&dyn Fn() -> Result<(), String>>,
    automatic_teardown: Option<&dyn Fn() -> Result<(), String>>,
) -> (bool, String) {
    // This function runs only on workers/CLI paths. Physical-path resolution
    // must not be moved into the loop-side lexical scheduling claim.
    // Taking ownership of pane stops is deliberate: on refusal below, dropping
    // them unsignalled leaves those panes running.
    let handed_stops = take_pane_stops(worktree);
    let Some(_physical_claim) = try_physical_destroy_path(worktree) else {
        return (
            false,
            "physical worktree cleanup is already in progress".into(),
        );
    };
    if let Some(reason) = thegn_core::worktree::removal_refusal(repo_root, worktree) {
        return (false, reason);
    }
    // Cross-process admission (THE-728): non-blocking exclusive lock held for
    // the whole removal. A pane open elsewhere holding it, or an unusable lock,
    // refuses the destroy; nothing has been touched yet.
    // Both spellings are locked: the pane side keys on its lexical root and
    // never canonicalizes on the loop.
    let canonical = destroy_key(worktree);
    let admission =
        match crate::worktree_admission::DestroyLock::try_acquire(&[worktree, &canonical]) {
            Ok(lock) => lock,
            Err(error) => return (false, error),
        };
    // Remote/provider worktrees are never tombstoned: their local path is not
    // authoritative, and a later worktree at that path must not be dropped.
    let location = match destroy_location(db, worktree) {
        Ok(location) => location,
        Err(error) => return (false, error),
    };
    let is_remote = location.is_remote();
    if let Err(error) = local_changes_refusal(
        worktree,
        &location,
        mode,
        keep_files,
        discard_local_changes,
        remove.is_some(),
    ) {
        return (false, error);
    }
    if let Err(error) = guard() {
        return (false, error);
    }
    // The session boundary is live while `worktree` is still a valid cwd. It
    // must precede both the vetoing pre-hook and all teardown that can remove
    // the directory. The latch makes this once-only and warn-only.
    end_session_before_destroy(cfg, repo_root, worktree, branch, workspace, db);

    if let Err(error) = guard() {
        return (false, error);
    }

    let pre = run_event_with_db(
        cfg,
        repo_root,
        worktree,
        branch,
        workspace,
        HookEvent::PreDestroy,
        mode,
        db,
    );
    if pre.blocked() {
        return (false, pre.message());
    }
    // The vetoing hook has passed: stop the worktree's programs and wait for
    // them before any teardown can delete the folder under them.
    let stop_note = stop_worktree_processes(worktree, handed_stops);

    let tip_before = (delete_branch && !branch.is_empty())
        .then(|| local_branch_tip(repo_root, branch))
        .flatten();

    if let Err(error) = guard() {
        return (false, error);
    }

    let notes = match automatic_teardown {
        Some(teardown) => teardown().map(|()| Vec::new()),
        None => teardown_runtime(
            cfg,
            repo_root,
            worktree,
            &location,
            db,
            discard_sandbox,
            discard_file_sync,
        ),
    };
    let mut notes = match notes {
        Ok(notes) => notes,
        Err(error) => return (false, error),
    };
    notes.extend(stop_note);

    let moved = delete_branch
        && !branch.is_empty()
        && branch_moved(
            tip_before.as_deref(),
            local_branch_tip(repo_root, branch).as_deref(),
        );
    let delete_branch = delete_branch && !moved;
    if moved {
        thegn_core::msg::warn(&format!(
            "branch {branch} kept: it received commits from the sandbox before the worktree was removed"
        ));
    }

    if let Err(error) = guard() {
        return (false, error);
    }

    let removed = if let Some(remove) = remove {
        match remove() {
            Ok(()) => true,
            Err(error) => return (false, error),
        }
    } else if keep_files {
        let marker = worktree.join(".git");
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                let reason = format!("could not detach kept worktree: {error}");
                // Keep this warning even when the status widget is hidden or
                // clips the path. The cause also leads the status message.
                thegn_core::msg::warn(&format!(
                    "{reason} at {} ({})",
                    worktree.display(),
                    marker.display()
                ));
                return (false, format!("{reason} at {}", worktree.display()));
            }
        }
        match thegn_core::worktree::prune_registrations(repo_root) {
            Ok(()) => true,
            Err(why) => {
                let reason =
                    format!("could not detach kept worktree: git worktree prune failed: {why}");
                thegn_core::msg::warn(&format!("{reason} at {}", worktree.display()));
                return (false, format!("{reason} at {}", worktree.display()));
            }
        }
    } else {
        match thegn_core::worktree::remove_detailed(
            repo_root,
            worktree,
            if delete_branch { branch } else { "" },
            delete_branch,
            discard_local_changes,
        ) {
            Ok(()) => {
                if let Err(error) = thegn_core::worktree::purge_worktree_files(&location) {
                    thegn_core::msg::warn(&format!(
                        "local worktree was removed, but remote cleanup did not complete: {error}"
                    ));
                }
                !worktree.exists()
            }
            Err(why) => {
                return (
                    false,
                    format!("could not remove worktree at {}: {why}", worktree.display()),
                );
            }
        }
    };
    if !removed {
        return (
            false,
            format!("could not remove worktree at {}", worktree.display()),
        );
    }
    if !is_remote {
        note_worktree_removed(worktree);
    }
    resolve_removed_worktree_attention(worktree, db);
    // Removal is finished; hooks after this no longer need the admission hold.
    drop(admission);

    let post = run_event_with_db(
        cfg,
        repo_root,
        worktree,
        branch,
        workspace,
        HookEvent::PostDestroy,
        mode,
        db,
    );
    if post.results.iter().any(|result| !result.succeeded()) {
        // Post-destroy is warn-only, so physical success remains success.
        return (
            true,
            if notes.is_empty() {
                post.message()
            } else {
                format!("{}; {}", post.message(), notes.join("; "))
            },
        );
    }
    (
        true,
        if notes.is_empty() {
            "removed".into()
        } else {
            format!("removed; {}", notes.join("; "))
        },
    )
}

/// Whether `teardown_runtime` should checkpoint on close. The destroy/recycle is
/// attempted exactly when `sync_succeeded && !placement_is_local`; after that a
/// checkpoint is pointless.
fn close_checkpoint_wanted(placement_is_local: bool, sync_succeeded: bool) -> bool {
    placement_is_local || !sync_succeeded
}

fn clear_gone_vercel_marker(provider: &str, proven_absent_name: Option<&str>) {
    if provider.trim() == "vercel"
        && let Some(name) = proven_absent_name
    {
        crate::vercel_pull_marker::clear(name);
    }
}

#[derive(Debug)]
enum ProviderSyncResult {
    Succeeded,
    Failed(String),
    InProgress(String),
}

impl ProviderSyncResult {
    fn from_result(result: Result<(), String>) -> Self {
        match result {
            Ok(()) => Self::Succeeded,
            Err(error)
                if error.contains("already in progress")
                    || error.contains("already running in another thegn process") =>
            {
                Self::InProgress(error)
            }
            Err(error) => Self::Failed(error),
        }
    }
}

fn accept_loss(mode: HookExecutionMode) -> bool {
    matches!(mode, HookExecutionMode::Force | HookExecutionMode::Skip)
}

/// Refuse local edits before ending the session or tearing down runtime state.
fn local_changes_refusal(
    worktree: &Path,
    location: &thegn_core::remote::GitLoc,
    mode: HookExecutionMode,
    keep_files: bool,
    discard_local_changes: bool,
    custom_remove: bool,
) -> Result<(), String> {
    if accept_loss(mode) || keep_files || discard_local_changes || custom_remove {
        return Ok(());
    }
    let thegn_core::remote::GitLoc::Local(_) = location else {
        return Ok(());
    };
    // Without a checkout marker, git status could discover an enclosing repo.
    if !worktree.join(".git").is_file() {
        return Ok(());
    }
    let status = crate::cmd::wt_prune::read_status(location).map_err(|error| {
        format!(
            "could not read the status of {} ({error:#}); nothing was closed",
            worktree.display()
        )
    })?;
    match thegn_core::wt_prune::status_dirty_path(&status, false) {
        None => Ok(()),
        Some(path) => Err(format!(
            "{} has uncommitted changes ({path}); commit or stash first. Nothing was closed",
            worktree.display()
        )),
    }
}

/// THE-2477: bring a bound sandbox's commits home before it is destroyed
/// or recycled; refuse (unless forced) when that fails or it is dirty.
fn sandbox_pull_guard(
    cfg: &Config,
    worktree: &str,
    accept_loss: bool,
    fail_closed_uncertain: bool,
) -> Result<(Vec<String>, Option<String>), String> {
    sandbox_pull_guard_with(
        crate::provider_git::bound_offline(cfg, worktree).map_err(|error| format!("{error:#}")),
        accept_loss,
        fail_closed_uncertain,
        || {
            crate::provider_git::pull_before_destroy(cfg, worktree)
                .map_err(|error| format!("{error:#}"))
        },
    )
}

fn sandbox_pull_guard_with(
    binding: Result<crate::provider_git::OfflineBinding, String>,
    accept_loss: bool,
    fail_closed_uncertain: bool,
    pull: impl FnOnce() -> Result<crate::provider_git::BeforeDestroy, String>,
) -> Result<(Vec<String>, Option<String>), String> {
    let (sandbox, identified) = match binding {
        Ok(crate::provider_git::OfflineBinding::Unbound) => return Ok((Vec::new(), None)),
        Ok(crate::provider_git::OfflineBinding::Bound { sandbox }) => (sandbox, true),
        Ok(crate::provider_git::OfflineBinding::BoundUnknown) => ("of this worktree".into(), false),
        Err(error) if !accept_loss || fail_closed_uncertain => {
            return Err(format!(
                "cannot tell whether the worktree has a provider sandbox ({error}); nothing was removed — retry, or use this command's explicit sandbox-loss override"
            ));
        }
        Err(error) => {
            let note = format!(
                "cannot tell whether the worktree has a provider sandbox ({error}); removing it anyway under the explicit sandbox-loss override"
            );
            thegn_core::msg::warn(&note);
            return Ok((vec![note], None));
        }
    };
    let pre = pull();
    let gone = matches!(&pre, Ok(crate::provider_git::BeforeDestroy::Gone)) && identified;
    if fail_closed_uncertain && let Ok(crate::provider_git::BeforeDestroy::Uncertain(reason)) = &pre
    {
        return Err(format!(
            "{reason}; nothing was destroyed because sandbox identity or presence is uncertain"
        ));
    }
    let notes =
        crate::provider_git::destroy_guard(pre.map_err(anyhow::Error::msg), &sandbox, accept_loss)?;
    let notes = notes
        .into_iter()
        .map(|note| {
            if note.warn {
                thegn_core::msg::warn(&note.text);
            } else {
                thegn_core::msg::info(&note.text);
            }
            note.text
        })
        .collect();
    Ok((notes, gone.then_some(sandbox)))
}

/// Split the pull guard's proven-absent sandbox name from the boolean the
/// teardown policy consumes, so the caller can clear provider markers.
/// The pull guard result the teardown policy consumes: notes, and whether the
/// sandbox is already consumed.
type PullGuardResult = Result<(Vec<String>, bool), String>;

fn split_gone_sandbox(
    guard: Result<(Vec<String>, Option<String>), String>,
) -> (PullGuardResult, Option<String>) {
    match guard {
        Ok((notes, gone)) => {
            let consumed = gone.is_some();
            (Ok((notes, consumed)), gone)
        }
        Err(error) => (Err(error), None),
    }
}

fn local_branch_tip(repo_root: &Path, branch: &str) -> Option<String> {
    thegn_core::remote::GitLoc::Local(repo_root.to_path_buf())
        .git_text(&[
            "rev-parse",
            "--verify",
            "-q",
            &format!("refs/heads/{branch}"),
        ])
        .ok()
        .filter(|tip| !tip.is_empty())
}

fn branch_moved(before: Option<&str>, after: Option<&str>) -> bool {
    before != after
}

/// Tear down every runtime resource that was attached to the worktree while
/// its DB row and selected environment are still available. The caller has
/// already resolved the worktree location. These operations are deliberately
/// off-loop because provider and projection teardown may do network, mount,
/// or container work.
fn teardown_runtime(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    loc: &thegn_core::remote::GitLoc,
    db: Option<&Db>,
    discard_sandbox: bool,
    discard_file_sync: bool,
) -> Result<Vec<String>, String> {
    #[cfg(test)]
    teardown_fixture::refuse_observed_path(worktree)?;
    let selected = teardown_selection(match db {
        Some(db) => {
            db.effective_env_checked(&worktree.to_string_lossy(), &repo_root.to_string_lossy())
        }
        None => Db::open().and_then(|db| {
            db.effective_env_checked(&worktree.to_string_lossy(), &repo_root.to_string_lossy())
        }),
    })?;
    let env = cfg.resolve_env(
        repo_root,
        loc,
        worktree,
        &thegn_core::sandbox_pin::EnvSelection {
            name: selected.clone(),
            profile: None,
        },
    );
    let path = worktree.to_string_lossy().into_owned();
    let mut guard_notes: Vec<String> = Vec::new();
    let mut failures = Vec::new();

    if let thegn_core::placement::Placement::Ssh(ssh) = &env.placement {
        let target = thegn_core::remote::SshTarget {
            host: ssh.host.clone(),
            port: ssh.port,
            forward_agent: ssh.forward_agent,
            ssh_config: ssh.ssh_config.clone(),
            jump_host: ssh.jump_host.clone(),
            identity: ssh.identity.clone(),
            extra_args: ssh.extra_args.clone(),
        };
        // Revoke while the DB row still retains the environment/host ownership
        // tuple. A failure blocks physical deletion rather than orphaning a live
        // return grant whose owner metadata is about to disappear.
        if let Err(error) = crate::remote_enqueue_auth::revoke_for_ssh(&target, &path) {
            failures.push(format!("SSH route credential: {error:#}"));
        }
        if let Err((remote_path, error)) =
            reap_ssh_sessions_for_teardown(&env.placement, loc, "ssh")
        {
            let note = format!("could not reap remote SSH sessions for {remote_path}: {error}");
            thegn_core::msg::warn(&note);
            guard_notes.push(note);
        }
    }
    #[cfg(test)]
    let provider_override = teardown_fixture::provider_teardown_override(&path);
    #[cfg(test)]
    let sync = provider_override
        .as_ref()
        .map(|(sync, _, _, _)| sync.clone())
        .unwrap_or_else(|| crate::agent::deprovision_sync(&path));
    #[cfg(not(test))]
    let sync = crate::agent::deprovision_sync(&path);
    let sync_result = ProviderSyncResult::from_result(sync);
    let is_provider = env.placement.is_provider();
    let (pull_guard, gone_sandbox) = if is_provider {
        #[cfg(test)]
        if let Some((_, pull_guard, _, _)) = provider_override.as_ref() {
            (pull_guard.clone(), None)
        } else {
            split_gone_sandbox(sandbox_pull_guard(
                cfg,
                &path,
                discard_sandbox,
                discard_file_sync,
            ))
        }
        #[cfg(not(test))]
        split_gone_sandbox(sandbox_pull_guard(
            cfg,
            &path,
            discard_sandbox,
            discard_file_sync,
        ))
    } else {
        (Ok((Vec::new(), false)), None)
    };
    // Taken when the checks admit the destroy: a tunnel left running, or armed
    // meanwhile, could wake the sandbox or follow it back into the spare pool.
    let mut tunnel_hold = None;
    let teardown = provider_teardown_after_pulls(
        sync_result,
        pull_guard,
        ProviderTeardownContext {
            loc_is_provider: matches!(loc, thegn_core::remote::GitLoc::Provider { .. }),
            placement: &env.placement,
            env_name: &env.name,
            worktree: &path,
            discard_file_sync,
        },
        &mut || {
            tunnel_hold = crate::revtunnel::hold_stopped(&path);
            #[cfg(test)]
            if let Some((_, _, destroy, calls)) = provider_override.as_ref() {
                calls.set(calls.get() + 1);
                teardown_fixture::run_destroy_hook();
                return destroy.clone();
            }
            crate::agent_teardown::destroy_provider_sandbox_with(cfg, &path, &env.name)
        },
    )?;
    // No destroy ran (a local env, or a sandbox already gone): stop them here.
    if tunnel_hold.is_none() {
        tunnel_hold = crate::revtunnel::hold_stopped(&path);
    }
    guard_notes.extend(teardown.notes);
    if let Some(sandbox) = &gone_sandbox {
        let provider = cfg
            .env
            .get(&env.name)
            .map_or("", |selected_env| selected_env.provider.provider.as_str());
        clear_gone_vercel_marker(provider, Some(sandbox));
    }
    crate::agent::deregister_vpn(&path);
    crate::agent::deproject(&path);
    // THE-2055: after a successful provider destroy/recycle the sandbox is gone
    // or reset to its pool base, so a close checkpoint would only 404.
    if close_checkpoint_wanted(env.placement.is_local(), teardown.sync_succeeded)
        && !teardown.sandbox_consumed
    {
        crate::agent::checkpoint_on_close(&path);
    }
    crate::bridge_sup::disconnect_path(&path);
    crate::close_teardown::sandbox_teardown(cfg, &env, loc, &path);
    crate::placement_flow::release(&path);
    drop(tunnel_hold);

    if failures.is_empty() {
        Ok(guard_notes)
    } else {
        Err(failures.join("; "))
    }
}

/// Stop dtach/mosh masters whose command tree belongs to this remote worktree.
/// This is intentionally bounded: a dead host must not hold up local removal.
fn reap_ssh_sessions_for_teardown(
    placement: &thegn_core::placement::Placement,
    loc: &thegn_core::remote::GitLoc,
    program: &str,
) -> Result<(), (String, String)> {
    if !matches!(placement, thegn_core::placement::Placement::Ssh(_)) {
        return Ok(());
    }
    let thegn_core::remote::GitLoc::Remote {
        ssh: remote_ssh,
        path: remote_path,
        ..
    } = loc
    else {
        return Ok(());
    };
    reap_ssh_worktree_sessions_with_program(remote_ssh, remote_path, program)
        .map_err(|error| (remote_path.clone(), error))
}

#[expect(
    clippy::disallowed_methods,
    reason = "bounded 3 s ssh call on the removal path; wait() only reaps a child already killed"
)]
pub(crate) fn reap_ssh_worktree_sessions_with_program(
    target: &thegn_core::remote::SshTarget,
    remote_path: &str,
    program: &str,
) -> Result<(), String> {
    let mut command =
        crate::remote_session_reaper::ssh_command_with_program(target, remote_path, program);
    let mut child = command
        .spawn()
        .map_err(|error| format!("could not start ssh: {error}"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("ssh exited with {status}")),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Ok(None) => {
                child
                    .kill()
                    .map_err(|error| format!("ssh timed out and could not be stopped: {error}"))?;
                child
                    .wait()
                    .map_err(|error| format!("ssh timed out and could not be reaped: {error}"))?;
                return Err("ssh timed out after 3 seconds".into());
            }
            Err(error) => return Err(format!("could not check ssh status: {error}")),
        }
    }
}

#[cfg(all(test, unix))]
mod remote_session_reaper_tests {
    use super::reap_ssh_sessions_for_teardown;
    use std::os::unix::fs::PermissionsExt;
    use thegn_core::remote::SshTarget;

    fn decoded_scripts(arguments: &str) -> Vec<String> {
        use base64::Engine as _;

        const PREFIX: &str = "/bin/sh -c 'if decoded=$(printf %s ";
        arguments
            .lines()
            .filter_map(|line| {
                let payload = line
                    .strip_prefix(PREFIX)?
                    .split_once(" | base64 -d 2>/dev/null)")?
                    .0;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(payload)
                    .expect("decode wrapped SSH command");
                Some(String::from_utf8(bytes).expect("SSH script is UTF-8"))
            })
            .collect()
    }

    #[test]
    fn reap_on_wt_rm_kills_dtach_and_removes_socket() {
        let scratch = tempfile::tempdir().unwrap();
        let log = scratch.path().join("ssh.log");
        let fake_ssh = scratch.path().join("ssh");
        std::fs::write(
            &fake_ssh,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n",
                thegn_core::util::sh_quote(&log.to_string_lossy())
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&fake_ssh).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&fake_ssh, permissions).unwrap();

        let target = SshTarget::plain("test-host.invalid".into(), 22, false);
        let loc = thegn_core::remote::GitLoc::Remote {
            ssh: target,
            path: "/srv/work/feature".into(),
        };
        let placement =
            thegn_core::placement::Placement::Ssh(thegn_core::placement::SshPlacement::plain(
                "test-host.invalid".into(),
                22,
                false,
                thegn_core::placement::TransportKind::Ssh,
            ));
        reap_ssh_sessions_for_teardown(&placement, &loc, fake_ssh.to_str().unwrap()).unwrap();

        let arguments = std::fs::read_to_string(log).unwrap();
        assert!(arguments.contains("test-host.invalid\n"), "{arguments}");
        let scripts = decoded_scripts(&arguments);
        assert_eq!(scripts.len(), 1, "{arguments}");
        let script = &scripts[0];
        assert!(script.contains("/srv/work/feature"), "{script}");
        assert_eq!(script.matches(" awk ").count(), 1, "{script}");
        assert!(script.contains("THEGN_REAP_WORKTREE=/srv/work/feature awk "));
        assert!(script.contains("kill -TERM \"$pid\""), "{script}");
        assert!(script.contains(".cache/thegn/dtach/*) rel="), "{script}");
        assert!(script.contains("*/*|.|.."), "{script}");
    }

    #[test]
    fn reap_on_env_teardown_covers_all_worktrees() {
        let scratch = tempfile::tempdir().unwrap();
        let log = scratch.path().join("ssh.log");
        let fake_ssh = scratch.path().join("ssh");
        std::fs::write(
            &fake_ssh,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> {}\n",
                thegn_core::util::sh_quote(&log.to_string_lossy())
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&fake_ssh).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&fake_ssh, permissions).unwrap();

        for path in ["/srv/work/alpha", "/srv/work/beta"] {
            let target = SshTarget::plain("test-host.invalid".into(), 22, false);
            super::reap_ssh_worktree_sessions_with_program(
                &target,
                path,
                fake_ssh.to_str().unwrap(),
            )
            .unwrap();
        }

        let arguments = std::fs::read_to_string(log).unwrap();
        let scripts = decoded_scripts(&arguments);
        assert_eq!(scripts.len(), 2, "{arguments}");
        for (script, path) in scripts.iter().zip(["/srv/work/alpha", "/srv/work/beta"]) {
            assert!(script.contains(path), "{script}");
            assert!(script.contains(&format!("THEGN_REAP_WORKTREE={path} awk ")));
            assert_eq!(script.matches("rm -f --").count(), 2, "{script}");
        }
    }

    #[test]
    fn reap_ignores_other_worktrees_sockets() {
        let command = crate::remote_session_reaper::ssh_command_with_program(
            &SshTarget::plain("test-host.invalid".into(), 22, false),
            "/srv/work/feature",
            "ssh",
        );
        assert_eq!(command.get_program(), "ssh");
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .map(|arg| arg.into_owned())
            .collect::<Vec<_>>();
        assert!(args.starts_with(&["-o".into(), "BatchMode=yes".into()]));
        assert_eq!(args[args.len() - 2], "test-host.invalid");
        assert!(
            args.last()
                .unwrap()
                .starts_with("/bin/sh -c 'if decoded=$(printf %s ")
        );
        let scripts = decoded_scripts(&args.join("\n"));
        assert_eq!(scripts.len(), 1, "{args:?}");
        let script = &scripts[0];
        assert!(script.contains("worktree_command"), "{script}");
        assert!(script.contains("length(worktree)"), "{script}");
        assert!(script.contains("suffix == \"/\""), "{script}");
        assert!(script.contains(".cache/thegn/dtach/*"), "{script}");
        assert!(script.contains("*/*|.|.."), "{script}");
    }
}

/// Refuse a teardown whose stored location is a provider sandbox while the
/// env it now resolves to is not a provider env: the destroy would resolve no
/// sandbox, and deleting the row would orphan a sandbox that may still bill.
fn orphan_refusal(
    loc_is_provider: bool,
    env_is_provider: bool,
    worktree: &str,
    env: &str,
) -> Option<String> {
    (loc_is_provider && !env_is_provider).then(|| {
        format!(
            "worktree {worktree} was placed on a provider sandbox, but env {env} is not a \
             provider env now; deleting would orphan the sandbox. Restore the env, or run \
             `thegn env set --worktree {worktree} <env>` first."
        )
    })
}

/// The provider-sandbox step of `teardown_runtime`. An orphaning teardown is
/// refused without calling `destroy`; otherwise a remote env whose sync
/// succeeded destroys (or recycles) its sandbox, and only an `Err` is a
/// failure. Returns the failure to record, if any.
#[cfg(test)]
fn provider_destroy_step(
    loc_is_provider: bool,
    placement: &thegn_core::placement::Placement,
    env_name: &str,
    worktree: &str,
    sync_succeeded: bool,
    destroy: &mut dyn FnMut() -> Result<crate::agent_teardown::Teardown, String>,
) -> Option<String> {
    if let Some(refusal) =
        orphan_refusal(loc_is_provider, placement.is_provider(), worktree, env_name)
    {
        return Some(refusal);
    }
    if !sync_succeeded || placement.is_local() {
        return None;
    }
    match destroy() {
        Ok(_) => None,
        Err(error) => Some(format!("provider sandbox {env_name}: {error}")),
    }
}

struct ProviderTeardownContext<'a> {
    loc_is_provider: bool,
    placement: &'a thegn_core::placement::Placement,
    env_name: &'a str,
    worktree: &'a str,
    discard_file_sync: bool,
}

#[derive(Debug)]
struct ProviderTeardownOutcome {
    notes: Vec<String>,
    sync_succeeded: bool,
    sandbox_consumed: bool,
}

/// Apply the provider pull-back and destruction policy after both pull paths
/// have been attempted. Explicit discard may accept a failed provider file
/// sync, but only after the sandbox identity/Git pull guard has completed; a
/// confirmed-absent sandbox is never sent to the destroy operation.
fn provider_teardown_after_pulls(
    sync: ProviderSyncResult,
    pull_guard: Result<(Vec<String>, bool), String>,
    context: ProviderTeardownContext<'_>,
    destroy: &mut dyn FnMut() -> Result<crate::agent_teardown::Teardown, String>,
) -> Result<ProviderTeardownOutcome, String> {
    let (mut notes, sandbox_gone) = pull_guard?;

    // Check ownership before reporting or authorizing any pull loss. The
    // location/env mismatch is still an orphaning refusal, even for a missing
    // sandbox, and must keep the worktree row available for recovery.
    if let Some(refusal) = orphan_refusal(
        context.loc_is_provider,
        context.placement.is_provider(),
        context.worktree,
        context.env_name,
    ) {
        return Err(refusal);
    }
    if sandbox_gone {
        return Ok(ProviderTeardownOutcome {
            notes,
            sync_succeeded: false,
            sandbox_consumed: true,
        });
    }

    let sync_succeeded = match sync {
        ProviderSyncResult::Succeeded => true,
        ProviderSyncResult::Failed(error)
            if context.discard_file_sync && context.placement.is_provider() =>
        {
            let note = format!(
                "provider sync {}: {error}; unpulled sandbox files may be lost",
                context.env_name
            );
            thegn_core::msg::warn(&note);
            notes.push(note);
            true
        }
        ProviderSyncResult::Failed(error) => {
            return Err(format!("provider sync {}: {error}", context.env_name));
        }
        ProviderSyncResult::InProgress(error) => {
            return Err(format!(
                "provider sync {} is still in progress: {error}; removal is blocked",
                context.env_name
            ));
        }
    };

    if let Some(refusal) = orphan_refusal(
        context.loc_is_provider,
        context.placement.is_provider(),
        context.worktree,
        context.env_name,
    ) {
        return Err(refusal);
    }
    if !sync_succeeded || context.placement.is_local() {
        return Ok(ProviderTeardownOutcome {
            notes,
            sync_succeeded,
            sandbox_consumed: false,
        });
    }
    match destroy() {
        Ok(
            crate::agent_teardown::Teardown::Destroyed { .. }
            | crate::agent_teardown::Teardown::Recycled { .. },
        ) => Ok(ProviderTeardownOutcome {
            notes,
            sync_succeeded,
            sandbox_consumed: true,
        }),
        Ok(crate::agent_teardown::Teardown::NoSandbox) => Ok(ProviderTeardownOutcome {
            notes,
            sync_succeeded,
            sandbox_consumed: false,
        }),
        Err(error) => Err(format!("provider sandbox {}: {error}", context.env_name)),
    }
}

/// The env selection explicit teardown acts on. A failed read refuses the
/// teardown: resolving the default env would destroy the wrong sandbox.
fn teardown_selection(read: anyhow::Result<Option<String>>) -> Result<Option<String>, String> {
    match read {
        Ok(selected) => Ok(selected),
        Err(error) => Err(format!(
            "the environment selection could not be read ({error:#}); runtime teardown refused so another environment's sandbox is never torn down — retry when the state database is readable"
        )),
    }
}

/// Resolve the worktree location once before teardown or removal. A failed
/// read (or a state DB that cannot be re-opened when the caller has no handle)
/// and a recorded location that is not recognised refuse the delete: guessing
/// "local" could tombstone a remote path, tear down the wrong host's runtime,
/// and skip the remote purge, leaking the remote checkout once the row is
/// forgotten.
fn destroy_location(
    db: Option<&Db>,
    worktree: &Path,
) -> Result<thegn_core::remote::GitLoc, String> {
    let path = worktree.to_string_lossy();
    let read = match db {
        Some(db) => db.location_for(&path),
        None => Db::open().and_then(|db| db.location_for(&path)),
    };
    match read {
        Err(error) => Err(format!(
            "cannot read where {} lives ({error:#}); nothing was removed — retry once the state database is readable",
            worktree.display()
        )),
        Ok(location) => {
            let loc = thegn_core::remote::GitLoc::from_db(&path, location.as_deref());
            if location.as_deref().is_some_and(|recorded| {
                let recorded = recorded.trim();
                !recorded.is_empty() && recorded != "local"
            }) && !loc.is_remote()
            {
                Err(format!(
                    "unrecognised worktree location recorded for {}; nothing was removed",
                    worktree.display()
                ))
            } else {
                Ok(loc)
            }
        }
    }
}

fn context(
    event: HookEvent,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
) -> HookContext {
    HookContext {
        event,
        repo_root: repo_root.to_string_lossy().into_owned(),
        worktree: worktree.to_string_lossy().into_owned(),
        branch: branch.to_string(),
        workspace: workspace.to_string(),
    }
}

fn cwd(event: HookEvent, repo_root: &Path, worktree: &Path) -> PathBuf {
    match event {
        HookEvent::PreCreate | HookEvent::PostDestroy => repo_root.to_path_buf(),
        HookEvent::PostCreate
        | HookEvent::PreDestroy
        | HookEvent::SessionStart
        | HookEvent::SessionEnd => worktree.to_path_buf(),
    }
}

/// The standard user-facing blocking policy for an event. Kept here so all
/// physical removal paths can use the same explicit force/unattended switch.
pub const fn mode_for_user(force: bool, unattended: bool) -> HookExecutionMode {
    if unattended {
        HookExecutionMode::Unattended
    } else if force {
        HookExecutionMode::Force
    } else {
        HookExecutionMode::User
    }
}

/// Force-clean a speculative wizard worktree. Rollback must not leak a
/// checkout because a hook failed while the user was cancelling or renaming.
pub fn rollback_remove(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
) -> Result<(), String> {
    rollback_remove_with_branch_created(
        cfg,
        repo_root,
        worktree,
        branch,
        true,
        HookExecutionMode::Force,
    )
}

/// Roll back a failed `git worktree add` without deleting a branch that was
/// already present before that add attempt. `branch_created` comes from the
/// core add operation while its git mutation lock was held. `mode` is `Force`,
/// or `Skip` when the create ran no hooks either.
pub fn rollback_remove_with_branch_created(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    branch_created: bool,
    mode: HookExecutionMode,
) -> Result<(), String> {
    let workspace = thegn_core::repo::repo_slug(repo_root);
    let db = Db::open().ok();
    let (success, message) = if worktree.exists() {
        destroy_one(
            cfg,
            repo_root,
            worktree,
            branch,
            &workspace,
            false,
            branch_created,
            mode,
            db.as_ref(),
        )
    } else {
        // `git worktree add -b` can create the branch before failing to create
        // the checkout. There is no directory for `destroy_one` to remove in
        // that case, but the speculative branch and worktree metadata still
        // need the same force-cleanup treatment.
        let mut failures = Vec::new();
        if let Err(why) = thegn_core::worktree::prune_registrations(repo_root) {
            failures.push(format!("could not prune failed worktree metadata: {why}"));
        }
        if branch_created && !branch.is_empty() {
            match thegn_core::worktree::branch_exists_checked(repo_root, branch) {
                Ok(true) => {
                    if let Err(why) = thegn_core::worktree::delete_branch(repo_root, branch) {
                        failures.push(format!(
                            "could not delete speculative branch {branch}: {why}"
                        ));
                    }
                }
                Ok(false) => {}
                Err(why) => failures.push(format!(
                    "could not verify speculative branch {branch}: {why}"
                )),
            }
        }
        let post = run_event_with_db(
            cfg,
            repo_root,
            worktree,
            branch,
            &workspace,
            HookEvent::PostDestroy,
            mode,
            db.as_ref(),
        );
        if post.results.iter().any(|result| !result.succeeded()) {
            failures.push(post.message());
        }
        if failures.is_empty() {
            (true, "removed".to_string())
        } else {
            (false, failures.join("; "))
        }
    };
    if success {
        if message != "removed" {
            thegn_core::msg::warn(&format!("wizard rollback: {message}"));
        }
        Ok(())
    } else {
        Err(message)
    }
}

/// Preserve a create failure while reporting any failure from the shared
/// force-cleanup transaction. This keeps the primary diagnostic actionable
/// without allowing a partial `git worktree add` to leak state.
pub fn create_failure_with_rollback(
    primary: impl Into<String>,
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
) -> String {
    let primary = primary.into();
    match rollback_remove(cfg, repo_root, worktree, branch) {
        Ok(()) => primary,
        Err(cleanup) => format!("{primary}; rollback failed: {cleanup}"),
    }
}

/// [`create_failure_with_add_state`] for a structured add failure. A refused
/// pre-existing destination is someone else's path (another worktree, user
/// data, a racing create), so NO rollback runs against it (THE-516).
pub fn create_failure_after_add(
    primary: impl Into<String>,
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    add: &thegn_core::worktree::AddError,
) -> String {
    create_failure_after_add_in_mode(
        primary,
        cfg,
        repo_root,
        worktree,
        branch,
        add,
        HookExecutionMode::Force,
    )
}

/// [`create_failure_after_add`] with the hook mode of the rollback.
pub fn create_failure_after_add_in_mode(
    primary: impl Into<String>,
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    add: &thegn_core::worktree::AddError,
    mode: HookExecutionMode,
) -> String {
    let primary = primary.into();
    if add.destination_preexisted {
        return format!("{primary}; the existing destination was left untouched");
    }
    if add.lock_unavailable || add.rename_journal_pending || add.branch_probe_failed {
        // Nothing was mutated, or the branch's prior existence is unknown:
        // rollback could destroy another checkout or a pre-existing branch.
        return format!("{primary}; nothing was created, so nothing was rolled back");
    }
    create_failure_with_add_state(
        primary,
        cfg,
        repo_root,
        worktree,
        branch,
        add.branch_created,
        mode,
    )
}

pub fn create_failure_with_add_state(
    primary: impl Into<String>,
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    branch_created: bool,
    mode: HookExecutionMode,
) -> String {
    let primary = primary.into();
    let rolled_back = rollback_remove_with_branch_created(
        cfg,
        repo_root,
        worktree,
        branch,
        branch_created,
        mode,
    );
    match rolled_back {
        Ok(()) => primary,
        Err(cleanup) => format!("{primary}; rollback failed: {cleanup}"),
    }
}

type SessionKey = (String, String);

#[derive(Default)]
struct SessionRuntime {
    latches: HashSet<SessionKey>,
    pending_ends: HashSet<SessionKey>,
    ending: HashMap<SessionKey, Vec<Arc<SessionEndInFlight>>>,
}

#[derive(Default)]
struct SessionEndInFlight {
    done: Mutex<bool>,
    completed: Condvar,
}

impl SessionEndInFlight {
    fn finish(&self) {
        *self.done.lock().expect("session end mutex poisoned") = true;
        self.completed.notify_all();
    }

    fn wait(&self) {
        let mut done = self.done.lock().expect("session end mutex poisoned");
        while !*done {
            done = self
                .completed
                .wait(done)
                .expect("session end mutex poisoned");
        }
    }
}

struct SessionEndGuard {
    key: SessionKey,
    in_flight: Arc<SessionEndInFlight>,
    started: Arc<AtomicBool>,
}

impl Drop for SessionEndGuard {
    fn drop(&mut self) {
        let mut runtime = session_runtime()
            .lock()
            .expect("session runtime mutex poisoned");
        if !self.started.load(Ordering::Acquire) {
            runtime.pending_ends.insert(self.key.clone());
        }
        if let Some(events) = runtime.ending.get_mut(&self.key) {
            events.retain(|event| !Arc::ptr_eq(event, &self.in_flight));
            if events.is_empty() {
                runtime.ending.remove(&self.key);
            }
        }
        // Publish deferred work before waking a destroy waiter. The waiter can
        // now observe the pending end as soon as it reacquires session_runtime.
        drop(runtime);
        self.in_flight.finish();
    }
}

static SESSION_RUNTIME: OnceLock<Mutex<SessionRuntime>> = OnceLock::new();
static DESTROY_CLAIMS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
static PHYSICAL_DESTROY_CLAIMS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

struct PhysicalDestroyClaim(PathBuf);

impl Drop for PhysicalDestroyClaim {
    fn drop(&mut self) {
        // Identity is captured before deletion; never canonicalize a deleted
        // or replaced alias during release.
        PHYSICAL_DESTROY_CLAIMS
            .get()
            .expect("physical claims initialized")
            .lock()
            .expect("physical claim mutex poisoned")
            .remove(&self.0);
    }
}

fn try_physical_destroy_path(path: &Path) -> Option<PhysicalDestroyClaim> {
    let key = destroy_key(path);
    PHYSICAL_DESTROY_CLAIMS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .expect("physical claim mutex poisoned")
        .insert(key.clone())
        .then(|| PhysicalDestroyClaim(key))
}

fn physical_destroy_claims_exist() -> bool {
    PHYSICAL_DESTROY_CLAIMS.get().is_some_and(|claims| {
        !claims
            .lock()
            .expect("physical claim mutex poisoned")
            .is_empty()
    })
}

fn physical_destroy_in_progress(key: &Path) -> bool {
    PHYSICAL_DESTROY_CLAIMS.get().is_some_and(|claims| {
        claims
            .lock()
            .expect("physical claim mutex poisoned")
            .contains(key)
    })
}

/// A removed worktree has nobody left to answer its `agent_attention` rows:
/// mark them read on the removal itself (THE-2732). Worker/CLI thread only.
fn resolve_removed_worktree_attention(worktree: &Path, db: Option<&Db>) {
    let path = worktree.to_string_lossy();
    let kind = thegn_core::notification::NotificationKind::AgentAttention.as_str();
    let resolved = match db {
        Some(db) => db.mark_kind_read_for_worktree(kind, &path),
        None => Db::open().and_then(|db| db.mark_kind_read_for_worktree(kind, &path)),
    };
    if let Err(error) = resolved {
        tracing::debug!(target: "thegn::db", %error, "could not resolve a removed worktree's attention rows");
    }
}

/// Bound on remembered removals; the oldest entry is dropped first.
const REMOVED_WORKTREES_CAP: usize = 1024;

#[derive(Clone)]
struct RemovedWorktree {
    path: String,
    generation: u64,
}

static REMOVED_WORKTREES: OnceLock<Mutex<std::collections::VecDeque<RemovedWorktree>>> =
    OnceLock::new();
static REMOVED_WORKTREE_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Remember a LOCAL worktree path that this process physically removed, so a
/// layout snapshot captured before the removal cannot recreate its tab rows
/// after the cleanup deleted them (THE-689 race 2). Per-process only: a removal
/// made by another process (e.g. the CLI landing) is not covered.
fn note_worktree_removed(worktree: &Path) {
    crate::agent::forget_provider_sync(&worktree.to_string_lossy());
    // Resolve the canonical alias BEFORE taking the mutex (filesystem work).
    let raw = worktree.to_string_lossy().into_owned();
    let canonical = destroy_key(worktree).to_string_lossy().into_owned();
    let generation = REMOVED_WORKTREE_GENERATION.fetch_add(1, Ordering::Relaxed);
    let mut set = REMOVED_WORKTREES
        .get_or_init(|| Mutex::new(std::collections::VecDeque::new()))
        .lock()
        .expect("removed worktree mutex poisoned");
    let paths = if raw == canonical {
        vec![raw]
    } else {
        vec![raw, canonical]
    };
    set.retain(|entry| !paths.contains(&entry.path));
    for path in paths {
        if set.len() >= REMOVED_WORKTREES_CAP {
            set.pop_front();
        }
        set.push_back(RemovedWorktree { path, generation });
    }
}

/// A worktree exists at `worktree` again (created, registered, or a session
/// started in it): it is no longer a removal tombstone.
pub(crate) fn forget_removed_worktree(worktree: &Path) {
    let Some(set) = REMOVED_WORKTREES.get() else {
        return;
    };
    let mut set = set.lock().expect("removed worktree mutex poisoned");
    if set.is_empty() {
        return;
    }
    let raw = worktree.to_string_lossy();
    set.retain(|entry| entry.path != raw);
    drop(set);
    // Canonical alias: only resolved when something is actually remembered.
    let canonical = destroy_key(worktree).to_string_lossy().into_owned();
    if let Some(set) = REMOVED_WORKTREES.get() {
        set.lock()
            .expect("removed worktree mutex poisoned")
            .retain(|entry| entry.path != canonical);
    }
}

/// Drop snapshot groups (and their tabs) for worktrees this process removed and
/// whose directory is still absent. A re-created directory is not filtered (and
/// its entry is pruned), and a path never removed here (a transiently missing
/// registry row, a remote worktree) is never touched.
pub(crate) struct RemovedWorktreeFilter {
    candidates: HashMap<String, u64>,
    recreated: HashSet<String>,
}

impl RemovedWorktreeFilter {
    pub(crate) fn prepare(
        groups: &[thegn_core::models::TabGroupRow],
        path_exists: impl Fn(&str) -> bool,
    ) -> Self {
        let Some(set) = REMOVED_WORKTREES.get() else {
            return Self {
                candidates: HashMap::new(),
                recreated: HashSet::new(),
            };
        };
        let candidates: HashMap<String, u64> = {
            let set = set.lock().expect("removed worktree mutex poisoned");
            groups
                .iter()
                .filter(|group| !group.worktree.is_empty())
                .filter_map(|group| {
                    set.iter()
                        .find(|entry| entry.path == group.worktree)
                        .map(|entry| (group.worktree.clone(), entry.generation))
                })
                .collect()
        };
        let recreated = candidates
            .keys()
            .filter(|path| path_exists(path))
            .cloned()
            .collect();
        Self {
            candidates,
            recreated,
        }
    }

    pub(crate) fn apply(
        self,
        groups: &[thegn_core::models::TabGroupRow],
        tabs: &[thegn_core::models::GroupTabRow],
    ) -> (
        Vec<thegn_core::models::TabGroupRow>,
        Vec<thegn_core::models::GroupTabRow>,
    ) {
        let Some(set) = REMOVED_WORKTREES.get() else {
            return (groups.to_vec(), tabs.to_vec());
        };
        let mut set = set.lock().expect("removed worktree mutex poisoned");
        // Clear only the exact tombstone observed by the probe. A newer removal
        // for the same lexical path must continue to suppress stale layouts.
        set.retain(|entry| {
            !(self.recreated.contains(&entry.path)
                && self.candidates.get(&entry.path) == Some(&entry.generation))
        });
        let dead: HashSet<String> = groups
            .iter()
            .filter(|group| {
                set.iter().any(|entry| entry.path == group.worktree)
                    && (!self.recreated.contains(&group.worktree)
                        || self
                            .candidates
                            .get(&group.worktree)
                            .is_some_and(|generation| {
                                set.iter().any(|entry| {
                                    entry.path == group.worktree && entry.generation != *generation
                                })
                            }))
            })
            .map(|group| group.name.clone())
            .collect();
        (
            groups
                .iter()
                .filter(|group| !dead.contains(&group.name))
                .cloned()
                .collect(),
            tabs.iter()
                .filter(|tab| !dead.contains(&tab.group_name))
                .cloned()
                .collect(),
        )
    }
}

/// Process-local ownership for a synchronous destroy transaction. Async UI
/// workers keep their manual claim until the compositor consumes completion;
/// synchronous callers use this guard so every return path releases ownership.
pub(crate) struct ScopedDestroyClaim(PathBuf);

impl Drop for ScopedDestroyClaim {
    fn drop(&mut self) {
        release_destroy_path(&self.0);
    }
}

fn session_runtime() -> &'static Mutex<SessionRuntime> {
    SESSION_RUNTIME.get_or_init(|| Mutex::new(SessionRuntime::default()))
}

fn destroy_claims() -> &'static Mutex<HashSet<PathBuf>> {
    DESTROY_CLAIMS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Atomically claim one physical worktree path for teardown. The same claim is
/// shared by sidebar and workspace deletion so overlapping requests cannot run
/// destroy hooks or git removal twice.
pub(crate) fn try_claim_destroy_path(path: &Path) -> bool {
    destroy_claims()
        .lock()
        .expect("destroy claim mutex poisoned")
        .insert(path.to_path_buf())
}

/// Claim a physical path for the duration of a synchronous destroy operation.
pub(crate) fn try_scoped_destroy_path(path: &Path) -> Option<ScopedDestroyClaim> {
    try_claim_destroy_path(path).then(|| ScopedDestroyClaim(path.to_path_buf()))
}

fn destroy_key(path: &Path) -> PathBuf {
    if let Ok(path) = path.canonicalize() {
        return path;
    }
    // Removal may already have deleted the final component. Resolve its parent
    // so a claim made via a symlink alias can still be released afterwards.
    match (
        path.parent().and_then(|p| p.canonicalize().ok()),
        path.file_name(),
    ) {
        (Some(parent), Some(name)) => parent.join(name),
        _ => path.to_path_buf(),
    }
}

/// True when this process is physically destroying `cwd`'s worktree or a
/// parent of it. Filesystem work happens only when a destroy claim exists.
pub(crate) fn destroy_in_progress_for(cwd: &Path) -> bool {
    if !physical_destroy_claims_exist() {
        return false;
    }
    let key = destroy_key(cwd);
    key.ancestors().any(physical_destroy_in_progress)
}

fn release_destroy_path(path: &Path) {
    destroy_claims()
        .lock()
        .expect("destroy claim mutex poisoned")
        .remove(path);
}

/// Schedule `session_start` once for the current host session and worktree.
/// The latch is process-local and intentionally not persisted in SQLite.
///
/// THE-689 scope: this admission closes the destroy race for shell panes only
/// (other pane kinds do not go through here), and both it and the removal
/// tombstone are per-process; a cross-process removal is not covered.
pub fn session_start_once(
    cfg: &Config,
    worktree: &Path,
    waker: Option<termwiz::terminal::TerminalWaker>,
) -> std::io::Result<bool> {
    if worktree.as_os_str().is_empty() {
        return Ok(false);
    }
    let key = session_key(worktree);
    // Admission (THE-689, shell panes only; per-process). Destroy takes its
    // physical claim first and its guards read the latch afterwards, so under
    // this one lock either start sees the claim or the destroy guard sees the
    // latch. The common case (no destroy in flight) never touches the
    // filesystem: only when a claim exists do we release the lock, resolve the
    // canonical claim key, and retry.
    let mut claim_key: Option<PathBuf> = None;
    loop {
        let mut runtime = session_runtime()
            .lock()
            .expect("session runtime mutex poisoned");
        if physical_destroy_claims_exist() {
            let Some(resolved) = claim_key.as_ref() else {
                drop(runtime);
                claim_key = Some(destroy_key(worktree));
                continue;
            };
            if physical_destroy_in_progress(resolved) {
                return Err(std::io::Error::other(
                    "worktree is being cleaned up; session not started",
                ));
            }
        }
        if !runtime.latches.insert(key.clone()) {
            return Ok(false);
        }
        break;
    }
    // A live session means a live worktree: never a removal tombstone.
    forget_removed_worktree(worktree);
    let spawned = spawn_session_event(
        cfg.clone(),
        worktree.to_path_buf(),
        HookEvent::SessionStart,
        waker,
        None,
    );
    finish_session_start_spawn(&key, spawned)
}

fn finish_session_start_spawn(
    key: &SessionKey,
    spawned: std::io::Result<()>,
) -> std::io::Result<bool> {
    match spawned {
        Ok(()) => Ok(true),
        Err(error) => {
            session_runtime()
                .lock()
                .expect("session runtime mutex poisoned")
                .latches
                .remove(key);
            Err(error)
        }
    }
}

/// Release a claimed `session_start` when the pane it was preparing could not
/// be spawned. The next retry must be allowed to run the hook again.
pub fn release_session_start(worktree: &Path) {
    let key = session_key(worktree);
    session_runtime()
        .lock()
        .expect("session runtime mutex poisoned")
        .latches
        .remove(&key);
}

/// Schedule `session_end` once for the current host session and worktree.
pub fn session_end_once(
    cfg: &Config,
    worktree: &Path,
    waker: Option<termwiz::terminal::TerminalWaker>,
) -> std::io::Result<bool> {
    session_end_once_with(worktree, |guard| {
        spawn_session_event(
            cfg.clone(),
            worktree.to_path_buf(),
            HookEvent::SessionEnd,
            waker,
            Some(guard),
        )
    })
}

fn session_end_once_with(
    worktree: &Path,
    schedule: impl FnOnce(SessionEndGuard) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    let key = session_key(worktree);
    let Some(guard) = claim_session_end(&key) else {
        return Ok(false);
    };
    schedule(guard)?;
    Ok(true)
}

fn session_key(worktree: &Path) -> SessionKey {
    (
        worktree.to_string_lossy().into_owned(),
        std::process::id().to_string(),
    )
}

fn claim_session_end(key: &SessionKey) -> Option<SessionEndGuard> {
    let mut runtime = session_runtime()
        .lock()
        .expect("session runtime mutex poisoned");
    if !runtime.latches.remove(key) {
        return None;
    }
    let in_flight = Arc::new(SessionEndInFlight::default());
    runtime
        .ending
        .entry(key.clone())
        .or_default()
        .push(Arc::clone(&in_flight));
    Some(SessionEndGuard {
        key: key.clone(),
        in_flight,
        started: Arc::new(AtomicBool::new(false)),
    })
}

fn claim_session_end_for_destroy(runtime: &mut SessionRuntime, key: &SessionKey) -> bool {
    let was_latched = runtime.latches.remove(key);
    let was_pending = runtime.pending_ends.remove(key);
    was_latched || was_pending
}

/// Automatic collection must not take over an active/in-flight session hook.
pub(crate) fn automatic_cleanup_session_absent(worktree: &Path) -> Result<(), String> {
    let key = session_key(worktree);
    let pid = key.1.clone();
    let candidates: Vec<String> = {
        let runtime = session_runtime()
            .lock()
            .map_err(|_| "session registry unavailable")?;
        if runtime.latches.contains(&key) || runtime.ending.contains_key(&key) {
            return Err("active session requires explicit cleanup".into());
        }
        runtime
            .latches
            .iter()
            .chain(runtime.ending.keys())
            .filter(|(path, p)| *p == pid && !path.is_empty())
            .map(|(path, _)| path.clone())
            .collect()
    };
    // Path aliases: a session latched under a different spelling of this
    // directory (symlink) must also veto. Resolved outside the lock; a start
    // that races past this snapshot began after our destroy claim and is
    // refused by admission instead.
    if !candidates.is_empty() {
        let target = destroy_key(worktree);
        if candidates
            .iter()
            .any(|path| destroy_key(Path::new(path)) == target)
        {
            return Err("active session requires explicit cleanup".into());
        }
    }
    Ok(())
}

fn end_session_before_destroy(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    workspace: &str,
    db: Option<&Db>,
) {
    let key = session_key(worktree);
    let (mut claimed, in_flight) = {
        let mut runtime = session_runtime()
            .lock()
            .expect("session runtime mutex poisoned");
        let claimed = claim_session_end_for_destroy(&mut runtime, &key);
        let in_flight = runtime.ending.get(&key).cloned().unwrap_or_default();
        (claimed, in_flight)
    };
    // Destruction already runs on a lifecycle worker. Waiting here serializes
    // cwd ownership without ever blocking the compositor loop.
    for event in in_flight {
        event.wait();
    }
    let mut runtime = session_runtime()
        .lock()
        .expect("session runtime mutex poisoned");
    claimed |= claim_session_end_for_destroy(&mut runtime, &key);
    drop(runtime);
    if !claimed {
        return;
    }
    let report = run_event_with_db(
        cfg,
        repo_root,
        worktree,
        branch,
        workspace,
        HookEvent::SessionEnd,
        HookExecutionMode::Unattended,
        db,
    );
    if report.results.iter().any(|result| !result.succeeded()) {
        thegn_core::msg::warn(&format!("session_end: {}", report.message()));
    }
}

/// A pane process a delete-from-disk stops before the folder goes (THE-2736).
pub(crate) enum PaneStop {
    /// A PTY pane's child: bounded TERM, grace, KILL and reap through its owner.
    Owned(crate::pane_pty::PtyProcessOwner),
    /// A daemon-backed pane's session child, which leads its own process group.
    Group(u32),
}

/// How long a delete waits for programs in the worktree to exit after their
/// panes were stopped, before it deletes anyway and says so.
const PROCESS_EXIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn pane_stops() -> &'static Mutex<HashMap<PathBuf, Vec<PaneStop>>> {
    static STOPS: OnceLock<Mutex<HashMap<PathBuf, Vec<PaneStop>>>> = OnceLock::new();
    STOPS.get_or_init(Default::default)
}

/// Hand the panes' processes to the destroy worker for `worktree` (keyed by
/// the lexical path the worker receives). Loop-side and I/O-free: it only
/// stores handles; the worker signals and waits.
pub(crate) fn register_pane_stops(worktree: &Path, stops: Vec<PaneStop>) {
    if stops.is_empty() {
        return;
    }
    pane_stops()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(worktree.to_path_buf(), stops);
}

/// Take (and so unregister) the stops handed over for `worktree`.
pub(crate) fn take_pane_stops(worktree: &Path) -> Vec<PaneStop> {
    pane_stops()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .remove(worktree)
        .unwrap_or_default()
}

/// Stop the panes' processes, then wait (bounded) until no other process has
/// its working directory inside `worktree`. The directory scan only sees
/// anything on Linux; elsewhere the pane stop alone applies. Returns a note
/// naming what outlived the wait; the delete then goes ahead as before.
fn stop_worktree_processes(worktree: &Path, stops: Vec<PaneStop>) -> Option<String> {
    if stops.is_empty() {
        return None;
    }
    let groups: Vec<crate::platform::GroupHandle> = stops
        .iter()
        .filter_map(|stop| match stop {
            PaneStop::Group(pid) => i32::try_from(*pid)
                .ok()
                .map(crate::platform::GroupHandle::from_pid),
            PaneStop::Owned(_) => None,
        })
        .collect();
    for group in &groups {
        group.terminate();
    }
    for stop in &stops {
        if let PaneStop::Owned(owner) = stop {
            owner.terminate_and_reap();
        }
    }
    if !groups.is_empty() {
        std::thread::sleep(crate::platform::pty_term_grace());
        for group in &groups {
            group.kill();
        }
    }
    let own = std::process::id();
    let deadline = std::time::Instant::now() + PROCESS_EXIT_TIMEOUT;
    loop {
        let left: Vec<String> = crate::platform::proc::pids_with_cwd_under(worktree)
            .into_iter()
            .filter(|&pid| pid != own)
            .map(|pid| pid.to_string())
            .collect();
        if left.is_empty() {
            return None;
        }
        if std::time::Instant::now() >= deadline {
            return Some(format!(
                "{} process(es) not started by thegn still use the folder (pid {})",
                left.len(),
                left.join(", ")
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// End a worktree session when the pane that just exited was its last live
/// process. The exited pane is still present in the session tree until the
/// drain reconciles it, so callers pass its id explicitly.
pub fn session_end_after_pane_exit(
    cfg: &Config,
    session: &crate::session::Session,
    panes: &crate::panes::Panes,
    exited_pane: u32,
    waker: Option<termwiz::terminal::TerminalWaker>,
) {
    for group in &session.worktrees {
        if group.path.is_empty() {
            continue;
        }
        let has_exited = group
            .tabs
            .iter()
            .any(|tab| tab.center.pane_ids().contains(&exited_pane));
        if has_exited {
            let other_live = group.tabs.iter().any(|tab| {
                tab.center
                    .pane_ids()
                    .into_iter()
                    .any(|id| id != exited_pane && panes.table.contains_key(&id))
            });
            if !other_live && let Err(error) = session_end_once(cfg, Path::new(&group.path), waker)
            {
                thegn_core::msg::warn(&format!(
                    "session_end lifecycle worker could not start: {error}"
                ));
            }
            return;
        }
    }
}

fn spawn_session_event(
    cfg: Config,
    worktree: PathBuf,
    event: HookEvent,
    waker: Option<termwiz::terminal::TerminalWaker>,
    completion: Option<SessionEndGuard>,
) -> std::io::Result<()> {
    // `spawn_event` performs trust/config resolution on its worker and derives
    // the real repo root from this worktree path.
    spawn_event_with_completion(
        cfg,
        worktree.clone(),
        worktree,
        String::new(),
        String::new(),
        event,
        HookExecutionMode::Unattended,
        waker,
        completion,
    )
}

fn report_failure(context: &HookContext, result: &crate::hook_run::HookRunResult) {
    let Some(state) = NOTIFY_STATE.get() else {
        return;
    };
    let Ok(db) = Db::open() else {
        return;
    };
    let tail = result.failure_tail();
    let message = if tail.is_empty() {
        format!("{}: {}", context.event.as_str(), result.summary())
    } else {
        format!(
            "{}: {}\noutput tail:\n{}",
            context.event.as_str(),
            result.summary(),
            tail
        )
    };
    let (decision, _) = crate::notify::record(
        &db,
        state,
        "hook_failed",
        context.event.as_str(),
        &message,
        &context.worktree,
    );
    state.emit_sound(&decision);
}

fn report_log_failure(context: &HookContext, result: &crate::hook_run::HookRunResult) {
    let Some(state) = NOTIFY_STATE.get() else {
        return;
    };
    let Ok(db) = Db::open() else {
        return;
    };
    let message = format!("{}: {}", context.event.as_str(), result.summary());
    let (decision, _) = crate::notify::record(
        &db,
        state,
        "hook_log_failed",
        context.event.as_str(),
        &message,
        &context.worktree,
    );
    state.emit_sound(&decision);
}

#[cfg(test)]
mod tests {
    use super::*;

    type DestroyResult = Result<crate::agent_teardown::Teardown, String>;

    #[test]
    fn remote_delete_timeout_says_the_server_may_still_be_deleting() {
        use crate::control_handle::HandleError;
        use thegn_svc::control::client::ControlBoundError;

        let shown = |bound: ControlBoundError| {
            remote_delete_error(&HandleError::Transport(anyhow::Error::new(bound)))
        };
        assert_eq!(
            shown(ControlBoundError::RequestTimeout),
            "no answer yet; the server may still be deleting it"
        );
        // The request never reached the server, so nothing can be running.
        assert_eq!(
            shown(ControlBoundError::ConnectTimeout),
            "control connection timed out"
        );
    }

    fn provider_placement() -> thegn_core::placement::Placement {
        thegn_core::placement::Placement::Provider(thegn_core::placement::ProviderPlacement {
            provider: "sprites".into(),
            id: "tg-a".into(),
            interactive_prefix: vec!["x".into()],
            control_prefix: vec!["x".into()],
            up_command: vec![],
            down_command: vec![],
        })
    }

    fn run_destroy_step(
        loc_is_provider: bool,
        placement: &thegn_core::placement::Placement,
        outcome: DestroyResult,
    ) -> (Option<String>, usize) {
        let mut calls = 0;
        let failure = provider_destroy_step(
            loc_is_provider,
            placement,
            "box",
            "/wt/a",
            true,
            &mut || {
                calls += 1;
                outcome.clone()
            },
        );
        (failure, calls)
    }

    #[test]
    fn orphan_refusal_only_for_a_provider_location_under_a_non_provider_env() {
        assert!(orphan_refusal(false, false, "/wt/a", "local").is_none());
        assert!(orphan_refusal(false, true, "/wt/a", "box").is_none());
        assert!(orphan_refusal(true, true, "/wt/a", "box").is_none());
        let refusal = orphan_refusal(true, false, "/wt/a", "local").expect("refused");
        assert!(refusal.contains("worktree /wt/a was placed on a provider sandbox"));
        assert!(refusal.contains("env local is not a provider env now"));
        assert!(refusal.contains("thegn env set --worktree /wt/a <env>"));
    }

    #[test]
    fn teardown_of_a_provider_location_under_a_local_env_refuses_without_destroy() {
        let (failure, calls) = run_destroy_step(
            true,
            &thegn_core::placement::Placement::Local,
            Ok(crate::agent_teardown::Teardown::NoSandbox),
        );
        assert!(failure.expect("refused").contains("orphan the sandbox"));
        assert_eq!(calls, 0);
    }

    #[test]
    fn unreadable_offline_binding_refuses_before_a_later_destroy_lookup() {
        use crate::agent_teardown::Teardown;

        let binding_error = sandbox_pull_guard_with(
            Err("offline binding database read failed".into()),
            true,
            true,
            || panic!("pull lookup must not run after the binding read fails"),
        );
        let destroy_calls = std::cell::Cell::new(0);
        let result = provider_teardown_after_pulls(
            ProviderSyncResult::Succeeded,
            split_gone_sandbox(binding_error).0,
            ProviderTeardownContext {
                loc_is_provider: true,
                placement: &provider_placement(),
                env_name: "box",
                worktree: "/wt/a",
                discard_file_sync: true,
            },
            &mut || {
                destroy_calls.set(destroy_calls.get() + 1);
                // This models the later provider destroy lookup succeeding.
                Ok(Teardown::Destroyed {
                    name: "tg-a".into(),
                })
            },
        );

        assert!(
            result
                .expect_err("an unreadable offline binding refuses even with discard")
                .contains("offline binding database read failed")
        );
        assert_eq!(destroy_calls.get(), 0);
    }

    #[test]
    fn uncertain_provider_presence_stays_fenced_for_rm_discard_but_force_keeps_legacy_file_sync_policy()
     {
        let provider = provider_placement();
        let uncertain = sandbox_pull_guard_with(
            Ok(crate::provider_git::OfflineBinding::Bound {
                sandbox: "tg-a".into(),
            }),
            true,
            true,
            || {
                Ok(crate::provider_git::BeforeDestroy::Uncertain(
                    "inventory incomplete".into(),
                ))
            },
        );
        assert!(
            uncertain
                .expect_err("rm discard cannot authorize uncertain presence")
                .contains("presence is uncertain")
        );

        let mut destroy_calls = 0;
        let tui_force = provider_teardown_after_pulls(
            ProviderSyncResult::from_result(Err("completed file sync failed".into())),
            Ok((Vec::new(), false)),
            ProviderTeardownContext {
                loc_is_provider: true,
                placement: &provider,
                env_name: "box",
                worktree: "/wt/a",
                discard_file_sync: false,
            },
            &mut || {
                destroy_calls += 1;
                Ok(crate::agent_teardown::Teardown::Destroyed {
                    name: "tg-a".into(),
                })
            },
        );
        assert!(
            tui_force
                .expect_err("TUI force keeps its original file-sync refusal")
                .contains("provider sync box")
        );
        assert_eq!(destroy_calls, 0);
    }

    #[test]
    fn provider_sync_failure_requires_discard_and_discard_warns_before_destroy() {
        use crate::agent_teardown::Teardown;

        let provider = provider_placement();
        let mut yes_destroy_calls = 0;
        let yes_only = provider_teardown_after_pulls(
            ProviderSyncResult::from_result(Err("file pull failed".into())),
            Ok((Vec::new(), false)),
            ProviderTeardownContext {
                loc_is_provider: true,
                placement: &provider,
                env_name: "box",
                worktree: "/wt/a",
                discard_file_sync: false,
            },
            &mut || {
                yes_destroy_calls += 1;
                Ok(Teardown::Destroyed {
                    name: "tg-a".into(),
                })
            },
        );
        assert!(
            yes_only
                .expect_err("--yes must retain the sandbox after a failed provider sync")
                .contains("provider sync box: file pull failed")
        );
        assert_eq!(yes_destroy_calls, 0);

        let mut discard_destroy_calls = 0;
        let discarded = provider_teardown_after_pulls(
            ProviderSyncResult::from_result(Err("file pull failed".into())),
            Ok((Vec::new(), false)),
            ProviderTeardownContext {
                loc_is_provider: true,
                placement: &provider,
                env_name: "box",
                worktree: "/wt/a",
                discard_file_sync: true,
            },
            &mut || {
                discard_destroy_calls += 1;
                Ok(Teardown::Destroyed {
                    name: "tg-a".into(),
                })
            },
        )
        .expect("explicit discard authorizes the provider sync failure");
        assert_eq!(discard_destroy_calls, 1);
        assert!(
            discarded
                .notes
                .iter()
                .any(|note| note.contains("file pull failed"))
        );
    }

    #[tokio::test]
    async fn destroying_a_worktree_aborts_its_reverse_tunnels() {
        let _state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let worktree = base.path().join("feature");
        std::fs::create_dir_all(&worktree).unwrap();
        let path = worktree.to_string_lossy().into_owned();
        let tunnels = crate::revtunnel::ReverseTunnelSupervisor::global_for_test();
        let task = tokio::spawn(std::future::pending());
        let abort = task.abort_handle();
        tunnels.track_for_test(&path, 8484, task);

        let root = base.path().to_path_buf();
        tokio::task::spawn_blocking(move || {
            teardown_runtime(
                &Config::default(),
                &root,
                &worktree,
                &thegn_core::remote::GitLoc::Local(worktree.clone()),
                Some(&Db::open_memory().unwrap()),
                false,
                false,
            )
        })
        .await
        .unwrap()
        .unwrap();

        assert!(!tunnels.has(&path, 8484));
        crate::revtunnel::wait_finished(&abort).await;
    }

    #[tokio::test]
    async fn a_provider_destroy_starts_with_tunnels_stopped_and_unable_to_rearm() {
        use thegn_core::store::WorkspaceStore;

        let _state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("repo");
        let worktree = base.path().join("feature");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        let root_s = root.to_string_lossy().into_owned();
        let path = worktree.to_string_lossy().into_owned();
        let cfg: Config = toml::from_str(
            "[sandbox]\ndefault_env = 'box'\n[env.box]\nplacement = 'provider'\n[env.box.provider]\nprovider = 'sprites'\nid = 'tg-a'\nexec_command = ['true']\n",
        )
        .unwrap();

        let tunnels = crate::revtunnel::ReverseTunnelSupervisor::global_for_test();
        let before = tunnels.activate(&path);
        let task = tokio::spawn(std::future::pending());
        let abort = task.abort_handle();
        assert!(tunnels.arm_for_test(&before, 8484, task));

        let runtime = tokio::runtime::Handle::current();
        let (seen, seen_path) = (tunnels.clone(), path.clone());
        let destroy_calls = tokio::task::spawn_blocking(move || {
            let db = Db::open_memory().unwrap();
            db.put_worktree("repo/feature", &root_s, &seen_path, "feature", None, None)
                .unwrap();
            db.set_worktree_env(&seen_path, "box").unwrap();
            let teardown = teardown_fixture::ProviderTeardownOverride::install(
                &worktree,
                Ok(()),
                Ok((Vec::new(), false)),
                Ok(crate::agent_teardown::Teardown::Recycled {
                    name: "tg-a".into(),
                }),
            );
            teardown.on_destroy(move || {
                assert!(abort.is_finished(), "canceled before the destroy starts");
                let during = seen.activate(&seen_path);
                for ticket in [&before, &during] {
                    let connect = runtime.spawn(std::future::pending());
                    assert!(!seen.arm_for_test(ticket, 8484, connect), "re-armed");
                }
            });
            teardown_runtime(
                &cfg,
                &root,
                &worktree,
                &thegn_core::remote::GitLoc::Local(worktree.clone()),
                Some(&db),
                false,
                false,
            )
            .unwrap();
            teardown.destroy_calls()
        })
        .await
        .unwrap();
        assert_eq!(destroy_calls, 1);

        let recreated = tunnels.activate(&path);
        assert!(
            tunnels.arm_for_test(&recreated, 8484, tokio::spawn(std::future::pending())),
            "the hold ends with the teardown"
        );
        tunnels.stop_worktree(&path);
    }

    #[test]
    fn yes_provider_sync_failure_keeps_the_worktree_and_registered_row_through_runtime() {
        use crate::agent_teardown::Teardown;
        use thegn_core::store::WorkspaceStore;

        let _state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("repo");
        let worktree = base.path().join("feature");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "test"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        git(&root, &["commit", "--allow-empty", "-q", "-m", "base"]);
        let worktree_s = worktree.to_string_lossy().into_owned();
        git(
            &root,
            &["worktree", "add", "-q", "-b", "feature", &worktree_s],
        );

        let db = Db::open_memory().unwrap();
        let repo_s = root.to_string_lossy().into_owned();
        db.put_worktree("repo/feature", &repo_s, &worktree_s, "feature", None, None)
            .unwrap();
        let teardown = teardown_fixture::ProviderTeardownOverride::install(
            &worktree,
            Err("file pull failed".into()),
            Ok((Vec::new(), false)),
            Ok(Teardown::Destroyed {
                name: "tg-a".into(),
            }),
        );
        let (removed, message) = destroy_one_checked_with_loss(
            &Config::default(),
            &root,
            &worktree,
            "feature",
            "repo",
            false,
            false,
            HookExecutionMode::User,
            false,
            false,
            false,
            Some(&db),
            &|| Ok(()),
            None,
            None,
        );

        assert!(!removed);
        assert!(
            message.contains("provider sync") && message.contains("file pull failed"),
            "{message}"
        );
        assert_eq!(teardown.destroy_calls(), 0);
        assert!(worktree.exists());
        assert!(
            db.worktrees()
                .unwrap()
                .iter()
                .any(|row| row.worktree == worktree_s)
        );
    }

    #[test]
    fn provider_sync_discard_still_requires_git_guard_ownership_and_destroy_success() {
        use crate::agent_teardown::Teardown;

        let provider = provider_placement();
        let mut calls = 0;
        let git_refusal = provider_teardown_after_pulls(
            ProviderSyncResult::from_result(Err("file pull failed".into())),
            Err("provider identity is ambiguous".into()),
            ProviderTeardownContext {
                loc_is_provider: true,
                placement: &provider,
                env_name: "box",
                worktree: "/wt/a",
                discard_file_sync: true,
            },
            &mut || {
                calls += 1;
                Ok(Teardown::Destroyed {
                    name: "tg-a".into(),
                })
            },
        );
        assert!(
            git_refusal
                .expect_err("a failed identity/Git pull guard still refuses teardown")
                .contains("provider identity is ambiguous")
        );
        assert_eq!(calls, 0);

        let absent = provider_teardown_after_pulls(
            ProviderSyncResult::from_result(Err("file pull failed".into())),
            Ok((vec!["sandbox tg-a is already gone".into()], true)),
            ProviderTeardownContext {
                loc_is_provider: true,
                placement: &provider,
                env_name: "box",
                worktree: "/wt/a",
                discard_file_sync: false,
            },
            &mut || {
                calls += 1;
                Ok(Teardown::Destroyed {
                    name: "tg-a".into(),
                })
            },
        )
        .expect("provider-confirmed absence permits row cleanup");
        assert!(
            absent
                .notes
                .iter()
                .any(|note| note.contains("already gone"))
        );
        assert_eq!(calls, 0);

        let destroy_failure = provider_teardown_after_pulls(
            ProviderSyncResult::Succeeded,
            Ok((Vec::new(), false)),
            ProviderTeardownContext {
                loc_is_provider: true,
                placement: &provider,
                env_name: "box",
                worktree: "/wt/a",
                discard_file_sync: true,
            },
            &mut || Err("provider refused destroy".into()),
        );
        assert!(
            destroy_failure
                .expect_err("a failed provider destroy keeps the row")
                .contains("provider refused destroy")
        );

        let ownership_failure = provider_teardown_after_pulls(
            ProviderSyncResult::from_result(Err("file pull failed".into())),
            Ok((Vec::new(), false)),
            ProviderTeardownContext {
                loc_is_provider: true,
                placement: &thegn_core::placement::Placement::Local,
                env_name: "local",
                worktree: "/wt/a",
                discard_file_sync: true,
            },
            &mut || {
                calls += 1;
                Ok(Teardown::NoSandbox)
            },
        );
        assert!(
            ownership_failure
                .expect_err("provider location under a local env remains fenced")
                .contains("orphan the sandbox")
        );
        assert_eq!(calls, 0);
    }

    #[test]
    fn provider_sync_in_progress_blocks_explicit_discard_and_recycle_skips_checkpoint() {
        use crate::agent_teardown::Teardown;

        let provider = provider_placement();
        let mut calls = 0;
        let in_progress = provider_teardown_after_pulls(
            ProviderSyncResult::from_result(Err("provider sync is already in progress".into())),
            Ok((Vec::new(), false)),
            ProviderTeardownContext {
                loc_is_provider: true,
                placement: &provider,
                env_name: "box",
                worktree: "/wt/a",
                discard_file_sync: true,
            },
            &mut || {
                calls += 1;
                Ok(Teardown::Destroyed {
                    name: "tg-a".into(),
                })
            },
        )
        .expect_err("an active pull must block discard");
        assert!(in_progress.contains("still in progress"));
        assert_eq!(calls, 0);

        let recycled = provider_teardown_after_pulls(
            ProviderSyncResult::from_result(Err(
                "provider sync journal baseline is unreadable".into()
            )),
            Ok((Vec::new(), false)),
            ProviderTeardownContext {
                loc_is_provider: true,
                placement: &provider,
                env_name: "box",
                worktree: "/wt/a",
                discard_file_sync: true,
            },
            &mut || {
                Ok(Teardown::Recycled {
                    name: "tg-a".into(),
                })
            },
        )
        .expect("explicit discard allows a completed pull failure");
        assert!(recycled.sandbox_consumed);
        assert!(!close_checkpoint_wanted(false, recycled.sync_succeeded));
    }

    #[test]
    fn teardown_destroy_step_keeps_ok_outcomes_and_fails_on_err() {
        use crate::agent_teardown::Teardown;
        let provider = provider_placement();
        for ok in [
            Teardown::NoSandbox,
            Teardown::Recycled {
                name: "tg-a".into(),
            },
            Teardown::Destroyed {
                name: "tg-a".into(),
            },
        ] {
            let (failure, calls) = run_destroy_step(true, &provider, Ok(ok));
            assert_eq!(failure, None);
            assert_eq!(calls, 1);
        }
        let (failure, calls) =
            run_destroy_step(true, &provider, Err("could not be confirmed".into()));
        assert_eq!(calls, 1);
        let failure = failure.expect("an unconfirmed destroy refuses the delete");
        assert!(
            failure.contains("provider sandbox box: could not be confirmed"),
            "{failure}"
        );
        // A local env with a local location never calls the provider.
        let (failure, calls) = run_destroy_step(
            false,
            &thegn_core::placement::Placement::Local,
            Err("unreachable".into()),
        );
        assert_eq!((failure, calls), (None, 0));
    }

    #[test]
    fn close_checkpoint_wanted_skips_after_provider_destroy() {
        assert!(close_checkpoint_wanted(true, true));
        assert!(close_checkpoint_wanted(true, false));
        assert!(close_checkpoint_wanted(false, false));
        assert!(!close_checkpoint_wanted(false, true));
    }

    #[test]
    fn removal_guard_proof_clears_only_the_named_vercel_marker() {
        let _state = crate::testenv::IsolatedState::new();
        crate::vercel_pull_marker::mark("tg-gone");
        assert!(crate::vercel_pull_marker::is_marked("tg-gone"));

        clear_gone_vercel_marker("vercel", Some("tg-gone"));

        assert!(!crate::vercel_pull_marker::is_marked("tg-gone"));
        crate::vercel_pull_marker::mark("tg-other");
        clear_gone_vercel_marker("vercel", None);
        clear_gone_vercel_marker("sprites", Some("tg-other"));
        assert!(crate::vercel_pull_marker::is_marked("tg-other"));
    }

    #[test]
    fn accept_loss_only_for_force() {
        assert!(!accept_loss(HookExecutionMode::User));
        assert!(!accept_loss(HookExecutionMode::Unattended));
        assert!(accept_loss(HookExecutionMode::Force));
        assert!(accept_loss(HookExecutionMode::Skip));
    }

    #[test]
    fn branch_moved_table() {
        let tip = "a";
        assert!(!branch_moved(None, None));
        assert!(branch_moved(None, Some(tip)));
        assert!(branch_moved(Some(tip), None));
        assert!(!branch_moved(Some(tip), Some(tip)));
        assert!(branch_moved(Some(tip), Some("b")));
    }

    #[test]
    fn refused_trusted_overlay_contributes_no_lifecycle_hooks() {
        // THE-515: `[project.acme]` + `[project.ACME]` is ambiguous — neither
        // block's hooks run; a unique block's hooks do.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("acme");
        std::fs::create_dir(&root).unwrap();
        let mut cfg = Config::default();
        let mut ws = thegn_core::config::WorkspaceConfig {
            repo_path: Some(root.to_string_lossy().into_owned()),
            ..Default::default()
        };
        ws.hooks.post_create = vec![thegn_core::hooks::HookEntry::Command("echo trusted".into())];
        cfg.workspace.insert("acme".into(), ws);
        assert_eq!(
            resolve(&cfg, &root, None)
                .entries(HookEvent::PostCreate)
                .len(),
            1
        );
        cfg.workspace.insert(
            "ACME".into(),
            thegn_core::config::WorkspaceConfig::default(),
        );
        assert!(
            resolve(&cfg, &root, None)
                .entries(HookEvent::PostCreate)
                .is_empty()
        );
    }

    #[test]
    fn physical_claims_cover_aliases_and_release_captured_deleted_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worktree");
        std::fs::create_dir(&path).unwrap();
        let claim = try_physical_destroy_path(&path).unwrap();
        assert!(try_physical_destroy_path(&path).is_none());
        assert!(
            try_physical_destroy_path(&path).is_none(),
            "failed acquisition must not release owner"
        );
        if crate::platform::test_symlink_supported() {
            let alias = dir.path().join("alias");
            crate::platform::test_symlink(&path, &alias).unwrap();
            assert!(try_physical_destroy_path(&alias).is_none());
        }
        std::fs::remove_dir(&path).unwrap();
        drop(claim);
        let missing = try_physical_destroy_path(&path).unwrap();
        drop(missing);
        std::fs::create_dir(&path).unwrap();
        assert!(try_physical_destroy_path(&path).is_some());
    }

    #[test]
    fn physical_claim_release_survives_alias_replacement_without_loop_io() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let alias = dir.path().join("alias");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        crate::platform::test_symlink(&first, &alias).unwrap();
        let claim = try_physical_destroy_path(&alias).unwrap();
        std::fs::remove_file(&alias).unwrap();
        crate::platform::test_symlink(&second, &alias).unwrap();
        drop(claim);
        assert!(try_physical_destroy_path(&first).is_some());
        assert!(try_physical_destroy_path(&alias).is_some());
        // Lexical reservations deliberately do not resolve aliases on the loop.
        let lexical = try_scoped_destroy_path(&first).unwrap();
        assert!(
            try_physical_destroy_path(&first).is_some(),
            "separate claim domains cannot self-deadlock"
        );
        drop(lexical);
    }

    #[expect(clippy::disallowed_methods)]
    fn git(dir: &Path, args: &[&str]) {
        let output = thegn_core::util::git_cmd(dir)
            .args(args)
            .output()
            .expect("git should start");
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn classify_head_branch_arms() {
        assert_eq!(classify_head_branch(Ok("main".into())).unwrap(), "main");
        let exit = |code| GitOutcome::Exit {
            code: Some(code),
            stderr_tail: String::new(),
        };
        assert_eq!(classify_head_branch(Err(exit(1))).unwrap(), "");
        assert!(classify_head_branch(Err(exit(128))).is_err());
        assert!(classify_head_branch(Err(GitOutcome::Timeout)).is_err());
        assert!(classify_head_branch(Err(GitOutcome::Spawn(std::io::Error::other("x")))).is_err());
    }

    #[test]
    fn head_branch_reads_a_branch_and_a_detached_head() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        git(
            dir.path(),
            &[
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        assert_eq!(head_branch(dir.path()).unwrap(), "main");
        git(dir.path(), &["checkout", "-q", "--detach"]);
        assert_eq!(head_branch(dir.path()).unwrap(), "");
        assert!(head_branch(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn externally_removed_linked_worktree_deletes_clean_git_and_sqlite_for_both_entrypoints() {
        use thegn_core::store::WorkspaceStore;

        fn wait_for(path: &str, workspace: bool) -> LifecycleCompletion {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                {
                    let mut pending = completions().lock().unwrap();
                    if let Some(index) = pending.iter().position(|completion| match completion {
                        LifecycleCompletion::WorktreeDelete {
                            path: completed, ..
                        }
                        | LifecycleCompletion::WorkspaceDelete {
                            path: completed, ..
                        } => {
                            completed == path
                                && matches!(completion, LifecycleCompletion::WorkspaceDelete { .. })
                                    == workspace
                        }
                        _ => false,
                    }) {
                        return pending.remove(index);
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "delete worker timed out"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }

        for workspace_delete in [false, true] {
            let _state = crate::testenv::IsolatedState::new();
            let base = tempfile::tempdir().unwrap();
            let repo = base.path().join("repo");
            let worktree = base.path().join("feature");
            std::fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "-q", "-b", "main"]);
            git(&repo, &["config", "user.name", "test"]);
            git(&repo, &["config", "user.email", "test@example.invalid"]);
            git(&repo, &["config", "commit.gpgsign", "false"]);
            git(&repo, &["commit", "--allow-empty", "-q", "-m", "base"]);
            git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feature",
                    worktree.to_str().unwrap(),
                ],
            );
            let db = Db::open().unwrap();
            let repo_s = repo.to_string_lossy().into_owned();
            let worktree_s = worktree.to_string_lossy().into_owned();
            db.put_workspace(&repo_s, "repo", "repo").unwrap();
            let slug = db.slug_for_repo(&repo_s, "repo").unwrap();
            db.put_worktree("feature", &repo_s, &worktree_s, "feature", None, None)
                .unwrap();
            let (group, tab) = layout_rows(&worktree_s, "repo/feature");
            let snap = crate::session::LayoutSnapshot {
                session: "missing-dir-delete".into(),
                groups: vec![group],
                tabs: vec![tab],
                active: None,
                now: 1,
            };
            crate::session::Session::write_layout(&db, &snap).unwrap();
            std::fs::remove_dir_all(&worktree).unwrap();

            if workspace_delete {
                spawn_workspace_destroy(
                    Config::default(),
                    repo.clone(),
                    slug,
                    "missing-dir-delete".into(),
                    Vec::new(),
                    None,
                )
                .unwrap();
            } else {
                spawn_worktree_destroy(
                    worktree.clone(),
                    "repo/feature".into(),
                    "missing-dir-delete".into(),
                    false,
                    HookExecutionMode::Force,
                    None,
                )
                .unwrap();
            }
            let completion = wait_for(&worktree_s, workspace_delete);
            assert!(match completion {
                LifecycleCompletion::WorktreeDelete { success, .. }
                | LifecycleCompletion::WorkspaceDelete { success, .. } => success,
                _ => false,
            });
            #[expect(clippy::disallowed_methods)]
            let listed = thegn_core::util::git_cmd(&repo)
                .args(["worktree", "list", "--porcelain"])
                .output()
                .unwrap();
            assert!(listed.status.success());
            assert!(!String::from_utf8_lossy(&listed.stdout).contains(worktree_s.as_str()));
            assert!(db.worktree_record(&worktree_s).unwrap().is_none());
            crate::session::Session::write_layout(&db, &snap).unwrap();
            assert!(
                db.groups_for_session("missing-dir-delete")
                    .unwrap()
                    .is_empty()
            );
            assert!(
                db.group_tabs_for_session("missing-dir-delete")
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn cwd_contract_uses_repo_for_create_before_and_destroy_after() {
        assert_eq!(
            cwd(HookEvent::PreCreate, Path::new("r"), Path::new("w")),
            Path::new("r")
        );
        assert_eq!(
            cwd(HookEvent::PostDestroy, Path::new("r"), Path::new("w")),
            Path::new("r")
        );
        assert_eq!(
            cwd(HookEvent::PreDestroy, Path::new("r"), Path::new("w")),
            Path::new("w")
        );
    }

    #[test]
    fn force_and_unattended_modes_are_distinct() {
        assert_eq!(mode_for_user(false, false), HookExecutionMode::User);
        assert_eq!(mode_for_user(true, false), HookExecutionMode::Force);
        assert_eq!(mode_for_user(false, true), HookExecutionMode::Unattended);
    }

    #[test]
    fn duplicate_destroy_requests_share_one_path_claim() {
        let path = std::env::temp_dir().join(format!(
            "tg-lifecycle-destroy-claim-{}-{}",
            std::process::id(),
            thegn_core::util::now()
        ));
        assert!(try_claim_destroy_path(&path));
        assert!(!try_claim_destroy_path(&path));
        release_destroy_path(&path);
        assert!(try_claim_destroy_path(&path));
        release_destroy_path(&path);
    }

    #[test]
    fn scoped_destroy_claim_releases_on_drop() {
        let path = std::env::temp_dir().join(format!(
            "tg-lifecycle-scoped-destroy-claim-{}-{}",
            std::process::id(),
            thegn_core::util::now()
        ));
        let claim = try_scoped_destroy_path(&path).expect("first claim should succeed");
        assert!(try_scoped_destroy_path(&path).is_none());
        drop(claim);
        assert!(try_scoped_destroy_path(&path).is_some());
    }

    #[test]
    fn workspace_destroy_reports_partially_overlapping_path_claims() {
        let root = std::env::temp_dir().join(format!(
            "tg-lifecycle-workspace-overlap-{}-{}",
            std::process::id(),
            thegn_core::util::now()
        ));
        let busy = root.join("busy");
        let free = root.join("free");
        assert!(try_claim_destroy_path(&busy));

        let (claimed, failed) = claim_destroy_candidates(vec![
            busy.to_string_lossy().into_owned(),
            free.to_string_lossy().into_owned(),
        ]);
        assert_eq!(claimed, vec![free.to_string_lossy().into_owned()]);
        assert_eq!(failed.len(), 1);
        assert!(failed[0].contains("already being deleted"));

        release_destroy_path(&busy);
        release_destroy_path(&free);
    }

    #[test]
    fn workspace_destroy_keeps_workspace_when_registry_is_unavailable() {
        let live = vec!["/tmp/live-worktree".to_string()];
        let (candidates, failures) = workspace_destroy_candidates(
            live.clone(),
            Err("injected database failure".to_string()),
        );
        assert_eq!(candidates, live);
        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains("injected database failure"));
    }

    #[test]
    fn destroy_claim_is_released_when_completion_is_consumed() {
        let path = std::env::temp_dir().join(format!(
            "tg-lifecycle-completion-claim-{}-{}",
            std::process::id(),
            thegn_core::util::now()
        ));
        assert!(try_claim_destroy_path(&path));
        let path_s = path.to_string_lossy().into_owned();
        let mut session = completion_test_session();
        session.worktrees[0].path = path_s.clone();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        let mut model = crate::chrome::FrameModel::default();
        let mut sb = crate::run::SidebarState::default();

        assert!(apply_completions_from(
            vec![LifecycleCompletion::WorktreeDelete {
                group_name: "repo/feature".into(),
                path: path_s,
                success: false,
                message: "injected failure".into(),
            }],
            &mut session,
            &mut panes,
            &mut model,
            &mut sb,
        ));
        assert!(try_claim_destroy_path(&path));
        release_destroy_path(&path);
    }

    /// A fresh directory inside a self-cleaning tempdir. Returns the guard too.
    fn unique_tmp(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(tag);
        (dir, path)
    }

    #[test]
    fn session_start_is_refused_while_a_physical_destroy_claim_is_held() {
        let (_td, worktree) = unique_tmp("admit");
        std::fs::create_dir_all(&worktree).unwrap();
        let claim = try_physical_destroy_path(&worktree).unwrap();
        let err = session_start_once(&Config::default(), &worktree, None).unwrap_err();
        assert!(err.to_string().contains("being cleaned up"));
        // The refused start must not leave a latch the destroy guard would trip on.
        assert!(automatic_cleanup_session_absent(&worktree).is_ok());
        drop(claim);
        assert!(session_start_once(&Config::default(), &worktree, None).unwrap());
        release_session_start(&worktree);
    }

    #[test]
    fn destroy_guard_sees_a_session_started_before_the_claim() {
        let (_td, worktree) = unique_tmp("guard");
        std::fs::create_dir_all(&worktree).unwrap();
        assert!(session_start_once(&Config::default(), &worktree, None).unwrap());
        let _claim = try_physical_destroy_path(&worktree).unwrap();
        assert!(automatic_cleanup_session_absent(&worktree).is_err());
        release_session_start(&worktree);
    }

    fn layout_rows(
        worktree: &str,
        name: &str,
    ) -> (
        thegn_core::models::TabGroupRow,
        thegn_core::models::GroupTabRow,
    ) {
        (
            thegn_core::models::TabGroupRow {
                name: name.into(),
                kind: "branch".into(),
                worktree: worktree.into(),
                ordinal: 0,
                active_tab: 0,
            },
            thegn_core::models::GroupTabRow {
                group_name: name.into(),
                ordinal: 0,
                title: "1".into(),
                pane_tree: r#"{"leaf":0}"#.into(),
                focused_pane: 0,
                pane_cwds: String::new(),
                pane_cmds: String::new(),
                pane_sessions: String::new(),
                scrollback_snapshot: String::new(),
            },
        )
    }

    #[test]
    fn stale_layout_snapshot_cannot_resurrect_a_removed_worktree() {
        use thegn_core::store::WorkspaceStore;
        let (_td, base) = unique_tmp("base");
        let gone = base.join("gone");
        let kept = base.join("kept");
        std::fs::create_dir_all(&gone).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        let (g1, t1) = layout_rows(&gone.to_string_lossy(), "app/gone");
        let (g2, t2) = layout_rows(&kept.to_string_lossy(), "app/kept");
        // Snapshot captured while both worktrees were live.
        let snap = crate::session::LayoutSnapshot {
            session: "s689".into(),
            groups: vec![g1, g2],
            tabs: vec![t1, t2],
            active: Some("app/gone".into()),
            now: 1,
        };
        // Sweep removes one worktree, then the queued snapshot is written.
        std::fs::remove_dir_all(&gone).unwrap();
        note_worktree_removed(&gone);
        let db = Db::open_memory().unwrap();
        crate::session::Session::write_layout(&db, &snap).unwrap();
        let groups = db.groups_for_session("s689").unwrap();
        assert_eq!(
            groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
            vec!["app/kept"],
            "only the swept worktree's group is dropped"
        );
        let tabs = db.group_tabs_for_session("s689").unwrap();
        assert!(tabs.iter().all(|t| t.group_name == "app/kept"));
        assert_eq!(
            db.active_tab("s689").unwrap().as_deref(),
            Some("app/kept"),
            "active group must fall back to the first surviving group"
        );
        // A re-created directory is a live worktree again: no filtering.
        std::fs::create_dir_all(&gone).unwrap();
        crate::session::Session::write_layout(&db, &snap).unwrap();
        assert_eq!(db.groups_for_session("s689").unwrap().len(), 2);
    }

    #[test]
    fn removed_sole_group_clears_active_pointer_and_preserves_pins() {
        use thegn_core::store::WorkspaceStore;
        let (_td, path) = unique_tmp("empty-layout");
        std::fs::create_dir_all(&path).unwrap();
        let path_str = path.to_string_lossy().into_owned();
        let (group, tab) = layout_rows(&path_str, "app/gone");
        let snap = crate::session::LayoutSnapshot {
            session: "s-empty-layout".into(),
            groups: vec![group],
            tabs: vec![tab],
            active: Some("app/gone".into()),
            now: 2,
        };
        let db = Db::open_memory().unwrap();
        db.set_active_tab("s-empty-layout", "app/gone", 1).unwrap();
        db.set_pin_state("s-empty-layout", "[\"pin\"]", 1).unwrap();
        std::fs::remove_dir_all(&path).unwrap();
        note_worktree_removed(&path);

        crate::session::Session::write_layout(&db, &snap).unwrap();

        assert!(db.groups_for_session("s-empty-layout").unwrap().is_empty());
        assert_eq!(db.active_tab("s-empty-layout").unwrap(), None);
        assert_eq!(
            db.pin_state("s-empty-layout").unwrap().as_deref(),
            Some("[\"pin\"]")
        );
        forget_removed_worktree(&path);
    }

    #[test]
    fn layout_write_probes_before_transaction_and_keeps_newer_tombstones() {
        use thegn_core::store::WorkspaceStore;
        let (td, path) = unique_tmp("tombstone-stat");
        let raw = path.to_string_lossy().into_owned();
        note_worktree_removed(&path);
        let (group, tab) = layout_rows(&raw, "app/tombstone-stat");
        let snap = crate::session::LayoutSnapshot {
            session: "s689-probe".into(),
            groups: vec![group],
            tabs: vec![tab],
            active: None,
            now: 1,
        };
        let db_path = td.path().join("layout.db");
        let db = Db::open_at(&db_path).unwrap();
        let probe_db = Db::open_at(&db_path).unwrap();
        crate::session::Session::write_layout_with_probe(&db, &snap, |checked| {
            assert_eq!(checked, raw);
            assert!(
                REMOVED_WORKTREES
                    .get()
                    .expect("tombstone registry initialized")
                    .try_lock()
                    .is_ok(),
                "filesystem probe must not hold tombstone mutex"
            );
            assert!(
                probe_db.transaction_immediate_nowait(|_| Ok(())).is_ok(),
                "filesystem probe must run before SQLite's write transaction"
            );
            std::fs::create_dir_all(&path).unwrap();
            note_worktree_removed(&path);
            true
        })
        .unwrap();
        assert!(db.groups_for_session("s689-probe").unwrap().is_empty());
        assert!(db.group_tabs_for_session("s689-probe").unwrap().is_empty());
        let tombstones = REMOVED_WORKTREES.get().unwrap().lock().unwrap();
        assert!(tombstones.iter().any(|entry| entry.path == raw));
        drop(tombstones);
        std::fs::remove_dir(&path).unwrap();
    }

    #[test]
    fn missing_directory_never_removed_here_keeps_its_layout() {
        use thegn_core::store::WorkspaceStore;
        let (g, t) = layout_rows("/nonexistent/tg-689-remote", "app/remote");
        let snap = crate::session::LayoutSnapshot {
            session: "s689b".into(),
            groups: vec![g],
            tabs: vec![t],
            active: None,
            now: 1,
        };
        let db = Db::open_memory().unwrap();
        crate::session::Session::write_layout(&db, &snap).unwrap();
        assert_eq!(db.groups_for_session("s689b").unwrap().len(), 1);
    }

    #[test]
    fn re_registering_a_removed_path_clears_its_tombstone() {
        use thegn_core::store::WorkspaceStore;
        let (_td, path) = unique_tmp("reuse");
        let p = path.to_string_lossy().into_owned();
        note_worktree_removed(&path);
        forget_removed_worktree(&path);
        let (g, t) = layout_rows(&p, "app/reuse");
        let snap = crate::session::LayoutSnapshot {
            session: "s689c".into(),
            groups: vec![g],
            tabs: vec![t],
            active: None,
            now: 1,
        };
        let db = Db::open_memory().unwrap();
        // Directory transiently absent, but the path was re-registered.
        crate::session::Session::write_layout(&db, &snap).unwrap();
        assert_eq!(db.groups_for_session("s689c").unwrap().len(), 1);
    }

    #[test]
    fn destroy_guard_vetoes_a_session_latched_under_a_path_alias() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let (_td, base) = unique_tmp("alias");
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = base.join("link");
        crate::platform::test_symlink(&real, &link).unwrap();
        assert!(session_start_once(&Config::default(), &link, None).unwrap());
        assert!(automatic_cleanup_session_absent(&real).is_err());
        release_session_start(&link);
        assert!(automatic_cleanup_session_absent(&real).is_ok());
    }

    #[test]
    fn failed_pane_spawn_releases_session_start_claim_for_retry() {
        let worktree = std::env::temp_dir().join(format!(
            "tg-lifecycle-session-retry-{}-{}",
            std::process::id(),
            thegn_core::util::now()
        ));
        assert!(session_start_once(&Config::default(), &worktree, None).unwrap());
        release_session_start(&worktree);
        assert!(session_start_once(&Config::default(), &worktree, None).unwrap());
        release_session_start(&worktree);
    }

    #[test]
    fn failed_session_end_worker_spawn_preserves_end_for_destroy() {
        let _state = crate::testenv::IsolatedState::new();
        let (_td, worktree) = unique_tmp("session-end-spawn-failure");
        let repo = worktree.parent().unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        let started = repo.join("deferred-session-end-ran");
        let mut cfg = Config::default();
        cfg.hooks.session_end = vec![thegn_core::hooks::HookEntry::Spec(
            thegn_core::hooks::HookEntrySpec {
                command: format!("printf ended > {}", started.display()),
                wait: Some(true),
                timeout_secs: Some(5),
                on_failure: Some(thegn_core::hooks::HookFailure::Warn),
            },
        )];
        let key = session_key(&worktree);
        session_runtime()
            .lock()
            .expect("session runtime mutex poisoned")
            .latches
            .insert(key);
        let error = session_end_once_with(&worktree, |guard| {
            drop(guard);
            Err(std::io::Error::other("injected thread failure"))
        })
        .expect_err("injected session-end worker failure must propagate");
        assert!(error.to_string().contains("injected thread failure"));

        end_session_before_destroy(&cfg, repo, &worktree, "feature", "repo", None);
        assert!(started.exists(), "destroy did not consume the deferred end");
        assert!(session_start_once(&cfg, &worktree, None).unwrap());
        release_session_start(&worktree);
    }

    #[test]
    fn closing_a_worktree_releases_the_session_latch_for_reopen() {
        let worktree = std::env::temp_dir().join(format!(
            "tg-lifecycle-session-close-{}-{}",
            std::process::id(),
            thegn_core::util::now()
        ));
        assert!(session_start_once(&Config::default(), &worktree, None).unwrap());
        assert!(session_end_once(&Config::default(), &worktree, None).unwrap());
        assert!(session_start_once(&Config::default(), &worktree, None).unwrap());
        release_session_start(&worktree);
    }

    #[test]
    fn lifecycle_worker_spawn_failures_release_claims_and_surface_errors() {
        let worktree = std::env::temp_dir().join(format!(
            "tg-lifecycle-spawn-failure-{}-{}",
            std::process::id(),
            thegn_core::util::now()
        ));
        let key = session_key(&worktree);
        session_runtime()
            .lock()
            .expect("session runtime mutex poisoned")
            .latches
            .insert(key.clone());
        let error =
            finish_session_start_spawn(&key, Err(std::io::Error::other("injected thread failure")))
                .expect_err("the session-start scheduling failure must propagate");
        assert!(error.to_string().contains("injected thread failure"));
        assert!(
            !session_runtime()
                .lock()
                .expect("session runtime mutex poisoned")
                .latches
                .contains(&key)
        );

        assert!(try_claim_destroy_path(&worktree));
        let error = release_destroy_claim_on_spawn_failure(
            &worktree,
            Err(std::io::Error::other("injected destroy failure")),
        )
        .expect_err("the destroy scheduling failure must propagate");
        assert!(error.to_string().contains("injected destroy failure"));
        assert!(try_claim_destroy_path(&worktree));
        release_destroy_path(&worktree);

        session_runtime()
            .lock()
            .expect("session runtime mutex poisoned")
            .latches
            .insert(key.clone());
        let guard = claim_session_end(&key).expect("session end should be claimed");
        drop(guard); // Builder::spawn drops its closure and guard on failure.
        assert!(
            !session_runtime()
                .lock()
                .expect("session runtime mutex poisoned")
                .ending
                .contains_key(&key)
        );

        let report = spawn_failure_report(
            HookEvent::PostCreate,
            std::io::Error::other("injected post-create failure"),
        );
        assert!(report.blocked());
        assert!(report.message().contains("injected post-create failure"));
    }

    /// A repo at `base/repo` with a linked worktree `base/feature` on branch
    /// `feature`, plus a `sleep` running in that worktree in its own group.
    fn feature_worktree_with_sleep(base: &Path) -> (PathBuf, PathBuf, std::process::Child) {
        let root = base.join("repo");
        let worktree = base.join("feature");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "test"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        git(&root, &["commit", "--allow-empty", "-q", "-m", "base"]);
        let wt = worktree.to_str().unwrap();
        git(&root, &["worktree", "add", "-q", "-b", "feature", wt]);
        let mut sleep = std::process::Command::new("sleep");
        sleep.arg("60").current_dir(&worktree);
        let (child, _group) = crate::platform::spawn_grouped(&mut sleep).unwrap();
        (root, worktree, child)
    }

    fn exited_within(child: &mut std::process::Child, limit: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + limit;
        while std::time::Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn explicit_rm_refuses_a_dirty_local_worktree_before_ending_its_session() {
        if !cfg!(unix) {
            return;
        }
        let _state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let (root, worktree, mut sleep) = feature_worktree_with_sleep(base.path());
        let dirty = worktree.join("notes.txt");
        std::fs::write(&dirty, "keep this file\n").unwrap();
        let session_marker = base.path().join("session-end-ran");
        let pre_destroy_marker = base.path().join("pre-destroy-ran");
        let hook = |marker: &Path| {
            thegn_core::hooks::HookEntry::Spec(thegn_core::hooks::HookEntrySpec {
                command: format!("printf x > {}", marker.display()),
                wait: Some(true),
                timeout_secs: Some(10),
                on_failure: Some(thegn_core::hooks::HookFailure::Warn),
            })
        };
        let mut cfg = Config::default();
        cfg.hooks.session_end = vec![hook(&session_marker)];
        cfg.hooks.pre_destroy = vec![hook(&pre_destroy_marker)];
        session_runtime()
            .lock()
            .expect("session runtime mutex poisoned")
            .latches
            .insert(session_key(&worktree));
        register_pane_stops(&worktree, vec![PaneStop::Group(sleep.id())]);

        let (success, message) = destroy_one_with_file_sync_discard(
            &cfg,
            &root,
            &worktree,
            "feature",
            "repo",
            false,
            false,
            HookExecutionMode::User,
            false,
            false,
            None,
        );

        assert!(!success, "dirty removal must be refused");
        assert!(message.contains("uncommitted changes"), "{message}");
        assert!(message.contains("notes.txt"), "{message}");
        assert!(!session_marker.exists() && !pre_destroy_marker.exists());
        assert!(worktree.exists() && dirty.exists());
        assert!(sleep.try_wait().unwrap().is_none());
        assert!(thegn_core::worktree::branch_exists(&root, "feature"));
        let _ = sleep.kill(); // best-effort: test cleanup
        #[expect(clippy::disallowed_methods)]
        let _ = sleep.wait(); // best-effort: reap the killed sleep
    }

    #[test]
    fn forced_rm_still_discards_a_dirty_local_worktree() {
        if !cfg!(unix) {
            return;
        }
        let _state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let (root, worktree, mut sleep) = feature_worktree_with_sleep(base.path());
        std::fs::write(worktree.join("notes.txt"), "discard this file\n").unwrap();
        register_pane_stops(&worktree, vec![PaneStop::Group(sleep.id())]);

        let (success, message) = destroy_one(
            &Config::default(),
            &root,
            &worktree,
            "feature",
            "repo",
            false,
            false,
            HookExecutionMode::Force,
            None,
        );

        assert!(success, "forced destroy failed: {message}");
        assert!(!worktree.exists());
        assert!(thegn_core::worktree::branch_exists(&root, "feature"));
        #[expect(clippy::disallowed_methods)]
        let _ = sleep.wait(); // reap the process stopped during forced removal
    }

    #[test]
    fn explicit_rm_of_a_clean_worktree_is_unchanged() {
        if !cfg!(unix) {
            return;
        }
        let _state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let (root, worktree, mut sleep) = feature_worktree_with_sleep(base.path());
        register_pane_stops(&worktree, vec![PaneStop::Group(sleep.id())]);

        let (success, message) = destroy_one(
            &Config::default(),
            &root,
            &worktree,
            "feature",
            "repo",
            false,
            false,
            HookExecutionMode::User,
            None,
        );

        assert!(success, "clean destroy failed: {message}");
        assert!(!worktree.exists());
        assert!(thegn_core::worktree::branch_exists(&root, "feature"));
        assert!(exited_within(&mut sleep, std::time::Duration::from_secs(5)));
    }

    #[test]
    fn destroy_stops_the_worktrees_programs_before_deleting_it() {
        if !cfg!(unix) {
            return;
        }
        let _state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let (root, worktree, mut sleep) = feature_worktree_with_sleep(base.path());
        register_pane_stops(&worktree, vec![PaneStop::Group(sleep.id())]);

        let (success, message) = destroy_one(
            &Config::default(),
            &root,
            &worktree,
            "feature",
            "repo",
            false,
            false,
            HookExecutionMode::Force,
            None,
        );

        assert!(success, "destroy failed: {message}");
        assert!(
            exited_within(&mut sleep, std::time::Duration::from_secs(5)),
            "the worktree's program outlived its removal"
        );
        assert!(!worktree.exists(), "the worktree folder must be gone");
        assert!(thegn_core::worktree::branch_exists(&root, "feature"));
        assert!(take_pane_stops(&worktree).is_empty());
    }

    #[test]
    fn keep_files_delete_refuses_a_checkout_whose_registration_does_not_verify() {
        if !cfg!(unix) {
            return;
        }
        let _state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let (root, worktree, mut sleep) = feature_worktree_with_sleep(base.path());
        let _ = sleep.kill(); // best-effort: the program is not part of this test
        #[expect(clippy::disallowed_methods)]
        let _ = sleep.wait(); // best-effort: reap the killed sleep
        // Git still lists the checkout, but its `.git` marker is not the one Git
        // wrote: nobody can say which instance owns it, so nothing is touched.
        let marker = worktree.join(".git");
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        std::fs::write(marker.join("keep"), "x").unwrap();

        let (success, message) = destroy_one(
            &Config::default(),
            &root,
            &worktree,
            "feature",
            "repo",
            true,
            false,
            HookExecutionMode::Force,
            None,
        );

        assert!(!success, "an unverified checkout must not report success");
        assert!(
            message.contains("could not verify the worktree registration")
                && message.contains("Nothing was closed"),
            "the status must name the cause and that nothing changed: {message}"
        );
        assert!(worktree.exists() && marker.join("keep").exists());
    }

    #[test]
    fn destroy_refuses_main_and_locked_worktrees_without_stopping_anything() {
        if !cfg!(unix) {
            return;
        }
        let _state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let (root, worktree, mut sleep) = feature_worktree_with_sleep(base.path());
        let wt = worktree.to_str().unwrap();
        git(&root, &["worktree", "lock", "--reason", "in use", wt]);
        let destroy = |target: &Path| {
            register_pane_stops(target, vec![PaneStop::Group(sleep.id())]);
            destroy_one(
                &Config::default(),
                &root,
                target,
                "feature",
                "repo",
                false,
                false,
                HookExecutionMode::Force,
                None,
            )
        };

        let (locked_ok, locked) = destroy(&worktree);
        let (main_ok, main) = destroy(&root);

        assert!(
            !locked_ok && locked.contains("is locked (in use)"),
            "{locked}"
        );
        assert!(!main_ok && main.contains("main checkout"), "{main}");
        assert!(worktree.exists() && root.join(".git").is_dir());
        assert!(thegn_core::worktree::branch_exists(&root, "feature"));
        assert!(
            sleep.try_wait().unwrap().is_none(),
            "a refused delete must not stop the worktree's programs"
        );
        assert!(take_pane_stops(&worktree).is_empty() && take_pane_stops(&root).is_empty());
        let _ = sleep.kill(); // best-effort: test cleanup: the sleep is still running
        #[expect(clippy::disallowed_methods)]
        let _ = sleep.wait(); // best-effort: test cleanup: reap the killed sleep
    }

    #[test]
    fn destroy_waits_for_detached_session_end_before_removing_worktree() {
        let _state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("repo");
        let worktree = base.path().join("feature");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "test"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("file"), "base\n").unwrap();
        git(&root, &["add", "file"]);
        git(&root, &["commit", "-q", "-m", "base"]);
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                worktree.to_str().unwrap(),
            ],
        );

        let started = base.path().join("session-end-started");
        let release = base.path().join("release-session-end");
        let mut cfg = Config::default();
        cfg.hooks.session_end = vec![thegn_core::hooks::HookEntry::Spec(
            thegn_core::hooks::HookEntrySpec {
                command: format!(
                    "printf started > {}; while [ ! -e {} ]; do sleep 0.01; done",
                    started.display(),
                    release.display()
                ),
                wait: Some(false),
                timeout_secs: Some(60),
                on_failure: Some(thegn_core::hooks::HookFailure::Warn),
            },
        )];
        let key = session_key(&worktree);
        session_runtime()
            .lock()
            .expect("session runtime mutex poisoned")
            .latches
            .insert(key);
        assert!(session_end_once(&cfg, &worktree, None).unwrap());

        let hook_deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !started.exists() && std::time::Instant::now() < hook_deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(started.exists(), "session_end hook did not start");

        let (tx, rx) = std::sync::mpsc::channel();
        let destroy_cfg = cfg.clone();
        let destroy_root = root.clone();
        let destroy_worktree = worktree.clone();
        std::thread::spawn(move || {
            let result = destroy_one(
                &destroy_cfg,
                &destroy_root,
                &destroy_worktree,
                "feature",
                "repo",
                false,
                false,
                HookExecutionMode::Force,
                None,
            );
            tx.send(result).unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(150))
                .is_err(),
            "destroy completed while session_end still owned the cwd"
        );
        assert!(worktree.exists());

        std::fs::write(&release, "release\n").unwrap();
        let (success, message) = rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("destroy should resume after session_end completion");
        assert!(success, "destroy failed: {message}");
        assert!(!worktree.exists());
    }

    #[test]
    fn waiting_post_create_failure_blocks_create_pipeline() {
        let _state = crate::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.hooks.post_create = vec![thegn_core::hooks::HookEntry::Spec(
            thegn_core::hooks::HookEntrySpec {
                command: "exit 9".into(),
                wait: Some(true),
                timeout_secs: Some(2),
                on_failure: Some(thegn_core::hooks::HookFailure::Block),
            },
        )];

        let report = schedule_post_create(
            &cfg,
            dir.path(),
            dir.path(),
            "feature",
            "workspace",
            None,
            None,
        )
        .expect_err("a blocking wait hook must stop creation");
        assert!(report.blocked());
        assert!(report.message().contains("hook failed"));
    }

    #[test]
    fn rollback_removes_branch_when_add_left_no_checkout() {
        let _state = crate::testenv::IsolatedState::new();
        let root = std::env::temp_dir().join(format!(
            "tg-lifecycle-rollback-repo-{}-{}",
            std::process::id(),
            thegn_core::util::now()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "test"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("file"), "base\n").unwrap();
        git(&root, &["add", "file"]);
        git(&root, &["commit", "-q", "-m", "base"]);
        git(&root, &["branch", "partial", "main"]);

        let missing = root.join("missing");
        let result = rollback_remove(&Config::default(), &root, &missing, "partial");

        assert!(result.is_ok(), "rollback failed: {result:?}");
        assert!(!thegn_core::worktree::branch_exists(&root, "partial"));
    }

    #[test]
    fn add_failure_preserves_primary_error_after_force_cleanup() {
        let _state = crate::testenv::IsolatedState::new();
        let root = std::env::temp_dir().join(format!(
            "tg-lifecycle-add-repo-{}-{}",
            std::process::id(),
            thegn_core::util::now()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "test"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("file"), "base\n").unwrap();
        git(&root, &["add", "file"]);
        git(&root, &["commit", "-q", "-m", "base"]);
        git(&root, &["branch", "partial", "main"]);

        let error = create_failure_with_add_state(
            "git worktree add failed: partial checkout",
            &Config::default(),
            &root,
            &root.join("missing"),
            "partial",
            true,
            HookExecutionMode::Force,
        );

        assert!(error.contains("git worktree add failed: partial checkout"));
        assert!(!thegn_core::worktree::branch_exists(&root, "partial"));

        git(&root, &["branch", "preexisting", "main"]);
        let result = rollback_remove_with_branch_created(
            &Config::default(),
            &root,
            &root.join("missing-preexisting"),
            "preexisting",
            false,
            HookExecutionMode::Force,
        );
        assert!(result.is_ok(), "rollback failed: {result:?}");
        assert!(thegn_core::worktree::branch_exists(&root, "preexisting"));
    }

    #[test]
    fn rollback_reports_an_unverifiable_speculative_branch() {
        let _state = crate::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let result = rollback_remove_with_branch_created(
            &Config::default(),
            dir.path(),
            &dir.path().join("missing"),
            "partial",
            true,
            HookExecutionMode::Force,
        );
        let Err(message) = result else {
            panic!("rollback unexpectedly succeeded for an unverifiable repository");
        };
        assert!(
            message.contains("could not verify speculative branch partial"),
            "{message}"
        );
        assert!(message.contains("not a git repository"), "{message}");
    }

    fn completion_test_session() -> crate::session::Session {
        crate::session::Session {
            id: "repo".into(),
            worktrees: vec![crate::session::WorktreeGroup::new(
                "repo/feature",
                crate::session::GroupKind::Branch,
                "/tmp/repo-feature",
            )],
            active: 0,
        }
    }

    fn apply_test_completion(
        completion: LifecycleCompletion,
    ) -> (crate::session::Session, crate::chrome::FrameModel) {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        let mut session = completion_test_session();
        let mut model = crate::chrome::FrameModel::default();
        let mut sb = crate::run::SidebarState::default();
        assert!(apply_completions_from(
            vec![completion],
            &mut session,
            &mut panes,
            &mut model,
            &mut sb,
        ));
        (session, model)
    }

    #[test]
    fn workspace_removal_completion_queues_drawer_eviction() {
        use crate::drawer_state::{DrawerPoolKey, DrawerRuntime};
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        let mut runtime = DrawerRuntime::default();
        let key = DrawerPoolKey::worktree(
            Path::new("/tmp/repo-feature"),
            thegn_core::config_drawer::FILES_OCCUPANT_ID,
        );
        runtime.pool.stash_key(key.clone(), 21, 8, &mut panes);
        assert!(runtime.pool.contains_key(&key));

        let (session, _) = apply_test_completion(LifecycleCompletion::WorkspaceDelete {
            repo_path: "/tmp/repo".into(),
            slug: "repo".into(),
            path: "/tmp/repo-feature".into(),
            success: true,
            message: String::new(),
        });
        assert!(session.worktrees.is_empty());

        assert!(runtime.drain_evictions(&mut panes));
        assert!(!runtime.pool.contains_key(&key));
    }

    #[test]
    fn successful_completion_variants_reconcile_without_loop_io() {
        let (session, model) = apply_test_completion(LifecycleCompletion::WorktreeDelete {
            group_name: "repo/feature".into(),
            path: "/tmp/repo-feature".into(),
            success: true,
            message: String::new(),
        });
        assert!(session.worktrees.is_empty());
        assert_eq!(model.status, "Deleted worktree /tmp/repo-feature");

        let (session, _) = apply_test_completion(LifecycleCompletion::WorkspaceDelete {
            repo_path: "/tmp/repo".into(),
            slug: "repo".into(),
            path: "/tmp/repo-feature".into(),
            success: true,
            message: String::new(),
        });
        assert!(session.worktrees.is_empty());

        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        let mut session = completion_test_session();
        let mut model = crate::chrome::FrameModel {
            sidebar_workspaces: vec![("repo".into(), "repo".into(), "repo".into(), "repo".into())],
            ..Default::default()
        };
        let mut sb = crate::run::SidebarState::default();
        assert!(apply_completions_from(
            vec![LifecycleCompletion::WorkspaceDeleteFinished {
                repo_path: "repo".into(),
                slug: "repo".into(),
                failed_paths: Vec::new(),
            }],
            &mut session,
            &mut panes,
            &mut model,
            &mut sb,
        ));
        assert!(session.worktrees.is_empty());
        assert!(model.sidebar_workspaces.is_empty());
    }

    #[test]
    fn workspace_completion_prunes_only_successful_parked_paths() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        panes.insert_test_pane(40);
        panes.insert_test_pane(41);
        let mut removed = crate::session::WorktreeGroup::new(
            "lib/removed",
            crate::session::GroupKind::Home,
            "/repo/removed",
        );
        removed.tabs[0].center = crate::center::CenterTree::Leaf(40);
        let mut refused = crate::session::WorktreeGroup::new(
            "lib/refused",
            crate::session::GroupKind::Branch,
            "/repo/refused",
        );
        refused.tabs[0].center = crate::center::CenterTree::Leaf(41);
        let mut workspace_pool = crate::workspace_pool::WorkspacePool::default();
        workspace_pool.stash(
            "repo".into(),
            crate::workspace_pool::ResidentWorkspace {
                worktrees: vec![removed, refused],
                active: 0,
            },
            &mut panes,
        );
        let mut session = completion_test_session();
        let mut model = crate::chrome::FrameModel::default();
        let mut sb = crate::run::SidebarState::default();

        apply_completion_batch(
            vec![
                LifecycleCompletion::WorkspaceDelete {
                    repo_path: "/repo".into(),
                    slug: "lib".into(),
                    path: "/repo/removed".into(),
                    success: true,
                    message: String::new(),
                },
                LifecycleCompletion::WorkspaceDelete {
                    repo_path: "/repo".into(),
                    slug: "lib".into(),
                    path: "/repo/refused".into(),
                    success: false,
                    message: "locked".into(),
                },
                LifecycleCompletion::WorkspaceDeleteFinished {
                    repo_path: "/repo".into(),
                    slug: "lib".into(),
                    failed_paths: vec!["/repo/refused".into()],
                },
            ],
            &mut session,
            &mut panes,
            &mut workspace_pool,
            &mut model,
            &mut sb,
            None,
        );

        let parked: Vec<_> = workspace_pool
            .resident_groups()
            .map(|group| group.name.as_str())
            .collect();
        assert_eq!(parked, ["lib/refused"]);
        assert!(!panes.table.contains_key(&40));
        assert!(panes.table.contains_key(&41));
        assert!(model.status.contains("kept"));
    }

    #[test]
    fn delete_completion_drops_the_registry_ghost_even_when_the_group_was_already_reaped() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        let mut session = completion_test_session();
        session.worktrees.clear();
        let mut model = crate::chrome::FrameModel {
            sidebar_db_worktrees: vec![crate::sidebar::DbWorktree {
                slug: "repo".into(),
                branch: "feature".into(),
                repo_path: "/tmp/repo".into(),
                tab_name: "repo/feature".into(),
                path: "/tmp/repo-feature".into(),
                folder_id: None,
                sandbox_backend: None,
                env_name: None,
                sandbox_profile: None,
                env_degraded: false,
                external: false,
                folder_gone: false,
            }],
            ..Default::default()
        };
        let mut sb = crate::run::SidebarState::default();

        assert!(
            apply_completion_batch(
                vec![LifecycleCompletion::WorktreeDelete {
                    group_name: "repo/feature".into(),
                    path: "/tmp/repo-feature".into(),
                    success: true,
                    message: String::new(),
                }],
                &mut session,
                &mut panes,
                &mut crate::workspace_pool::WorkspacePool::default(),
                &mut model,
                &mut sb,
                None,
            )
            .changed
        );
        assert!(model.sidebar_db_worktrees.is_empty());
        assert_eq!(sb.recently_deleted.get("/tmp/repo-feature"), Some(&None));
    }

    #[test]
    fn partial_workspace_delete_drops_the_removed_worktrees_registry_ghost() {
        let row = |path: &str, branch: &str| crate::sidebar::DbWorktree {
            slug: "repo".into(),
            branch: branch.into(),
            repo_path: "/tmp/repo".into(),
            tab_name: format!("repo/{branch}"),
            path: path.into(),
            folder_id: None,
            sandbox_backend: None,
            env_name: None,
            sandbox_profile: None,
            env_degraded: false,
            external: false,
            folder_gone: false,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        let mut session = completion_test_session();
        let mut model = crate::chrome::FrameModel {
            sidebar_db_worktrees: vec![
                row("/tmp/repo-feature", "feature"),
                row("/tmp/repo-stuck", "stuck"),
            ],
            ..Default::default()
        };
        let mut sb = crate::run::SidebarState::default();

        assert!(apply_completions_from(
            vec![
                LifecycleCompletion::WorkspaceDelete {
                    repo_path: "/tmp/repo".into(),
                    slug: "repo".into(),
                    path: "/tmp/repo-feature".into(),
                    success: true,
                    message: "removed".into(),
                },
                LifecycleCompletion::WorkspaceDelete {
                    repo_path: "/tmp/repo".into(),
                    slug: "repo".into(),
                    path: "/tmp/repo-stuck".into(),
                    success: false,
                    message: "worktree is locked; run `git worktree unlock` first".into(),
                },
                LifecycleCompletion::WorkspaceDeleteFinished {
                    repo_path: "/tmp/repo".into(),
                    slug: "repo".into(),
                    failed_paths: vec![
                        "/tmp/repo-stuck: worktree is locked; run `git worktree unlock` first"
                            .into(),
                    ],
                },
            ],
            &mut session,
            &mut panes,
            &mut model,
            &mut sb,
        ));

        assert!(session.worktrees.is_empty());
        let kept: Vec<&str> = model
            .sidebar_db_worktrees
            .iter()
            .map(|w| w.path.as_str())
            .collect();
        assert_eq!(
            kept,
            ["/tmp/repo-stuck"],
            "only the worktree that failed to delete keeps its row"
        );
        assert_eq!(sb.recently_deleted.get("/tmp/repo-feature"), Some(&None));
        assert!(!sb.recently_deleted.contains_key("/tmp/repo-stuck"));
        assert!(
            model.status.contains("Workspace 'repo' kept"),
            "{}",
            model.status
        );

        // A delayed adoption worker can still return the registry snapshot it
        // read before the successful removal. The completion tombstone must
        // keep that row out while preserving the failed sibling.
        let mut stale_registry_snapshot = vec![
            row("/tmp/repo-feature", "feature"),
            row("/tmp/repo-stuck", "stuck"),
        ];
        sb.filter_recently_deleted(&mut stale_registry_snapshot);
        assert_eq!(
            stale_registry_snapshot
                .iter()
                .map(|worktree| worktree.path.as_str())
                .collect::<Vec<_>>(),
            ["/tmp/repo-stuck"]
        );
    }

    #[test]
    fn removing_the_active_workspace_lands_on_the_next_remaining_one() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        let mut session = completion_test_session();
        let mut model = crate::chrome::FrameModel {
            sidebar_workspaces: vec![
                ("repo".into(), "repo".into(), "repo".into(), "repo".into()),
                ("lib".into(), "lib".into(), "repo".into(), "/r/lib".into()),
            ],
            ..Default::default()
        };
        let mut sb = crate::run::SidebarState::default();

        let applied = apply_completion_batch(
            vec![LifecycleCompletion::WorkspaceDeleteFinished {
                repo_path: "repo".into(),
                slug: "repo".into(),
                failed_paths: Vec::new(),
            }],
            &mut session,
            &mut panes,
            &mut crate::workspace_pool::WorkspacePool::default(),
            &mut model,
            &mut sb,
            None,
        );

        assert!(applied.changed);
        assert_eq!(applied.land_on.as_deref(), Some("/r/lib"));
        assert!(session.id.is_empty());
    }

    #[test]
    fn removing_another_workspace_queues_no_landing() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        let mut session = completion_test_session();
        let mut model = crate::chrome::FrameModel {
            sidebar_workspaces: vec![
                ("repo".into(), "repo".into(), "repo".into(), "repo".into()),
                ("lib".into(), "lib".into(), "repo".into(), "/r/lib".into()),
            ],
            ..Default::default()
        };
        let mut sb = crate::run::SidebarState::default();

        let applied = apply_completion_batch(
            vec![LifecycleCompletion::WorkspaceDeleteFinished {
                repo_path: "/r/lib".into(),
                slug: "lib".into(),
                failed_paths: Vec::new(),
            }],
            &mut session,
            &mut panes,
            &mut crate::workspace_pool::WorkspacePool::default(),
            &mut model,
            &mut sb,
            None,
        );

        assert!(applied.changed);
        assert_eq!(applied.land_on, None);
        assert_eq!(session.id, "repo");
    }

    #[test]
    fn removing_the_last_workspace_queues_no_landing() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        let mut session = completion_test_session();
        let mut model = crate::chrome::FrameModel {
            sidebar_workspaces: vec![("repo".into(), "repo".into(), "repo".into(), "repo".into())],
            ..Default::default()
        };
        let mut sb = crate::run::SidebarState::default();

        let applied = apply_completion_batch(
            vec![LifecycleCompletion::WorkspaceDeleteFinished {
                repo_path: "repo".into(),
                slug: "repo".into(),
                failed_paths: Vec::new(),
            }],
            &mut session,
            &mut panes,
            &mut crate::workspace_pool::WorkspacePool::default(),
            &mut model,
            &mut sb,
            None,
        );

        assert!(applied.changed);
        assert_eq!(applied.land_on, None);
        assert!(session.id.is_empty());
    }

    #[test]
    fn add_failure_journal_refusal_runs_no_rollback() {
        let worktree = tempfile::tempdir().unwrap();
        let sentinel = worktree.path().join("sentinel");
        std::fs::write(&sentinel, b"preserve").unwrap();
        let add = thegn_core::worktree::AddError {
            message: "rename journal pending".into(),
            branch_created: false,
            destination_preexisted: false,
            lock_unavailable: false,
            rename_journal_pending: true,
            branch_probe_failed: false,
        };

        let result = create_failure_after_add(
            "create failed",
            &Config::default(),
            Path::new("/not-a-git-repository"),
            worktree.path(),
            "feat",
            &add,
        );

        assert!(result.ends_with("nothing was created, so nothing was rolled back"));
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"preserve");
    }

    #[test]
    fn add_failure_branch_probe_refusal_runs_no_rollback() {
        let worktree = tempfile::tempdir().unwrap();
        let sentinel = worktree.path().join("sentinel");
        std::fs::write(&sentinel, b"preserve").unwrap();
        let add = thegn_core::worktree::AddError {
            message: "branch probe failed".into(),
            branch_created: false,
            destination_preexisted: false,
            lock_unavailable: false,
            rename_journal_pending: false,
            branch_probe_failed: true,
        };

        let result = create_failure_after_add(
            "create failed",
            &Config::default(),
            Path::new("/not-a-git-repository"),
            worktree.path(),
            "feat",
            &add,
        );

        assert!(result.ends_with("nothing was created, so nothing was rolled back"));
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"preserve");
    }

    #[test]
    fn hook_thread_names_fit_the_comm_limit_and_are_distinct() {
        let names = HookEvent::ALL.map(hook_thread_name);
        for name in names {
            assert!(name.starts_with("thegn-"));
            assert!(name.len() <= 15);
        }
        let distinct: std::collections::BTreeSet<_> = names.into_iter().collect();
        assert_eq!(distinct.len(), 6);
    }

    #[test]
    fn teardown_selection_refuses_an_unreadable_selection() {
        let Err(message) = teardown_selection(Err(anyhow::anyhow!("database is locked"))) else {
            panic!("unreadable selection must refuse runtime teardown");
        };

        assert!(message.contains("could not be read"));
        assert!(message.contains("database is locked"));
        assert!(message.contains("refused"));
    }

    #[test]
    fn teardown_selection_passes_a_read_through() {
        assert_eq!(teardown_selection(Ok(None)), Ok(None));
        assert_eq!(
            teardown_selection(Ok(Some("box".into()))),
            Ok(Some("box".into()))
        );
    }

    #[test]
    fn destroy_location_refuses_when_the_database_cannot_be_opened() {
        let state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(state.state_home().join("thegn/thegn.db")).unwrap();

        let result = destroy_location(None, Path::new("/wt/x"));
        assert!(matches!(result, Err(message)
            if message.contains("nothing was removed") && message.contains("/wt/x")));

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let worktree = dir.path().join("worktree");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        let (success, message) = destroy_one_checked(
            &Config::default(),
            &root,
            &worktree,
            "feature",
            "repo",
            false,
            false,
            HookExecutionMode::Force,
            None,
            &|| Err("guard must not run before location resolution".into()),
            None,
            None,
        );
        assert!(!success);
        assert!(message.contains("cannot read where"));
        assert!(message.contains("nothing was removed"));
        assert!(worktree.exists());
    }

    #[test]
    fn destroy_location_refuses_an_unrecognised_recorded_location() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("t.db")).unwrap();
        db.put_worktree("tab", "/repo", "/wt/x", "feat", Some("garbage"), None)
            .unwrap();

        let result = destroy_location(Some(&db), Path::new("/wt/x"));
        assert!(matches!(result, Err(message)
            if message.contains("unrecognised worktree location")));
    }

    #[test]
    fn destroy_location_resolves_recorded_and_absent_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("t.db")).unwrap();

        assert!(matches!(
            destroy_location(Some(&db), Path::new("/wt/none")),
            Ok(thegn_core::remote::GitLoc::Local(_))
        ));
        db.put_worktree("local", "/repo", "/wt/local", "feat", Some("local"), None)
            .unwrap();
        assert!(matches!(
            destroy_location(Some(&db), Path::new("/wt/local")),
            Ok(thegn_core::remote::GitLoc::Local(_))
        ));

        let control_prefix = vec!["sprite".to_string(), "exec".to_string()];
        let recorded =
            thegn_core::remote::GitLoc::provider_db_string(&control_prefix, "/workspace");
        db.put_worktree(
            "provider",
            "/repo",
            "/wt/provider",
            "feat",
            Some(&recorded),
            None,
        )
        .unwrap();
        let location = destroy_location(Some(&db), Path::new("/wt/provider")).unwrap();
        assert!(location.is_remote());
        assert_eq!(location.path(), "/workspace");
    }

    #[test]
    fn missing_worktree_shortcut_propagates_stat_errors_and_refuses_remote_locations() {
        use thegn_core::store::WorkspaceStore;
        let base = tempfile::tempdir().unwrap();
        let worktree = base.path().join("missing");
        let stat_error = missing_local_worktree_with(None, &worktree, || {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected stat failure",
            ))
        })
        .expect_err("a stat failure must not authorize registry cleanup");
        assert!(stat_error.contains("injected stat failure"));

        let db = Db::open_at(&base.path().join("t.db")).unwrap();
        let control_prefix = vec!["sprite".to_string(), "exec".to_string()];
        let location =
            thegn_core::remote::GitLoc::provider_db_string(&control_prefix, "/workspace");
        db.put_worktree(
            "provider",
            "/repo",
            &worktree.to_string_lossy(),
            "feat",
            Some(&location),
            None,
        )
        .unwrap();
        let error = missing_local_worktree(Some(&db), &worktree)
            .expect_err("an absent remote checkout cannot use local prune shortcut");
        assert!(error.contains("not a local checkout"));
    }

    #[test]
    fn destroy_one_refuses_before_removal_when_the_location_is_unrecognised() {
        let _state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("repo");
        let worktree = base.path().join("feature");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "test"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("file"), "base\n").unwrap();
        git(&root, &["add", "file"]);
        git(&root, &["commit", "-q", "-m", "base"]);
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                worktree.to_str().unwrap(),
            ],
        );
        let db = Db::open().unwrap();
        db.put_worktree(
            "feature",
            root.to_str().unwrap(),
            worktree.to_str().unwrap(),
            "feature",
            Some("garbage"),
            None,
        )
        .unwrap();
        let hook_marker = base.path().join("pre-destroy-ran");
        let mut cfg = Config::default();
        cfg.hooks.pre_destroy = vec![thegn_core::hooks::HookEntry::Spec(
            thegn_core::hooks::HookEntrySpec {
                command: format!("touch {}", hook_marker.display()),
                wait: Some(true),
                timeout_secs: Some(5),
                on_failure: Some(thegn_core::hooks::HookFailure::Warn),
            },
        )];

        let (success, message) = destroy_one(
            &cfg,
            &root,
            &worktree,
            "feature",
            "repo",
            false,
            false,
            HookExecutionMode::Force,
            Some(&db),
        );

        assert!(!success);
        assert!(message.contains("unrecognised worktree location"));
        assert!(worktree.exists());
        assert!(!hook_marker.exists(), "pre-destroy hook ran before refusal");
    }
}

#[cfg(test)]
mod landing_tests {
    //! Where focus and the sidebar cursor land when a delete's worker
    //! completes. The fixture's session order (home, alpha, zeta, mid) differs
    //! from its name-sorted display order (home, alpha, mid, zeta), which is
    //! exactly what made the old slot-based landing read as a random jump.
    use super::{LifecycleCompletion, apply_completions_from};
    use crate::chrome::FrameModel;
    use crate::run::SidebarState;
    use crate::session::{GroupKind, Session, WorktreeGroup};

    fn tree(active: usize) -> (Session, FrameModel, SidebarState) {
        let session = Session {
            id: "/tmp/app".into(),
            worktrees: vec![
                WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
                WorktreeGroup::new("app/alpha", GroupKind::Branch, "/tmp/app-alpha"),
                WorktreeGroup::new("app/zeta", GroupKind::Branch, "/tmp/app-zeta"),
                WorktreeGroup::new("app/mid", GroupKind::Branch, "/tmp/app-mid"),
            ],
            active,
        };
        let mut model = crate::hydrate::build_initial_model(&session, None);
        let mut sb = SidebarState::default();
        sb.view.sort = crate::sidebar::SortMode::Name;
        crate::run::refresh_tab_model(&mut model, &session, &mut sb);
        assert_eq!(
            worktree_paths(&model),
            [
                "/tmp/app",
                "/tmp/app-alpha",
                "/tmp/app-mid",
                "/tmp/app-zeta"
            ],
            "fixture: display order must differ from session order"
        );
        (session, model, sb)
    }

    fn worktree_paths(model: &FrameModel) -> Vec<&str> {
        model
            .sidebar_rows
            .iter()
            .filter(|r| r.visible && r.kind == crate::sidebar::RowKind::Worktree)
            .filter_map(|r| r.worktree_path.as_deref())
            .collect()
    }

    fn focus_cursor_on(model: &mut FrameModel, sb: &mut SidebarState, path: &str) {
        sb.focused = true;
        sb.cursor = model
            .sidebar_rows
            .iter()
            .filter(|r| r.visible)
            .position(|r| r.worktree_path.as_deref() == Some(path))
            .expect("row on screen");
        sb.sync(model);
    }

    fn cursor_path(model: &FrameModel, sb: &SidebarState) -> Option<String> {
        model
            .sidebar_rows
            .iter()
            .filter(|r| r.visible)
            .nth(sb.cursor)
            .and_then(|r| r.worktree_path.clone())
    }

    fn delete(session: &mut Session, model: &mut FrameModel, sb: &mut SidebarState, name: &str) {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        let path = session
            .worktrees
            .iter()
            .find(|g| g.name == name)
            .map(|g| g.path.clone())
            .expect("group");
        assert!(apply_completions_from(
            vec![LifecycleCompletion::WorktreeDelete {
                group_name: name.into(),
                path,
                success: true,
                message: String::new(),
            }],
            session,
            &mut panes,
            model,
            sb,
        ));
    }

    fn active_name(session: &Session) -> &str {
        &session.active_group().expect("active group").name
    }

    #[test]
    fn deleting_the_active_worktree_lands_on_its_visual_neighbour() {
        // Session slot 1 would hand focus to `zeta`; on screen the next row
        // after `alpha` is `mid`.
        let (mut session, mut model, mut sb) = tree(1);
        delete(&mut session, &mut model, &mut sb, "app/alpha");
        assert_eq!(active_name(&session), "app/mid");
        assert_eq!(cursor_path(&model, &sb).as_deref(), Some("/tmp/app-mid"));
    }

    #[test]
    fn deleting_effective_active_with_stale_index_uses_visual_neighbour() {
        let (mut session, mut model, mut sb) = tree(usize::MAX);
        // Effective active is mid. Its next visual neighbour is zeta, but
        // removing its last session slot falls back to alpha without landing.
        session.worktrees.swap(1, 2);
        crate::run::refresh_tab_model(&mut model, &session, &mut sb);
        assert_eq!(active_name(&session), "app/mid");
        delete(&mut session, &mut model, &mut sb, "app/mid");
        assert_eq!(active_name(&session), "app/zeta");
        assert_eq!(cursor_path(&model, &sb).as_deref(), Some("/tmp/app-zeta"));
    }

    #[test]
    fn deleting_another_group_with_stale_index_preserves_effective_active() {
        let (mut session, mut model, mut sb) = tree(usize::MAX);
        delete(&mut session, &mut model, &mut sb, "app/alpha");
        assert_eq!(active_name(&session), "app/mid");
        assert!(session.active < session.worktrees.len());
    }

    #[test]
    fn mixed_batch_lands_on_failed_neighbour_independent_of_completion_order() {
        for reverse in [false, true] {
            let (mut session, mut model, mut sb) = tree(1);
            focus_cursor_on(&mut model, &mut sb, "/tmp/app-alpha");
            let mut completions = vec![
                LifecycleCompletion::WorktreeDelete {
                    group_name: "app/alpha".into(),
                    path: "/tmp/app-alpha".into(),
                    success: true,
                    message: String::new(),
                },
                LifecycleCompletion::WorktreeDelete {
                    group_name: "app/mid".into(),
                    path: "/tmp/app-mid".into(),
                    success: false,
                    message: "still in use".into(),
                },
                LifecycleCompletion::WorktreeDelete {
                    group_name: "app/zeta".into(),
                    path: "/tmp/app-zeta".into(),
                    success: true,
                    message: String::new(),
                },
            ];
            if reverse {
                completions.reverse();
            }
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            let mut panes = crate::panes::Panes::new(tx);
            assert!(apply_completions_from(
                completions,
                &mut session,
                &mut panes,
                &mut model,
                &mut sb,
            ));
            assert_eq!(active_name(&session), "app/mid");
            assert_eq!(cursor_path(&model, &sb).as_deref(), Some("/tmp/app-mid"));
            assert_eq!(worktree_paths(&model), ["/tmp/app", "/tmp/app-mid"]);
        }
    }

    #[test]
    fn deleting_active_without_visible_row_falls_back_to_workspace_home() {
        let (mut session, mut model, mut sb) = tree(1);
        sb.view.filter = "zeta".into();
        crate::run::refresh_tab_model(&mut model, &session, &mut sb);
        assert_eq!(worktree_paths(&model), ["/tmp/app-zeta"]);
        focus_cursor_on(&mut model, &mut sb, "/tmp/app-zeta");
        delete(&mut session, &mut model, &mut sb, "app/alpha");
        assert_eq!(active_name(&session), "app/home");
        assert_eq!(cursor_path(&model, &sb).as_deref(), Some("/tmp/app-zeta"));
    }

    #[test]
    fn deleting_the_last_row_lands_on_the_previous_one() {
        let (mut session, mut model, mut sb) = tree(2);
        delete(&mut session, &mut model, &mut sb, "app/zeta");
        assert_eq!(active_name(&session), "app/mid");
    }

    #[test]
    fn deleting_another_worktree_keeps_focus_and_moves_the_cursor_to_its_neighbour() {
        // The user is working in `home` and deletes `alpha` from the sidebar.
        // Focus must stay on `home`, and the cursor must stay where the user
        // was — on the row that replaced `alpha` — not jump to the top.
        let (mut session, mut model, mut sb) = tree(0);
        focus_cursor_on(&mut model, &mut sb, "/tmp/app-alpha");
        delete(&mut session, &mut model, &mut sb, "app/alpha");
        assert_eq!(active_name(&session), "app/home");
        assert_eq!(cursor_path(&model, &sb).as_deref(), Some("/tmp/app-mid"));
    }

    #[test]
    fn a_focused_cursor_on_the_last_deleted_row_steps_back_not_off_the_workspace() {
        let (mut session, mut model, mut sb) = tree(0);
        focus_cursor_on(&mut model, &mut sb, "/tmp/app-zeta");
        delete(&mut session, &mut model, &mut sb, "app/zeta");
        assert_eq!(active_name(&session), "app/home");
        assert_eq!(cursor_path(&model, &sb).as_deref(), Some("/tmp/app-mid"));
    }

    #[test]
    fn a_focused_cursor_elsewhere_stays_on_its_row() {
        let (mut session, mut model, mut sb) = tree(0);
        focus_cursor_on(&mut model, &mut sb, "/tmp/app-zeta");
        delete(&mut session, &mut model, &mut sb, "app/alpha");
        assert_eq!(active_name(&session), "app/home");
        assert_eq!(cursor_path(&model, &sb).as_deref(), Some("/tmp/app-zeta"));
    }

    #[test]
    fn optimistic_delete_hides_the_row_and_lands_once() {
        let (mut session, mut model, mut sb) = tree(1);
        let scheduled = ["/tmp/app-alpha".to_string()];
        assert!(crate::handlers::worktree_delete::begin_optimistic_delete(
            &mut session,
            &mut model,
            &mut sb,
            &scheduled,
        ));
        assert_eq!(
            worktree_paths(&model),
            ["/tmp/app", "/tmp/app-mid", "/tmp/app-zeta"]
        );
        assert_eq!(active_name(&session), "app/mid");
        assert_eq!(session.worktrees.len(), 4);
        delete(&mut session, &mut model, &mut sb, "app/alpha");
        assert_eq!(active_name(&session), "app/mid");
        assert!(sb.deleting.is_empty());
    }

    #[test]
    fn failed_optimistic_delete_restores_the_row_in_place_without_moving_focus() {
        let (mut session, mut model, mut sb) = tree(1);
        assert!(crate::handlers::worktree_delete::begin_optimistic_delete(
            &mut session,
            &mut model,
            &mut sb,
            &["/tmp/app-alpha".to_string()],
        ));
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        assert!(apply_completions_from(
            vec![LifecycleCompletion::WorktreeDelete {
                group_name: "app/alpha".into(),
                path: "/tmp/app-alpha".into(),
                success: false,
                message: "could not remove worktree at /tmp/app-alpha: locked".into(),
            }],
            &mut session,
            &mut panes,
            &mut model,
            &mut sb,
        ));
        assert_eq!(
            worktree_paths(&model),
            [
                "/tmp/app",
                "/tmp/app-alpha",
                "/tmp/app-mid",
                "/tmp/app-zeta"
            ]
        );
        assert_eq!(active_name(&session), "app/mid");
        assert!(model.status.contains("locked"));
        assert!(sb.deleting.is_empty());
    }

    #[test]
    fn partial_failure_restores_only_the_failed_row() {
        let (mut session, mut model, mut sb) = tree(0);
        assert!(!crate::handlers::worktree_delete::begin_optimistic_delete(
            &mut session,
            &mut model,
            &mut sb,
            &["/tmp/app-alpha".to_string(), "/tmp/app-zeta".to_string()],
        ));
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        assert!(apply_completions_from(
            vec![
                LifecycleCompletion::WorktreeDelete {
                    group_name: "app/alpha".into(),
                    path: "/tmp/app-alpha".into(),
                    success: true,
                    message: String::new(),
                },
                LifecycleCompletion::WorktreeDelete {
                    group_name: "app/zeta".into(),
                    path: "/tmp/app-zeta".into(),
                    success: false,
                    message: "locked".into(),
                },
            ],
            &mut session,
            &mut panes,
            &mut model,
            &mut sb,
        ));
        assert_eq!(
            worktree_paths(&model),
            ["/tmp/app", "/tmp/app-mid", "/tmp/app-zeta"]
        );
        assert!(
            !session
                .worktrees
                .iter()
                .any(|group| group.path == "/tmp/app-alpha")
        );
        assert!(model.status.contains("locked"));
    }

    #[test]
    fn reap_during_pending_window_clears_the_marker() {
        let (mut session, mut model, mut sb) = tree(0);
        assert!(!crate::handlers::worktree_delete::begin_optimistic_delete(
            &mut session,
            &mut model,
            &mut sb,
            &["/tmp/app-alpha".to_string()],
        ));
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        let gi = session
            .worktrees
            .iter()
            .position(|group| group.path == "/tmp/app-alpha")
            .expect("alpha group");
        assert!(!crate::handlers::worktree_delete::remove_group(
            &mut session,
            &mut panes,
            gi,
            None,
        ));
        assert!(apply_completions_from(
            vec![LifecycleCompletion::WorktreeDelete {
                group_name: "app/alpha".into(),
                path: "/tmp/app-alpha".into(),
                success: true,
                message: String::new(),
            }],
            &mut session,
            &mut panes,
            &mut model,
            &mut sb,
        ));
        assert!(!worktree_paths(&model).contains(&"/tmp/app-alpha"));
        assert!(sb.deleting.is_empty());
    }

    #[test]
    fn focused_cursor_on_a_pending_row_moves_to_its_neighbour() {
        let (mut session, mut model, mut sb) = tree(0);
        focus_cursor_on(&mut model, &mut sb, "/tmp/app-alpha");
        assert!(!crate::handlers::worktree_delete::begin_optimistic_delete(
            &mut session,
            &mut model,
            &mut sb,
            &["/tmp/app-alpha".to_string()],
        ));
        assert_eq!(cursor_path(&model, &sb).as_deref(), Some("/tmp/app-mid"));
    }
}

#[cfg(test)]
#[path = "worktree_teardown_fixture.rs"]
pub(crate) mod teardown_fixture;
