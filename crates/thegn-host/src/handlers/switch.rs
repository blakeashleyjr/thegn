//! The tab/worktree switch **fast path**, extracted from the ratchet-pinned
//! `run.rs`.
//!
//! A pure switch moves only the session's active pointer (`session.active` /
//! a group's `active_tab`); no row *data* changes and — because no
//! [`crate::sidebar::SortMode`] reads the active pointer — row *order* cannot
//! change either. So instead of the full `refresh_tab_model` (whose
//! `sidebar::build_rows` walks every workspace × worktree with per-row
//! allocations, the only O(N) work on the switch keystroke),
//! `refresh_tab_model_switch` patches the existing rows in place with one
//! zero-allocation pass (`retarget_active`) when the active workspace stays
//! the same. A workspace identity change rebuilds the sidebar fold immediately.
//!
//! # Contract
//!
//! The light path is legal **iff the only session mutation since the last full
//! `refresh_tab_model` is the active pointer** (which group / which tab is
//! focused). Its callers are exactly:
//!
//! - `Action::NextTab` / `Action::PrevTab` (`cycle_tab`)
//! - `Action::NextWorktree` / `Action::PrevWorktree` (`cycle_worktree`)
//! - `activate_row_target`'s pure-focus arms (`RowTarget::Tab`, and the
//!   terminal sentinel when the group is already resident)
//!
//! Everything else — terminal materialize, hydration arrival, worktree
//! create/delete, filter/collapse/sort/reorder — keeps
//! calling the full `refresh_tab_model`. The locked
//! `retarget_matches_full_rebuild_*` tests below pin patch ≡ rebuild for a
//! pure pointer move across every sort mode.

use crate::chrome::FrameModel;
use crate::compositor::Rect;
use crate::panes::Panes;
use crate::run::{
    DrawerRuntime, SidebarState, persist_active_focus, sidebar_worktree_order,
    visible_index_of_active,
};
use crate::session::Session;

/// Light sibling of `run::refresh_tab_model` for pure active-pointer moves:
/// same tab-strip/model fields, but
/// - **no filesystem stat** — `container_name` needs only the path *string*;
///   a stale/deleted dir is re-verified by the next off-loop hydration (which
///   also owns the cwd fallback the stat-based path had), and
/// - **no workspace-list merge** — the workspace set cannot change on an
///   in-workspace switch, and
/// - `retarget_active` patches same-workspace moves and rebuilds the sidebar
///   only when its active-workspace fold must change.
pub(crate) fn refresh_tab_model_switch(
    model: &mut FrameModel,
    session: &Session,
    sb: &mut SidebarState,
) {
    // Escape hatch + A/B lever: `THEGN_SWITCH_FULL_REBUILD=1` routes every
    // switch through the full rebuild — for measuring the fast path's win on
    // one binary (`just perf-flood`), and as a runtime fallback should a
    // stale-row bug surface in the field.
    static FORCE_FULL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *FORCE_FULL
        .get_or_init(|| std::env::var_os("THEGN_SWITCH_FULL_REBUILD").is_some_and(|v| v == "1"))
    {
        return crate::run::refresh_tab_model(model, session, sb);
    }
    let _g = crate::perf::measure(crate::perf::Subsys::Switch);
    let (worktree, tabs, active_tab) = crate::hydrate::tab_strip(session);
    model.worktree = worktree;
    model.tabs = tabs;
    model.active_tab = active_tab;
    // `active_container_name` is NOT recomputed here: it is hydration-owned
    // (profile-aware, in-env path) and travels with the switch-cache slice.
    // No glyph re-seed here: this fast path only fires for in-workspace pointer
    // moves, whose worktrees' glyphs are already resident in `sidebar_status`.
    // Cross-workspace switches (which need the re-seed) route through the full
    // `refresh_tab_model`, keeping this path pure/zero-alloc.
    retarget_active(sb, model, session);
}

