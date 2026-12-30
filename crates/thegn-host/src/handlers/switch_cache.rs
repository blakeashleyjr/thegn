//! Stale-while-revalidate switch cache: the last-known per-worktree slice of
//! the frame model, painted on a worktree switch so the frame shows the
//! DESTINATION worktree's data instantly (stale-but-right-worktree) while the
//! background hydration refreshes it in place.
//!
//! Before this cache only `model.panel` was cached; the tab-bar chips
//! (sandbox backend, placement, LOC, disk) and the Timeline/Containers feeds
//! kept showing the PREVIOUS worktree's values until the ~100-500ms full
//! `build_model` landed — the visible "content pop-in" on every switch.

use crate::chrome::FrameModel;

/// How long a seeded slice counts as fresh for prefetch purposes. Before this
/// TTL existed, the prefetch loop skipped any already-cached worktree
/// **forever** — a once-warmed neighbor never re-warmed, so switching to it an
/// hour later painted hour-old data until hydration landed.
pub(crate) const FRESH_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// The path-derived fields `hydrate::build_model` computes for the ACTIVE
/// worktree — everything that must swap with it on a switch.
#[derive(Default, Clone)]
pub(crate) struct WorktreeSlice {
    pub panel: crate::panel::PanelData,
    pub sandbox_backend: String,
    pub devcontainer_status: std::collections::BTreeMap<String, String>,
    /// The hydration-resolved container name (profile-aware, in-env path for
    /// remote/provider worktrees). Loop-side switch paths used to recompute
    /// this profile-blind from the local path, flipping System ▸ Sandbox to
    /// "not sandboxed" on every switch under a `[profile]` and defeating the
    /// idle guard for remote worktrees; it now travels with the slice.
    pub container_name: String,
    pub placement_kind: Option<String>,
    pub placement_label: Option<String>,
    pub preview_ssh: Option<thegn_core::placement::SshPlacement>,
    pub loc: Option<thegn_core::loc::LocReport>,
    pub disk: Option<u64>,
    pub container_events: Vec<thegn_core::models::ContainerEvent>,
    pub timeline: Vec<thegn_core::models::TimelineEvent>,
    /// When this slice was last seeded/refreshed (`None` = never): drives the
    /// prefetch re-warm decision via [`WorktreeSlice::is_fresh`].
    pub seeded_at: Option<std::time::Instant>,
}

impl WorktreeSlice {
    /// Capture the active worktree's slice from a freshly-hydrated model
    /// (pre LSP-merge for the panel: LSP diags live in their own per-root
    /// store and are re-merged on every paint).
    pub(crate) fn seed_from(model: &FrameModel) -> Self {
        WorktreeSlice {
            panel: model.panel.clone(),
            sandbox_backend: model.active_sandbox_backend.clone(),
            devcontainer_status: model.sidebar_status.devcontainer_status.clone(),
            container_name: model.active_container_name.clone(),
            placement_kind: model.active_placement_kind.clone(),
            placement_label: model.active_placement_label.clone(),
            preview_ssh: model.active_preview_ssh.clone(),
            loc: model.loc.clone(),
            disk: model.active_worktree_disk,
            container_events: model.container_events.clone(),
            timeline: model.timeline.clone(),
            seeded_at: Some(std::time::Instant::now()),
        }
    }

    /// Fresh enough that a prefetch pass can skip re-warming this worktree.
    pub(crate) fn is_fresh(&self) -> bool {
        self.seeded_at.is_some_and(|t| t.elapsed() < FRESH_TTL)
    }

    /// Paint this slice into the live model (worktree switch, cache hit).
    pub(crate) fn apply(&self, model: &mut FrameModel) {
        // Now-playing is loop-owned and player-global, not per-worktree —
        // carry it across the panel swap or a switch blinks the badge off
        // until the next media push.
        let media = model.panel.media.take();
        model.panel = self.panel.clone();
        model.panel.media = media;
        model.panel_pending = false;
        model.panel_error = None;
        model.active_sandbox_backend = self.sandbox_backend.clone();
        model.sidebar_status.devcontainer_status = self.devcontainer_status.clone();
        model.active_container_name = self.container_name.clone();
        model.active_placement_kind = self.placement_kind.clone();
        model.active_placement_label = self.placement_label.clone();
        model.active_preview_ssh = self.preview_ssh.clone();
        model.loc = self.loc.clone();
        model.active_worktree_disk = self.disk;
        model.container_events = self.container_events.clone();
        model.timeline = self.timeline.clone();
        // Health is derived from the cached listing + the active container
        // name; the name just changed, so recompute rather than show the
        // previous worktree's container state until the next listing.
        model.container_health =
            crate::run::container_health_for(&model.active_container_name, &model.containers);
    }

