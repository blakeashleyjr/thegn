//! The sidebar's interaction state (`SidebarState`) and its persisted view
//! state. Extracted from ratchet-pinned `run.rs`; loop-coupled methods
//! (`rebuild`/`sync`/`effective_cols`) stay in `run.rs` impl blocks, key
//! handling lives in `crate::handlers::sidebar_keys`.
//!
//! ## Persisted key inventory (client preferences, `sidebar` group)
//!
//! The view state is per seat, so it lives in the client-preferences document
//! ([`crate::client_prefs`], typed as
//! [`thegn_ui_core::prefs::SidebarPrefs`]), never in the workspace state. The
//! handlers speak the key vocabulary below through [`SidebarState::persist`] /
//! [`SidebarState::unpersist`]; `SidebarPrefs::set_key` maps each key onto its
//! typed field.
//!
//! | key                  | value                | written by                        |
//! |----------------------|----------------------|-----------------------------------|
//! | `collapse:<key>`     | `"1"` (absent=open)  | toggle_collapse / collapse_parent |
//! | `pin:<key>`          | `"order:<n>"` (legacy `"1"`; absent=unpinned) | toggle_pin |
//! | `sort_mode`          | `SortMode::as_str()` | sort menu                         |
//! | `sidebar_cols`       | width in columns     | adjust_width (`<`/`>`)            |
//! | `sidebar_expanded`   | `"1"`/`"0"`          | `e` wide toggle                   |
//! | `sidebar_mode`       | `SidebarMode::as_key()` | ToggleSidebar cycle            |
//! | `sidebar_flat`       | `"1"` (absent=grouped) | toggle_flat (`g`)               |
//! | `sidebar_focus_detail` | `FocusDetail::as_str()` (absent=`[ui]` config) | cycle_focus_detail (`i`) |
//! | `other_open:<slug>`  | `"1"` open / `"0"` collapsed (absent=`[ui] sidebar_other_group_collapsed`) | toggle_collapse on the "Other" group |
//! | `batch_open:<key>`   | `"1"` (absent=collapsed) | toggle_collapse on a batch row (`batch:{slug}/{token}`) |
//! | `more_open:<key>`    | `"1"` (absent=truncated to the row limit) | toggle_show_more ("show more"/"show fewer") |
//! | `finished_cleared:<slug>` | epoch ms cut-off | "Clear finished" on a `Finished` pipelines row |
//!
//! `<key>` is the row's stable identity: a workspace slug, `{slug}/{branch}`
//! for worktrees, `{slug}/folder:{id}` for folders, `terminals/host:{key}` for
//! terminal host groups. Boolean keys are REMOVED when they return to their
//! default state (never stored as `"0"`). Entity removal prunes its keys by
//! path segment (see `SidebarPrefs::clear_segment`).
//!
//! Scope contract: this is process-global view state — the sidebar is a single
//! global tree showing every workspace at once, so it is NOT keyed by the
//! active workspace. Two *separate* stores it must not be confused with: the
//! `""`-scope `active_workspace` pointer (which workspace hydrates first) and
//! per-session `session_state.active_tab` (which worktree tab focus restores
//! to); both are workspace state and stay with the service.

use thegn_ui_core::prefs::SidebarPrefs;

use crate::chrome::FrameModel;

