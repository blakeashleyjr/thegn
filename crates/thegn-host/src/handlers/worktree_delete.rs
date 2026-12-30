//! Loop-side handling of worktree-group delete requests (`Action::CloseWorktree`
//! and `SidebarOutcome::DeleteGroups`). Extracted from `run.rs` (file-size
//! ratchet) and, critically, adds the uncommitted-changes safety net: a dirty
//! target forces the warning confirm menu even when `confirm_delete` is off, so
//! a delete-from-disk of unsaved work is never silent.
//!
//! Runs ON the loop and stays I/O-free: dirtiness is a cached in-memory lookup
//! into `sidebar_status.git` (populated off-thread by the hydration pass) — this
//! MUST NOT run blocking git on the event loop.

use crate::compositor::Rect;
use crate::menu::{self, MenuOverlay};
use std::path::Path;

/// Map target indices to their groups' stable names (skipping any out of range),
/// for stashing across a confirm modal.
pub(crate) fn group_names_for(session: &crate::session::Session, targets: &[usize]) -> Vec<String> {
    targets
        .iter()
        .filter_map(|&i| session.worktrees.get(i).map(|g| g.name.clone()))
        .collect()
}

/// Re-resolve stashed group names to their *current* indices. Names that no
/// longer exist (reaped while the modal was open) are dropped, so a confirm can
/// only ever act on groups that still exist under the name the user saw.
pub(crate) fn resolve_group_indices(
    session: &crate::session::Session,
    names: &[String],
) -> Vec<usize> {
    names
        .iter()
        .filter_map(|name| session.worktrees.iter().position(|g| &g.name == name))
        .collect()
}

/// Refuse name-based activation when the resident or registered worktree is
/// already being destroyed.
pub(crate) fn pending_delete_refusal(
    name: &str,
    session: &crate::session::Session,
    db_worktrees: &[crate::sidebar::DbWorktree],
    deleting: &std::collections::HashSet<String>,
) -> Option<String> {
    if deleting.is_empty() {
        return None;
    }
    let is_pending = session
        .worktrees
        .iter()
        .any(|group| group.name == name && deleting.contains(&group.path))
        || db_worktrees
            .iter()
            .any(|worktree| worktree.tab_name == name && deleting.contains(&worktree.path));
    is_pending.then(|| format!("'{name}' is being deleted"))
}

/// Resolve a visible row target to its pending worktree path, if any.
pub(crate) fn pending_target_refusal(
    target: &crate::sidebar::RowTarget,
    session: &crate::session::Session,
    db_worktrees: &[crate::sidebar::DbWorktree],
    deleting: &std::collections::HashSet<String>,
) -> Option<String> {
    match target {
        crate::sidebar::RowTarget::Tab(gi, _) => session.worktrees.get(*gi).and_then(|group| {
            deleting
                .contains(&group.path)
                .then(|| format!("'{}' is being deleted", group.name))
        }),
        crate::sidebar::RowTarget::Workspace { repo_path, group } if repo_path != "terminal" => {
            group
                .as_deref()
                .and_then(|name| pending_delete_refusal(name, session, db_worktrees, deleting))
        }
        _ => None,
    }
}

pub(crate) struct DeleteCtx<'a> {
    pub session: &'a mut crate::session::Session,
    pub panes: &'a mut crate::panes::Panes,
    pub model: &'a mut crate::chrome::FrameModel,
    pub sb: &'a mut crate::run::SidebarState,
    pub drawer_runtime: &'a mut crate::run::DrawerRuntime,
    pub active_menu: &'a mut Option<MenuOverlay>,
    /// Targets stashed across the confirm modal as **stable group names**, not
    /// indices: a background reap/prune can shift `session.worktrees` indices
    /// while the modal is open, so an index captured at open time would resolve
    /// to a *different* worktree on confirm (and delete the wrong files).
    /// Re-resolved to current indices via [`resolve_group_indices`] on confirm.
    pub pending: &'a mut Option<Vec<String>>,
    pub need_relayout: &'a mut bool,
    pub waker: &'a termwiz::terminal::TerminalWaker,
    pub cfg: &'a thegn_core::config::Config,
    pub center: Rect,
    pub confirm_delete: bool,
    pub group_indexed_state: crate::handlers::tab_keys::GroupIndexedState<'a>,
}

fn remote_delete_description(
    session: &crate::session::Session,
    status: &crate::sidebar::SidebarStatus,
    targets: &[usize],
) -> Option<(String, bool, bool)> {
    let mut placements = Vec::new();
    let mut unpulled = false;
    let mut provider = false;
    for &index in targets {
        let Some(group) = session.worktrees.get(index) else {
            continue;
        };
        let Some(placement) = status.delete_placements.get(&group.path) else {
            continue;
        };
        let display = crate::merge_sweep::safe_display(&placement.display);
        if !placements.contains(&display) {
            placements.push(display);
        }
        unpulled |= placement.unpulled;
        provider |= placement.provider;
    }
    (!placements.is_empty()).then(|| (placements.join(", "), unpulled, provider))
}

fn lead_terminal_close_refusal(
    session: &crate::session::Session,
    targets: &[usize],
) -> Option<&'static str> {
    let [gi] = targets else {
        return None;
    };
    let group = session.worktrees.get(*gi)?;
    (group.kind == crate::session::GroupKind::Terminal
        && crate::lead::group::is_lead_group(&group.name))
    .then_some("The Lead can't be closed from the sidebar")
}

fn delete_details_verified(session: &crate::session::Session, targets: &[usize]) -> bool {
    let active_path = session.active_group().map(|group| group.path.as_str());
    let live_agents = crate::agent_output::snapshot_live_agents();
    let paths: Option<Vec<&str>> = targets
        .iter()
        .map(|&index| {
            session
                .worktrees
                .get(index)
                .map(|group| group.path.as_str())
        })
        .collect();
    paths.is_some_and(|paths| delete_paths_verified(&paths, active_path, &live_agents))
}

fn delete_paths_verified(
    paths: &[&str],
    active_path: Option<&str>,
    live_agents: &std::collections::BTreeSet<String>,
) -> bool {
    paths
        .iter()
        .all(|path| active_path == Some(*path) || live_agents.contains(*path))
}

/// Resolve the sidebar's `d` into the close-or-delete chooser: a
/// *disambiguation* modal (close = safe default / delete = danger arm), so it
/// ALWAYS opens regardless of `confirm_delete`. The dirty-tree variant
/// preserves the safety net verbatim — it shouts the dirty names and
/// pre-selects Cancel. Pending targets are stashed for the Pick handler
/// (`ConfirmCloseWorktrees` / `ConfirmDeleteWorktrees`).
pub(crate) fn request_close_or_delete(mut cx: DeleteCtx<'_>, raw_targets: Vec<usize>) {
    let (targets, skipped_home) = crate::run::deletable_group_targets(cx.session, raw_targets);
    if targets.is_empty() {
        cx.model.status = if skipped_home > 0 {
            "The home worktree can't be closed or deleted".into()
        } else {
            "No worktree selected".into()
        };
        return;
    }
    let (names, dirty_names) = target_names(&mut cx, &targets);
    if !delete_details_verified(cx.session, &targets) {
        *cx.active_menu = Some(menu::close_or_delete_unverified_menu(
            names.len(),
            &names.join(", "),
        ));
        *cx.pending = Some(group_names_for(cx.session, &targets));
        return;
    }
    let remote = remote_delete_description(cx.session, &cx.model.sidebar_status, &targets);
    *cx.active_menu = Some(if dirty_names.is_empty() {
        if let Some((placement, unpulled, provider)) = remote {
            menu::close_or_delete_remote_menu(
                names.len(),
                &names.join(", "),
                &placement,
                unpulled,
                provider,
            )
        } else {
            menu::close_or_delete_menu(names.len(), &names.join(", "))
        }
    } else if let Some((placement, unpulled, provider)) = remote {
        menu::close_or_delete_remote_menu_dirty(
            dirty_names.len(),
            &dirty_names.join(", "),
            &placement,
            unpulled,
            provider,
        )
    } else {
        menu::close_or_delete_menu_dirty(dirty_names.len(), &dirty_names.join(", "))
    });
    *cx.pending = Some(group_names_for(cx.session, &targets));
}

