//! Panel view-scope values, legacy TUI toggle storage, and the selected
//! pipeline lane in the right-hand panel.
//!
//! `PanelScope` is copied into panel hydration so filtering belongs to that
//! panel's selected worktree. The atomics remain the TUI's toggle storage; a
//! hydration snapshots them before dispatch and never reads them on its worker.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Scope values captured by one hydration and carried with its panel data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PanelScope {
    pub mine_all: bool,
    pub system_all: bool,
    pub active_wt_tag: String,
}

impl PanelScope {
    /// Capture the legacy TUI toggles at the call boundary.
    pub(crate) fn current(active_wt_tag: String) -> Self {
        Self {
            mine_all: mine_all(),
            system_all: system_all(),
            active_wt_tag,
        }
    }
}

/// "My Work" (Mine): when set, load the cross-repo `ALL_SCOPE` feed instead of
/// the active repo's scoped feed.
static MINE_ALL: AtomicBool = AtomicBool::new(false);
/// System tab: when set, show platform-wide notifications / containers instead
/// of only the active repo's.
static SYSTEM_ALL: AtomicBool = AtomicBool::new(false);

/// Whether the "My Work" feed is showing every repo (the toggle is on).
pub fn mine_all() -> bool {
    MINE_ALL.load(Ordering::Relaxed)
}

/// Set the "My Work" all-repos toggle; returns the new value.
pub fn set_mine_all(on: bool) -> bool {
    MINE_ALL.store(on, Ordering::Relaxed);
    on
}

/// Flip the "My Work" all-repos toggle; returns the new value.
pub fn toggle_mine_all() -> bool {
    set_mine_all(!mine_all())
}

/// Across section: when set, aggregate excerpts from every workspace's
/// worktrees instead of only the active repo's.
static ACROSS_ALL: AtomicBool = AtomicBool::new(false);
/// Merge-queue section: when set, list every workspace's queued branches
/// instead of only the active repo's.
static MERGE_ALL: AtomicBool = AtomicBool::new(false);

/// The lane selected in the panel's pipeline view. The panel is unique per
/// session, so this scope is read at render time like the other panel scopes.
#[cfg(not(test))]
static PIPELINE_LANE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

