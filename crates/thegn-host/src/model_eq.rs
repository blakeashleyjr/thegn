//! The hydration idle-guard equality for [`FrameModel`] (extracted from the
//! ratchet-pinned `chrome.rs`).

use crate::chrome::FrameModel;

/// What the process tab is allowed to present from the loop-owned snapshot.
/// A sampler publication changes this to `Fresh`; visibility transitions and
/// terminal sampler errors deliberately make the old snapshot unavailable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProcessViewState {
    #[default]
    Waiting,
    Fresh,
    Failed(&'static str),
}

/// Semantic revision for hydrated row caches. Exhaustion disables caching
/// instead of wrapping into an old valid key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ContentRevision {
    value: u64,
    exhausted: bool,
}
impl ContentRevision {
    fn advanced(self, changed: bool) -> Self {
        if !changed || self.exhausted {
            return self;
        }
        match self.value.checked_add(1) {
            Some(value) => Self {
                value,
                exhausted: false,
            },
            None => Self {
                value: self.value,
                exhausted: true,
            },
        }
    }
    pub fn same_cacheable(self, other: Self) -> bool {
        !self.exhausted && !other.exhausted && self.value == other.value
    }
}

/// What an accepted hydration changed versus the frame on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HydrationDelta {
    /// Something rendered changed, so the frame must repaint.
    pub model_changed: bool,
    /// The panel changed, so its hunk previews were dropped.
    pub panel_changed: bool,
}

impl FrameModel {
    /// The compositor's sole live process publisher. Reconcile visibility
    /// before final take so a sample queued across pause cannot replace the
    /// frozen model which navigation and signal confirmation read.
    pub fn take_process_publication(
        &mut self,
        control: &crate::proc_worker::Control,
        enabled: bool,
    ) -> bool {
        control.set_enabled(enabled);
        let Some(publication) = control.take_latest() else {
            return false;
        };
        self.process_revision = publication.revision;
        self.procs = crate::e2e_freeze::procs_or(publication.snapshot);
        self.process_state = ProcessViewState::Fresh;
        true
    }

    /// Drop process data when the live Processes view is no longer active.
    /// Keeping the publication revision avoids pretending a UI transition is
    /// a sampler publication; `ProcessViewState` is part of monitor identity.
    pub fn invalidate_processes(&mut self) {
        self.procs = Default::default();
        self.process_state = ProcessViewState::Waiting;
    }

    /// Replace a previously visible snapshot with an explicit sampler error.
    pub fn fail_processes(&mut self, reason: &'static str) {
        self.procs = Default::default();
        self.process_state = ProcessViewState::Failed(reason);
    }

    /// Hydration owns Git/DB state, while the process sampler owns this snapshot.
    /// Transfer it at the authoritative swap so hydration cannot blank a live
    /// process table between samples. Moving avoids copying the bounded row set.
    /// Disk row inputs receive a semantic revision without cloning either map.
    pub fn carry_monitor_state_from(&mut self, current: &mut Self) {
        let disk_changed = self.sidebar_status.disk_sizes != current.sidebar_status.disk_sizes
            || self.sidebar_status.disk_stamps != current.sidebar_status.disk_stamps
            || self.sidebar_status.disk_remote != current.sidebar_status.disk_remote;
        self.monitor_disk_revision = current.monitor_disk_revision.advanced(disk_changed);
        if self.procs_disabled {
            self.invalidate_processes();
        } else {
            self.procs = std::mem::take(&mut current.procs);
            self.process_revision = current.process_revision;
            self.process_state = current.process_state;
            // Published with the process snapshot (only while the cpu popup or
            // monitor is open); a hydration swap must not blank it.
            self.pane_owners = std::mem::take(&mut current.pane_owners);
        }
    }

    /// Prepare this accepted hydration to replace `current`: carry the panel
    /// fields the event loop owns, compare, then drop the hunk previews if the
    /// panel really changed. One step, because comparing before the carry reads
    /// the empty defaults as a change on every tick.
    pub(crate) fn settle_hydration(
        &mut self,
        current: &Self,
        worktree: &std::path::Path,
        ui: &mut crate::panel::PanelUi,
    ) -> HydrationDelta {
        self.panel.carry_loop_owned_from(&current.panel, worktree);
        let delta = HydrationDelta {
            model_changed: !current.hydration_eq(self),
            panel_changed: self.panel != current.panel,
        };
        if delta.panel_changed {
            ui.clear_hunks();
        }
        delta
    }