/// Close (forget) the worktree groups at `targets` — the `[c]` arm of the
/// chooser and the menu's "Close": branch + files stay on disk, the groups
/// leave the session and the DB registry. Restores focus to the pre-close
/// active group when it survives. (The former inline `CloseGroups` body from
/// `run.rs`, shared by the direct outcome and the chooser's Pick handler.)
pub(crate) fn perform_close(cx: &mut DeleteCtx<'_>, targets: Vec<usize>) {
    let (mut targets, skipped_home) = crate::run::deletable_group_targets(cx.session, targets);
    if targets.is_empty() {
        cx.model.status = if skipped_home > 0 {
            "The home worktree can't be closed".into()
        } else {
            "No worktree selected".into()
        };
        return;
    }

    // A close forgets rows in this machine's registry; on a remote connection
    // the worktrees are the server's. Terminals have no checkout and still close.
    let closes_worktree = targets.iter().any(|&gi| {
        cx.session
            .worktrees
            .get(gi)
            .is_some_and(|g| g.kind != crate::session::GroupKind::Terminal)
    });
    if closes_worktree
        && let Some(refusal) =
            crate::worktree_lifecycle::remote_connection_refusal("Closing a worktree")
    {
        cx.model.status = refusal;
        return;
    }

    // Capture the groups and worktree paths being closed BEFORE the loop shifts indices, so
    // we can optimistically drop their merge-queue rows from the in-memory model
    // (the authoritative DB delete happens in `forget_worktree_group`; this keeps
    // the MQ badge correct on the same frame instead of next hydration tick).
    let removed_paths: Vec<String> = targets
        .iter()
        .filter_map(|&gi| cx.session.worktrees.get(gi).map(|g| g.path.clone()))
        .filter(|p| !p.is_empty())
        .collect();

    let removed_groups: Vec<crate::session::WorktreeGroup> = targets
        .iter()
        .filter_map(|&gi| cx.session.worktrees.get(gi).cloned())
        .collect();
    for group in removed_groups
        .iter()
        .filter(|g| g.kind == crate::session::GroupKind::Terminal)
    {
        crate::lead::mcp::revoke_closed_tab_off_loop(cx.cfg, &group.name, 0);
    }
    let session_id = cx.session.id.clone();
    // Now, not in the queued cleanup: that may run after the path is reopened.
    for path in &removed_paths {
        crate::revtunnel::stop_worktree(path);
    }

    // Closing a group keeps its checkout, so the destroy worker cannot own
    // the session boundary. Release any live session latch before removing
    // the group; otherwise reopening it in this process suppresses the next
    // session_start and session_end never runs for an explicit close.
    let mut session_end_errors = Vec::new();
    for group in &removed_groups {
        if !group.path.is_empty()
            && let Err(error) = crate::worktree_lifecycle::session_end_once(
                cx.cfg,
                std::path::Path::new(&group.path),
                Some(cx.waker.clone()),
            )
        {
            session_end_errors.push(format!("{}: {error}", group.path));
        }
    }

    // Cache pruning is a worker operation. Close from the highest index down so
    // earlier in-memory indices stay valid without opening SQLite on the loop.
    let cfg = cx.cfg.clone();
    crate::db_task::persist_critical(move |db| {
        let outcome = close_groups_durably(db, &session_id, &removed_groups, Some(&cfg));
        if let Some(notice) = close_failure_notice(&outcome.failures) {
            crate::db_task::status(&notice);
        } else if let Some(notice) = kept_sandbox_notice(&outcome.kept) {
            crate::db_task::status(&notice);
        }
    });

    // Plan the landing against the rows still on screen, then close from the
    // highest index down so earlier indices stay valid.
    let removed: Vec<&str> = removed_paths.iter().map(String::as_str).collect();
    let landing = Landing::plan(cx.model, cx.session, cx.sb, &removed);
    targets.sort_unstable_by(|a, b| b.cmp(a));
    let mut active_removed = false;
    for gi in targets {
        active_removed |= remove_group(cx.session, cx.panes, gi, Some(&mut cx.group_indexed_state));
    }
    if active_removed {
        landing.land(cx.session);
    }
    // A worktree re-created at an old path must not inherit its drawer panes.
    for path in &removed_paths {
        cx.drawer_runtime
            .forget_worktree(std::path::Path::new(path), cx.panes);
    }

    cx.model
        .panel
        .merge_queue
        .retain(|r| !removed_paths.contains(&r.worktree));

    if skipped_home > 0 {
        cx.model.status = "The home worktree can't be closed".into();
    }
    crate::run::persist_session_layout_cached(cx.session);
    cx.sb.marked.clear();
    crate::run::refresh_tab_model(cx.model, cx.session, cx.sb);
    if !session_end_errors.is_empty() {
        cx.model.status = format!(
            "Closed worktree; session_end failed to start: {}",
            session_end_errors.join("; ")
        );
    }
    landing.place_cursor(cx.model, cx.sb);
    *cx.need_relayout = true;
    if let Some(dir) = crate::run::active_cwd(cx.session) {
        cx.drawer_runtime
            .reconcile(cx.cfg, &dir, cx.panes, cx.center);
    }
}

/// What closing a set of groups did: the closes that were not recorded, and
/// the provider sandboxes the close left running.
#[derive(Debug, Default)]
pub(crate) struct CloseOutcome {
    pub(crate) failures: Vec<String>,
    /// `(provider, sandbox name)` for each closed provider worktree.
    pub(crate) kept: Vec<(String, String)>,
}

/// The provider sandbox a worktree row is bound to, when its stored location
/// is a provider one. Local rows return `None` without any env resolution.
/// A resolution error is a debug log only.
fn kept_sandbox_for_with(
    db: &thegn_core::db::Db,
    cfg: &thegn_core::config::Config,
    path: &str,
    bound: &mut dyn FnMut(&str) -> anyhow::Result<crate::provider_git::OfflineBinding>,
) -> Option<(String, String)> {
    use thegn_core::store::WorkspaceStore;
    let sandbox = match bound(path) {
        Ok(crate::provider_git::OfflineBinding::Unbound) => return None,
        Ok(crate::provider_git::OfflineBinding::Bound { sandbox }) => sandbox,
        Ok(crate::provider_git::OfflineBinding::BoundUnknown) => "unknown".into(),
        Err(error) => {
            tracing::debug!(target: "thegn::worktree", %error, "kept-sandbox notice: offline binding lookup failed");
            return None;
        }
    };
    let repo = db.repo_root_for(path).ok().flatten().unwrap_or_default();
    let provider = match db.effective_env_checked(path, &repo) {
        Ok(Some(env)) => cfg
            .env
            .get(&env)
            .map(|e| e.provider.provider.trim().to_string())
            .filter(|provider| !provider.is_empty())
            .unwrap_or_else(|| "provider".into()),
        Ok(None) => "provider".into(),
        Err(error) => {
            tracing::debug!(target: "thegn::worktree", %error, "kept-sandbox notice: env lookup failed");
            "provider".into()
        }
    };
    Some((provider, sandbox))
}

fn kept_sandbox_for(
    db: &thegn_core::db::Db,
    cfg: &thegn_core::config::Config,
    path: &str,
) -> Option<(String, String)> {
    kept_sandbox_for_with(db, cfg, path, &mut |path| {
        crate::provider_git::bound_offline(cfg, path)
    })
}

/// The one-line notice for sandboxes a close left running.
pub(crate) fn kept_sandbox_notice(kept: &[(String, String)]) -> Option<String> {
    match kept {
        [] => None,
        [(provider, name)] => {
            let name = crate::merge_sweep::safe_display(name);
            let provider = crate::merge_sweep::safe_display(provider);
            if provider == "provider" {
                Some(format!(
                    "Closed. Sandbox {name} ({provider}) was kept and may still bill when awake; reopen the worktree to use it."
                ))
            } else {
                Some(format!(
                    "Closed. Sandbox {name} ({provider}) was kept and may still bill when awake; reopen the worktree to use it, or run `thegn env reap --provider {provider}` to remove it."
                ))
            }
        }
        many => {
            let names = many
                .iter()
                .map(|(_, name)| crate::merge_sweep::safe_display(name))
                .collect::<Vec<_>>()
                .join(", ");
            Some(format!("{} sandboxes kept: {names}", many.len()))
        }
    }
}