    /// Cache miss: blank the per-worktree fields rather than leaving the
    /// PREVIOUS worktree's values on screen — wrong-worktree data is worse
    /// than empty — and raise `panel_pending` so the panel renders its
    /// skeleton (dim placeholder bars) instead of a bare void while the
    /// hydration is in flight. The next accepted hydration's model swap
    /// clears the flag (a fresh `build_model` carries `false`).
    pub(crate) fn clear(model: &mut FrameModel) {
        WorktreeSlice::default().apply(model);
        model.panel_pending = true;
        model.panel_error = None;
    }

    /// A terminal has no worktree path from which to build the worktree panel.
    /// Resolve its cold-switch placeholder immediately instead of waiting for
    /// a panel worker that cannot be started.
    pub(crate) fn clear_terminal(model: &mut FrameModel, name: &str) {
        WorktreeSlice::default().apply(model);
        model.panel_pending = false;
        model.panel_error = Some(if crate::lead::group::is_lead_group(name) {
            "The Lead has no worktree panel. Press Alt i to check setup and restart the daemon."
                .into()
        } else {
            "Terminal tabs have no worktree panel. Switch to a worktree to see its changes.".into()
        });
    }
}

/// One prefetched / fast-filled worktree slice in flight.
///
/// This was a bare `(PathBuf, PanelData)`. LOC and disk ride along now that both
/// are plain indexed DB reads rather than a tokei walk and a `du`: a COLD switch
/// can fill its chips from cache immediately instead of blanking them until the
/// next full hydration lands.
pub(crate) struct PrefetchResult {
    pub path: std::path::PathBuf,
    pub generation: Option<u64>,
    pub panel: crate::panel::PanelData,
    pub loc: Option<thegn_core::loc::LocReport>,
    pub disk: Option<u64>,
    pub successful: bool,
    pub error: Option<String>,
}

/// The two cached measurements for `cwd`, as cheap indexed reads. Both scans own
/// the values; this only ever reads them, so it is safe on any lane.
pub(crate) fn cached_measurements(
    db: &thegn_core::db::Db,
    cwd: &std::path::Path,
    cfg: &thegn_core::config::Config,
) -> (Option<thegn_core::loc::LocReport>, Option<u64>) {
    use thegn_core::store::{CacheStore, WorktreeAuxStore};
    let key = cwd.to_string_lossy().into_owned();
    let loc = cfg
        .loc
        .enabled
        .then(|| {
            db.get_loc_cache_entry(&key)
                .ok()
                .flatten()
                .and_then(|(json, _)| {
                    serde_json::from_str::<thegn_core::loc::LocReport>(&json).ok()
                })
                .filter(thegn_core::loc::LocReport::is_measurable)
        })
        .flatten();
    let disk = cfg
        .disk
        .show_sizes
        .then(|| {
            db.get_worktree_disk(&key)
                .ok()
                .flatten()
                .map(|(total, _, _)| total.max(0) as u64)
        })
        .flatten();
    (loc, disk)
}