// Tests get one lane per test thread, so parallel tests cannot see, set or
// clear each other's selection.
#[cfg(test)]
thread_local! {
    static PIPELINE_LANE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` on the selected lane; `None` when its storage is unavailable.
#[cfg(not(test))]
fn with_lane<R>(f: impl FnOnce(&mut Option<String>) -> R) -> Option<R> {
    PIPELINE_LANE.lock().ok().map(|mut lane| f(&mut lane))
}

#[cfg(test)]
fn with_lane<R>(f: impl FnOnce(&mut Option<String>) -> R) -> Option<R> {
    Some(PIPELINE_LANE.with(|lane| f(&mut lane.borrow_mut())))
}

/// The selected pipeline lane key, if the lane is still present.
pub fn pipeline_lane() -> Option<String> {
    with_lane(|lane| lane.clone()).flatten()
}

/// Select a lane present in the displayed roster, or clear the selection.
/// Returns true when the scope changed.
pub fn set_pipeline_lane(key: Option<&str>, available: &[String]) -> bool {
    with_lane(|lane| {
        let next = match key {
            Some(key) => match available.iter().find(|candidate| candidate.as_str() == key) {
                Some(key) => Some(key.clone()),
                None => return false,
            },
            None => None,
        };
        if *lane == next {
            return false;
        }
        *lane = next;
        true
    })
    .unwrap_or(false)
}

/// Clear a selected lane when a fresh roster no longer contains its key.
/// Returns true when the selection changed.
pub(crate) fn retain_pipeline_lane(keys: &[String]) -> bool {
    with_lane(|selected| retain_pipeline_lane_key(selected, keys)).unwrap_or(false)
}

/// Reconcile against the latest accepted sample. A failed read preserves the
/// last-known lane keys; with no selection, the event loop does no lane walk.
pub(crate) fn reconcile_pipeline_lane(roster: &crate::monitor_pipeline::DispatchRoster) -> bool {
    if roster.stale.is_some() || pipeline_lane().is_none() {
        return false;
    }
    let keys: Vec<String> = roster.lanes.iter().map(|lane| lane.key.clone()).collect();
    retain_pipeline_lane(&keys)
}

fn retain_pipeline_lane_key(selected: &mut Option<String>, keys: &[String]) -> bool {
    let Some(key) = selected.as_ref() else {
        return false;
    };
    if keys.contains(key) {
        return false;
    }
    *selected = None;
    true
}

/// Whether the Across section spans all workspaces (the toggle is on).
pub fn across_all() -> bool {
    ACROSS_ALL.load(Ordering::Relaxed)
}

/// Set the Across all-workspaces toggle; returns the new value.
pub fn set_across_all(on: bool) -> bool {
    ACROSS_ALL.store(on, Ordering::Relaxed);
    on
}

/// Flip the Across all-workspaces toggle; returns the new value.
pub fn toggle_across_all() -> bool {
    set_across_all(!across_all())
}

/// Whether the Merge-queue section spans all workspaces (the toggle is on).
pub fn merge_all() -> bool {
    MERGE_ALL.load(Ordering::Relaxed)
}

/// Set the Merge-queue all-workspaces toggle; returns the new value.
pub fn set_merge_all(on: bool) -> bool {
    MERGE_ALL.store(on, Ordering::Relaxed);
    on
}

/// Flip the Merge-queue all-workspaces toggle; returns the new value.
pub fn toggle_merge_all() -> bool {
    set_merge_all(!merge_all())
}

/// The effective `[merge_queue] merged_ttl_secs` for the active repo, mirrored
/// here so the merge section can render a landed row's countdown. `0` means "no
/// expiry" (either `merged_ttl_secs = 0` or an `on_landed` without a grace
/// period), which renders as no countdown at all.
///
/// A mirror rather than a config read because the section builder has no
/// `Config` — same reasoning as the flags above, and it is refreshed from the
/// repo-resolved table whenever the active repo changes, so a
/// `[workspace.<slug>]` override is honored.
static MERGED_TTL_SECS: AtomicU64 = AtomicU64::new(0);

/// The active repo's merged-worktree grace period, in seconds. `0` = no expiry.
pub fn merged_ttl_secs() -> u64 {
    MERGED_TTL_SECS.load(Ordering::Relaxed)
}

/// Mirror the active repo's grace period for the renderer.
pub fn set_merged_ttl_secs(secs: u64) {
    MERGED_TTL_SECS.store(secs, Ordering::Relaxed);
}

/// Whether the System tab is showing platform-wide data (the toggle is on).
pub fn system_all() -> bool {
    SYSTEM_ALL.load(Ordering::Relaxed)
}

/// Set the System-tab all toggle; returns the new value.
pub fn set_system_all(on: bool) -> bool {
    SYSTEM_ALL.store(on, Ordering::Relaxed);
    on
}

/// Flip the System-tab all toggle; returns the new value.
pub fn toggle_system_all() -> bool {
    set_system_all(!system_all())
}

#[cfg(test)]
mod spec {
    use super::*;

    #[test]
    fn toggles_flip_and_report() {
        // Independent flags; default off. (Serialized within one test to avoid
        // cross-test races on the process-global atomics.)
        set_mine_all(false);
        set_system_all(false);
        assert!(!mine_all() && !system_all());
        assert!(toggle_mine_all());
        assert!(mine_all());
        assert!(!system_all()); // system unaffected by the mine toggle
        assert!(!toggle_mine_all());
        assert!(toggle_system_all());
        assert!(system_all());
        set_mine_all(false);
        set_system_all(false);
    }

    #[test]
    fn selected_pipeline_lane_is_retained_until_its_key_leaves_the_roster() {
        let lanes = vec!["THE-694".to_string(), "THE-695".to_string()];
        assert!(set_pipeline_lane(Some("THE-694"), &lanes));
        assert_eq!(pipeline_lane().as_deref(), Some("THE-694"));
        assert!(!set_pipeline_lane(Some("missing"), &lanes));
        assert!(set_pipeline_lane(Some("THE-695"), &lanes));
        assert_eq!(pipeline_lane().as_deref(), Some("THE-695"));
        let stale = crate::monitor_pipeline::DispatchRoster {
            stale: Some(crate::monitor_pipeline::RosterStale {
                last_good_ms: Some(1),
                error: "sample failed".to_string(),
            }),
            ..Default::default()
        };
        assert!(!reconcile_pipeline_lane(&stale));
        assert_eq!(pipeline_lane().as_deref(), Some("THE-695"));
        assert!(set_pipeline_lane(Some("THE-694"), &lanes));
        let fresh = crate::monitor_pipeline::DispatchRoster {
            lanes: vec![crate::sidebar_pipeline::Lane {
                key: "THE-694".to_string(),
                label: "THE-694".to_string(),
                finished: false,
                last_ms: 1,
                worktrees: Vec::new(),
            }],
            ..Default::default()
        };
        assert!(!reconcile_pipeline_lane(&fresh));
        assert_eq!(pipeline_lane().as_deref(), Some("THE-694"));
        assert!(reconcile_pipeline_lane(
            &crate::monitor_pipeline::DispatchRoster::default()
        ));
        assert_eq!(pipeline_lane(), None);
    }
}