pub(crate) fn close_groups_durably(
    db: &thegn_core::db::Db,
    session_id: &str,
    groups: &[crate::session::WorktreeGroup],
    cfg: Option<&thegn_core::config::Config>,
) -> CloseOutcome {
    let mut failures = Vec::new();
    let mut kept = Vec::new();
    for group in groups {
        if group.kind == crate::session::GroupKind::Terminal {
            // The follow-up session-layout persist removes the terminal's
            // layout rows. Deleting them by name here would also drop a
            // same-named worktree's layout, and the worktree registry and
            // caches are not ours to touch.
            crate::run::forget_terminal_group(&group.name);
            continue;
        }
        if group.path.is_empty() {
            crate::run::forget_worktree_group(db, session_id, group, true, cfg);
            continue;
        }
        // Before the row is forgotten: the binding is gone afterwards.
        let kept_here = cfg.and_then(|cfg| kept_sandbox_for(db, cfg, &group.path));
        let result = thegn_core::worktree_suppress::keys_for(std::path::Path::new(&group.path))
            .and_then(|keys| {
                thegn_core::worktree_suppress::close_with_suppression(
                    db,
                    &group.path,
                    &keys,
                    &thegn_core::worktree_suppress::record_json(&group.path, &group.name),
                )
            });
        if let Err(error) = result {
            tracing::warn!(
                target: "thegn::worktree",
                path = %group.path,
                %error,
                "close kept the worktree registered: could not record the close"
            );
            failures.push(format!("{}: {error}", group.path));
        } else {
            crate::run::forget_worktree_group(db, session_id, group, true, cfg);
            kept.extend(kept_here);
        }
    }
    CloseOutcome { failures, kept }
}

pub(crate) fn close_failure_notice(failures: &[String]) -> Option<String> {
    if failures.is_empty() {
        return None;
    }

    let shown = crate::merge_sweep::safe_display(&failures[0]);
    let shown = shown.chars().take(120).collect::<String>();
    Some(format!(
        "Close not recorded for {} worktree(s); first failure: {shown}",
        failures.len()
    ))
}

/// What the cached sidebar status says about a delete target's working tree.
/// `Unknown` (no entry: not yet hydrated, or the first-ever scan failed) is
/// NEVER clean — it takes the same always-confirm path as `Dirty`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetState {
    Clean,
    Dirty,
    Unknown,
}

fn target_state(glyphs: Option<&crate::sidebar::GitGlyphs>) -> TargetState {
    match glyphs {
        None => TargetState::Unknown,
        Some(gl)
            if gl.add == thegn_svc::git::DiffCount::Unavailable
                || gl.del == thegn_svc::git::DiffCount::Unavailable =>
        {
            TargetState::Unknown
        }
        Some(gl) if gl.dirty || gl.submodule_dirty => TargetState::Dirty,
        Some(_) => TargetState::Clean,
    }
}

/// Names for the menu body + the subset needing the warning menu (dirty or
/// unverified), from the cached sidebar status (keyed by worktree path). A
/// missing entry fails closed: it is listed as "status unknown".
fn target_names(cx: &mut DeleteCtx<'_>, targets: &[usize]) -> (Vec<String>, Vec<String>) {
    let mut names = Vec::with_capacity(targets.len());
    let mut dirty_names = Vec::new();
    for &gi in targets {
        if let Some(g) = cx.session.worktrees.get(gi) {
            names.push(g.name.clone());
            match target_state(cx.model.sidebar_status.git.get(&g.path)) {
                TargetState::Clean => {}
                TargetState::Dirty => dirty_names.push(g.name.clone()),
                TargetState::Unknown => dirty_names.push(format!("{} (status unknown)", g.name)),
            }
        }
    }
    (names, dirty_names)
}

/// Resolve a delete request into either a confirm menu (stashing the pending
/// targets for the menu's Pick handler) or an immediate disk-removal + UI
/// refresh. A target needs the warning menu when its cached `GitGlyphs.dirty` is set or
/// its status is unknown (unhydrated); ANY such target forces the warning menu regardless of `confirm_delete`. Sets
/// `model.status` on every path.
pub(crate) fn request_group_delete(mut cx: DeleteCtx<'_>, raw_targets: Vec<usize>) {
    // A standalone terminal isn't a git worktree: the delete path below only
    // touches the `worktrees` table (a terminal's `path` is empty), so it would
    // leave the `terminals` registry row + its sidebar entry behind. Route a
    // terminal target to the terminal-close confirm — the `sidebar-close-terminal`
    // menu handler calls `close_terminal`, which deletes the DB row and drops it
    // from the model, exactly like the sidebar `d` flow. Alt-X on a terminal
    // reaches here with the active group as the sole target.
    if let [gi] = raw_targets[..]
        && cx.session.worktrees.get(gi).map(|g| g.kind) == Some(crate::session::GroupKind::Terminal)
    {
        if let Some(reason) = lead_terminal_close_refusal(cx.session, &raw_targets) {
            cx.model.status = reason.into();
            return;
        }
        let name = cx.session.worktrees[gi].name.clone();
        *cx.active_menu = Some(menu::confirm_menu(
            format!("Close terminal '{name}'?"),
            "the shell process ends; scrollback is lost",
            "sidebar-close-terminal",
            name,
            true,
        ));
        return;
    }
    let (targets, skipped_home) = crate::run::deletable_group_targets(cx.session, raw_targets);
    if targets.is_empty() {
        cx.model.status = if skipped_home > 0 {
            "Root workspace cannot be deleted".into()
        } else {
            "No worktree selected".into()
        };
        return;
    }

    let (names, dirty_names) = target_names(&mut cx, &targets);
    let any_dirty = !dirty_names.is_empty();
    if !delete_details_verified(cx.session, &targets) {
        *cx.active_menu = Some(menu::delete_unverified_worktree_menu(
            names.len(),
            &names.join(", "),
        ));
        *cx.pending = Some(group_names_for(cx.session, &targets));
        return;
    }
    let remote = remote_delete_description(cx.session, &cx.model.sidebar_status, &targets);

    // Dirty ALWAYS confirms (safety net); clean confirms only when configured.
    if any_dirty || cx.confirm_delete {
        *cx.active_menu = Some(if any_dirty {
            if let Some((placement, unpulled, provider)) = remote {
                menu::delete_remote_worktree_menu_dirty(
                    dirty_names.len(),
                    &dirty_names.join(", "),
                    &placement,
                    unpulled,
                    provider,
                )
            } else {
                menu::delete_worktree_menu_dirty(dirty_names.len(), &dirty_names.join(", "))
            }
        } else if let Some((placement, unpulled, provider)) = remote {
            menu::delete_remote_worktree_menu(
                names.len(),
                &names.join(", "),
                &placement,
                unpulled,
                provider,
            )
        } else {
            menu::delete_worktree_menu(names.len(), &names.join(", "))
        });
        *cx.pending = Some(group_names_for(cx.session, &targets));
        return;
    }

    // Clean + confirm disabled: remove from disk now, then refresh the UI.
    perform_delete(&mut cx, targets);
}

/// Delete `targets` from disk (keep_files = false).
fn perform_delete(cx: &mut DeleteCtx<'_>, targets: Vec<usize>) {
    confirm_delete_worktrees(cx, targets, false, false);
}

/// The `ConfirmDeleteWorktrees` menu-Pick path from `run.rs`: same body as
/// `perform_delete` but honoring the chooser's `keep_files` (Close-keeps-files
/// vs delete-from-disk). Exposed so the loop's confirm arm delegates here
/// instead of re-inlining `delete_groups` + refresh.
///
/// Teardown is scheduled in the background. Its row is hidden and focus/cursor
/// land immediately; the session group remains until worker success, so a
/// failure can restore the row in place without moving focus again.
pub(crate) fn confirm_delete_worktrees(
    cx: &mut DeleteCtx<'_>,
    targets: Vec<usize>,
    keep_files: bool,
    force: bool,
) {
    let (status, scheduled) = crate::run::delete_groups_with_mode(
        cx.session,
        cx.panes,
        targets,
        keep_files,
        crate::worktree_lifecycle::mode_for_user(force, false),
        Some(cx.waker.clone()),
    );
    cx.model.status = status;
    if begin_optimistic_delete(cx.session, cx.model, cx.sb, &scheduled) {
        crate::run::persist_session_layout_cached(cx.session);
        if let Some(dir) = crate::run::active_cwd(cx.session) {
            cx.drawer_runtime
                .reconcile(cx.cfg, &dir, cx.panes, cx.center);
        }
    }
    cx.sb.marked.clear();
    crate::run::refresh_tab_model(cx.model, cx.session, cx.sb);
    *cx.need_relayout = true;
}