/// The full sidebar/model rebuild for a switch (extracted from the ratchet-pinned
/// `run.rs`; re-exported as `crate::run::refresh_tab_model`). Unlike the light
/// `refresh_tab_model_switch`, this re-derives the workspace list and rebuilds
/// every row — used whenever more than the active pointer changed (workspace
/// switch, worktree create/delete, hydration arrival, filter/sort).
pub(crate) fn refresh_tab_model(model: &mut FrameModel, session: &Session, sb: &mut SidebarState) {
    let _g = crate::perf::measure(crate::perf::Subsys::Switch);
    let (worktree, tabs, active_tab) = crate::hydrate::tab_strip(session);
    model.worktree = worktree;
    model.tabs = tabs;
    model.active_tab = active_tab;
    // `active_container_name` stays as hydration / the switch slice set it
    // (see `refresh_tab_model_switch`).
    // The workspace list can change when worktrees are added/closed or the
    // workspace switches: keep the DB-backed entries (refreshed by the next
    // hydration), re-derive the live fallbacks from the current session, and
    // drop stale fallbacks — replace semantics, never append-only (appending
    // duplicated workspaces whose live prefix didn't match their DB slug).
    let prev = std::mem::take(&mut model.sidebar_workspaces);
    model.sidebar_workspaces =
        crate::hydrate::merge_workspace_lists(prev, crate::hydrate::workspace_list(session, None));
    // Recover lost repo paths from the worktree registry after a switch:
    // a live-fallback workspace that has registered worktrees picks up its
    // real root so those rows render in the sidebar.
    let registry = std::mem::take(&mut model.sidebar_db_worktrees);
    crate::hydrate::heal_workspace_paths(&mut model.sidebar_workspaces, &registry, session);
    model.sidebar_db_worktrees = registry;
    // Overlay last-known-good git glyphs from the persistent cache so
    // dirty-dots / ahead-behind arrows persist instantly across a switch
    // instead of blanking until the async hydration lands. Seed every path
    // the tree can render — the incoming session's groups, every registered
    // worktree, and every workspace repo root (dormant home rows render by
    // repo path) — all from model fields already in memory: no DB or git on
    // the loop.
    let seed_paths: Vec<String> = session
        .worktrees
        .iter()
        .map(|g| g.path.clone())
        .chain(model.sidebar_db_worktrees.iter().map(|w| w.path.clone()))
        .chain(
            model
                .sidebar_workspaces
                .iter()
                .map(|(_, _, _, repo_path)| repo_path.clone()),
        )
        .filter(|p| !p.is_empty())
        .collect();
    let crate::sidebar::SidebarStatus {
        git,
        branches,
        branch_meta,
        ..
    } = &mut model.sidebar_status;
    crate::glyph_refresh::seed_from_global_cache(git, branches, branch_meta, seed_paths);
    sb.rebuild(model, session);
}