/// Interaction + persisted view state for the workspace tree (items 16–27).
/// The single source of truth the event loop mutates; `SidebarState::rebuild`
/// (in `run.rs`) derives `FrameModel`'s sidebar fields from it plus the
/// model's data carriers.
#[derive(Default)]
pub(crate) struct SidebarState {
    pub(crate) view: crate::sidebar::ViewState,
    pub(crate) focused: bool,
    /// Cursor over the *visible* rows.
    pub(crate) cursor: usize,
    pub(crate) filtering: bool,
    /// Marked rows for bulk actions (item 26), keyed by the stable per-row
    /// `pin_key` so the selection survives rebuilds (collapse/sort/filter/
    /// hydration/reorder) instead of drifting when row indices shift.
    pub(crate) marked: std::collections::HashSet<String>,
    /// Open context menu, if any (item 27).
    pub(crate) menu: Option<crate::sidebar_view::RowMenu>,
    /// When the last OPTIMISTIC edit to the model's sidebar DB lists
    /// (`sidebar_db_worktrees` / `sidebar_db_folders`) happened — reorder,
    /// re-file, folder create/delete all mutate the model on the gesture's
    /// frame and defer the durable write off-loop. While fresh, the model swap
    /// keeps the loop's lists instead of adopting a hydration whose DB read
    /// predates the write (which visibly snapped the row back, then re-moved
    /// it when the write's own refresh landed).
    pub(crate) optimistic_db_edit_at: Option<std::time::Instant>,
    /// Adjustable bar width in columns (item 25); `None` = layout default.
    pub(crate) width: Option<usize>,
    /// Wide expand toggle (`e`): mirrors the panel's expand affordance. When
    /// set, the sidebar claims ~half the window, ignoring `width`.
    pub(crate) expanded: bool,
    /// Runtime override for `[ui] sidebar_focus_detail`, cycled by `i`.
    /// `None` = follow config. Held separately from `view.display` because a
    /// config reload rebuilds that struct from `[ui]` and would drop it.
    pub(crate) focus_detail_override: Option<thegn_core::config::FocusDetail>,
    /// Display mode cycled by `ToggleSidebar`: full panel, slim rail, hidden.
    pub(crate) mode: crate::layout::SidebarMode,
    /// The full tree is temporarily open on a screen too narrow for it
    /// (`FocusSidebar` below `SIDEBAR_MIN_COLS`). Overrides `mode` while set and
    /// closes when focus leaves the sidebar. NEVER persisted: it says something
    /// about this terminal's width, and the preferences file is shared with the
    /// user's wide terminals.
    pub(crate) overlay: bool,
    /// Top visible-row index of the scroll window. FIRST-CLASS state,
    /// independent of the cursor: `build_sidebar` only clamps it to
    /// `[0, max_sidebar_scroll]`, and revealing the cursor is
    /// `handlers::sidebar_scroll`'s job. Deliberately NOT persisted — row
    /// identity isn't stable across restarts (hydration order, repos resolving
    /// late, out-of-band worktree add/prune), so a restored *index* would point
    /// at a different row; see the key inventory above.
    pub(crate) scroll: usize,
    /// The cursor position `settle_scroll` last revealed. Lets the pre-render
    /// settle be skipped in O(1) when nothing moved, which is what keeps a
    /// pane-output frame from paying for a heights pass.
    pub(crate) revealed_cursor: usize,
    /// Window cache stamped by `scroll_by`/`settle_scroll`, for the O(1)
    /// `reanchor_cursor` check and the PageUp/Down step. Frame-derived and
    /// LOOP-SIDE ONLY — `build_sidebar` must never read these, or paint and
    /// hit-test could disagree about the same frame.
    pub(crate) first_visible: usize,
    pub(crate) last_visible: usize,
    pub(crate) last_list_rows: usize,
    /// Group names of worktrees mid-creation; `rebuild` overlays a loading dot
    /// on their rows (a build in flight has no CPU-based activity yet).
    pub(crate) creating: std::collections::HashSet<String>,
    /// Group names of worktrees whose env bring-up failed (mirrors the loop's
    /// `materialize_failed`/`prewarm_failed`); `rebuild` overlays a red error
    /// dot so the failure stays visible after the halt modal is dismissed.
    pub(crate) env_failed: std::collections::HashSet<String>,
    /// Worktree paths whose destroy workers are in flight. Process-local only:
    /// groups remain in the session (and persisted layout) until completion.
    pub(crate) deleting: std::collections::HashSet<String>,
    /// Deadline for the post-navigation grace freeze — the window after an
    /// `Alt+↑/↓` / `Alt+<digit>` jump made from a **pane**, where the sidebar
    /// never takes focus so the focus-edge freeze can't cover it. `None` = no
    /// grace pending (the freeze, if any, is held by focus instead).
    ///
    /// LOOP-SIDE ONLY, and evaluated LAZILY at the top of `rebuild` — never
    /// armed as a timer and never a wake source, so the loop still blocks on
    /// `poll_input(None)` and idles at 0%. The 500ms hydration ticker
    /// guarantees the expiry is noticed within a tick of the deadline.
    pub(crate) freeze_until: Option<std::time::Instant>,
    /// Mirror of `[ui] sidebar_freeze_sort`, seeded at startup and on config
    /// reload beside `view.workspace_sort`. Held here rather than read from the
    /// config at each call site because the arm/thaw points are spread across
    /// the key handlers, which have no config in scope.
    ///
    /// `Default` is `false` (the derive), i.e. a `SidebarState` that never saw
    /// a config simply doesn't freeze — the conservative direction: a test
    /// fixture gets today's unheld behaviour rather than a silent hold.
    pub(crate) freeze_sort: bool,
    /// THE-2470: worktree paths whose delete completed, with the hydration
    /// generation current when the completion was applied (`None` until stamped).
    pub(crate) recently_deleted: std::collections::HashMap<String, Option<u64>>,
    /// THE-2463 Q1: the preview project row a pending create added: (seq, entry).
    pub(crate) create_preview: crate::workspace_switch_prep::CreatePreview,
    /// THE-2737: the focused tab the user just marked unread. The loop's
    /// focus-ack skips it so the filled dot is not re-read on the very next
    /// frame; cleared once focus leaves the tab or its dot leaves `Waiting`,
    /// so focusing it again reads it as normal. Loop-side only, never persisted.
    pub(crate) unread_hold: Option<String>,
}