/// Cache-miss switch: blank the stale per-worktree fields (skeleton), then kick
/// a fast interactive-lane panel-only build for `cwd`. It's the same cheap
/// `build_panel` the neighbor prefetch uses (no sidebar rebuild, no `git log` —
/// the ~1s tail of the full `build_model`), but on the interactive lane so the
/// cold worktree's changes list lands ASAP and replaces the skeleton. Ships on
/// the prefetch channel; [`drain_prefetch_results`] applies it to the live frame
/// the moment it arrives, while still active + pending.
pub(crate) fn clear_and_fill(
    model: &mut FrameModel,
    cwd: &std::path::Path,
    tx: &tokio::sync::mpsc::UnboundedSender<PrefetchResult>,
    hints: &crate::hydrate::HydrateHints,
    waker: &termwiz::terminal::TerminalWaker,
) {
    WorktreeSlice::clear(model);
    let (tx, cwd, hints, waker) = (tx.clone(), cwd.to_path_buf(), hints.clone(), waker.clone());
    tokio::task::spawn_blocking(move || {
        let mut error = None;
        let db = if !cwd.is_dir() {
            error = Some(format!(
                "Cannot load panel for {}: this tab has no worktree directory.",
                cwd.display()
            ));
            None
        } else {
            match thegn_core::db::Db::open() {
                Ok(db) => Some(db),
                Err(e) => {
                    error = Some(format!("Cannot load panel: database unavailable: {e}"));
                    None
                }
            }
        };
        let (panel, loc, disk) = if let Some(db) = db {
            let cfg = crate::hydrate::load_hydration_config();
            let panel = {
                let _g = crate::perf::measure(crate::perf::Subsys::Hydrate);
                crate::hydrate::build_panel(&cwd, &db, &hints, &cfg)
            };
            let (loc, disk) = cached_measurements(&db, &cwd, &cfg);
            (panel, loc, disk)
        } else {
            (crate::panel::PanelData::default(), None, None)
        };
        if tx
            .send(PrefetchResult {
                path: cwd,
                generation: None,
                panel,
                loc,
                disk,
                successful: error.is_none(),
                error,
            })
            .is_ok()
        {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
}

/// Drain the prefetch/fast-fill channel: every result seeds the switch cache;
/// a fast-fill for the still-active, still-`panel_pending` worktree also paints
/// the live frame (skeleton → real changes list), leaving neighbor warms
/// repaint-free. Returns whether the live frame changed (caller repaints).
pub(crate) fn drain_prefetch_results(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<PrefetchResult>,
    cache: &mut std::collections::HashMap<std::path::PathBuf, WorktreeSlice>,
    inflight: &mut crate::handlers::prefetch_policy::PrefetchInflight,
    model: &mut FrameModel,
    session: &crate::session::Session,
    lsp: &crate::lsp::LspDiagnostics,
    loop_perf: &mut crate::perf::LoopPerf,
) -> bool {
    let mut painted = false;
    while let Ok(res) = rx.try_recv() {
        let PrefetchResult {
            path,
            generation,
            mut panel,
            loc,
            disk,
            successful,
            error,
        } = res;
        loop_perf.tick(crate::perf::WakeSource::Prefetch);
        if !successful {
            if generation.is_none()
                && path == crate::hydrate::active_slice_key(session)
                && model.panel_pending
            {
                apply_panel_failure(
                    model,
                    error.unwrap_or_else(|| {
                        "Cannot load this panel. Switch away and back to retry.".into()
                    }),
                );
                painted = true;
            }
            // Failed workers release only their own generation; a replacement
            // request remains protected from an older completion.
            if let Some(generation) = generation {
                inflight.finish(&path, generation);
            }
            continue;
        }
        // A stale generation still carries a freshly built slice worth
        // retaining. It cannot release the replacement request's latch or
        // paint the live frame, but it may seed the path cache.
        let current_generation =
            generation.is_none_or(|generation| inflight.finish(&path, generation));
        // Keyed like the switch detection: a terminal never matches a dir's
        // prefetch, so the launch-dir worktree's panel can't paint onto it.
        let is_active = path == crate::hydrate::active_slice_key(session);
        // A fast-fill for the worktree the user just cold-switched to (still
        // active + pending) paints the live frame: preserve the loop-owned
        // fields (a repo map can finish loading before this fill lands) and
        // re-merge this worktree's LSP diags, mirroring the full model swap.
        let paints = current_generation && is_active && model.panel_pending;
        let slice = cache.entry(path).or_default();
        slice.disk = disk;
        // A prefetched panel is fresh — stamps the re-warm TTL.
        slice.seeded_at = Some(std::time::Instant::now());
        if !paints {
            // Neighbor warms (the common case) only seed the cache: move the
            // panel in rather than deep-cloning it and dropping the original.
            slice.panel = panel;
            slice.loc = loc;
            continue;
        }
        slice.panel = panel.clone();
        slice.loc = loc.clone();
        let root = crate::hydrate::active_tab_path(session);
        panel.carry_loop_owned_from(&model.panel, &root);
        model.panel = panel;
        if !lsp.is_empty() {
            lsp.merge_into(&root, &mut model.panel.diagnostics);
        }
        // The chips too: `WorktreeSlice::clear` blanked them on the cold
        // switch, and the full hydration that would refill them is the slow
        // path we are racing. Both are cached values, so this is free.
        model.loc = loc;
        model.active_worktree_disk = disk;
        model.panel_pending = false;
        model.panel_error = None;
        painted = true;
    }
    painted
}

fn apply_panel_failure(model: &mut FrameModel, error: String) {
    model.panel_pending = false;
    model.panel_error = Some(error);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_panel_hydration_replaces_the_skeleton_with_an_error() {
        let mut model = FrameModel {
            panel_pending: true,
            ..Default::default()
        };
        apply_panel_failure(
            &mut model,
            "this tab has no worktree directory; switch away and back to retry".into(),
        );
        assert!(!model.panel_pending);
        assert!(model.panel_error.as_deref().unwrap().contains("retry"));
    }

    #[test]
    fn lead_terminal_resolves_the_panel_skeleton_to_a_recovery_error() {
        let mut model = FrameModel {
            panel_pending: true,
            ..Default::default()
        };

        WorktreeSlice::clear_terminal(&mut model, crate::lead::group::LEAD_GROUP_NAME);

        assert!(!model.panel_pending);
        let error = model.panel_error.as_deref().expect("Lead panel error");
        assert!(error.contains("Alt i"));
        assert!(error.contains("restart the daemon"));
    }

    fn model_with(backend: &str, kind: Option<&str>, disk: Option<u64>) -> FrameModel {
        FrameModel {
            active_sandbox_backend: backend.to_string(),
            active_placement_kind: kind.map(str::to_string),
            active_placement_label: kind.map(|k| format!("label:{k}")),
            active_worktree_disk: disk,
            ..Default::default()
        }
    }

    fn container(name: &str, status: &str) -> thegn_core::sandbox::ContainerInfo {
        thegn_core::sandbox::ContainerInfo {
            name: name.into(),
            image: "img".into(),
            status: status.into(),
            ours: true,
            backend: "docker".into(),
            cpu: String::new(),
            mem: String::new(),
            net: String::new(),
            containment: String::new(),
            mounts: String::new(),
        }
    }

    #[test]
    fn apply_and_clear_recompute_container_health_for_the_new_worktree() {
        use crate::chrome::ContainerHealth;
        let mut src = model_with("podman", None, None);
        src.active_container_name = "thegn-b".into();
        let slice = WorktreeSlice::seed_from(&src);

        let mut model = model_with("podman", None, None);
        model.containers = vec![
            container("thegn-a", "Up 1 hour"),
            container("thegn-b", "Exited (1)"),
        ];
        model.active_container_name = "thegn-a".into();
        model.container_health = ContainerHealth::Healthy;
        slice.apply(&mut model);
        assert_eq!(
            model.container_health,
            ContainerHealth::Degraded("Exited (1)".into()),
            "health must follow the newly active container, not the previous one"
        );
        WorktreeSlice::clear(&mut model);
        assert_eq!(model.container_health, ContainerHealth::Unknown);
    }

    #[test]
    fn seed_apply_round_trips_the_per_worktree_fields() {
        let src = model_with("bwrap", Some("ssh"), Some(42));
        let slice = WorktreeSlice::seed_from(&src);

        let mut dst = model_with("podman", Some("k8s"), Some(7));
        slice.apply(&mut dst);
        assert_eq!(dst.active_sandbox_backend, "bwrap");
        assert_eq!(dst.active_placement_kind.as_deref(), Some("ssh"));
        assert_eq!(dst.active_placement_label.as_deref(), Some("label:ssh"));
        assert_eq!(dst.active_worktree_disk, Some(42));
    }

    #[test]
    fn clear_blanks_stale_chips_instead_of_keeping_previous_worktree() {
        let mut model = model_with("podman", Some("k8s"), Some(7));
        model.timeline = vec![];
        WorktreeSlice::clear(&mut model);
        assert!(model.active_sandbox_backend.is_empty());
        assert!(model.active_placement_kind.is_none());
        assert!(model.active_placement_label.is_none());
        assert!(model.active_worktree_disk.is_none());
        assert!(model.container_events.is_empty());
        assert!(model.timeline.is_empty());
        assert!(model.loc.is_none());
    }

    #[test]
    fn seed_apply_round_trips_the_loc_report() {
        let mut src = model_with("bwrap", None, None);
        src.loc = Some(thegn_core::loc::LocReport::total_only(1234));
        let slice = WorktreeSlice::seed_from(&src);
        let mut dst = FrameModel::default();
        slice.apply(&mut dst);
        assert_eq!(dst.loc.map(|r| r.total_code), Some(1234));
    }

    /// Both chips must honor their config switch even on the fast paths that
    /// read the cache directly — otherwise turning the feature off still paints
    /// whatever the last scan left behind.
    #[test]
    fn cached_measurements_respect_the_config_switches() {
        use thegn_core::store::{CacheStore, WorktreeAuxStore};
        let db = thegn_core::db::Db::open_memory().unwrap();
        let report = thegn_core::loc::LocReport::total_only(999);
        db.put_loc_cache("/wt", 999, &serde_json::to_string(&report).unwrap())
            .unwrap();
        db.put_worktree_disk("/wt", 4096, 0).unwrap();
        let path = std::path::Path::new("/wt");

        let mut cfg = thegn_core::config::Config::default();
        let (loc, disk) = cached_measurements(&db, path, &cfg);
        assert_eq!(loc.map(|r| r.total_code), Some(999));
        assert_eq!(disk, Some(4096));

        cfg.loc.enabled = false;
        cfg.disk.show_sizes = false;
        let (loc, disk) = cached_measurements(&db, path, &cfg);
        assert!(loc.is_none(), "[loc] enabled = false hides a cached count");
        assert!(disk.is_none(), "show_sizes = false hides a cached size");
    }

    /// An all-zero report is "not measured", not "an empty tree" — reading it
    /// back must not resurrect the `0 LOC` chip.
    #[test]
    fn cached_measurements_drop_an_unmeasurable_report() {
        use thegn_core::store::CacheStore;
        let db = thegn_core::db::Db::open_memory().unwrap();
        let empty = thegn_core::loc::LocReport::default();
        db.put_loc_cache("/wt", 0, &serde_json::to_string(&empty).unwrap())
            .unwrap();
        let (loc, _) = cached_measurements(
            &db,
            std::path::Path::new("/wt"),
            &thegn_core::config::Config::default(),
        );
        assert!(loc.is_none());
    }

    fn prefetched(path: &str, generation: Option<u64>, branch: &str) -> PrefetchResult {
        PrefetchResult {
            path: path.into(),
            generation,
            panel: crate::panel::PanelData {
                branch: branch.into(),
                ..Default::default()
            },
            loc: Some(thegn_core::loc::LocReport::total_only(7)),
            disk: Some(64),
            successful: true,
            error: None,
        }
    }

    /// Neighbor warms move their panel into the cache (no paint), while the
    /// active cold-switch fast-fill both seeds the cache and paints the live
    /// frame. Pins the move-instead-of-clone split in `drain_prefetch_results`:
    /// the cached allocations keep the source addresses, which only holds when
    /// the paint-free path moves instead of cloning.
    #[test]
    fn drain_seeds_neighbors_without_painting_and_paints_the_pending_active_fill() {
        use crate::session::{GroupKind, Session, WorktreeGroup};
        let session = Session {
            id: "/tmp/app".into(),
            worktrees: vec![
                WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
                WorktreeGroup::new("app/feat", GroupKind::Branch, "/tmp/app-feat"),
            ],
            active: 0,
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cache = std::collections::HashMap::new();
        let mut inflight = crate::handlers::prefetch_policy::PrefetchInflight::new();
        let neighbor = std::path::Path::new("/tmp/app-feat");
        assert!(inflight.try_begin(neighbor));
        let generation = inflight.generation(neighbor);
        let mut model = FrameModel {
            panel_pending: true,
            ..Default::default()
        };
        let lsp = crate::lsp::LspDiagnostics::default();
        let mut loop_perf = crate::perf::LoopPerf::default();

        let neighbor_result = PrefetchResult {
            path: "/tmp/app-feat".into(),
            generation,
            panel: crate::panel::PanelData {
                branch: "feat".into(),
                ..Default::default()
            },
            loc: Some(thegn_core::loc::LocReport::from_langs(vec![
                thegn_core::loc::LocLang {
                    name: "Rust".into(),
                    files: 1,
                    lines: 10,
                    code: 7,
                    comments: 2,
                    blanks: 1,
                },
            ])),
            disk: Some(64),
            successful: true,
            error: None,
        };
        let branch_ptr = neighbor_result.panel.branch.as_ptr();
        let loc_langs_ptr = neighbor_result
            .loc
            .as_ref()
            .expect("neighbor result carries a LOC report")
            .langs
            .as_ptr();
        tx.send(neighbor_result).unwrap();
        assert!(!drain_prefetch_results(
            &mut rx,
            &mut cache,
            &mut inflight,
            &mut model,
            &session,
            &lsp,
            &mut loop_perf,
        ));
        let warmed = &cache[neighbor];
        assert_eq!(warmed.panel.branch, "feat");
        assert_eq!(
            warmed.panel.branch.as_ptr(),
            branch_ptr,
            "neighbor warm moves the branch allocation into the cache instead of cloning it"
        );
        assert_eq!(warmed.loc.as_ref().map(|r| r.total_code), Some(7));
        assert_eq!(
            warmed
                .loc
                .as_ref()
                .expect("cached slice carries the LOC report")
                .langs
                .as_ptr(),
            loc_langs_ptr,
            "neighbor warm moves the LOC rows into the cache instead of cloning them"
        );
        assert_eq!(warmed.disk, Some(64));
        assert!(warmed.is_fresh());
        assert!(model.panel_pending, "a neighbor warm never paints");
        assert!(model.panel.branch.is_empty());

        tx.send(prefetched("/tmp/app", None, "main")).unwrap();
        assert!(drain_prefetch_results(
            &mut rx,
            &mut cache,
            &mut inflight,
            &mut model,
            &session,
            &lsp,
            &mut loop_perf,
        ));
        assert_eq!(cache[std::path::Path::new("/tmp/app")].panel.branch, "main");
        assert_eq!(model.panel.branch, "main");
        assert_eq!(model.loc.as_ref().map(|r| r.total_code), Some(7));
        assert_eq!(model.active_worktree_disk, Some(64));
        assert!(!model.panel_pending);
    }

    /// Regression (THE-4810): the `map` action can finish while a cold switch
    /// is still waiting for its fast-fill, which then erased the loaded map.
    #[test]
    fn active_fast_fill_keeps_a_repo_map_loaded_while_pending() {
        use crate::session::{GroupKind, Session, WorktreeGroup};
        let session = Session {
            id: "/tmp/app".into(),
            worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
            active: 0,
        };
        // The map's worktree, and whether the fill for /tmp/app keeps it.
        for (map_root, kept) in [("/tmp/app", true), ("/tmp/app-feat", false)] {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let mut model = FrameModel::default();
            WorktreeSlice::clear(&mut model);
            model.panel.media = Some(Default::default());
            model.panel.repo_map = Some(std::sync::Arc::new(thegn_core::repo_map::RepoMap::new(
                Vec::new(),
                false,
            )));
            model.panel.repo_map_worktree = map_root.into();
            model.panel.repo_map_budget = 40;

            tx.send(prefetched("/tmp/app", None, "main")).unwrap();
            assert!(drain_prefetch_results(
                &mut rx,
                &mut std::collections::HashMap::new(),
                &mut crate::handlers::prefetch_policy::PrefetchInflight::new(),
                &mut model,
                &session,
                &crate::lsp::LspDiagnostics::default(),
                &mut crate::perf::LoopPerf::default(),
            ));
            assert_eq!(model.panel.branch, "main", "the fill still lands");
            assert!(!model.panel_pending);
            assert!(model.panel.media.is_some());
            assert_eq!(model.panel.repo_map.is_some(), kept, "{map_root}");
            assert_eq!(model.panel.repo_map_worktree == map_root, kept);
            assert_eq!(model.panel.repo_map_budget == 40, kept);
        }
    }

    #[test]
    fn cached_measurements_are_none_for_an_unmeasured_path() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let (loc, disk) = cached_measurements(
            &db,
            std::path::Path::new("/never/scanned"),
            &thegn_core::config::Config::default(),
        );
        assert!(loc.is_none() && disk.is_none());
    }
}