    /// True when a freshly hydrated model carries no render-affecting change
    /// versus the one on screen — i.e. the 2 s "safety" refresh tick produced
    /// byte-identical git/db data. The event loop uses this to drain the
    /// hydration result without repainting (and to carry the previous
    /// `sidebar_rows` over the model swap instead of an on-loop `build_rows`),
    /// keeping idle CPU at ~0%.
    ///
    /// Compares exactly the fields `crate::hydrate::build_model` populates,
    /// and nothing else (`status` is loop-owned — `handlers::status_line`): stats/metrics/containers/accent/
    /// bars/pins/app-tabs are owned by other handlers or config and have their
    /// own dirty triggers, while the session-derived tab/sidebar fields are
    /// stable during an idle period. KEEP THIS IN SYNC WITH `build_model` —
    /// every input `sidebar::build_rows` reads MUST be compared here, or the
    /// rows carry-over serves stale rows without a repaint.
    pub fn hydration_eq(&self, other: &Self) -> bool {
        self.state_db == other.state_db
            && self.worktree == other.worktree
            && self.tabs == other.tabs
            && self.active_tab == other.active_tab
            && self.sidebar_workspaces == other.sidebar_workspaces
            && self.workspace_envs == other.workspace_envs
            && self.zone_catalog == other.zone_catalog
            && self.sidebar_db_worktrees == other.sidebar_db_worktrees
            && self.sidebar_db_folders == other.sidebar_db_folders
            && self.sidebar_db_terminals == other.sidebar_db_terminals
            && self.sidebar_status == other.sidebar_status
            && self.loc == other.loc
            && self.active_container_name == other.active_container_name
            && self.active_sandbox_backend == other.active_sandbox_backend
            && self.active_sandbox_profile_pin == other.active_sandbox_profile_pin
            && self.active_sandbox_profile == other.active_sandbox_profile
            && self.connectivity == other.connectivity
            && self.active_placement_kind == other.active_placement_kind
            && self.active_placement_label == other.active_placement_label
            && self.active_preview_ssh == other.active_preview_ssh
            && self.container_events == other.container_events
            && self.timeline == other.timeline
            && self.panel == other.panel
            && self.disk_warn_threshold_gb == other.disk_warn_threshold_gb
            && self.procs_disabled == other.procs_disabled
            && self.layout_hints_off == other.layout_hints_off
            && self.context_hints_off == other.context_hints_off
            && self.active_worktree_disk == other.active_worktree_disk
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hydration_eq_ignores_non_hydration_fields() {
        let base = FrameModel::default();
        // Fields owned by other handlers / config must NOT count as a change,
        // or the idle guard would still repaint on every safety tick.
        let mut other = base.clone();
        other.accent = "ff0000".into();
        other.pins.push(crate::pins::PinChip {
            index: 0,
            label: "p".into(),
            glyph: '●',
        });
        other.stats.cpu_pct = Some(99);
        other.procs.total = 42;
        other.procs.enabled = true;
        // Loop-owned like `sidebar_focused`: re-derived by `SidebarState::sync`
        // after every model swap, so hydration equality must not read it.
        // Pinned here deliberately — if it ever joined `hydration_eq`, arming
        // the freeze would itself count as "hydration changed" and force the
        // repaint the idle guard exists to avoid.
        other.sidebar_sort_frozen = true;
        other.sidebar_flat = true;
        // Loop-owned, like `stats`: pushed by the weather task, never by
        // hydration — which is exactly why the swap in `run.rs` has to CARRY it
        // (a dropped snapshot is not visible here, it just blanks the widget
        // until the next poll, up to half an hour later).
        other.weather = Some(thegn_core::weather::WeatherSnapshot {
            provider: "wttr_in".into(),
            place: "Berlin".into(),
            sky: thegn_core::weather::Sky::Clear,
            description: "Sunny".into(),
            temp: 24.0,
            feels_like: 25.0,
            hi: 26.0,
            lo: 14.0,
            humidity_pct: 41,
            wind: 8.0,
            units: thegn_core::weather::Units::Metric,
            fetched_at: 1_700_000_000,
            forecast: Vec::new(),
        });
        other.app_tabs.push("chat".into());
        other.preview = Some(crate::chrome::PreviewView {
            worktree: "/repo".into(),
            port: 5173,
            url: "http://localhost:5173/".into(),
            source: thegn_core::preview::PortHintSource::PaneOutput,
            status: thegn_core::preview::PreviewStatus::Up,
        });
        other.sidebar_selected = 3;
        other.center_focused = !base.center_focused;
        other.status = "Copied log line".into();
        assert!(
            base.hydration_eq(&other),
            "non-hydration fields should not trip the idle guard"
        );
    }

    #[test]
    fn hydration_eq_detects_real_changes() {
        let base = FrameModel::default();
        let mut db_state_changed = base.clone();
        db_state_changed.state_db = crate::chrome::StateDbAvailability::SchemaRefused {
            observed: 68,
            build: 67,
        };
        assert!(
            !base.hydration_eq(&db_state_changed),
            "availability change must repaint persistent chrome"
        );

        let mut panel_changed = base.clone();
        panel_changed.panel.branch = "feature".into();
        assert!(
            !base.hydration_eq(&panel_changed),
            "panel change must repaint"
        );

        let mut sidebar_changed = base.clone();
        sidebar_changed
            .sidebar_status
            .activity
            .insert("tab".into(), crate::sidebar::ActivityState::Active);
        assert!(
            !base.hydration_eq(&sidebar_changed),
            "sidebar status change must repaint"
        );

        let mut loc_changed = base.clone();
        loc_changed.loc = Some(thegn_core::loc::LocReport::total_only(42));
        assert!(!base.hydration_eq(&loc_changed), "loc change must repaint");
    }

    /// An on-screen model with every loop-owned panel field set.
    fn model_with_loop_owned_panel(worktree: &str) -> FrameModel {
        let mut model = FrameModel::default();
        let panel = &mut model.panel;
        panel.branch = "main".into();
        panel.media = Some(Default::default());
        panel
            .task_last_runs
            .insert("build".into(), Default::default());
        panel.log_lines_structured = vec![thegn_core::log::parser::parse_log("a log line")];
        panel.log_first_seq = 7;
        panel.diagnostics = vec![crate::panel::DiagnosticItem {
            file: "src/lib.rs".into(),
            line: 1,
            col: None,
            severity: crate::panel::Severity::Error,
            message: "broken".into(),
            source: "cargo check".into(),
            code: None,
        }];
        panel.symbols_file = "src/lib.rs".into();
        panel.symbols = vec![crate::panel::SymbolRow {
            kind: "fn".into(),
            name: "run".into(),
            file: "src/lib.rs".into(),
            line: 1,
            col: 0,
            depth: 0,
        }];
        panel.symbols_note = "note".into();
        panel.repo_map = Some(std::sync::Arc::new(thegn_core::repo_map::RepoMap::new(
            Vec::new(),
            false,
        )));
        panel.repo_map_has_indexable_files = true;
        panel.repo_map_worktree = worktree.into();
        panel.repo_map_budget = 40;
        model
    }

    /// What `build_model` returns for the same git/db state: the loop-owned
    /// fields are at their defaults.
    fn hydrated_model() -> FrameModel {
        let mut model = FrameModel::default();
        model.panel.branch = "main".into();
        model
    }

    const UNCHANGED: HydrationDelta = HydrationDelta {
        model_changed: false,
        panel_changed: false,
    };

    /// Settle `next` against `current` as the event loop does, with one hunk
    /// preview open. Returns the decisions and whether the preview stayed.
    fn settle(
        next: &mut FrameModel,
        current: &FrameModel,
        worktree: &str,
    ) -> (HydrationDelta, bool) {
        let mut ui = crate::panel::PanelUi::default();
        ui.hunks.insert("src/lib.rs".into(), Vec::new());
        let delta = next.settle_hydration(current, std::path::Path::new(worktree), &mut ui);
        (delta, ui.hunks.contains_key("src/lib.rs"))
    }

    /// Regression (THE-4810): non-empty loop-owned panel fields made every
    /// hydration compare as changed, forcing a repaint and a hunk refetch.
    #[test]
    fn loop_owned_panel_fields_do_not_trip_the_idle_guard() {
        let current = model_with_loop_owned_panel("/repo/a");
        let mut next = hydrated_model();
        assert!(!current.hydration_eq(&next), "fixture must need the carry");

        assert_eq!(settle(&mut next, &current, "/repo/a"), (UNCHANGED, true));

        let mut next = hydrated_model();
        next.panel.branch = "feature".into();
        let changed = HydrationDelta {
            model_changed: true,
            panel_changed: true,
        };
        assert_eq!(settle(&mut next, &current, "/repo/a"), (changed, false));
        assert_eq!(next.panel.branch, "feature");
    }

    /// A change outside the panel repaints but keeps the hunk previews.
    #[test]
    fn non_panel_change_repaints_without_dropping_hunk_previews() {
        let current = model_with_loop_owned_panel("/repo/a");
        let mut next = hydrated_model();
        next.loc = Some(thegn_core::loc::LocReport::total_only(42));
        let repaint_only = HydrationDelta {
            model_changed: true,
            panel_changed: false,
        };
        assert_eq!(settle(&mut next, &current, "/repo/a"), (repaint_only, true));
    }

    /// Regression (THE-4810): the first hydration after a map loaded erased it.
    #[test]
    fn repo_map_carries_only_within_its_worktree() {
        let current = model_with_loop_owned_panel("/repo/a");

        let mut same = hydrated_model();
        settle(&mut same, &current, "/repo/a");
        assert!(same.panel.repo_map.is_some());
        assert!(same.panel.repo_map_has_indexable_files);
        assert_eq!(same.panel.repo_map_worktree, "/repo/a");
        assert_eq!(same.panel.repo_map_budget, 40);
        assert_eq!(same.panel.symbols_note, "note");

        let mut other = hydrated_model();
        let (delta, _) = settle(&mut other, &current, "/repo/b");
        assert!(delta.model_changed, "dropping the map must repaint");
        assert!(other.panel.repo_map.is_none());
        assert!(!other.panel.repo_map_has_indexable_files);
        assert!(other.panel.repo_map_worktree.is_empty());
        assert_eq!(other.panel.repo_map_budget, 0);
        assert!(other.panel.symbols_note.is_empty());
        assert_eq!(other.panel.task_last_runs, current.panel.task_last_runs);
    }

    /// A references note exists without any map request and must survive too.
    #[test]
    fn symbols_note_carries_when_no_map_was_requested() {
        let mut current = hydrated_model();
        current.panel.symbols_note = "no references".into();
        let mut next = hydrated_model();
        assert_eq!(settle(&mut next, &current, "/repo/a"), (UNCHANGED, true));
        assert_eq!(next.panel.symbols_note, "no references");
    }

    /// Regression: `build_model` populates the isolation pin/profile (tab-bar
    /// `(backend:profile)` chip) and the connectivity snapshot (offline chip);
    /// a hydration changing only one of them must not take the no-repaint path.
    #[test]
    fn hydration_eq_detects_profile_pin_and_connectivity_changes() {
        let base = FrameModel::default();

        let mut pin_changed = base.clone();
        pin_changed.active_sandbox_profile_pin = Some("sealed".into());
        assert!(
            !base.hydration_eq(&pin_changed),
            "isolation pin change must repaint the env chip"
        );

        let mut profile_changed = base.clone();
        profile_changed.active_sandbox_profile = Some(thegn_core::config::SandboxProfile::Sealed);
        assert!(!base.hydration_eq(&profile_changed));

        let mut offline = base.clone();
        offline.connectivity = thegn_core::connectivity::Connectivity::Offline;
        assert_ne!(base.connectivity, offline.connectivity);
        assert!(
            !base.hydration_eq(&offline),
            "connectivity change must repaint the offline chip"
        );
    }

    #[test]
    fn hydration_eq_detects_zone_catalog_change() {
        let base = FrameModel::default();
        let mut changed = base.clone();
        changed.zone_catalog.read_failed = true;
        assert!(!base.hydration_eq(&changed));
        let mut changed = base.clone();
        changed
            .zone_catalog
            .by_repo
            .insert("/repo".into(), "z1".into());
        assert!(!base.hydration_eq(&changed), "zone change must repaint");
    }

    #[test]
    fn hydration_eq_detects_workspace_env_change() {
        let base = FrameModel::default();
        let mut env_changed = base.clone();
        env_changed
            .workspace_envs
            .insert("/repo".into(), "sprites".into());

        assert!(
            !base.hydration_eq(&env_changed),
            "workspace environment change must repaint and apply hydration"
        );
    }

    /// Regression: folders + terminals ARE build_rows inputs that build_model
    /// populates — a hydration changing only them must repaint (and must not
    /// take the rows carry-over path). This was a silent gap before the
    /// carry-over existed.
    #[test]
    fn hydration_eq_detects_folder_and_terminal_changes() {
        let base = FrameModel::default();

        let mut folder_changed = base.clone();
        folder_changed
            .sidebar_db_folders
            .push(thegn_core::models::FolderRow {
                folder_id: 1,
                repo_path: "/tmp/app".into(),
                name: "wip".into(),
                position: 0,
                created_at: 0,
            });
        assert!(
            !base.hydration_eq(&folder_changed),
            "folder change must repaint"
        );

        let mut term_changed = base.clone();
        term_changed
            .sidebar_db_terminals
            .push(thegn_core::models::TerminalRow {
                id: 1,
                name: "build-box".into(),
                kind: "ssh".into(),
                connection_string: "ssh build".into(),
                folder_id: None,
                created_at: 0,
                last_active: 0,
                position: 0,
                sandbox_backend: String::new(),
                observed_backend: String::new(),
                env_name: String::new(),
            });
        assert!(
            !base.hydration_eq(&term_changed),
            "terminal change must repaint"
        );
    }
}

#[cfg(test)]
mod revision_tests {
    use super::*;
    #[test]
    fn carry_monitor_state_keeps_pane_owners() {
        let mut current = FrameModel {
            pane_owners: std::sync::Arc::from(vec![thegn_core::cpu_attrib::PaneOwner {
                pane_id: 7,
                workspace: "w".into(),
                worktree: "w/main".into(),
                worktree_path: None,
                tab: "1".into(),
                program: None,
            }]),
            ..Default::default()
        };
        let mut next = FrameModel::default();
        next.carry_monitor_state_from(&mut current);
        assert_eq!(next.pane_owners.len(), 1);
        assert_eq!(next.pane_owners[0].pane_id, 7);
    }