impl SidebarState {
    pub(crate) fn note_deleted(&mut self, path: &str) {
        self.recently_deleted.insert(path.to_string(), None);
    }

    pub(crate) fn stamp_deleted(&mut self, hydration_gen: u64) {
        for generation in self.recently_deleted.values_mut() {
            if generation.is_none() {
                *generation = Some(hydration_gen);
            }
        }
    }

    /// Drop entries a newer hydration supersedes (stamped gen < generation),
    /// then remove rows whose path is still recorded.
    pub(crate) fn filter_deleted(
        &mut self,
        generation: u64,
        rows: &mut Vec<crate::sidebar::DbWorktree>,
    ) {
        self.recently_deleted
            .retain(|_, stamped| stamped.is_none_or(|stamp| stamp >= generation));
        rows.retain(|row| !self.recently_deleted.contains_key(&row.path));
    }

    /// Remove deletion tombstones from an adoption snapshot without aging
    /// them. Adoption work can finish after a delete and may have read the
    /// registry before that delete reached the database.
    pub(crate) fn filter_recently_deleted(
        &self,
        rows: &mut Vec<crate::sidebar::DbWorktree>,
    ) {
        rows.retain(|row| !self.recently_deleted.contains_key(&row.path));
    }

    /// Restore the persisted view state (collapse, pins, sort, width, mode, …)
    /// from the client preferences loaded at startup.
    ///
    /// Values naming a host enum (`sort`, `mode`, `focus_detail`) are parsed
    /// here; an unreadable one falls back to the default (or to `[ui]` config
    /// for the detail override) rather than failing the load.
    pub(crate) fn load(&mut self, prefs: &SidebarPrefs) {
        self.view.collapsed.extend(prefs.collapsed.iter().cloned());
        for pin in &prefs.pins {
            if !self.view.pins.contains(pin) {
                self.view.pins.push(pin.clone());
            }
        }
        if let Some(sort) = &prefs.sort {
            self.view.sort = crate::sidebar::SortMode::from_str(sort);
            // Normalize legacy spellings ("activity") to the canonical string
            // once, so the stored value always round-trips.
            if sort.as_str() != self.view.sort.as_str() {
                self.persist("sort_mode", self.view.sort.as_str());
            }
        }
        // An absent width is "no override"; a stored one is the dragged width,
        // floored at the nudge minimum: a value `adjust_width` can never store
        // (a hand edit, an old build) at or below `RAIL_COLS` made the layout
        // treat the FULL tree as the slim rail.
        self.width = prefs
            .cols
            .and_then(|cols| usize::try_from(cols).ok())
            .map(|w| w.max(crate::layout::SIDEBAR_MIN_WIDTH))
            .or(self.width);
        self.expanded |= prefs.expanded;
        self.view.flat |= prefs.flat;
        // An unparseable stored value just falls back to the `[ui]` config
        // value rather than failing the load.
        self.focus_detail_override = prefs
            .focus_detail
            .as_deref()
            .and_then(|v| thegn_core::config::FocusDetail::from_str_validated(v).ok());
        if let Some(mode) = &prefs.mode {
            self.mode = crate::layout::SidebarMode::from_key(mode);
        }
        self.view.more_open.extend(prefs.more_open.iter().cloned());
        self.view.batch_open.extend(prefs.batch_open.iter().cloned());
        self.view.finished_cleared.extend(
            prefs
                .finished_cleared
                .iter()
                .map(|(slug, cut)| (slug.clone(), *cut)),
        );
        self.view.other_open.extend(
            prefs
                .other_open
                .iter()
                .map(|(slug, open)| (slug.clone(), *open)),
        );
    }