/// Hide pending worktree rows and their pipeline mirrors without changing
/// their session or sidebar index.
pub(crate) fn hide_pending_deletes(
    rows: &mut [crate::sidebar::SidebarRow],
    deleting: &std::collections::HashSet<String>,
) {
    if deleting.is_empty() {
        return;
    }
    for index in 0..rows.len() {
        let hidden_depth = {
            let row = &mut rows[index];
            if matches!(
                row.kind,
                crate::sidebar::RowKind::Worktree | crate::sidebar::RowKind::PipelineWorktree
            ) && let Some(path) = &row.worktree_path
                && deleting.contains(path)
            {
                row.visible = false;
                Some(row.depth)
            } else {
                None
            }
        };
        if let Some(depth) = hidden_depth
            && let Some(parent) = rows[..index]
                .iter_mut()
                .rev()
                .find(|candidate| candidate.depth < depth)
            && matches!(
                parent.kind,
                crate::sidebar::RowKind::Folder
                    | crate::sidebar::RowKind::PipelineLane
                    | crate::sidebar::RowKind::OtherGroup
                    | crate::sidebar::RowKind::BatchGroup
            )
        {
            parent.child_count = parent.child_count.saturating_sub(1);
        }
    }
}

/// Mark scheduled paths pending and move focus/cursor once, based on the rows
/// currently shown. Returns whether the active group moved.
pub(crate) fn begin_optimistic_delete(
    session: &mut crate::session::Session,
    model: &mut crate::chrome::FrameModel,
    sb: &mut crate::run::SidebarState,
    scheduled: &[String],
) -> bool {
    if scheduled.is_empty() {
        return false;
    }
    let removed: Vec<&str> = scheduled.iter().map(String::as_str).collect();
    let landing = Landing::plan(model, session, sb, &removed);
    let active_name = session.active_group().map(|group| group.name.clone());
    let active_scheduled = session
        .active_group()
        .is_some_and(|group| scheduled.iter().any(|path| path == &group.path));
    sb.deleting.extend(scheduled.iter().cloned());
    if active_scheduled {
        landing.land(session);
        if session
            .active_group()
            .is_some_and(|group| sb.deleting.contains(&group.path))
            && let Some(index) = active_name.as_ref().and_then(|name| {
                session
                    .worktrees
                    .iter()
                    .position(|group| &group.name == name)
            })
        {
            session.switch_to(index);
        }
    }
    let active_moved = active_scheduled
        && active_name.as_ref().is_some_and(|name| {
            session
                .active_group()
                .is_some_and(|group| &group.name != name)
        });
    crate::run::refresh_tab_model(model, session, sb);
    landing.place_cursor(model, sb);
    active_moved
}

/// Where focus goes when worktree rows leave the tree, planned against the
/// PRE-removal sidebar rows — the order the user was looking at.
///
/// The removal primitive (`switch_to` + `close_active_group`) lands the active
/// pointer on whatever slid into the freed *session* slot, and session order is
/// not display order (sort, pins, folders, home-first), so on screen that read
/// as a jump to a random row — often the home row at the very top — and
/// `focus_active_row` then dragged a focused cursor there too. Instead:
///
/// - a surviving active worktree stays active ([`remove_group`] re-pins it by
///   name), whichever worktree was removed;
/// - a removed active worktree hands focus to its **next** visible worktree in
///   the same workspace, else the **previous** one — the `NextWorktree` rule —
///   with [`landing_for_slug`] as the last resort (row not visible, no live
///   neighbour);
/// - a focused cursor that sat on a removed row moves to that row's neighbour
///   by the same rule; anywhere else, `SidebarState::rebuild`'s identity
///   re-anchor keeps it on its row. An unfocused cursor follows the active row
///   as it always does.
#[derive(Debug, Default)]
pub(crate) struct Landing {
    /// Group name of the active row's surviving live neighbour.
    active: Option<String>,
    /// The active worktree's workspace slug, for the fallback.
    slug: Option<String>,
    /// `pin_key` of the row a focused cursor on a removed row moves to.
    cursor: Option<String>,
}

impl Landing {
    /// Plan against `model.sidebar_rows` as currently built for `session`,
    /// before any of the worktrees at `removed` (paths) leave it.
    pub(crate) fn plan(
        model: &crate::chrome::FrameModel,
        session: &crate::session::Session,
        sb: &crate::run::SidebarState,
        removed: &[&str],
    ) -> Self {
        use crate::sidebar::{RowTarget, SidebarRow};
        let rows: Vec<&SidebarRow> = model.sidebar_rows.iter().filter(|r| r.visible).collect();
        let gone = |r: &SidebarRow| {
            r.worktree_path
                .as_deref()
                .is_some_and(|p| removed.contains(&p))
        };
        // The nearest surviving worktree row of `at`'s workspace that passes
        // `keep`: after `at` first, else before it.
        let neighbour = |at: usize, keep: &dyn Fn(&SidebarRow) -> bool| {
            let slug = &rows[at].workspace_slug;
            let order: Vec<usize> = (0..rows.len())
                .filter(|&i| {
                    i == at
                        || (rows[i].kind.is_worktree()
                            && &rows[i].workspace_slug == slug
                            && keep(rows[i]))
                })
                .collect();
            let deleted: std::collections::HashSet<usize> =
                order.iter().copied().filter(|&i| gone(rows[i])).collect();
            let pos = order.iter().position(|&i| i == at)?;
            next_or_prev(&order, pos, &deleted)
        };

        let active_group = session.active_group();
        let slug = active_group.and_then(|g| crate::sidebar::split_tab(&g.name).map(|(s, _)| s));
        // Resolved by path, not by the row's group index: a batch of worker
        // completions removes several groups against one plan, and the rows'
        // `Tab(gi, _)` indices go stale after the first.
        let active = active_group
            .filter(|g| !g.path.is_empty() && removed.contains(&g.path.as_str()))
            .and_then(|g| {
                rows.iter().position(|r| {
                    r.kind.is_worktree() && r.worktree_path.as_deref() == Some(&g.path)
                })
            })
            .and_then(|at| neighbour(at, &|r| matches!(r.tab_target, Some(RowTarget::Tab(..)))))
            .and_then(|i| rows[i].worktree_path.as_deref())
            .and_then(|p| session.worktrees.iter().find(|g| g.path == p))
            .map(|g| g.name.clone());
        let cursor = Some(sb.cursor)
            .filter(|&c| sb.focused && rows.get(c).is_some_and(|r| gone(r)))
            .and_then(|c| neighbour(c, &|_| true))
            .map(|i| rows[i].pin_key.clone())
            .filter(|k| !k.is_empty());
        Self {
            active,
            slug,
            cursor,
        }
    }

    /// Re-point `session.active` after the active worktree was removed.
    pub(crate) fn land(&self, session: &mut crate::session::Session) {
        let target = self
            .active
            .as_deref()
            .and_then(|name| session.worktrees.iter().position(|g| g.name == name))
            .or_else(|| landing_for_slug(session, self.slug.as_deref()));
        if let Some(idx) = target {
            session.switch_to(idx);
        }
    }

    /// Seat a focused cursor that sat on a removed row on the planned
    /// neighbour. Call after the rows are rebuilt.
    pub(crate) fn place_cursor(
        &self,
        model: &mut crate::chrome::FrameModel,
        sb: &mut crate::run::SidebarState,
    ) {
        if !sb.focused {
            return;
        }
        if let Some(key) = &self.cursor
            && let Some(idx) = model
                .sidebar_rows
                .iter()
                .filter(|r| r.visible)
                .position(|r| &r.pin_key == key)
        {
            sb.cursor = idx;
            sb.sync(model);
        }
    }
}

/// Remove group `gi` from the session, reaping its panes, WITHOUT moving focus
/// off a surviving active group. Returns whether the removed group was the
/// active one — the caller's cue to [`Landing::land`].
pub(crate) fn remove_group(
    session: &mut crate::session::Session,
    panes: &mut crate::panes::Panes,
    gi: usize,
    group_indexed_state: Option<&mut crate::handlers::tab_keys::GroupIndexedState<'_>>,
) -> bool {
    let Some(group) = session.worktrees.get(gi) else {
        return false;
    };
    crate::panel_header_cache::remove_worktree(&group.path);
    crate::panel_git_cache::remove_worktree(Path::new(&group.path));
    for tab in &group.tabs {
        for id in tab.center.pane_ids() {
            panes.table.remove(&id);
            panes.forget_pane_metadata(id);
        }
    }
    // Rendering and Landing::plan use active_group(), which clamps stale
    // indices to the last group. Compare against that same effective index.
    let was_active = gi == session.active.min(session.worktrees.len() - 1);
    let prior = session.active_group().map(|g| g.name.clone());
    session.switch_to(gi);
    session.close_active_group();
    if let Some(state) = group_indexed_state {
        state.on_group_removed(gi);
    }
    if !was_active
        && let Some(name) = prior
        && let Some(idx) = session.worktrees.iter().position(|g| g.name == name)
    {
        session.switch_to(idx);
    }
    was_active
}

