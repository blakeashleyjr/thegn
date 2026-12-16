//! DB-writer preparation and loop-side fencing for workspace switches.

use crate::session::{PreparedWorkspaceSwitch, Session};
use thegn_core::store::WorkspaceStore;

type WorktreeRegistryRow = (String, String, String, String);
type ConnectRegistry = (Vec<WorktreeRegistryRow>, Vec<(String, String)>);

#[derive(Debug, Clone, Default)]
pub(crate) struct AfterSwitch {
    /// Pane request that initiated a sidebar activation leading to this result.
    pub(crate) pane_request_id: Option<crate::perf_timing::PaneRequestId>,
    pub(crate) focus_center: bool,
    pub(crate) landed_status: Option<String>,
    pub(crate) landed_notice: Option<String>,
    /// The DB-shaped sidebar entry `(slug, name, kind, repo_path)` of a project
    /// just created, so its row shows the display name at once instead of the
    /// slug until hydration.
    pub(crate) sidebar_entry: Option<(String, String, String, String)>,
    pub(crate) set_region_last_w: bool,
    pub(crate) reveal_active: bool,
    pub(crate) focus_active_row: bool,
    pub(crate) region_bookmark: Option<(bool, Option<String>)>,
    pub(crate) open_merge_queue: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct SwitchRequestSpec {
    pub(crate) target: String,
    pub(crate) group: Option<String>,
    pub(crate) after: AfterSwitch,
}

#[derive(Debug, Clone)]
pub(crate) struct SwitchRequest {
    pub(crate) seq: u64,
    pub(crate) target: String,
    pub(crate) group: Option<String>,
    pub(crate) after: AfterSwitch,
    pub(crate) requested_at: std::time::Instant,
}

#[derive(Debug, Default)]
pub(crate) struct PendingSwitch {
    seq: u64,
    request: Option<SwitchRequest>,
    spinner: Option<(u64, String)>,
}

impl PendingSwitch {
    pub(crate) fn begin(&mut self, spec: SwitchRequestSpec) -> SwitchRequest {
        self.seq = self.seq.wrapping_add(1);
        let request = SwitchRequest {
            seq: self.seq,
            target: spec.target,
            group: spec.group,
            after: spec.after,
            requested_at: std::time::Instant::now(),
        };
        self.request = Some(request.clone());
        request
    }

    pub(crate) fn seq(&self) -> u64 {
        self.seq
    }

    pub(crate) fn current(&self, seq: u64) -> bool {
        self.request
            .as_ref()
            .is_some_and(|request| request.seq == seq)
    }

    /// Whether a cold workspace switch is still loading. Removing the active
    /// project empties the session and queues the landing switch here; the
    /// loop must not read that transient empty session as "last worktree
    /// closed" and quit.
    pub(crate) fn in_flight(&self) -> bool {
        self.request.is_some()
    }

    pub(crate) fn request_target(&self) -> Option<&str> {
        self.request.as_ref().map(|request| request.target.as_str())
    }

    pub(crate) fn set_spinner(&mut self, seq: u64, status: String) {
        self.spinner = Some((seq, status));
    }

    pub(crate) fn clear_spinner_if_matches(&mut self, seq: u64, status: &mut String) {
        if let Some((spinner_seq, spinner)) = &self.spinner
            && *spinner_seq == seq
            && status == spinner
        {
            status.clear();
            self.spinner = None;
        }
    }

    pub(crate) fn clear(&mut self, seq: u64) {
        if self.current(seq) {
            self.request = None;
        }
    }