    /// Record (and persist) whether a project's derived "Other" group is
    /// open. Stored explicitly in both directions: the default it overrides
    /// is `[ui] sidebar_other_group_collapsed`, which a config edit can flip,
    /// so "absent" cannot stand for either state.
    pub(crate) fn set_other_open(&mut self, slug: &str, open: bool) {
        self.view.other_open.insert(slug.to_string(), open);
        self.persist(&format!("other_open:{slug}"), if open { "1" } else { "0" });
    }

    /// "Clear finished": hide every pipeline lane of workspace `slug` that has
    /// finished by `now_ms` (persisted as `finished_cleared:<slug>`). Lanes
    /// that finish later still show; worktrees are never touched.
    pub(crate) fn clear_finished(&mut self, slug: &str, now_ms: i64) {
        self.view.finished_cleared.insert(slug.to_string(), now_ms);
        self.persist(&format!("finished_cleared:{slug}"), &now_ms.to_string());
    }

    /// Record (and persist) whether a batch row is open. Collapsed is the
    /// default, so closing deletes the key rather than tombstoning it.
    pub(crate) fn set_batch_open(&mut self, key: &str, open: bool) {
        let ui_key = format!("batch_open:{key}");
        if open {
            self.view.batch_open.insert(key.to_string());
            self.persist(&ui_key, "1");
        } else {
            self.view.batch_open.remove(key);
            self.unpersist(&ui_key);
        }
    }

    /// Record (and persist) whether a row-limited group is expanded past its
    /// limit. `group` is the group head's collapse key. Truncated is the
    /// default, so collapsing deletes the key rather than tombstoning it.
    pub(crate) fn set_more_open(&mut self, group: &str, open: bool) {
        let key = format!("more_open:{group}");
        if open {
            self.view.more_open.insert(group.to_string());
            self.persist(&key, "1");
        } else {
            self.view.more_open.remove(group);
            self.unpersist(&key);
        }
    }

    /// The effective per-row detail mode: the runtime override (`i`) if the
    /// user has cycled it this install, else whatever `[ui]` config resolved to.
    pub(crate) fn focus_detail(&self) -> thegn_core::config::FocusDetail {
        self.focus_detail_override
            .unwrap_or(self.view.display.focus_detail)
    }