/// Given worktree group indices in sidebar-visual order (`order`), the position
/// of the active worktree within that order (`pos`), and the set of indices
/// being deleted, pick the neighbor to land on: the nearest surviving worktree
/// AFTER the active one, else the nearest surviving worktree BEFORE it. Returns
/// the pre-delete group index, or None if no neighbor survives. Pure so the
/// next/prev landing rule is unit-tested without a `FrameModel`.
fn next_or_prev(
    order: &[usize],
    pos: usize,
    deleted: &std::collections::HashSet<usize>,
) -> Option<usize> {
    let survives = |g: &&usize| !deleted.contains(g);
    // Forward: the next worktree; else backward: the previous one (deleted last).
    order[pos + 1..]
        .iter()
        .find(survives)
        .or_else(|| order[..pos].iter().rev().find(survives))
        .copied()
}

/// Pick a non-terminal group to focus after the active worktree was deleted.
/// Priority: (1) the home worktree of `slug`, (2) any non-terminal worktree of
/// `slug`, (3) the first non-terminal group anywhere. A workspace's home is
/// never deletable (`delete_groups` skips `GroupKind::Home`), so #1 resolves
/// whenever `slug` is known — this keeps focus in the workspace, never on the
/// Terminals section.
fn landing_for_slug(session: &crate::session::Session, slug: Option<&str>) -> Option<usize> {
    use crate::session::GroupKind;
    let slug_of = |name: &str| crate::sidebar::split_tab(name).map(|(s, _)| s);
    if let Some(slug) = slug {
        // Home of the same workspace first.
        if let Some(i) = session
            .worktrees
            .iter()
            .position(|g| g.kind == GroupKind::Home && slug_of(&g.name).as_deref() == Some(slug))
        {
            return Some(i);
        }
        // Any surviving non-terminal worktree of the same workspace.
        if let Some(i) = session.worktrees.iter().position(|g| {
            g.kind != GroupKind::Terminal && slug_of(&g.name).as_deref() == Some(slug)
        }) {
            return Some(i);
        }
    }
    // Fall back to the first non-terminal group anywhere.
    session
        .worktrees
        .iter()
        .position(|g| g.kind != GroupKind::Terminal)
}

#[cfg(test)]
mod tests {
    use super::{
        DeleteCtx, TargetState, close_failure_notice, close_groups_durably, delete_paths_verified,
        group_names_for, hide_pending_deletes, kept_sandbox_for_with, kept_sandbox_notice,
        landing_for_slug, lead_terminal_close_refusal, next_or_prev, pending_delete_refusal,
        pending_target_refusal, remote_delete_description, request_group_delete,
        resolve_group_indices, target_state,
    };
    #[cfg(unix)]
    use super::{confirm_delete_worktrees, perform_close};
    use crate::session::{GroupKind, Session, WorktreeGroup};
    use std::collections::HashSet;

    fn deleted(items: &[usize]) -> HashSet<usize> {
        items.iter().copied().collect()
    }

    #[test]
    fn dormant_delete_details_are_unverified_until_active_or_agent_live() {
        let live_agents = std::collections::BTreeSet::from(["/repo/agent".to_string()]);
        assert!(!delete_paths_verified(
            &["/repo/provider-dormant"],
            Some("/repo/active"),
            &live_agents,
        ));
        assert!(delete_paths_verified(
            &["/repo/active"],
            Some("/repo/active"),
            &live_agents,
        ));
        assert!(delete_paths_verified(
            &["/repo/agent"],
            Some("/repo/active"),
            &live_agents,
        ));
    }

    #[test]
    fn next_or_prev_lands_on_next_when_middle_deleted() {
        // Visual order [10, 20, 30]; active 20 (pos 1) deleted → next is 30.
        let order = [10, 20, 30];
        assert_eq!(next_or_prev(&order, 1, &deleted(&[20])), Some(30));
    }

    #[test]
    fn next_or_prev_lands_on_previous_when_last_deleted() {
        // Active is last (pos 2); nothing after it → previous survivor 20.
        let order = [10, 20, 30];
        assert_eq!(next_or_prev(&order, 2, &deleted(&[30])), Some(20));
    }

    #[test]
    fn next_or_prev_skips_a_run_of_deletions() {
        // Active 10 (pos 0) plus 20 and 30 all deleted → first survivor after is 40.
        let order = [10, 20, 30, 40];
        assert_eq!(next_or_prev(&order, 0, &deleted(&[10, 20, 30])), Some(40));
    }

    #[test]
    fn next_or_prev_finds_home_at_index_zero_backward() {
        // Only survivor is the home worktree at the top; active last is deleted.
        let order = [1, 2];
        assert_eq!(next_or_prev(&order, 1, &deleted(&[2])), Some(1));
    }

    #[test]
    fn next_or_prev_none_when_nothing_survives() {
        // The whole workspace order is being deleted → no neighbor.
        let order = [1, 2, 3];
        assert_eq!(next_or_prev(&order, 1, &deleted(&[1, 2, 3])), None);
    }

    fn group(name: &str, kind: GroupKind) -> WorktreeGroup {
        WorktreeGroup::new(name.to_string(), kind, String::new())
    }

    fn session_with(groups: Vec<WorktreeGroup>) -> Session {
        let mut s = Session::default();
        for g in groups {
            s.add_group(g);
        }
        s.active = 0;
        s
    }

    #[test]
    fn pending_targets_track_the_group_by_name_across_an_index_shift() {
        // User selects "b" (index 1) for delete; the confirm modal stashes NAMES.
        let s = session_with(vec![
            group("a", GroupKind::Branch),
            group("b", GroupKind::Branch),
            group("c", GroupKind::Branch),
        ]);
        let names = group_names_for(&s, &[1]);
        assert_eq!(names, vec!["b".to_string()]);

        // While the modal is open a background reap removes "a" (index 0), so
        // "b" is now at index 0. Re-resolving by name must yield the NEW index of
        // "b", not the stale index 1 (which now points at "c").
        let mut shifted = session_with(vec![
            group("b", GroupKind::Branch),
            group("c", GroupKind::Branch),
        ]);
        shifted.active = 0;
        assert_eq!(resolve_group_indices(&shifted, &names), vec![0]);

        // A name that vanished entirely resolves to nothing (never the wrong row).
        assert!(resolve_group_indices(&shifted, &["gone".to_string()]).is_empty());
    }

    #[test]
    fn unknown_status_is_never_clean() {
        use crate::sidebar::GitGlyphs;
        assert_eq!(target_state(None), TargetState::Unknown);
        assert_eq!(
            target_state(Some(&GitGlyphs::default())),
            TargetState::Clean
        );
        let unavailable = GitGlyphs {
            add: thegn_svc::git::DiffCount::Unavailable,
            del: thegn_svc::git::DiffCount::Unavailable,
            ..GitGlyphs::default()
        };
        assert_eq!(target_state(Some(&unavailable)), TargetState::Unknown);
        let dirty = GitGlyphs {
            dirty: true,
            ..GitGlyphs::default()
        };
        assert_eq!(target_state(Some(&dirty)), TargetState::Dirty);
        let sub = GitGlyphs {
            submodule_dirty: true,
            ..GitGlyphs::default()
        };
        assert_eq!(target_state(Some(&sub)), TargetState::Dirty);
    }

    #[test]
    fn lands_on_workspace_home_not_terminal() {
        // A terminal sits right after the branch worktree being deleted; the
        // landing must be the workspace's home, never the terminal.
        let s = session_with(vec![
            group("app/home", GroupKind::Home),
            group("term", GroupKind::Terminal),
        ]);
        assert_eq!(landing_for_slug(&s, Some("app")), Some(0));
    }

    #[test]
    fn prefers_home_over_sibling_branch() {
        let s = session_with(vec![
            group("app/other", GroupKind::Branch),
            group("app/home", GroupKind::Home),
            group("term", GroupKind::Terminal),
        ]);
        assert_eq!(landing_for_slug(&s, Some("app")), Some(1));
    }

    #[test]
    fn falls_back_to_first_non_terminal_when_slug_unknown() {
        let s = session_with(vec![
            group("term", GroupKind::Terminal),
            group("app/home", GroupKind::Home),
        ]);
        assert_eq!(landing_for_slug(&s, None), Some(1));
    }

    #[test]
    fn cross_workspace_home_not_chosen_over_own_branch() {
        // No home for slug "app" survives, so its own surviving branch wins over
        // another workspace's home.
        let s = session_with(vec![
            group("other/home", GroupKind::Home),
            group("app/feat", GroupKind::Branch),
            group("term", GroupKind::Terminal),
        ]);
        assert_eq!(landing_for_slug(&s, Some("app")), Some(1));
    }