    #[test]
    fn disk_revision_tracks_every_input_and_never_reuses_exhausted_keys() {
        let mut prior = FrameModel::default();
        let initial = prior.monitor_disk_revision;
        let mut next = prior.clone();
        next.sidebar_status
            .disk_sizes
            .insert("fixture".into(), (1, 2));
        next.carry_monitor_state_from(&mut prior);
        assert!(!initial.same_cacheable(next.monitor_disk_revision));
        let sizes = next.monitor_disk_revision;
        let mut stamp = next.clone();
        stamp
            .sidebar_status
            .disk_stamps
            .insert("fixture".into(), 100);
        stamp.carry_monitor_state_from(&mut next);
        assert!(!sizes.same_cacheable(stamp.monitor_disk_revision));
        let stamps = stamp.monitor_disk_revision;
        let mut remote = stamp.clone();
        remote.sidebar_status.disk_remote.insert("fixture".into());
        remote.carry_monitor_state_from(&mut stamp);
        assert!(!stamps.same_cacheable(remote.monitor_disk_revision));
        let exhausted = ContentRevision {
            value: u64::MAX,
            exhausted: false,
        }
        .advanced(true);
        assert!(!exhausted.same_cacheable(exhausted));
        assert_eq!(exhausted.advanced(true), exhausted);
    }

    #[test]
    fn hydration_does_not_carry_processes_when_sampling_is_disabled() {
        let mut prior = FrameModel {
            process_state: ProcessViewState::Fresh,
            ..Default::default()
        };
        prior.procs.enabled = true;
        prior.procs.total = 1;
        let mut next = FrameModel {
            procs_disabled: true,
            ..Default::default()
        };
        next.carry_monitor_state_from(&mut prior);
        assert_eq!(next.process_state, ProcessViewState::Waiting);
        assert!(!next.procs.enabled);
        assert_eq!(next.procs.total, 0);
    }
}