    /// Persist one key of the sidebar's vocabulary (see the inventory above) in
    /// the client preferences.
    ///
    /// The change is applied in memory immediately and written by the
    /// preferences writer thread after a short coalescing window, so this never
    /// blocks the loop on I/O and a burst (a width drag) costs one write.
    pub(crate) fn persist(&self, key: &str, value: &str) {
        crate::client_prefs::update(|prefs| {
            if !prefs.sidebar.set_key(key, value) {
                tracing::debug!(target: "thegn::sidebar", key, "unknown sidebar preference key");
            }
        });
    }

    /// Return a key to its default state — the counterpart of [`Self::persist`]
    /// for boolean keys going back to unpinned / expanded, which are removed
    /// rather than stored as `"0"`.
    pub(crate) fn unpersist(&self, key: &str) {
        crate::client_prefs::update(|prefs| prefs.sidebar.clear_key(key));
    }

    /// Persist the current pin order. Existing persisted pins are eligible
    /// for reordering, while only newly added pins may be introduced; this
    /// keeps workspace-pruned pins out even if the in-memory view has not yet
    /// been reconciled with that removal.
    pub(crate) fn persist_pin_order(&self, newly_added: &[String]) {
        let pins = &self.view.pins;
        let newly_added: std::collections::HashSet<&str> =
            newly_added.iter().map(String::as_str).collect();
        crate::client_prefs::update(|prefs| {
            let stored: std::collections::HashSet<String> =
                prefs.sidebar.pins.iter().cloned().collect();
            let next: Vec<String> = pins
                .iter()
                .filter(|key| stored.contains(key.as_str()) || newly_added.contains(key.as_str()))
                .cloned()
                .collect();
            prefs.sidebar.replace_pins(next);
        });
    }

    /// The currently-selected visible row, if any.
    pub(crate) fn selected_row<'a>(
        &self,
        model: &'a FrameModel,
    ) -> Option<&'a crate::sidebar::SidebarRow> {
        model
            .sidebar_rows
            .iter()
            .filter(|r| r.visible)
            .nth(self.cursor)
    }

    /// Number of currently-visible rows.
    pub(crate) fn visible_len(model: &FrameModel) -> usize {
        model.sidebar_rows.iter().filter(|r| r.visible).count()
    }
}

#[cfg(test)]
static SIDEBAR_WRITER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) struct SidebarWriterTestGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl SidebarWriterTestGuard {
    pub(crate) fn new() -> Self {
        let lock = SIDEBAR_WRITER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(
            crate::db_task::reset_for_test(std::time::Duration::from_secs(10)),
            "sidebar test writer must drain and close before changing state roots"
        );
        Self { _lock: lock }
    }

    pub(crate) fn flush(&self) {
        assert!(
            crate::db_task::flush(std::time::Duration::from_secs(10)),
            "sidebar test writes must drain before releasing the shared writer lock"
        );
    }
}

#[cfg(test)]
impl Drop for SidebarWriterTestGuard {
    fn drop(&mut self) {
        // Never assert while unwinding: a second panic in Drop aborts the test
        // process. Tests that need a checked drain call `flush` explicitly.
        if !std::thread::panicking() {
            self.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_worktree(path: &str) -> crate::sidebar::DbWorktree {
        crate::sidebar::DbWorktree {
            path: path.into(),
            slug: String::new(),
            branch: String::new(),
            repo_path: String::new(),
            tab_name: String::new(),
            folder_id: None,
            sandbox_backend: None,
            env_name: None,
            sandbox_profile: None,
            env_degraded: false,
            external: false,
            folder_gone: false,
        }
    }

    #[test]
    fn filter_deleted_hides_a_row_from_an_older_hydration() {
        let mut sb = SidebarState::default();
        sb.note_deleted("/gone");
        sb.stamp_deleted(7);
        let mut rows = vec![db_worktree("/gone"), db_worktree("/kept")];

        sb.filter_deleted(7, &mut rows);

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "/kept");
        assert_eq!(sb.recently_deleted.get("/gone"), Some(&Some(7)));
    }

    #[test]
    fn filter_deleted_forgets_the_path_once_a_newer_hydration_arrives() {
        let mut sb = SidebarState::default();
        sb.note_deleted("/gone");
        sb.stamp_deleted(7);
        let mut rows = vec![db_worktree("/gone")];

        sb.filter_deleted(8, &mut rows);

        assert_eq!(rows.len(), 1);
        assert!(sb.recently_deleted.is_empty());
    }

    #[test]
    fn adoption_snapshot_does_not_restore_a_recently_deleted_worktree() {
        let mut sb = SidebarState::default();
        sb.note_deleted("/gone");
        sb.stamp_deleted(7);
        let mut rows = vec![db_worktree("/gone"), db_worktree("/kept")];

        sb.filter_recently_deleted(&mut rows);

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "/kept");
        assert_eq!(sb.recently_deleted.get("/gone"), Some(&Some(7)));
    }