    pub(crate) fn supersede(&mut self) {
        self.seq = self.seq.wrapping_add(1);
        self.request = None;
    }
}

pub(crate) fn apply_landed_status(after: &AfterSwitch, status: &mut String) {
    if let Some(landed) = &after.landed_status {
        status.clone_from(landed);
    } else {
        status.clear();
    }
    if let Some(notice) = &after.landed_notice {
        status.clone_from(notice);
    }
}

#[derive(Debug)]
pub(crate) enum SwitchResult {
    /// THE-2463: a project create resolved its repo; show its row now.
    CreatePreview {
        seq: u64,
        entry: (String, String, String, String),
    },
    Cold {
        request: SwitchRequest,
        result: anyhow::Result<PreparedWorkspaceSwitch>,
    },
    Created {
        request: SwitchRequest,
        result: anyhow::Result<CreateOutcome>,
    },
    Adopted {
        seq: u64,
        session_id: String,
        rows: Vec<crate::session::WorktreeGroup>,
        /// Registry rows read fresh in the same DB-thread job, replacing the
        /// sidebar's snapshot so live and parked rows share one source (THE-1965).
        registry: Vec<crate::sidebar::DbWorktree>,
        /// Tab names of session groups the same job proved the DB no longer
        /// holds (neither by tab name nor path, quarantined rows included).
        /// The loop drops only those that own no live pane.
        removed: Vec<String>,
        land_on: Option<String>,
    },
    ConnectRoot {
        seq: u64,
        session_id: String,
        root: Option<std::path::PathBuf>,
        cwd: Option<std::path::PathBuf>,
        /// `(canonical path, original registry key)` per open group.
        group_paths: Vec<(String, String)>,
        result: anyhow::Result<ConnectRegistry>,
    },
}

#[derive(Debug)]
pub(crate) enum CreateOutcome {
    Repo {
        root: String,
        prepared: PreparedWorkspaceSwitch,
        sidebar_entry: Option<(String, String, String, String)>,
    },
    NotARepo(std::path::PathBuf),
}

pub(crate) fn workspace_create_spec(input: &str) -> SwitchRequestSpec {
    SwitchRequestSpec {
        target: input.trim().to_string(),
        group: None,
        after: AfterSwitch {
            focus_center: true,
            ..AfterSwitch::default()
        },
    }
}

pub(crate) fn request_workspace_create(
    input: &str,
    pending: &mut PendingSwitch,
    tx: &tokio::sync::mpsc::UnboundedSender<SwitchResult>,
    waker: &termwiz::terminal::TerminalWaker,
    cfg: &thegn_core::config::Config,
    status: &mut String,
) {
    request_workspace_create_with_notice(input, None, pending, tx, waker, cfg, status);
}

pub(crate) fn request_workspace_create_with_notice(
    input: &str,
    landed_notice: Option<String>,
    pending: &mut PendingSwitch,
    tx: &tokio::sync::mpsc::UnboundedSender<SwitchResult>,
    waker: &termwiz::terminal::TerminalWaker,
    cfg: &thegn_core::config::Config,
    status: &mut String,
) {
    let mut spec = workspace_create_spec(input);
    spec.after.landed_notice = landed_notice;
    let request = pending.begin(spec);
    let name = std::path::Path::new(&request.target)
        .file_name()
        .map(|part| part.to_string_lossy().into_owned())
        .unwrap_or_else(|| request.target.clone());
    *status = format!("{} Opening {}…", crate::loading::plan::spinner_now(), name);
    pending.set_spinner(request.seq, status.clone());

    let job_request = request.clone();
    let input = request.target.clone();
    let tx = tx.clone();
    let wake = waker.clone();
    let resolve_cfg = cfg.clone();
    let cfg = cfg.clone();
    tokio::spawn(async move {
        let resolve_started = std::time::Instant::now();
        let resolved = match tokio::task::spawn_blocking(move || {
            crate::workspace_create::resolve_workspace_input(&input, &resolve_cfg)
        })
        .await
        {
            Ok(resolved) => resolved,
            Err(error) => Err(anyhow::anyhow!("workspace resolver failed: {error}")),
        };
        let resolve_ms = resolve_started.elapsed().as_millis() as u64;
        match resolved {
            Ok(crate::workspace_create::WorkspaceResolution::Repo { root, name }) => {
                let entry = preview_entry(&root, &name);
                if let Err(error) = tx.send(SwitchResult::CreatePreview {
                    seq: job_request.seq,
                    entry,
                }) {
                    tracing::debug!(target: "thegn::workspace_switch", %error, "workspace create preview receiver is gone");
                }
                if let Err(error) = wake.wake() {
                    tracing::debug!(target: "thegn::workspace_switch", %error, "workspace create preview wake failed");
                }
                let enqueued_at = std::time::Instant::now();
                let runtime = tokio::runtime::Handle::current();
                crate::db_task::persist_critical(move |db| {
                    let queue_wait_ms = enqueued_at.elapsed().as_millis() as u64;
                    let seed_started = std::time::Instant::now();
                    let mut result =
                        crate::workspace_create::seed_workspace_create(db, &root, &name, &cfg);
                    let seed_ms = seed_started.elapsed().as_millis() as u64;
                    tracing::debug!(
                        target: "thegn::workspace_switch",
                        resolve_ms,
                        seed_ms,
                        queue_wait_ms,
                        "workspace create stages"
                    );
                    let capture_plan = match result.as_mut() {
                        Ok(CreateOutcome::Repo { prepared, .. }) => {
                            crate::drawer_state::prepare_group_identity_capture(
                                db,
                                &cfg,
                                &mut prepared.worktrees,
                            )
                        }
                        _ => crate::drawer_state::GroupIdentityCapturePlan::default(),
                    };
                    runtime.spawn_blocking(move || {
                        let result = result.map(|mut outcome| {
                            if let CreateOutcome::Repo { prepared, .. } = &mut outcome {
                                crate::drawer_state::run_group_identity_capture(
                                    &mut prepared.worktrees,
                                    capture_plan,
                                );
                            }
                            outcome
                        });
                        send_created(&tx, &wake, job_request, result);
                    });
                });
            }
            Ok(crate::workspace_create::WorkspaceResolution::NotARepo(path)) => {
                send_created(&tx, &wake, job_request, Ok(CreateOutcome::NotARepo(path)));
            }
            Err(error) => send_created(&tx, &wake, job_request, Err(error)),
        }
    });
}

fn send_created(
    tx: &tokio::sync::mpsc::UnboundedSender<SwitchResult>,
    wake: &termwiz::terminal::TerminalWaker,
    request: SwitchRequest,
    result: anyhow::Result<CreateOutcome>,
) {
    if let Err(error) = tx.send(SwitchResult::Created { request, result }) {
        tracing::debug!(target: "thegn::workspace_switch", %error, "workspace create result receiver is gone");
    }
    if let Err(error) = wake.wake() {
        tracing::debug!(target: "thegn::workspace_switch", %error, "workspace create result wake failed");
    }
}

// One route per created project, consumed at once; boxing the result would only add an allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub(crate) enum CreatedRoute {
    Drop { seq: u64 },
    Apply(SwitchResult),
    AlreadyOpen { seq: u64, status: String },
    InitGit { seq: u64, path: String },
    Failed { seq: u64, status: String },
}

pub(crate) fn route_created(
    request: SwitchRequest,
    result: anyhow::Result<CreateOutcome>,
    current: bool,
    current_session: &str,
) -> CreatedRoute {
    if !current {
        return CreatedRoute::Drop { seq: request.seq };
    }
    match result {
        Err(error) => CreatedRoute::Failed {
            seq: request.seq,
            status: format!("project create failed: {error:#}"),
        },
        Ok(CreateOutcome::NotARepo(path)) => CreatedRoute::InitGit {
            seq: request.seq,
            path: path.to_string_lossy().into_owned(),
        },
        Ok(CreateOutcome::Repo { root, .. }) if root == current_session => {
            CreatedRoute::AlreadyOpen {
                seq: request.seq,
                status: format!("project already open: {root}"),
            }
        }
        Ok(CreateOutcome::Repo {
            root,
            prepared,
            sidebar_entry,
        }) => {
            let mut request = request;
            request.target = root.clone();
            request.after = AfterSwitch {
                focus_center: true,
                landed_status: Some(format!("project created: {root}")),
                sidebar_entry,
                ..request.after
            };
            CreatedRoute::Apply(SwitchResult::Cold {
                request,
                result: Ok(prepared),
            })
        }
    }
}

pub(crate) fn request_workspace_switch(
    spec: SwitchRequestSpec,
    pending: &mut PendingSwitch,
    tx: &tokio::sync::mpsc::UnboundedSender<SwitchResult>,
    waker: &termwiz::terminal::TerminalWaker,
    cfg: &thegn_core::config::Config,
) -> SwitchRequest {
    let request = pending.begin(spec);
    let job_request = request.clone();
    let job_tx = tx.clone();
    let wake = waker.clone();
    let cfg = cfg.clone();
    let runtime = tokio::runtime::Handle::current();
    tokio::spawn(async move {
        let target = std::path::PathBuf::from(&job_request.target);
        let is_git_repo =
            tokio::task::spawn_blocking(move || thegn_core::repo::main_worktree(&target).is_some())
                .await
                .unwrap_or(false);
        crate::db_task::persist_critical(move |db| {
            let mut result =
                Session::prepare_workspace_switch(&job_request.target, db, &cfg, is_git_repo);
            let capture_plan = match result.as_mut() {
                Ok(prepared) => crate::drawer_state::prepare_group_identity_capture(
                    db,
                    &cfg,
                    &mut prepared.worktrees,
                ),
                Err(_) => crate::drawer_state::GroupIdentityCapturePlan::default(),
            };
            runtime.spawn_blocking(move || {
                let result = result.map(|mut prepared| {
                    crate::drawer_state::run_group_identity_capture(
                        &mut prepared.worktrees,
                        capture_plan,
                    );
                    prepared
                });
                if let Err(error) = job_tx.send(SwitchResult::Cold {
                    request: job_request,
                    result,
                }) {
                    tracing::debug!(target: "thegn::workspace_switch", %error, "workspace switch result receiver is gone");
                }
                if let Err(error) = wake.wake() {
                    tracing::debug!(target: "thegn::workspace_switch", %error, "workspace switch result wake failed");
                }
            });
        });
    });
    request
}