/// Patch the active highlight onto the existing sidebar rows — the
/// zero-allocation replacement for a full `build_rows` when only the active
/// pointer moved. Mirrors exactly what a rebuild would change:
///
/// - every row with a live `RowTarget::Tab(gi, _)` target is active iff
///   `gi == session.active` (worktree rows compare group index; terminal rows'
///   name-match in `build_rows` is equivalent because group names are unique);
/// - a Worktree row's `Tab(_, ti)` tracks its group's `active_tab` chip
///   (Terminal rows pin tab 0, as `build_rows` does);
///
/// then replays `SidebarState::rebuild`'s tail: cursor-follows-active while
/// the sidebar is unfocused, clamp, and mirror into the model.
pub(crate) fn retarget_active(sb: &mut SidebarState, model: &mut FrameModel, session: &Session) {
    let previous_workspace = model
        .sidebar_rows
        .iter()
        .find(|row| row.kind.is_worktree() && row.active)
        .map(|row| row.workspace_slug.clone());
    let next_workspace = session
        .active_group()
        .filter(|group| group.kind != crate::session::GroupKind::Terminal)
        .and_then(|group| crate::sidebar::split_tab(&group.name).map(|(slug, _)| slug));
    if previous_workspace != next_workspace {
        sb.view.inactive_workspace_open.clear();
        sb.rebuild(model, session);
        return;
    }
    for row in &mut model.sidebar_rows {
        if let Some(crate::sidebar::RowTarget::Tab(gi, ref mut ti)) = row.tab_target {
            row.active = gi == session.active;
            if row.kind.is_worktree()
                && let Some(g) = session.worktrees.get(gi)
            {
                *ti = g.active_tab;
            }
        }
    }
    // A batch row carries `active` and renders open while it holds the
    // active worktree (`sidebar::fold::push_batch_group`); a pointer move
    // into or out of a batch changes both, so take the full rebuild.
    let batch_moved = model.sidebar_rows.iter().enumerate().any(|(h, r)| {
        r.kind == crate::sidebar::RowKind::BatchGroup
            && r.active
                != model.sidebar_rows[h + 1..]
                    .iter()
                    .take_while(|m| m.depth > r.depth)
                    .any(|m| m.active)
    });
    if batch_moved {
        sb.rebuild(model, session);
        return;
    }
    if !sb.focused {
        sb.cursor = visible_index_of_active(model);
    }
    let visible = SidebarState::visible_len(model);
    if visible == 0 {
        sb.cursor = 0;
    } else if sb.cursor >= visible {
        sb.cursor = visible - 1;
    }
    sb.sync(model);
}

/// `Action::NextTab` / `Action::PrevTab`: rotate the active group's tab and run
/// the light refresh + drawer/persist tail. The caller stamps `switch_at`,
/// lands focus on the center zone, and sets `need_relayout`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cycle_tab(
    next: bool,
    session: &mut crate::session_handle::LocalSession,
    model: &mut FrameModel,
    sb: &mut SidebarState,
    panes: &mut Panes,
    drawer_runtime: &mut DrawerRuntime,
    cfg: &thegn_core::config::Config,
    center: Rect,
) {
    crate::session_handle::SessionHandle::cycle_tab(session, next);
    finish_switch(session, model, sb, panes, drawer_runtime, cfg, center);
}

/// `Action::NextWorktree` / `Action::PrevWorktree` (non-terminal arm): step to
/// the neighboring worktree in the sidebar's DISPLAY order, confined to the
/// active worktree's workspace so wrapping never crosses into another
/// workspace. A single-worktree workspace (or an active group filtered away)
/// is a no-op — never a fallback to session order. Returns the new active
/// group index (the caller's `region_last_w` bookmark).
#[allow(clippy::too_many_arguments)]
pub(crate) fn cycle_worktree(
    next: bool,
    session: &mut crate::session_handle::LocalSession,
    model: &mut FrameModel,
    sb: &mut SidebarState,
    panes: &mut Panes,
    drawer_runtime: &mut DrawerRuntime,
    cfg: &thegn_core::config::Config,
    center: Rect,
) -> usize {
    let active_slug = session
        .worktrees
        .get(session.active)
        .and_then(|g| crate::sidebar::split_tab(&g.name).map(|(s, _)| s));
    let order: Vec<usize> = sidebar_worktree_order(model)
        .into_iter()
        .filter(|&g| {
            session
                .worktrees
                .get(g)
                .and_then(|w| crate::sidebar::split_tab(&w.name).map(|(s, _)| s))
                == active_slug
        })
        .collect();
    let pos = order.iter().position(|&g| g == session.active);
    if let (n, Some(p)) = (order.len(), pos)
        && n > 1
    {
        let step = if next { (p + 1) % n } else { (p + n - 1) % n };
        crate::session_handle::SessionHandle::switch_to_group(session, order[step]);
    }
    finish_switch(session, model, sb, panes, drawer_runtime, cfg, center);
    session.active
}