    #[test]
    fn unstamped_deletes_are_filtered() {
        let mut sb = SidebarState::default();
        sb.note_deleted("/gone");
        let mut rows = vec![db_worktree("/gone")];

        sb.filter_deleted(8, &mut rows);

        assert!(rows.is_empty());
        assert_eq!(sb.recently_deleted.get("/gone"), Some(&None));
    }

    /// Run `f` against a clean shared copy and hand back the sidebar prefs it
    /// left, as a fresh [`SidebarState`] would load them after a restart.
    fn reloaded_after(f: impl FnOnce(&SidebarState)) -> (SidebarState, SidebarPrefs) {
        crate::client_prefs::reset_for_test();
        let state = SidebarState::default();
        f(&state);
        let stored = crate::client_prefs::snapshot().sidebar;
        let mut loaded = SidebarState::default();
        loaded.load(&stored);
        (loaded, stored)
    }
    #[test]
    fn persist_applies_in_memory_without_touching_the_disk_synchronously() {
        // The loop-side contract: the change is visible at once, and the call
        // returns without waiting for any write (there is no store to wait on
        // in this process, so a blocking implementation would hang or fail).
        let started = std::time::Instant::now();
        let (_, stored) = reloaded_after(|sb| sb.persist("sidebar_cols", "42"));
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
        assert_eq!(stored.cols, Some(42));
    }

    #[test]
    fn persist_then_unpersist_keeps_order() {
        let (_, stored) = reloaded_after(|sb| {
            sb.persist("pin:ordered", "1");
            sb.unpersist("pin:ordered");
        });
        assert!(!stored.pins.contains(&"ordered".to_string()));
    }

    #[test]
    fn load_reads_sidebar_flat() {
        // The `sidebar_flat` key restores the flat layout on startup.
        let (loaded, _) = reloaded_after(|sb| sb.persist("sidebar_flat", "1"));
        assert!(loaded.view.flat);

        // Absent key → grouped (the default).
        let mut sb2 = SidebarState::default();
        sb2.load(&SidebarPrefs::default());
        assert!(!sb2.view.flat);
    }

    /// A persisted width below the nudge minimum (never written by
    /// `adjust_width`) is floored on load; at or below `RAIL_COLS` it made the
    /// layout treat the full tree as the slim rail.
    #[test]
    fn load_floors_a_too_narrow_sidebar_width() {
        let mut prefs = SidebarPrefs::default();
        prefs.set_key("sidebar_cols", "3");
        let mut sb = SidebarState::default();
        sb.load(&prefs);
        assert_eq!(sb.width, Some(crate::layout::SIDEBAR_MIN_WIDTH));

        prefs.set_key("sidebar_cols", "30");
        let mut sb = SidebarState::default();
        sb.load(&prefs);
        assert_eq!(sb.width, Some(30), "a valid width is kept as stored");
    }