    #[test]
    fn hide_pending_deletes_hides_only_the_pending_worktree_rows() {
        let mut rows = vec![
            crate::sidebar::SidebarRow::base(crate::sidebar::RowKind::Worktree, 1, "first", "app"),
            crate::sidebar::SidebarRow::base(
                crate::sidebar::RowKind::PipelineWorktree,
                1,
                "pipeline mirror",
                "app",
            ),
            crate::sidebar::SidebarRow::base(
                crate::sidebar::RowKind::Workspace,
                0,
                "workspace",
                "app",
            ),
            crate::sidebar::SidebarRow::base(crate::sidebar::RowKind::Worktree, 1, "second", "app"),
        ];
        rows[0].worktree_path = Some("/tmp/app-alpha".into());
        rows[1].worktree_path = Some("/tmp/app-alpha".into());
        rows[2].worktree_path = Some("/tmp/app-alpha".into());
        rows[3].worktree_path = Some("/tmp/app-zeta".into());
        let deleting = HashSet::from(["/tmp/app-alpha".to_string()]);

        super::hide_pending_deletes(&mut rows, &deleting);
        assert_eq!(
            rows.iter().map(|row| row.visible).collect::<Vec<_>>(),
            [false, false, true, true]
        );
    }

    #[test]
    fn pending_delete_refusal_names_only_pending_groups() {
        let session = session_with(vec![WorktreeGroup::new(
            "app/active",
            GroupKind::Branch,
            "/tmp/active",
        )]);
        let pending = HashSet::from(["/tmp/active".to_string(), "/tmp/parked".to_string()]);
        let parked = crate::sidebar::DbWorktree {
            slug: "app".into(),
            branch: "parked".into(),
            folder_gone: false,
            repo_path: "/repo".into(),
            tab_name: "app/parked".into(),
            path: "/tmp/parked".into(),
            folder_id: None,
            sandbox_backend: None,
            env_name: None,
            env_degraded: false,
            sandbox_profile: None,
            external: false,
        };
        assert_eq!(
            pending_delete_refusal("app/active", &session, &[], &pending),
            Some("'app/active' is being deleted".into())
        );
        assert_eq!(
            pending_delete_refusal(
                "app/parked",
                &session,
                std::slice::from_ref(&parked),
                &pending
            ),
            Some("'app/parked' is being deleted".into())
        );
        assert_eq!(
            pending_delete_refusal("app/other", &session, &[parked], &pending),
            None
        );
        assert_eq!(
            pending_delete_refusal("app/active", &session, &[], &HashSet::new()),
            None
        );
    }