/// The shared switch tail: light model refresh, drawer sync, and the cheap
/// off-loop active-pointer persist.
#[allow(clippy::too_many_arguments)]
fn finish_switch(
    session: &mut Session,
    model: &mut FrameModel,
    sb: &mut SidebarState,
    panes: &mut Panes,
    drawer_runtime: &mut DrawerRuntime,
    cfg: &thegn_core::config::Config,
    center: Rect,
) {
    refresh_tab_model_switch(model, session, sb);
    if let Some(dir) = crate::run::active_cwd(session) {
        let identity = session
            .active_group()
            .and_then(|group| group.git_identity.as_ref());
        drawer_runtime.reconcile_with_identity(cfg, &dir, identity, panes, center);
    }
    persist_active_focus(session);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{GroupKind, WorktreeGroup};
    use termwiz::input::{KeyCode, Modifiers};

    fn session_two_workspaces() -> Session {
        Session {
            id: "/tmp/app".into(),
            worktrees: vec![
                WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
                WorktreeGroup::new("app/feat", GroupKind::Branch, "/tmp/app-feat"),
                WorktreeGroup::new("app/fix", GroupKind::Branch, "/tmp/app-fix"),
                WorktreeGroup::new("lib/home", GroupKind::Home, "/tmp/lib"),
            ],
            active: 0,
        }
    }

    #[tokio::test]
    async fn tab_keys_switch_and_frame_updates() {
        let _state = crate::testenv::IsolatedState::new();
        let mut session = Session {
            id: "/tmp/app".into(),
            worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
            active: 0,
        };
        session.active_group_mut().unwrap().add_tab();
        session.active_group_mut().unwrap().add_tab();
        let group = session.active_group_mut().unwrap();
        group.tabs[0].title = "amber".into();
        group.tabs[1].title = "blue".into();
        group.tabs[2].title = "coral".into();
        group.active_tab = 0;
        let mut session = crate::session_handle::LocalSession::new(session);
        let (mut model, mut sb) = built(&session, crate::sidebar::SortMode::Manual, &[]);
        let (tx, _rx) = tokio::sync::mpsc::channel::<crate::pane::PaneEvent>(1);
        let mut panes = Panes::new(tx);
        let mut drawer = crate::run::DrawerRuntime::default();
        let cfg = thegn_core::config::Config::default();
        let mut keymap = crate::keymap::default_keymap();
        keymap
            .insert(
                crate::keymap::Mode::Normal,
                "n",
                crate::keymap::Action::NextTab,
            )
            .unwrap();
        keymap
            .insert(
                crate::keymap::Mode::Normal,
                "p",
                crate::keymap::Action::PrevTab,
            )
            .unwrap();
        keymap
            .insert(
                crate::keymap::Mode::Normal,
                "x",
                crate::keymap::Action::CloseTab,
            )
            .unwrap();
        let center = crate::compositor::Rect {
            x: 0,
            y: 0,
            cols: 80,
            rows: 24,
        };

        let next = keymap.dispatch(
            crate::keymap::Mode::Normal,
            crate::sequence::Key::modified(KeyCode::Char('n'), Modifiers::NONE),
        );
        assert_eq!(
            next,
            crate::sequence::MatchResult::Matched(crate::keymap::Action::NextTab)
        );
        cycle_tab(
            true,
            &mut session,
            &mut model,
            &mut sb,
            &mut panes,
            &mut drawer,
            &cfg,
            center,
        );
        assert_eq!(
            model.tabs,
            vec!["amber".to_string(), "blue".to_string(), "coral".to_string()]
        );
        assert_eq!(model.active_tab, 1, "next selects the blue rendered chip");

        let previous = keymap.dispatch(
            crate::keymap::Mode::Normal,
            crate::sequence::Key::modified(KeyCode::Char('p'), Modifiers::NONE),
        );
        assert_eq!(
            previous,
            crate::sequence::MatchResult::Matched(crate::keymap::Action::PrevTab)
        );
        cycle_tab(
            false,
            &mut session,
            &mut model,
            &mut sb,
            &mut panes,
            &mut drawer,
            &cfg,
            center,
        );
        assert_eq!(
            model.active_tab, 0,
            "previous selects the amber rendered chip"
        );

        let close = keymap.dispatch(
            crate::keymap::Mode::Normal,
            crate::sequence::Key::modified(KeyCode::Char('x'), Modifiers::NONE),
        );
        assert_eq!(
            close,
            crate::sequence::MatchResult::Matched(crate::keymap::Action::CloseTab)
        );
        let crate::session::CloseResult::Tab(_) = session.close_active_tab() else {
            panic!("closing the non-final tab should update the frame");
        };
        refresh_tab_model(&mut model, &session, &mut sb);
        assert_eq!(model.tabs, vec!["blue".to_string(), "coral".to_string()]);
        assert_eq!(model.active_tab, 0);
    }

    /// Baseline (model, sb) pair whose rows were built by the FULL path for
    /// `session`, under `sort` (+ optional attention ranks).
    fn built(
        session: &Session,
        sort: crate::sidebar::SortMode,
        ranks: &[(&str, u32)],
    ) -> (FrameModel, SidebarState) {
        built_maybe_frozen(session, sort, ranks, false)
    }

    fn built_maybe_frozen(
        session: &Session,
        sort: crate::sidebar::SortMode,
        ranks: &[(&str, u32)],
        frozen: bool,
    ) -> (FrameModel, SidebarState) {
        let mut model = crate::hydrate::build_initial_model(session, None);
        let mut sb = SidebarState::default();
        sb.view.sort = sort;
        for (p, r) in ranks {
            model
                .sidebar_status
                .attention_ranks
                .insert((*p).to_string(), *r);
        }
        if frozen {
            sb.freeze_sort = true;
            sb.focused = true;
            crate::sidebar_freeze::arm(&mut sb, &model.sidebar_status);
        }
        crate::run::refresh_tab_model(&mut model, session, &mut sb);
        (model, sb)
    }

    fn rows_debug(model: &FrameModel) -> Vec<String> {
        model
            .sidebar_rows
            .iter()
            .map(|r| format!("{r:?}"))
            .collect()
    }

    /// The locked invariant: for a pure active-pointer move, the light patch
    /// produces row-for-row exactly what a full rebuild would — across every
    /// sort mode, so a future order-depends-on-active sort can't silently
    /// invalidate the fast path.
    #[test]
    fn retarget_matches_full_rebuild_for_pure_pointer_move() {
        for sort in [
            crate::sidebar::SortMode::Manual,
            crate::sidebar::SortMode::Name,
            crate::sidebar::SortMode::Recent,
            crate::sidebar::SortMode::Attention,
            crate::sidebar::SortMode::Live,
        ] {
            let ranks = [
                ("/tmp/app-fix", 0u32),
                ("/tmp/app", 1),
                ("/tmp/app-feat", 2),
            ];
            let mut session = session_two_workspaces();
            let (mut light_model, mut light_sb) = built(&session, sort, &ranks);
            let (mut full_model, mut full_sb) = built(&session, sort, &ranks);

            // Move the pointer (worktree switch), then patch vs rebuild.
            session.switch_to(2);
            refresh_tab_model_switch(&mut light_model, &session, &mut light_sb);
            crate::run::refresh_tab_model(&mut full_model, &session, &mut full_sb);

            assert_eq!(
                rows_debug(&light_model),
                rows_debug(&full_model),
                "patch ≡ rebuild violated under {sort:?}"
            );
            assert_eq!(light_sb.cursor, full_sb.cursor, "cursor under {sort:?}");
            assert_eq!(light_model.worktree, full_model.worktree);
            assert_eq!(light_model.tabs, full_model.tabs);
            assert_eq!(light_model.active_tab, full_model.active_tab);
        }
    }

    /// The same invariant with the sort freeze armed. The fast path never calls
    /// `build_rows`, so it cannot consult the freeze at all — which is only safe
    /// because a frozen rebuild produces the same rows. If the freeze ever
    /// started depending on the active pointer, this is what would catch it.
    #[test]
    fn retarget_matches_full_rebuild_with_the_sort_freeze_armed() {
        for sort in [
            crate::sidebar::SortMode::Manual,
            crate::sidebar::SortMode::Attention,
            crate::sidebar::SortMode::Live,
        ] {
            let ranks = [
                ("/tmp/app-fix", 0u32),
                ("/tmp/app", 1),
                ("/tmp/app-feat", 2),
            ];
            let mut session = session_two_workspaces();
            let (mut light_model, mut light_sb) = built_maybe_frozen(&session, sort, &ranks, true);
            let (mut full_model, mut full_sb) = built_maybe_frozen(&session, sort, &ranks, true);

            // The world re-ranks underneath, as a hydration pass would. The
            // freeze must absorb it identically on both paths.
            for m in [&mut light_model, &mut full_model] {
                m.sidebar_status
                    .attention_ranks
                    .insert("/tmp/app-feat".into(), 0);
            }

            session.switch_to(2);
            refresh_tab_model_switch(&mut light_model, &session, &mut light_sb);
            crate::run::refresh_tab_model(&mut full_model, &session, &mut full_sb);

            assert_eq!(
                rows_debug(&light_model),
                rows_debug(&full_model),
                "frozen patch ≡ rebuild violated under {sort:?}"
            );
            assert_eq!(light_sb.cursor, full_sb.cursor, "cursor under {sort:?}");
        }
    }

    /// Tab switches within a group must also patch ≡ rebuild (the Worktree
    /// row's `Tab(_, ti)` chip index tracks the group's `active_tab`).
    #[test]
    fn retarget_matches_full_rebuild_for_tab_move() {
        let mut session = session_two_workspaces();
        session.worktrees[0].tabs.push(crate::session::Tab {
            title: "second".into(),
            center: crate::center::CenterTree::Leaf(99),
            focused_pane: 99,
            focus_history: Vec::new(),
            pane_cwds: Default::default(),
            pane_cmds: Default::default(),
            pane_sessions: Default::default(),
            pane_scrollback: Default::default(),
            grow: Default::default(),
        });
        let (mut light_model, mut light_sb) =
            built(&session, crate::sidebar::SortMode::Manual, &[]);
        let (mut full_model, mut full_sb) = built(&session, crate::sidebar::SortMode::Manual, &[]);

        session.next_tab();
        refresh_tab_model_switch(&mut light_model, &session, &mut light_sb);
        crate::run::refresh_tab_model(&mut full_model, &session, &mut full_sb);

        assert_eq!(rows_debug(&light_model), rows_debug(&full_model));
        assert_eq!(light_model.active_tab, full_model.active_tab);
        assert_eq!(light_model.tabs, full_model.tabs);
    }

    /// A focused sidebar keeps the user's cursor; an unfocused one follows the
    /// active row — same as rebuild's tail.
    #[test]
    fn retarget_cursor_follows_active_only_when_unfocused() {
        let mut session = session_two_workspaces();
        let (mut model, mut sb) = built(&session, crate::sidebar::SortMode::Manual, &[]);

        session.switch_to(2);
        sb.focused = true;
        sb.cursor = 0;
        retarget_active(&mut sb, &mut model, &session);
        assert_eq!(sb.cursor, 0, "focused sidebar keeps the user's cursor");

        sb.focused = false;
        retarget_active(&mut sb, &mut model, &session);
        assert_eq!(
            sb.cursor,
            visible_index_of_active(&model),
            "unfocused sidebar follows the active row"
        );
    }

    #[test]
    fn workspace_switch_rebuilds_fold_expires_openings_and_moves_cursor_immediately() {
        let mut session = session_two_workspaces();
        let mut model = crate::hydrate::build_initial_model(&session, None);
        // Without a DB only the session's own workspace gets a live fallback;
        // the second workspace is registered, as hydration would load it.
        model.sidebar_workspaces.push((
            "lib".into(),
            "lib".into(),
            "repo".into(),
            "/tmp/lib".into(),
        ));
        let mut sb = SidebarState::default();
        sb.view.display.inactive_workspaces = thegn_core::config::InactiveWorkspaces::Main;
        sb.view
            .inactive_workspace_open
            .insert(("app".into(), "lib".into()));
        crate::run::refresh_tab_model(&mut model, &session, &mut sb);

        session.switch_to(3);
        retarget_active(&mut sb, &mut model, &session);

        let row = |slug: &str, label: &str| {
            model.sidebar_rows.iter().find(|row| {
                row.workspace_slug == slug && row.kind.is_worktree() && row.label == label
            })
        };
        assert!(row("app", "home").is_some_and(|home| home.visible));
        assert!(row("app", "feat").is_some_and(|feat| !feat.visible));
        assert!(row("lib", "home").is_some_and(|home| home.visible && home.active));
        assert!(sb.view.inactive_workspace_open.is_empty());
        assert_eq!(
            sb.selected_row(&model)
                .map(|selected| selected.workspace_slug.as_str()),
            Some("lib"),
            "the cursor follows the newly active workspace in the same model update"
        );
    }

    #[test]
    fn pipeline_worktree_fast_refresh_tracks_active_group_and_tab() {
        let mut session = session_two_workspaces();
        session.worktrees[1].tabs.push(crate::session::Tab {
            title: "second".into(),
            center: crate::center::CenterTree::Leaf(99),
            focused_pane: 99,
            focus_history: Vec::new(),
            pane_cwds: Default::default(),
            pane_cmds: Default::default(),
            pane_sessions: Default::default(),
            pane_scrollback: Default::default(),
            grow: Default::default(),
        });
        let (mut model, mut sb) = built(&session, crate::sidebar::SortMode::Manual, &[]);
        let row = model
            .sidebar_rows
            .iter_mut()
            .find(|row| row.tab_target == Some(crate::sidebar::RowTarget::Tab(1, 0)))
            .expect("feature worktree row");
        row.kind = crate::sidebar::RowKind::PipelineWorktree;

        session.switch_to(1);
        session.next_tab();
        retarget_active(&mut sb, &mut model, &session);

        let row = model
            .sidebar_rows
            .iter()
            .find(|row| row.kind == crate::sidebar::RowKind::PipelineWorktree)
            .unwrap();
        assert!(row.active, "the active pointer moves onto the pipeline row");
        assert_eq!(row.tab_target, Some(crate::sidebar::RowTarget::Tab(1, 1)));
    }

    #[test]
    fn pipeline_worktree_participates_in_sidebar_navigation_order() {
        let mut session = session_two_workspaces();
        session.switch_to(1);
        let model = FrameModel {
            sidebar_rows: vec![
                crate::sidebar::SidebarRow {
                    folder_gone: false,
                    visible: true,
                    tab_target: Some(crate::sidebar::RowTarget::Tab(0, 0)),
                    ..crate::sidebar::SidebarRow::base(
                        crate::sidebar::RowKind::Worktree,
                        1,
                        "home",
                        "app",
                    )
                },
                crate::sidebar::SidebarRow {
                    folder_gone: false,
                    visible: true,
                    tab_target: Some(crate::sidebar::RowTarget::Tab(1, 0)),
                    ..crate::sidebar::SidebarRow::base(
                        crate::sidebar::RowKind::PipelineWorktree,
                        3,
                        "pipeline-feature",
                        "app",
                    )
                },
                crate::sidebar::SidebarRow {
                    folder_gone: false,
                    visible: true,
                    tab_target: Some(crate::sidebar::RowTarget::Tab(2, 0)),
                    ..crate::sidebar::SidebarRow::base(
                        crate::sidebar::RowKind::Worktree,
                        1,
                        "fix",
                        "app",
                    )
                },
            ],
            ..Default::default()
        };
        let order = sidebar_worktree_order(&model);
        assert_eq!(order, [0, 1, 2]);
        assert_eq!(
            crate::hydrate::neighbor_worktree_paths(&session, &order),
            [
                std::path::PathBuf::from("/tmp/app"),
                std::path::PathBuf::from("/tmp/app-fix")
            ]
        );
    }
}