    /// Widths saved on wider terminals remain intact, while layout bounds
    /// the requested width to the current terminal before shrinking columns.
    #[test]
    fn loaded_wide_sidebar_width_is_bounded_by_current_layout() {
        let mut prefs = SidebarPrefs::default();
        prefs.set_key("sidebar_cols", &u32::MAX.to_string());
        let mut sb = SidebarState::default();
        sb.load(&prefs);
        assert_eq!(sb.width, usize::try_from(u32::MAX).ok());

        let layout = crate::layout::compute_with_width(
            80,
            24,
            true,
            false,
            sb.effective_cols(80),
        );
        let sidebar = layout.sidebar.expect("sidebar remains visible");
        assert!(sidebar.cols < 80, "center keeps at least one column");
        assert!(layout.center.cols >= 1);
    }

    /// The "Other" group's per-project open state round-trips through
    /// `ui_state`: written by `set_other_open`, read back by `load`, with
    /// junk values swept rather than misread.
    /// The "Other" group's per-project open state round-trips: written by
    /// `set_other_open`, read back by `load`, with junk values dropped rather
    /// than misread.
    #[test]
    fn other_open_round_trips() {
        crate::client_prefs::reset_for_test();
        let mut sidebar = SidebarState::default();
        sidebar.set_other_open("app", true);
        sidebar.set_other_open("lib", false);
        assert_eq!(sidebar.view.other_open.get("app"), Some(&true));
        let mut stored = crate::client_prefs::snapshot().sidebar;
        assert_eq!(stored.other_open.get("app"), Some(&true));
        assert_eq!(stored.other_open.get("lib"), Some(&false));

        stored.set_key("other_open:junk", "maybe");
        let mut loaded = SidebarState::default();
        loaded.load(&stored);
        assert_eq!(loaded.view.other_open.get("app"), Some(&true));
        assert_eq!(loaded.view.other_open.get("lib"), Some(&false));
        assert_eq!(loaded.view.other_open.get("junk"), None);
    }

    /// A group's "show more" expansion round-trips: `set_more_open(true)`
    /// stores it, `load` restores it, and collapsing again removes it
    /// (truncated is the default).
    #[test]
    fn more_open_round_trips() {
        crate::client_prefs::reset_for_test();
        let mut sidebar = SidebarState::default();
        sidebar.set_more_open("app/folder:3", true);
        sidebar.set_more_open("other:lib", true);
        sidebar.set_more_open("other:lib", false);
        assert!(sidebar.view.more_open.contains("app/folder:3"));
        assert!(!sidebar.view.more_open.contains("other:lib"));
        let mut stored = crate::client_prefs::snapshot().sidebar;
        assert!(stored.more_open.contains("app/folder:3"));
        assert!(!stored.more_open.contains("other:lib"));

        stored.set_key("more_open:stale", "0");
        let mut loaded = SidebarState::default();
        loaded.load(&stored);
        assert!(loaded.view.more_open.contains("app/folder:3"));
        assert!(!loaded.view.more_open.contains("stale"));
    }

    /// "Clear finished" persists its per-workspace cut-off and `load` restores
    /// it; an unparseable value is dropped.
    #[test]
    fn finished_cleared_round_trips() {
        crate::client_prefs::reset_for_test();
        let mut sidebar = SidebarState::default();
        sidebar.clear_finished("app", 1_234);
        assert_eq!(sidebar.view.finished_cleared.get("app"), Some(&1_234));
        let mut stored = crate::client_prefs::snapshot().sidebar;
        assert_eq!(stored.finished_cleared.get("app"), Some(&1_234));

        stored.set_key("finished_cleared:junk", "soon");
        let mut loaded = SidebarState::default();
        loaded.load(&stored);
        assert_eq!(loaded.view.finished_cleared.get("app"), Some(&1_234));
        assert_eq!(loaded.view.finished_cleared.get("junk"), None);
    }

    #[test]
    fn load_reads_sidebar_focus_detail() {
        use thegn_core::config::FocusDetail;
        let (sb, _) = reloaded_after(|sb| sb.persist("sidebar_focus_detail", "cursor"));
        assert_eq!(sb.focus_detail_override, Some(FocusDetail::Cursor));
        assert_eq!(sb.focus_detail(), FocusDetail::Cursor);
    }