pub(crate) fn request_registered_adoption(
    session: &Session,
    land_on: Option<String>,
    pending: &mut PendingSwitch,
    tx: &tokio::sync::mpsc::UnboundedSender<SwitchResult>,
    waker: &termwiz::terminal::TerminalWaker,
    cfg: &thegn_core::config::Config,
) {
    let session_id = session.id.clone();
    let existing = session.worktrees.clone();
    let request = pending.begin(SwitchRequestSpec {
        target: session_id.clone(),
        group: land_on.clone(),
        after: AfterSwitch::default(),
    });
    let seq = request.seq;
    let tx = tx.clone();
    let wake = waker.clone();
    let cfg = cfg.clone();
    let runtime = tokio::runtime::Handle::current();
    crate::db_task::persist_critical(move |db| {
        let mut rows = Session::prepare_registered_adoption(&session_id, &existing, db, &cfg);
        let capture_plan = crate::drawer_state::prepare_group_identity_capture(db, &cfg, &mut rows);
        let (registry, _observations) = crate::hydrate::db_worktree_list_with_snapshot(db, &cfg);
        // Read AFTER the registry pass: it deletes dead rows, and the raw rows
        // keep THE-516 quarantined tabs that the registry list drops on purpose.
        let removed = match db.worktrees() {
            Ok(raw) => removed_groups(&existing, &raw),
            Err(error) => {
                tracing::debug!(target: "thegn::workspace_switch", %error, "worktree registry re-read failed; keeping every group");
                Vec::new()
            }
        };
        runtime.spawn_blocking(move || {
            crate::drawer_state::run_group_identity_capture(&mut rows, capture_plan);
            if let Err(error) = tx.send(SwitchResult::Adopted {
                seq,
                session_id,
                rows,
                registry,
                removed,
                land_on,
            }) {
                tracing::debug!(target: "thegn::workspace_switch", %error, "worktree adoption result receiver is gone");
            }
            if let Err(error) = wake.wake() {
                tracing::debug!(target: "thegn::workspace_switch", %error, "worktree adoption result wake failed");
            }
        });
    });
}

/// Names of non-home branch groups the raw registry rows no longer list, by
/// tab name or path (THE-1965). Raw rows (not the sidebar list) so a quarantined
/// ambiguous tab is never reported as removed.
fn removed_groups(
    existing: &[crate::session::WorktreeGroup],
    raw: &[thegn_core::models::WorktreeRow],
) -> Vec<String> {
    existing
        .iter()
        .filter(|g| matches!(g.kind, crate::session::GroupKind::Branch))
        .filter(|g| {
            !raw.iter()
                .any(|w| w.tab_name == g.name || (!g.path.is_empty() && w.worktree == g.path))
        })
        .map(|g| g.name.clone())
        .collect()
}

/// Drop the `removed` groups that are not active and own no live pane, so a
/// removed worktree stops rendering live exactly as it does once parked. A group
/// with a running pane is never dropped (it stays reachable even when the
/// registry does not list it). The active index follows its group by name.
pub(crate) fn drop_removed_placeholders(
    session: &mut Session,
    removed: &[String],
    live_pane: impl Fn(u32) -> bool,
    group_indexed_state: &mut crate::handlers::tab_keys::GroupIndexedState<'_>,
) -> usize {
    let active_name = session
        .worktrees
        .get(session.active)
        .map(|g| g.name.clone());
    let removed_indices: Vec<usize> = session
        .worktrees
        .iter()
        .enumerate()
        .filter(|(_, g)| {
            removed.contains(&g.name)
                && Some(&g.name) != active_name.as_ref()
                && !g
                    .tabs
                    .iter()
                    .any(|t| t.center.pane_ids().into_iter().any(&live_pane))
        })
        .map(|(index, _)| index)
        .collect();
    // Remove from right to left so each index still identifies the group
    // whose positional state must be dropped and shifted.
    for index in removed_indices.iter().rev().copied() {
        session.worktrees.remove(index);
        group_indexed_state.on_group_removed(index);
    }
    if let Some(name) = active_name
        && let Some(idx) = session.worktrees.iter().position(|g| g.name == name)
    {
        session.active = idx;
    }
    removed_indices.len()
}

/// Whether an `Adopted` registry snapshot may replace the loop's: not while an
/// optimistic sidebar edit younger than hydration's 2 s window is still
/// unpersisted (the same carry-over rule hydration honours).
pub(crate) fn adopted_snapshot_may_replace(optimistic_edit_at: Option<std::time::Instant>) -> bool {
    !optimistic_edit_at.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2))
}

pub(crate) fn adopted_snapshot_is_newest(
    session_id: &str,
    seq: u64,
    newest_by_session: &mut std::collections::HashMap<String, u64>,
) -> bool {
    let newest = newest_by_session
        .entry(session_id.to_owned())
        .or_insert(seq);
    if seq < *newest {
        return false;
    }
    *newest = seq;
    true
}