    #[test]
    fn pending_target_refusal_covers_tab_and_workspace_targets() {
        let session = session_with(vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/home"),
            WorktreeGroup::new("app/branch", GroupKind::Branch, "/tmp/branch"),
        ]);
        let pending = HashSet::from(["/tmp/branch".to_string()]);
        assert_eq!(
            pending_target_refusal(
                &crate::sidebar::RowTarget::Tab(1, 0),
                &session,
                &[],
                &pending,
            ),
            Some("'app/branch' is being deleted".into())
        );
        assert_eq!(
            pending_target_refusal(
                &crate::sidebar::RowTarget::Workspace {
                    repo_path: session.id.clone(),
                    group: Some("app/branch".into()),
                },
                &session,
                &[],
                &pending,
            ),
            Some("'app/branch' is being deleted".into())
        );
        assert_eq!(
            pending_target_refusal(
                &crate::sidebar::RowTarget::Workspace {
                    repo_path: "terminal".into(),
                    group: Some("app/branch".into()),
                },
                &session,
                &[],
                &pending,
            ),
            None
        );
    }

    #[test]
    fn alt_x_lead_terminal_is_refused_with_the_sidebar_status() {
        let session = session_with(vec![WorktreeGroup::terminal(
            crate::lead::group::LEAD_GROUP_NAME,
        )]);
        assert_eq!(
            lead_terminal_close_refusal(&session, &[0]),
            Some("The Lead can't be closed from the sidebar")
        );
        assert_eq!(lead_terminal_close_refusal(&session, &[4]), None);
        assert_eq!(lead_terminal_close_refusal(&session, &[0, 1]), None);
    }

    /// A terminal on a private pty, for its waker. Keep both alive.
    #[cfg(unix)]
    fn pty_terminal() -> (std::fs::File, termwiz::terminal::unix::UnixTerminal) {
        use std::os::fd::FromRawFd;

        let mut master_fd = -1;
        let mut slave_fd = -1;
        // SAFETY: openpty initializes both descriptors on success; each is
        // immediately owned by a File below and remains live through waker creation.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master_fd,
                    &mut slave_fd,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        // Keep the PTY master alive while the terminal owns its duplicated slave.
        let master = unsafe { std::fs::File::from_raw_fd(master_fd) };
        let slave = unsafe { std::fs::File::from_raw_fd(slave_fd) };
        let caps = termwiz::caps::Capabilities::new_from_env().unwrap();
        let terminal =
            termwiz::terminal::unix::UnixTerminal::new_with(caps, &slave, &slave).unwrap();
        (master, terminal)
    }

    /// Run `act` against `session` with a throwaway UI around it. Returns the
    /// status line and the paths left marked as being deleted.
    #[cfg(unix)]
    fn with_delete_ctx(
        session: &mut Session,
        act: impl FnOnce(&mut DeleteCtx<'_>),
    ) -> (String, HashSet<String>) {
        use termwiz::terminal::Terminal;

        let (_master, terminal) = pty_terminal();
        let waker = terminal.waker();
        let (pane_tx, _pane_rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(pane_tx);
        let mut model = crate::chrome::FrameModel::default();
        let mut sb = crate::run::SidebarState::default();
        let mut drawer_runtime = crate::drawer_state::DrawerRuntime::default();
        let cfg = thegn_core::config::Config::default();
        act(&mut DeleteCtx {
            session,
            panes: &mut panes,
            model: &mut model,
            sb: &mut sb,
            drawer_runtime: &mut drawer_runtime,
            active_menu: &mut None,
            pending: &mut None,
            need_relayout: &mut false,
            waker: &waker,
            cfg: &cfg,
            center: crate::compositor::Rect::full(80, 24),
            confirm_delete: true,
            group_indexed_state: crate::handlers::tab_keys::GroupIndexedState {
                respawn_crash_count: &mut Default::default(),
                shell_watchdog_fired: &mut Default::default(),
                shell_watchdog_extended: &mut Default::default(),
            },
        });
        (model.status.clone(), sb.deleting.clone())
    }

    /// An existing directory registered in this machine's database, and a
    /// session whose second group points at it.
    #[cfg(unix)]
    fn registered_local_dir(root: &std::path::Path) -> (String, Session) {
        use thegn_core::store::WorkspaceStore;

        let dir = root.join("feature");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keep.txt"), "local work").unwrap();
        let path = dir.to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open_at(&thegn_core::db::state_db_path()).unwrap();
        db.put_worktree("app/feature", "/srv/app", &path, "feature", None, None)
            .unwrap();
        let session = session_with(vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/srv/app"),
            WorktreeGroup::new("app/feature", GroupKind::Branch, path.clone()),
        ]);
        (path, session)
    }

    #[cfg(unix)]
    fn assert_local_worktree_untouched(path: &str) {
        use thegn_core::store::WorkspaceStore;

        assert_eq!(
            std::fs::read_to_string(std::path::Path::new(path).join("keep.txt")).unwrap(),
            "local work"
        );
        let db = thegn_core::db::Db::open_at(&thegn_core::db::state_db_path()).unwrap();
        assert!(db.worktree_record(path).unwrap().is_some());
    }

    /// The (success, message) the destroy worker reports for `path`.
    #[cfg(unix)]
    fn wait_for_delete(path: &str) -> (bool, String) {
        use crate::worktree_lifecycle::LifecycleCompletion;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            for completion in crate::worktree_lifecycle::take_completions() {
                if let LifecycleCompletion::WorktreeDelete {
                    path: done,
                    success,
                    message,
                    ..
                } = completion
                    && done == path
                {
                    return (success, message);
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "delete worker timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Answer one control request with `status` and `body`; joins to the raw
    /// request.
    #[cfg(unix)]
    fn answer_one_request(
        listener: std::net::TcpListener,
        status: &'static str,
        body: String,
    ) -> std::thread::JoinHandle<String> {
        use std::io::{Read, Write};

        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            // The body is one flat JSON object, so its brace ends the request.
            while !request.ends_with(b"}") {
                let mut chunk = [0u8; 1024];
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0, "client closed before sending its request");
                request.extend_from_slice(&chunk[..n]);
            }
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8(request).unwrap()
        })
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_delete_goes_to_the_server_and_leaves_the_same_local_path_alone() {
        for (status, accepted) in [("200 OK", true), ("412 Precondition Failed", false)] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let _state = crate::testenv::IsolatedState::with_env(&[
                ("THEGN_CONTROL_ADDR", addr.as_str()),
                ("THEGN_CONTROL_TOKEN", "fixture-scoped-token"),
            ]);
            let temp = tempfile::tempdir().unwrap();
            let (path, mut session) = registered_local_dir(temp.path());
            let reply = if accepted {
                serde_json::json!({ "worktree": path, "deleted_files": true })
            } else {
                serde_json::json!({ "error": "uncommitted changes", "code": "failed_precondition" })
            };
            let server = answer_one_request(listener, status, reply.to_string());

            let (shown, deleting) = with_delete_ctx(&mut session, |cx| {
                confirm_delete_worktrees(cx, vec![1], false, false);
            });
            let (success, message) = wait_for_delete(&path);

            assert_eq!(shown, "Deleting 1 worktree(s) on the remote server…");
            assert_eq!(deleting, HashSet::from([path.clone()]));
            assert_eq!(success, accepted, "{message}");
            if !accepted {
                assert!(message.contains("uncommitted changes"), "{message}");
            }
            let request = server.join().unwrap();
            assert!(
                request.starts_with("POST /v1/worktrees/remove "),
                "{request}"
            );
            let (_, body) = request.split_once("\r\n\r\n").unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(body).unwrap(),
                serde_json::json!({ "worktree": path, "delete_files": true, "force": false })
            );
            assert_local_worktree_untouched(&path);
        }
    }

    #[cfg(unix)]
    #[test]
    fn remote_close_is_refused_and_keeps_the_local_row() {
        let _state = crate::testenv::IsolatedState::with_env(&[
            ("THEGN_CONTROL_ADDR", "127.0.0.1:4242"),
            ("THEGN_CONTROL_TOKEN", "fixture-scoped-token"),
        ]);
        let temp = tempfile::tempdir().unwrap();
        let (path, mut session) = registered_local_dir(temp.path());
        let refusal = "Closing a worktree is not available on a remote connection";

        let (shown, _) = with_delete_ctx(&mut session, |cx| perform_close(cx, vec![1]));
        assert_eq!(shown, refusal);
        let (shown, deleting) = with_delete_ctx(&mut session, |cx| {
            confirm_delete_worktrees(cx, vec![1], true, false);
        });
        assert_eq!(shown, refusal);
        assert!(deleting.is_empty());
        assert_eq!(session.worktrees.len(), 2);
        assert_local_worktree_untouched(&path);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn closing_a_worktree_aborts_its_reverse_tunnels_at_once() {
        let _state = crate::testenv::IsolatedState::with_env_unset(
            &[],
            &["THEGN_CONTROL_ADDR", "THEGN_CONTROL_TOKEN"],
        );
        let writer = crate::handlers::sidebar_persist::SidebarWriterTestGuard::new();
        // A relative path makes the queued cleanup refuse, so no teardown
        // worker outlives the test and only the close itself can stop tunnels.
        let path = "rel/close-stops-tunnels";
        let mut session = session_with(vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/srv/app"),
            WorktreeGroup::new("app/feature", GroupKind::Branch, path),
        ]);
        let tunnels = crate::revtunnel::ReverseTunnelSupervisor::global_for_test();
        let ticket = tunnels.activate(path);
        let task = tokio::spawn(std::future::pending());
        let abort = task.abort_handle();
        assert!(tunnels.arm_for_test(&ticket, 8484, task));

        with_delete_ctx(&mut session, |cx| perform_close(cx, vec![1]));

        assert!(!tunnels.has(path, 8484));
        assert!(
            !tunnels.arm_for_test(&ticket, 8484, tokio::spawn(std::future::pending())),
            "a connect in flight cannot re-arm the closed worktree"
        );
        crate::revtunnel::wait_finished(&abort).await;
        writer.flush();
    }

    #[cfg(unix)]
    #[test]
    fn local_delete_still_runs_the_local_destroy_worker() {
        let _state = crate::testenv::IsolatedState::with_env_unset(
            &[],
            &["THEGN_CONTROL_ADDR", "THEGN_CONTROL_TOKEN"],
        );
        let temp = tempfile::tempdir().unwrap();
        let (path, mut session) = registered_local_dir(temp.path());

        let (shown, _) = with_delete_ctx(&mut session, |cx| {
            confirm_delete_worktrees(cx, vec![1], false, false);
        });

        assert_eq!(shown, "Deleting 1 worktree(s) from disk…");
        // The directory is no git checkout, so only the local worker can
        // answer with this refusal.
        let (success, message) = wait_for_delete(&path);
        assert!(!success);
        assert!(
            message.contains("could not resolve repository"),
            "{message}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn request_group_delete_refuses_lead_without_opening_confirmation_menu() {
        use termwiz::terminal::Terminal;

        let (_master, terminal) = pty_terminal();
        let waker = terminal.waker();

        let mut session = session_with(vec![WorktreeGroup::terminal(
            crate::lead::group::LEAD_GROUP_NAME,
        )]);
        let (pane_tx, _pane_rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(pane_tx);
        let mut model = crate::chrome::FrameModel::default();
        let mut sb = crate::run::SidebarState::default();
        let mut drawer_runtime = crate::drawer_state::DrawerRuntime::default();
        let mut active_menu = None;
        let mut pending = None;
        let mut need_relayout = false;
        let cfg = thegn_core::config::Config::default();

        request_group_delete(
            DeleteCtx {
                session: &mut session,
                panes: &mut panes,
                model: &mut model,
                sb: &mut sb,
                drawer_runtime: &mut drawer_runtime,
                active_menu: &mut active_menu,
                pending: &mut pending,
                need_relayout: &mut need_relayout,
                waker: &waker,
                cfg: &cfg,
                center: crate::compositor::Rect::full(80, 24),
                confirm_delete: true,
                group_indexed_state: crate::handlers::tab_keys::GroupIndexedState {
                    respawn_crash_count: &mut Default::default(),
                    shell_watchdog_fired: &mut Default::default(),
                    shell_watchdog_extended: &mut Default::default(),
                },
            },
            vec![0],
        );

        assert_eq!(model.status, "The Lead can't be closed from the sidebar");
        assert!(active_menu.is_none());
    }

    #[test]
    fn missing_remote_delete_target_does_not_hide_valid_target_warning() {
        let session = session_with(vec![WorktreeGroup::new(
            "app/remote",
            GroupKind::Branch,
            "/wt/remote",
        )]);
        let mut status = crate::sidebar::SidebarStatus::default();
        status.delete_placements.insert(
            "/wt/remote".into(),
            crate::sidebar::RemoteDeletePlacement {
                display: "build-host-1".into(),
                unpulled: true,
                provider: true,
            },
        );

        assert_eq!(
            remote_delete_description(&session, &status, &[0, 99]),
            Some(("build-host-1".into(), true, true))
        );
    }

    #[test]
    fn hide_pending_deletes_drops_hidden_rows_from_folder_and_lane_counts() {
        let mut folder =
            crate::sidebar::SidebarRow::base(crate::sidebar::RowKind::Folder, 1, "folder", "app");
        folder.child_count = 2;
        let mut lane = crate::sidebar::SidebarRow::base(
            crate::sidebar::RowKind::PipelineLane,
            2,
            "lane",
            "app",
        );
        lane.child_count = 1;
        let mut pending_child = crate::sidebar::SidebarRow::base(
            crate::sidebar::RowKind::Worktree,
            2,
            "pending",
            "app",
        );
        pending_child.worktree_path = Some("/tmp/pending".into());
        let mut sibling = crate::sidebar::SidebarRow::base(
            crate::sidebar::RowKind::Worktree,
            2,
            "sibling",
            "app",
        );
        sibling.worktree_path = Some("/tmp/sibling".into());
        let mut mirror = crate::sidebar::SidebarRow::base(
            crate::sidebar::RowKind::PipelineWorktree,
            3,
            "mirror",
            "app",
        );
        mirror.worktree_path = Some("/tmp/mirror".into());
        let mut untouched_folder = crate::sidebar::SidebarRow::base(
            crate::sidebar::RowKind::Folder,
            0,
            "untouched",
            "other",
        );
        untouched_folder.child_count = 2;
        let untouched_child = crate::sidebar::SidebarRow::base(
            crate::sidebar::RowKind::Worktree,
            1,
            "untouched child",
            "other",
        );
        let mut rows = vec![
            untouched_folder,
            untouched_child,
            folder,
            pending_child,
            sibling,
            lane,
            mirror,
        ];

        hide_pending_deletes(
            &mut rows,
            &HashSet::from(["/tmp/pending".to_string(), "/tmp/mirror".to_string()]),
        );

        assert_eq!(rows[0].child_count, 2);
        assert_eq!(rows[2].child_count, 1);
        assert_eq!(rows[5].child_count, 0);
    }

    #[test]
    fn hide_pending_deletes_stops_parent_search_at_nearest_shallower_row() {
        let mut folder =
            crate::sidebar::SidebarRow::base(crate::sidebar::RowKind::Folder, 0, "folder", "app");
        folder.child_count = 3;
        let workspace = crate::sidebar::SidebarRow::base(
            crate::sidebar::RowKind::Workspace,
            0,
            "workspace",
            "app",
        );
        let mut pending = crate::sidebar::SidebarRow::base(
            crate::sidebar::RowKind::Worktree,
            1,
            "pending",
            "app",
        );
        pending.worktree_path = Some("/tmp/pending".into());
        let mut rows = vec![folder, workspace, pending];

        hide_pending_deletes(&mut rows, &HashSet::from(["/tmp/pending".to_string()]));

        assert_eq!(rows[0].child_count, 3);
    }

    #[test]
    fn close_suppress_records_and_forgets() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        use thegn_core::store::WorkspaceStore;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("external");
        let path = path.to_string_lossy().into_owned();
        db.put_worktree("repo/feature", "/repo", &path, "feature", None, None)
            .unwrap();
        let group = WorktreeGroup::new("repo/feature".to_string(), GroupKind::Branch, path.clone());

        assert!(
            close_groups_durably(&db, "session", &[group], None)
                .failures
                .is_empty()
        );

        assert!(db.worktree_record(&path).unwrap().is_none());
        let keys = thegn_core::worktree_suppress::keys_for(std::path::Path::new(&path)).unwrap();
        assert!(thegn_core::worktree_suppress::is_suppressed(&db, &keys).unwrap());
    }

    #[test]
    fn close_suppress_keeps_the_row_when_identity_fails() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        use thegn_core::store::WorkspaceStore;
        let path = "rel/wt";
        db.put_worktree("repo/feature", "/repo", path, "feature", None, None)
            .unwrap();
        let group = WorktreeGroup::new("repo/feature".to_string(), GroupKind::Branch, path);

        let failures = close_groups_durably(&db, "session", &[group], None).failures;

        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains(path));
        assert!(db.worktree_record(path).unwrap().is_some());
    }

    #[test]
    fn close_failure_notice_names_count_and_first_failed_close() {
        assert!(close_failure_notice(&[]).is_none());

        let failures = vec![
            "/worktrees/one: refused".into(),
            "/worktrees/two: refused".into(),
        ];
        let notice = close_failure_notice(&failures).unwrap();
        assert!(notice.contains("/worktrees/one"));
        assert!(!notice.contains("/worktrees/two"));
        assert!(notice.contains("first failure"));

        let unsafe_failure = vec!["/worktrees/unsafe\u{1b}[2J: refused".into()];
        let notice = close_failure_notice(&unsafe_failure).unwrap();
        assert!(!notice.contains('\u{1b}'));

        let failures = (1..=5)
            .map(|index| format!("/worktrees/{index}: refused"))
            .collect::<Vec<_>>();
        let notice = close_failure_notice(&failures).unwrap();
        assert!(notice.contains("/worktrees/1"));
        assert!(!notice.contains("/worktrees/2"));
        assert!(!notice.contains("/worktrees/3"));
        assert!(!notice.contains("/worktrees/4"));
        assert!(notice.contains("5 worktree(s)"));
    }

    #[test]
    fn kept_sandbox_notice_none_one_many() {
        assert!(kept_sandbox_notice(&[]).is_none());
        let one = kept_sandbox_notice(&[("sprites".into(), "wt-a".into())]).unwrap();
        assert!(one.contains("Sandbox wt-a (sprites) was kept"));
        assert!(one.contains("thegn env reap --provider sprites"));
        let unknown = kept_sandbox_notice(&[("provider".into(), "wt-a".into())]).unwrap();
        assert!(!unknown.contains("thegn env reap --provider provider"));
        let many = kept_sandbox_notice(&[
            ("sprites".into(), "a".into()),
            ("vercel".into(), "b".into()),
        ])
        .unwrap();
        assert_eq!(many, "2 sandboxes kept: a, b");
    }

    #[test]
    fn close_groups_reports_no_kept_sandbox_for_a_local_row() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        use thegn_core::store::WorkspaceStore;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("local").to_string_lossy().into_owned();
        db.put_worktree("repo/local", "/repo", &path, "local", None, None)
            .unwrap();
        let group = WorktreeGroup::new("repo/local".to_string(), GroupKind::Branch, path);
        let cfg = thegn_core::config::Config::default();
        let mut calls = 0;
        let kept = kept_sandbox_for_with(&db, &cfg, &group.path, &mut |_| {
            calls += 1;
            Ok(crate::provider_git::OfflineBinding::Unbound)
        });
        assert_eq!(kept, None);
        assert_eq!(calls, 1);
        let outcome = close_groups_durably(&db, "session", &[group], Some(&cfg));
        assert!(outcome.failures.is_empty());
        assert!(outcome.kept.is_empty());
    }

    #[test]
    fn close_groups_reports_the_kept_sandbox_for_a_provider_row() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let db = thegn_core::db::Db::open_memory().unwrap();
        use thegn_core::store::WorkspaceStore;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("prov").to_string_lossy().into_owned();
        db.put_worktree("repo/prov", "/repo", &path, "prov", None, None)
            .unwrap();
        db.set_worktree_env(&path, "sp").unwrap();
        let location = thegn_core::remote::GitLoc::provider_db_string(
            &[
                "sprite".into(),
                "exec".into(),
                "-s".into(),
                "box-1".into(),
                "--".into(),
            ],
            "/workspace",
        );
        db.set_worktree_location(&path, &location).unwrap();
        let mut cfg = thegn_core::config::Config::default();
        let mut env = thegn_core::config::EnvConfig {
            placement: thegn_core::config::PlacementMode::Provider,
            ..Default::default()
        };
        env.provider.provider = "sprites".into();
        cfg.env.insert("sp".into(), env);
        let mut calls = 0;
        let kept = super::kept_sandbox_for_with(&db, &cfg, &path, &mut |_| {
            calls += 1;
            Ok(crate::provider_git::OfflineBinding::Bound {
                sandbox: "tg-box-1".into(),
            })
        });
        assert_eq!(kept, Some(("sprites".into(), "tg-box-1".into())));
        assert_eq!(calls, 1);
    }

    #[test]
    fn close_reports_the_kept_sandbox_of_a_headless_row() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        use thegn_core::store::WorkspaceStore;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("headless").to_string_lossy().into_owned();
        db.put_worktree("repo/headless", "/repo", &path, "headless", None, None)
            .unwrap();
        db.set_worktree_env(&path, "sp").unwrap();
        let mut cfg = thegn_core::config::Config::default();
        let mut env = thegn_core::config::EnvConfig {
            placement: thegn_core::config::PlacementMode::Provider,
            ..Default::default()
        };
        env.provider.provider = "sprites".into();
        cfg.env.insert("sp".into(), env);
        let kept = super::kept_sandbox_for_with(&db, &cfg, &path, &mut |_| {
            Ok(crate::provider_git::OfflineBinding::Bound {
                sandbox: "tg-box-1".into(),
            })
        });
        assert_eq!(kept, Some(("sprites".into(), "tg-box-1".into())));
    }

    #[test]
    fn close_failure_notice_reports_the_relative_path_refusal() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        use thegn_core::store::WorkspaceStore;
        let path = "rel/wt";
        db.put_worktree("repo/feature", "/repo", path, "feature", None, None)
            .unwrap();
        let group = WorktreeGroup::new("repo/feature".to_string(), GroupKind::Branch, path);
        let failures = close_groups_durably(&db, "session", &[group], None).failures;

        let notice = close_failure_notice(&failures).unwrap();
        assert!(notice.contains("rel/wt"));
    }
}