    /// With no stored override the effective mode follows `[ui]` config, and a
    /// junk stored value degrades to config rather than failing the load.
    #[test]
    fn focus_detail_falls_back_to_config() {
        use thegn_core::config::FocusDetail;
        let mut prefs = SidebarPrefs::default();
        prefs.set_key("sidebar_focus_detail", "nonsense");
        let mut sb = SidebarState::default();
        sb.view.display.focus_detail = FocusDetail::Off;
        sb.load(&prefs);
        assert_eq!(sb.focus_detail_override, None);
        assert_eq!(sb.focus_detail(), FocusDetail::Off, "config wins");
    }

    /// A batch row's open state round-trips through the client preferences;
    /// closing removes the key and a stray `"0"` is dropped on load.
    #[test]
    fn batch_open_round_trips_through_client_prefs() {
        crate::client_prefs::reset_for_test();
        let mut sidebar = SidebarState::default();
        sidebar.set_batch_open("batch:app/b158", true);
        sidebar.set_batch_open("batch:app/b159", true);
        sidebar.set_batch_open("batch:app/b159", false);
        assert!(sidebar.view.batch_open.contains("batch:app/b158"));
        assert!(!sidebar.view.batch_open.contains("batch:app/b159"));
        let mut stored = crate::client_prefs::snapshot().sidebar;
        assert!(stored.batch_open.contains("batch:app/b158"));
        assert!(!stored.batch_open.contains("batch:app/b159"));

        stored.set_key("batch_open:batch:app/stale", "0");
        let mut loaded = SidebarState::default();
        loaded.load(&stored);
        assert!(loaded.view.batch_open.contains("batch:app/b158"));
        assert!(!loaded.view.batch_open.contains("batch:app/stale"));
    }

    /// Every scalar the sidebar persists comes back on load: width, wide
    /// toggle, display mode, sort and the pin order.
    #[test]
    fn load_restores_width_expand_mode_sort_and_pins() {
        let (sb, _) = reloaded_after(|sb| {
            sb.persist("sidebar_cols", "44");
            sb.persist("sidebar_expanded", "1");
            sb.persist("sidebar_mode", "rail");
            sb.persist("sort_mode", "recent");
            sb.persist("pin:b", "1");
            sb.persist("pin:a", "1");
            sb.persist("collapse:lib", "1");
        });
        assert_eq!(sb.width, Some(44));
        assert!(sb.expanded);
        assert_eq!(sb.mode, crate::layout::SidebarMode::Rail);
        assert_eq!(sb.view.sort.as_str(), "recent");
        assert_eq!(sb.view.pins, ["b", "a"]);
        assert!(sb.view.collapsed.contains("lib"));
    }

    /// A legacy sort spelling is normalized to the canonical string once, so
    /// the stored value always round-trips.
    #[test]
    fn a_legacy_sort_spelling_is_normalized_in_the_store() {
        crate::client_prefs::reset_for_test();
        let mut prefs = SidebarPrefs::default();
        prefs.set_key("sort_mode", "activity");
        let mut sb = SidebarState::default();
        sb.load(&prefs);
        let canonical = sb.view.sort.as_str();
        assert_ne!(canonical, "activity");
        assert_eq!(
            crate::client_prefs::snapshot().sidebar.sort.as_deref(),
            Some(canonical)
        );
    }

    /// A stored mode the host no longer knows degrades to the default mode
    /// instead of failing the load.
    #[test]
    fn an_unknown_stored_mode_degrades_to_full() {
        let mut prefs = SidebarPrefs::default();
        prefs.set_key("sidebar_mode", "future-mode");
        let mut sb = SidebarState::default();
        sb.load(&prefs);
        assert_eq!(sb.mode, crate::layout::SidebarMode::Full);
    }

    /// An unknown key is logged and ignored, never stored.
    #[test]
    fn an_unknown_key_changes_nothing() {
        let (_, stored) = reloaded_after(|sb| sb.persist("not_a_key", "1"));
        assert_eq!(stored, SidebarPrefs::default());
    }
}