pub(crate) fn request_connect_root(
    cwd: Option<std::path::PathBuf>,
    group_paths: Vec<String>,
    session_id: &str,
    pending: &mut PendingSwitch,
    tx: &tokio::sync::mpsc::UnboundedSender<SwitchResult>,
    waker: &termwiz::terminal::TerminalWaker,
) {
    let request = pending.begin(SwitchRequestSpec {
        target: session_id.to_string(),
        group: None,
        after: AfterSwitch::default(),
    });
    let seq = request.seq;
    let session_id = session_id.to_string();
    let tx = tx.clone();
    let wake = waker.clone();
    tokio::spawn(async move {
        let root_cwd = cwd.clone();
        let group_paths_for_worker = group_paths.clone();
        let fallback_group_paths = group_paths.clone();
        let (root, group_paths) = match tokio::task::spawn_blocking(move || {
            let root = resolve_connect_root(root_cwd);
            let group_paths = group_paths_for_worker
                .iter()
                .map(|path| (crate::nav::canonicalize_registered_path(path), path.clone()))
                .collect();
            (root, group_paths)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => {
                tracing::debug!(target: "thegn::workspace_switch", %error, "connect-root root lookup worker failed");
                (
                    None,
                    fallback_group_paths
                        .into_iter()
                        .map(|p| (p.clone(), p))
                        .collect(),
                )
            }
        };
        crate::db_task::persist_critical(move |db| {
            let result = read_connect_registry(db);
            if let Err(error) = tx.send(SwitchResult::ConnectRoot {
                seq,
                session_id,
                root,
                cwd,
                group_paths,
                result,
            }) {
                tracing::debug!(target: "thegn::workspace_switch", %error, "connect-root result receiver is gone");
            }
            if let Err(error) = wake.wake() {
                tracing::debug!(target: "thegn::workspace_switch", %error, "connect-root result wake failed");
            }
        });
    });
}

fn resolve_connect_root(cwd: Option<std::path::PathBuf>) -> Option<std::path::PathBuf> {
    cwd.as_deref()
        .and_then(thegn_core::repo::worktree_root_for_cwd)
}

fn read_connect_registry(db: &thegn_core::db::Db) -> anyhow::Result<ConnectRegistry> {
    use thegn_core::store::WorkspaceStore;
    let worktrees = db
        .worktrees()?
        .into_iter()
        .map(|row| {
            (
                crate::nav::canonicalize_registered_path(&row.worktree),
                crate::nav::canonicalize_registered_path(&row.repo_root),
                row.repo_root,
                row.tab_name,
            )
        })
        .collect();
    let workspaces = db
        .workspaces()?
        .into_iter()
        .map(|row| {
            (
                crate::nav::canonicalize_registered_path(&row.repo_path),
                row.repo_path,
            )
        })
        .collect();
    Ok((worktrees, workspaces))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColdResultDecision {
    Drop,
    ReportFailure,
    Apply,
}

pub(crate) fn cold_result_decision(
    seq: u64,
    current_seq: u64,
    current_session: &str,
    target: &str,
    succeeded: bool,
) -> ColdResultDecision {
    if seq != current_seq || current_session == target {
        ColdResultDecision::Drop
    } else if succeeded {
        ColdResultDecision::Apply
    } else {
        ColdResultDecision::ReportFailure
    }
}

/// Whether a just-applied cold switch must kick its model hydration itself.
/// The loop-top switch detection hydrates (and clears the launch splash) on
/// the next turn whenever the landed slice key differs from the last one it
/// saw; a hydration kicked here would carry a generation that detection then
/// bumps past, so its result is dropped on arrival. Only when the key is
/// unchanged (detection will not fire) does the apply arm hydrate directly.
pub(crate) fn applied_switch_hydrates_inline(
    last_active: Option<&std::path::Path>,
    landed: &std::path::Path,
) -> bool {
    last_active == Some(landed)
}

/// Put `entry` into the sidebar's workspace list, replacing any entry with the
/// same slug or the same non-empty repo path (the live fallback for it).
pub(crate) fn adopt_sidebar_entry(
    list: &mut Vec<(String, String, String, String)>,
    entry: (String, String, String, String),
) {
    if let Some(index) = list.iter().position(|(slug, _, _, repo_path)| {
        *slug == entry.0 || (!entry.3.is_empty() && *repo_path == entry.3)
    }) {
        list[index] = entry;
    } else {
        list.push(entry);
    }
}

pub(crate) type SidebarWorkspace = (String, String, String, String);

/// The sequence and row currently owned by a create preview.
pub(crate) type CreatePreview = Option<(u64, SidebarWorkspace)>;

/// Build the row shown while a newly-created repository is still switching.
pub(crate) fn preview_entry(
    root: &std::path::Path,
    name: &str,
) -> (String, String, String, String) {
    let fallback = root
        .file_name()
        .map(|part| part.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.to_string_lossy().into_owned());
    let slug_source = if name.is_empty() {
        fallback.as_str()
    } else {
        name
    };
    (
        thegn_core::util::slugify(slug_source),
        name.to_owned(),
        "repo".to_owned(),
        root.to_string_lossy().into_owned(),
    )
}

/// Append `entry` only when no listed workspace has its slug or repo path.
/// Returns true when the entry was added.
pub(crate) fn preview_sidebar_entry(
    list: &mut Vec<(String, String, String, String)>,
    entry: (String, String, String, String),
) -> bool {
    if list
        .iter()
        .any(|(slug, _, _, repo_path)| *slug == entry.0 || *repo_path == entry.3)
    {
        return false;
    }
    list.push(entry);
    true
}

/// Remove `entry` only while the sidebar still contains that exact preview row.
pub(crate) fn remove_preview_entry(
    list: &mut Vec<(String, String, String, String)>,
    entry: &(String, String, String, String),
) -> bool {
    let Some(index) = list.iter().position(|listed| listed == entry) else {
        return false;
    };
    list.remove(index);
    true
}

/// Clear preview ownership once hydration and the displayed list both contain
/// the same row. The row then belongs to the registered workspace, not preview
/// cleanup.
pub(crate) fn clear_hydrated_preview(
    preview: &mut CreatePreview,
    hydrated_contains_entry: bool,
    displayed: &[SidebarWorkspace],
) -> bool {
    if hydrated_contains_entry
        && preview
            .as_ref()
            .is_some_and(|(_, entry)| displayed.iter().any(|row| row == entry))
    {
        *preview = None;
        true
    } else {
        false
    }
}

/// Apply stale-create cleanup to its still-owned preview row, if any.
pub(crate) fn clear_stale_create_preview(
    list: &mut Vec<SidebarWorkspace>,
    preview: &mut CreatePreview,
    seq: u64,
) -> bool {
    if let Some((_, entry)) = preview.take_if(|(preview_seq, _)| *preview_seq == seq) {
        remove_preview_entry(list, &entry)
    } else {
        false
    }
}

/// Clear a create preview when another request lands, removing only a row
/// owned by a different request. A matching create keeps its landed row.
pub(crate) fn clear_preview_for_cold_switch(
    list: &mut Vec<SidebarWorkspace>,
    preview: &mut CreatePreview,
    applied_seq: u64,
) -> bool {
    match preview.take() {
        Some((seq, _)) if seq == applied_seq => false,
        Some((_, entry)) => remove_preview_entry(list, &entry),
        None => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AfterSwitchEffects {
    pub(crate) region_last_w: Option<Option<String>>,
    pub(crate) region_last_t: Option<Option<String>>,
    pub(crate) focus_center: bool,
    pub(crate) reveal_active: bool,
    pub(crate) focus_active_row: bool,
    pub(crate) open_merge_queue: bool,
}

pub(crate) fn after_switch_effects(after: &AfterSwitch, session: &Session) -> AfterSwitchEffects {
    let active = session
        .worktrees
        .get(session.active)
        .map(|g| g.name.clone());
    let (mut region_last_w, mut region_last_t) = (None, None);
    if let Some((was_terminal, previous)) = &after.region_bookmark {
        if *was_terminal {
            region_last_t = Some(previous.clone());
        } else {
            region_last_w = Some(previous.clone());
        }
    }
    if after.set_region_last_w {
        region_last_w = Some(active);
    }
    AfterSwitchEffects {
        region_last_w,
        region_last_t,
        focus_center: after.focus_center,
        reveal_active: after.reveal_active,
        focus_active_row: after.focus_active_row,
        open_merge_queue: after.open_merge_queue,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdoptionDecision {
    Ignore,
    Land,
    ReportStale,
}

pub(crate) fn adoption_decision(current: bool, found: bool) -> AdoptionDecision {
    match (current, found) {
        (false, _) => AdoptionDecision::Ignore,
        (true, true) => AdoptionDecision::Land,
        (true, false) => AdoptionDecision::ReportStale,
    }
}

pub(crate) fn should_replace_jump_status(activation_pending: bool) -> bool {
    !activation_pending
}

pub(crate) fn resolve_connect_tab_index(
    session_matches: bool,
    requested_index: usize,
    requested_paths: &[(String, String)],
    current_paths: &[String],
) -> Option<usize> {
    if !session_matches {
        return None;
    }
    let (_, target) = requested_paths.get(requested_index)?;
    current_paths
        .iter()
        .position(|path| path.as_str() == target.as_str())
}

pub(crate) fn seed_deferred_preset(
    applied_seq: Option<u64>,
    deferred: &mut Option<(u64, thegn_core::store::IntentRow)>,
) -> Option<thegn_core::store::IntentRow> {
    match (applied_seq, deferred.as_ref()) {
        (Some(applied), Some((seq, _))) if applied == *seq => deferred.take().map(|(_, row)| row),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{GroupKind, WorktreeGroup};

    #[test]
    fn switch_identity_capture_runs_after_db_writer_callback() {
        let source = include_str!("workspace_switch_prep.rs");
        for function in [
            "pub(crate) fn request_workspace_create_with_notice(",
            "pub(crate) fn request_workspace_switch(",
            "pub(crate) fn request_registered_adoption(",
        ] {
            let start = source.find(function).expect("switch request function");
            let function_source = &source[start..];
            let function_open = function_source.find('{').expect("function body");
            let mut function_depth = 0usize;
            let function_close = function_source[function_open..]
                .char_indices()
                .find_map(|(offset, ch)| {
                    match ch {
                        '{' => function_depth += 1,
                        '}' => function_depth -= 1,
                        _ => {}
                    }
                    (function_depth == 0).then_some(function_open + offset)
                })
                .expect("closed request function");
            let function_source = &function_source[..=function_close];
            let callback = function_source
                .find("persist_critical(move |db| {")
                .expect("DB writer callback");
            let open = callback
                + function_source[callback..]
                    .find('{')
                    .expect("callback body");
            let mut depth = 0usize;
            let close = function_source[open..]
                .char_indices()
                .find_map(|(offset, ch)| {
                    match ch {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                    (depth == 0).then_some(open + offset)
                })
                .expect("closed DB writer callback");
            let callback_body = &function_source[open..=close];
            let worker = callback_body
                .find("runtime.spawn_blocking(move ||")
                .expect("identity worker scheduled after DB reads");
            assert!(callback_body[..worker].contains("prepare_group_identity_capture("));
            assert!(!callback_body[..worker].contains("run_group_identity_capture("));
            assert!(callback_body[worker..].contains("run_group_identity_capture("));
        }
    }

    #[test]
    fn reverse_delivered_adoption_snapshots_reject_the_older_result() {
        let mut newest = std::collections::HashMap::new();
        assert!(adopted_snapshot_is_newest("/workspace/a", 2, &mut newest));
        assert!(!adopted_snapshot_is_newest("/workspace/a", 1, &mut newest));
        assert!(adopted_snapshot_is_newest("/workspace/b", 1, &mut newest));
    }

    fn group(name: &str, path: &str) -> WorktreeGroup {
        WorktreeGroup::new(name, GroupKind::Branch, path)
    }

    fn raw_row(tab: &str, path: &str) -> thegn_core::models::WorktreeRow {
        thegn_core::models::WorktreeRow {
            worktree: path.into(),
            branch: String::new(),
            agent: String::new(),
            created_at: 0,
            repo_root: String::new(),
            tab_name: tab.into(),
            session_name: String::new(),
            location: String::new(),
            position: 0,
            sandbox_backend: None,
            observed_backend: None,
            folder_id: None,
            env_name: None,
            sandbox_profile: None,
        }
    }

    #[test]
    fn removed_groups_matches_name_or_path_and_spares_home_and_terminals() {
        let mut home = group("app/home", "/repos/app");
        home.kind = GroupKind::Home;
        let existing = vec![
            home,
            group("app/feat", "/wt/feat"),
            group("app/renamed", "/wt/moved"),
            group("app/ghost", "/wt/ghost"),
            WorktreeGroup::terminal("term"),
        ];
        let raw = vec![raw_row("app/feat", "/x"), raw_row("app/other", "/wt/moved")];
        assert_eq!(
            removed_groups(&existing, &raw),
            vec!["app/ghost".to_string()]
        );
    }

    #[test]
    fn drop_removed_placeholders_keeps_active_and_live_pane_groups() {
        let removed = vec![
            "app/a".to_string(),
            "app/b".to_string(),
            "app/c".to_string(),
        ];
        let mut s = Session {
            id: "s".into(),
            worktrees: vec![
                group("app/home", "/h"),
                group("app/a", "/a"),
                group("app/b", "/b"),
                group("app/c", "/c"),
            ],
            active: 3,
        };
        // `a` is a placeholder, `b` has a live pane, `c` is active.
        let mut counts = std::collections::HashMap::new();
        let mut fired = std::collections::HashSet::new();
        let mut extended = std::collections::HashSet::new();
        let dropped = drop_removed_placeholders(
            &mut s,
            &removed,
            |_| false,
            &mut crate::handlers::tab_keys::GroupIndexedState {
                respawn_crash_count: &mut counts,
                shell_watchdog_fired: &mut fired,
                shell_watchdog_extended: &mut extended,
            },
        );
        assert_eq!(dropped, 2);
        assert_eq!(
            s.worktrees
                .iter()
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>(),
            ["app/home", "app/c"]
        );
        assert_eq!(s.active, 1);

        let mut live = Session {
            id: "s".into(),
            worktrees: vec![group("app/home", "/h"), group("app/b", "/b")],
            active: 0,
        };
        assert_eq!(
            drop_removed_placeholders(
                &mut live,
                &removed,
                |_| true,
                &mut crate::handlers::tab_keys::GroupIndexedState {
                    respawn_crash_count: &mut counts,
                    shell_watchdog_fired: &mut fired,
                    shell_watchdog_extended: &mut extended,
                },
            ),
            0
        );
        assert_eq!(live.worktrees.len(), 2);
    }

    #[test]
    fn dropping_a_group_rekeys_survivor_crash_and_watchdog_marks() {
        let removed = vec!["app/gone".to_string()];
        let mut session = Session {
            id: "s".into(),
            worktrees: vec![
                group("app/home", "/h"),
                group("app/gone", "/gone"),
                group("app/live", "/live"),
            ],
            active: 0,
        };
        let mut counts = std::collections::HashMap::from([((1, 0), 7), ((2, 1), 3)]);
        let mut fired = std::collections::HashSet::from([(1, 0), (2, 1)]);
        let mut extended = std::collections::HashSet::from([(1, 0), (2, 1)]);

        assert_eq!(
            drop_removed_placeholders(
                &mut session,
                &removed,
                |_| false,
                &mut crate::handlers::tab_keys::GroupIndexedState {
                    respawn_crash_count: &mut counts,
                    shell_watchdog_fired: &mut fired,
                    shell_watchdog_extended: &mut extended,
                },
            ),
            1
        );

        assert_eq!(counts, std::collections::HashMap::from([((1, 1), 3)]));
        assert_eq!(fired, std::collections::HashSet::from([(1, 1)]));
        assert_eq!(extended, std::collections::HashSet::from([(1, 1)]));
        assert_eq!(session.worktrees[1].name, "app/live");
    }

    #[test]
    fn adopted_snapshot_skipped_inside_optimistic_edit_window() {
        let now = std::time::Instant::now();
        assert!(!adopted_snapshot_may_replace(Some(now)));
        assert!(adopted_snapshot_may_replace(None));
        if let Some(old) = now.checked_sub(std::time::Duration::from_secs(3)) {
            assert!(adopted_snapshot_may_replace(Some(old)));
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "creates an isolated Git fixture for root resolution"
    )]
    fn connect_root_resolves_canonical_git_root_from_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let initialized = thegn_core::util::git_cmd(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "commit.gpgsign=false", "init", "--quiet"])
            .output()
            .unwrap();
        assert!(initialized.status.success());
        let nested = repo.join("nested");
        std::fs::create_dir(&nested).unwrap();
        assert_eq!(
            resolve_connect_root(Some(nested)),
            Some(repo.canonicalize().unwrap())
        );
    }

    /// Removing the active project empties the session while the landing
    /// switch loads; the loop keeps running only while `in_flight` holds.
    #[test]
    fn in_flight_tracks_the_pending_request() {
        let mut pending = PendingSwitch::default();
        assert!(!pending.in_flight());
        let request = pending.begin(SwitchRequestSpec {
            target: "/next".into(),
            group: None,
            after: AfterSwitch::default(),
        });
        assert!(pending.in_flight());
        pending.clear(request.seq);
        assert!(
            !pending.in_flight(),
            "a finished or failed switch clears it"
        );
        pending.begin(SwitchRequestSpec {
            target: "/next".into(),
            group: None,
            after: AfterSwitch::default(),
        });
        pending.supersede();
        assert!(!pending.in_flight());
    }

    #[test]
    fn superseded_cold_result_is_dropped() {
        let mut pending = PendingSwitch::default();
        let first = pending.begin(SwitchRequestSpec {
            target: "/one".into(),
            group: None,
            after: AfterSwitch::default(),
        });
        let second = pending.begin(SwitchRequestSpec {
            target: "/two".into(),
            group: None,
            after: AfterSwitch::default(),
        });
        assert!(!pending.current(first.seq));
        assert!(pending.current(second.seq));
        assert_eq!(
            cold_result_decision(first.seq, pending.seq(), "/old", "/one", true),
            ColdResultDecision::Drop
        );
    }

    #[test]
    fn result_for_now_active_target_is_dropped() {
        assert_eq!(
            cold_result_decision(7, 7, "/target", "/target", true),
            ColdResultDecision::Drop
        );
    }

    #[test]
    fn prepare_error_is_reported_for_a_different_current_workspace() {
        let result: anyhow::Result<PreparedWorkspaceSwitch> = Err(anyhow::anyhow!("unreadable"));
        assert_eq!(
            cold_result_decision(2, 2, "/current", "/other", result.is_ok()),
            ColdResultDecision::ReportFailure
        );
    }

    #[test]
    fn applied_switch_defers_hydration_to_switch_detection_on_a_new_key() {
        assert!(!applied_switch_hydrates_inline(
            Some(std::path::Path::new("/r/a")),
            std::path::Path::new("/r/b"),
        ));
    }

    #[test]
    fn applied_switch_defers_hydration_when_detection_has_seen_no_key() {
        assert!(!applied_switch_hydrates_inline(
            None,
            std::path::Path::new("/r/b"),
        ));
    }

    #[test]
    fn applied_switch_hydrates_inline_when_the_key_is_unchanged() {
        assert!(applied_switch_hydrates_inline(
            Some(std::path::Path::new("/r/a")),
            std::path::Path::new("/r/a"),
        ));
    }

    #[test]
    fn cold_request_changes_nothing_until_apply() {
        let mut session = Session::default();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        let mut pool = crate::run::WorkspacePool::default();
        let active = session.active;
        let id = session.id.clone();
        let groups = session.worktrees.clone();
        let (mut need_relayout, mut clear) = (false, false);
        assert_eq!(
            crate::run::switch_workspace(
                "/target",
                None,
                &mut session,
                &mut panes,
                &mut pool,
                &mut need_relayout,
                &mut clear,
            ),
            crate::run::SwitchStart::NeedsCold
        );
        assert_eq!(session.id, id);
        assert_eq!(session.active, active);
        assert_eq!(session.worktrees, groups);
        assert!(!need_relayout && !clear);
    }

    #[test]
    fn workspace_create_spec_targets_the_trimmed_input_and_focuses_center() {
        let spec = workspace_create_spec(" /r/new ");
        assert_eq!(spec.target, "/r/new");
        assert!(spec.group.is_none());
        assert!(spec.after.focus_center);
        assert!(spec.after.landed_status.is_none());
    }

    #[test]
    fn created_repo_carries_its_sidebar_entry_into_the_cold_apply() {
        let mut pending = PendingSwitch::default();
        let mut spec = workspace_create_spec("~/typed");
        spec.after.landed_notice =
            Some("submodules were not initialized: approval required".into());
        let request = pending.begin(spec);
        let prepared = PreparedWorkspaceSwitch {
            worktrees: vec![crate::session::WorktreeGroup::new(
                "new/home",
                crate::session::GroupKind::Home,
                "/r/new",
            )],
            active: 0,
            orphaned_daemon_sessions: Vec::new(),
        };
        let route = route_created(
            request.clone(),
            Ok(CreateOutcome::Repo {
                root: "/r/new".into(),
                prepared,
                sidebar_entry: Some((
                    "new-project".into(),
                    "New Project".into(),
                    "repo".into(),
                    "/r/new".into(),
                )),
            }),
            pending.current(request.seq),
            "/r/old",
        );
        let CreatedRoute::Apply(SwitchResult::Cold {
            request: cold,
            result: Ok(prepared),
        }) = route
        else {
            panic!("created repo should route through the existing cold apply")
        };
        assert_eq!(cold.seq, request.seq);
        assert_eq!(cold.target, "/r/new");
        assert!(cold.after.focus_center);
        assert_eq!(
            cold.after.sidebar_entry,
            Some((
                "new-project".into(),
                "New Project".into(),
                "repo".into(),
                "/r/new".into(),
            ))
        );
        assert_eq!(
            cold.after.landed_status.as_deref(),
            Some("project created: /r/new")
        );
        assert_eq!(
            cold.after.landed_notice.as_deref(),
            Some("submodules were not initialized: approval required")
        );
        let mut status = "Opening project…".to_string();
        apply_landed_status(&cold.after, &mut status);
        assert_eq!(status, "submodules were not initialized: approval required");
        assert_eq!(prepared.worktrees.len(), 1);
        assert_eq!(
            cold_result_decision(cold.seq, pending.seq(), "/r/old", &cold.target, true),
            ColdResultDecision::Apply
        );
    }

    #[test]
    fn created_repo_for_the_current_workspace_reports_already_open() {
        let mut pending = PendingSwitch::default();
        let request = pending.begin(workspace_create_spec("/r/new"));
        let prepared = PreparedWorkspaceSwitch {
            worktrees: Vec::new(),
            active: 0,
            orphaned_daemon_sessions: Vec::new(),
        };
        assert!(matches!(
            route_created(
                request.clone(),
                Ok(CreateOutcome::Repo {
                    root: "/r/new".into(),
                    prepared,
                    sidebar_entry: None,
                }),
                pending.current(request.seq),
                "/r/new",
            ),
            CreatedRoute::AlreadyOpen { seq, status }
                if seq == request.seq && status == "project already open: /r/new"
        ));
    }

    #[test]
    fn created_not_a_repo_offers_git_init() {
        let mut pending = PendingSwitch::default();
        let request = pending.begin(workspace_create_spec("/r/plain"));
        assert!(matches!(
            route_created(
                request.clone(),
                Ok(CreateOutcome::NotARepo("/r/plain".into())),
                pending.current(request.seq),
                "/r/old",
            ),
            CreatedRoute::InitGit { seq, path }
                if seq == request.seq && path == "/r/plain"
        ));
    }

    #[test]
    fn created_error_is_reported_visibly() {
        let mut pending = PendingSwitch::default();
        let request = pending.begin(workspace_create_spec("/nope"));
        assert!(matches!(
            route_created(
                request,
                Err(anyhow::anyhow!("path does not exist: /nope")),
                true,
                "/r/old",
            ),
            CreatedRoute::Failed { status, .. }
                if status.starts_with("project create failed: path does not exist")
        ));
    }

    #[test]
    fn superseded_create_result_is_dropped() {
        let mut pending = PendingSwitch::default();
        let first = pending.begin(workspace_create_spec("/one"));
        pending.begin(SwitchRequestSpec {
            target: "/two".into(),
            group: None,
            after: AfterSwitch::default(),
        });
        let prepared = PreparedWorkspaceSwitch {
            worktrees: Vec::new(),
            active: 0,
            orphaned_daemon_sessions: Vec::new(),
        };
        assert!(matches!(
            route_created(
                first.clone(),
                Ok(CreateOutcome::Repo {
                    root: "/one".into(),
                    prepared,
                    sidebar_entry: None,
                }),
                pending.current(first.seq),
                "/old",
            ),
            CreatedRoute::Drop { seq } if seq == first.seq
        ));
    }

    #[test]
    fn after_switch_effects_apply_bookmarks_and_flags_to_the_landed_session() {
        let after = AfterSwitch {
            focus_center: true,
            landed_status: None,
            landed_notice: None,
            sidebar_entry: None,
            set_region_last_w: true,
            reveal_active: true,
            focus_active_row: true,
            region_bookmark: Some((true, Some("terminal".into()))),
            open_merge_queue: true,
            pane_request_id: None,
        };
        let session = Session {
            id: "/repo".into(),
            worktrees: vec![crate::session::WorktreeGroup::new(
                "repo/main",
                crate::session::GroupKind::Home,
                "/repo",
            )],
            active: 0,
        };
        let effects = after_switch_effects(&after, &session);
        assert_eq!(effects.region_last_t, Some(Some("terminal".into())));
        assert_eq!(effects.region_last_w, Some(Some("repo/main".into())));
        assert!(effects.focus_center && effects.reveal_active && effects.focus_active_row);
        assert!(effects.open_merge_queue);
    }

    #[test]
    fn adopt_sidebar_entry_replaces_the_live_fallback_by_slug() {
        let mut list = vec![(
            "project".into(),
            "project".into(),
            "repo".into(),
            String::new(),
        )];
        adopt_sidebar_entry(
            &mut list,
            (
                "project".into(),
                "Project".into(),
                "repo".into(),
                "/repo/project".into(),
            ),
        );
        assert_eq!(list[0].1, "Project");
        assert_eq!(list[0].3, "/repo/project");
    }

    #[test]
    fn adopt_sidebar_entry_replaces_by_repo_path() {
        let mut list = vec![(
            "old-name".into(),
            "Old Name".into(),
            "repo".into(),
            "/repo/project".into(),
        )];
        adopt_sidebar_entry(
            &mut list,
            (
                "project".into(),
                "Project".into(),
                "repo".into(),
                "/repo/project".into(),
            ),
        );
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].0, "project");
        assert_eq!(list[0].1, "Project");
    }

    #[test]
    fn adopt_sidebar_entry_appends_when_new() {
        let mut list = vec![(
            "existing".into(),
            "Existing".into(),
            "repo".into(),
            "/repo/existing".into(),
        )];
        adopt_sidebar_entry(
            &mut list,
            (
                "project".into(),
                "Project".into(),
                "repo".into(),
                "/repo/project".into(),
            ),
        );
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].1, "Project");
    }

    #[test]
    fn preview_entry_uses_the_name_and_root() {
        assert_eq!(
            preview_entry(std::path::Path::new("/repo/New Project"), "New Project"),
            (
                "new-project".into(),
                "New Project".into(),
                "repo".into(),
                "/repo/New Project".into(),
            )
        );
    }

    #[test]
    fn preview_is_not_added_over_an_existing_slug_or_path() {
        let mut list = vec![
            (
                "new-project".into(),
                "Existing".into(),
                "repo".into(),
                "/old".into(),
            ),
            (
                "other".into(),
                "Other".into(),
                "repo".into(),
                "/repo/new".into(),
            ),
        ];
        assert!(!preview_sidebar_entry(
            &mut list,
            (
                "new-project".into(),
                "New".into(),
                "repo".into(),
                "/new".into()
            ),
        ));
        assert!(!preview_sidebar_entry(
            &mut list,
            (
                "new".into(),
                "New".into(),
                "repo".into(),
                "/repo/new".into()
            ),
        ));
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn remove_preview_entry_removes_only_that_preview_identity() {
        let mut list = vec![
            ("one".into(), "One".into(), "repo".into(), "/same".into()),
            ("two".into(), "Two".into(), "repo".into(), "/other".into()),
        ];
        let preview = list[0].clone();
        assert!(remove_preview_entry(&mut list, &preview));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].0, "two");
        assert!(!remove_preview_entry(
            &mut list,
            &("one".into(), "One".into(), "repo".into(), "/same".into())
        ));
    }

    #[test]
    fn remove_preview_entry_preserves_a_hydrated_row_for_the_same_root() {
        let preview = (
            "project".into(),
            "Project".into(),
            "repo".into(),
            "/same".into(),
        );
        let mut list = vec![(
            "project".into(),
            "project".into(),
            "repo".into(),
            "/same".into(),
        )];

        assert!(!remove_preview_entry(&mut list, &preview));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].1, "project");
    }

    #[test]
    fn identical_hydrated_row_is_preserved_by_later_stale_cleanup() {
        let preview = (
            "project".into(),
            "Project".into(),
            "repo".into(),
            "/same".into(),
        );
        let mut marker = Some((7, preview.clone()));
        let mut list = vec![preview.clone()];
        let hydrated = [preview.clone()];
        let hydrated_contains_entry = hydrated.iter().any(|row| row == &preview);

        assert!(clear_hydrated_preview(
            &mut marker,
            hydrated_contains_entry,
            &list
        ));
        assert!(!clear_stale_create_preview(&mut list, &mut marker, 7));
        assert!(marker.is_none());
        assert_eq!(list, vec![preview]);
    }

    #[test]
    fn cold_switch_clears_an_unrelated_preview_row() {
        let preview = (
            "project".into(),
            "Project".into(),
            "repo".into(),
            "/same".into(),
        );
        let mut list = vec![preview.clone()];
        let mut marker = Some((4, preview));

        assert!(clear_preview_for_cold_switch(&mut list, &mut marker, 5));
        assert!(list.is_empty());
        assert!(marker.is_none());
    }

    #[test]
    fn cold_switch_keeps_its_own_preview_row() {
        let preview = (
            "project".into(),
            "Project".into(),
            "repo".into(),
            "/same".into(),
        );
        let mut list = vec![preview.clone()];
        let mut marker = Some((5, preview));

        assert!(!clear_preview_for_cold_switch(&mut list, &mut marker, 5));
        assert_eq!(list.len(), 1);
        assert!(marker.is_none());
    }

    #[test]
    fn adopted_landing_reports_only_a_current_missing_group() {
        assert_eq!(adoption_decision(false, true), AdoptionDecision::Ignore);
        assert_eq!(adoption_decision(false, false), AdoptionDecision::Ignore);
        assert_eq!(adoption_decision(true, true), AdoptionDecision::Land);
        assert_eq!(
            adoption_decision(true, false),
            AdoptionDecision::ReportStale
        );
    }

    #[test]
    fn deferred_preset_survives_unrelated_iterations_and_releases_on_match() {
        let intent = thegn_core::store::IntentRow {
            id: 1,
            kind: "preset".into(),
            payload: String::new(),
            created_at: 0,
        };
        let mut deferred = Some((8, intent));
        assert!(seed_deferred_preset(Some(7), &mut deferred).is_none());
        assert!(deferred.is_some());
        assert!(seed_deferred_preset(None, &mut deferred).is_none());
        let released = seed_deferred_preset(Some(8), &mut deferred);
        assert!(released.is_some());
        assert!(deferred.is_none());
    }

    #[test]
    fn stale_cold_result_clears_only_its_own_spinner() {
        let mut pending = PendingSwitch::default();
        let first = pending.begin(SwitchRequestSpec {
            target: "/one".into(),
            group: None,
            after: AfterSwitch::default(),
        });
        pending.set_spinner(first.seq, "⠋ Opening one…".into());
        let second = pending.begin(SwitchRequestSpec {
            target: "/two".into(),
            group: None,
            after: AfterSwitch::default(),
        });
        pending.set_spinner(second.seq, "⠙ Opening two…".into());
        let mut status = "⠙ Opening two…".to_string();
        pending.clear_spinner_if_matches(first.seq, &mut status);
        assert_eq!(status, "⠙ Opening two…");
        pending.clear_spinner_if_matches(second.seq, &mut status);
        assert!(status.is_empty());
    }

    #[test]
    fn jump_status_is_suppressed_until_pending_activation_lands() {
        assert!(!should_replace_jump_status(true));
        assert!(should_replace_jump_status(false));
    }

    #[test]
    fn connect_root_tab_is_resolved_against_the_current_session_paths() {
        let requested = vec![
            ("/a".to_string(), "/a".to_string()),
            ("/b".to_string(), "/b".to_string()),
        ];
        let current = vec!["/b".to_string(), "/a".to_string()];
        assert_eq!(
            resolve_connect_tab_index(true, 1, &requested, &current),
            Some(0)
        );
        assert_eq!(
            resolve_connect_tab_index(false, 1, &requested, &current),
            None
        );
        assert_eq!(
            resolve_connect_tab_index(true, 1, &requested, &["/a".into()]),
            None
        );
    }
}
