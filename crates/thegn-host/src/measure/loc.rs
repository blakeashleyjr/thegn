//! The background tokei count behind the bottom-bar `LOC` chip, its detail
//! table, and the Files-section footer.
//!
//! There was no background LOC scan at all. The walk lived inside
//! `hydrate::worktree_loc`, gated on the panel's Files section being open — so a
//! worktree you had never opened Files on showed no count, ever, restart
//! included — and when it did run it ran inline on the interactive hydration
//! lane, stalling model/PR/CI refresh for the length of a full-tree walk. This
//! module is the disk scan's twin: same planner, same lane, same guards.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, OnceLock};

use termwiz::terminal::TerminalWaker;
use thegn_core::db::Db;
use thegn_core::scan_sched;
use thegn_core::scan_sched::RoundTrigger;
use thegn_core::store::CacheStore;

use super::LOG;

static INFLIGHT: AtomicBool = AtomicBool::new(false);
static WATCH_PENDING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Pick this submission's trigger. A queued watch path still inside its
/// debounce window (`debounced`) stays queued for a later submission but does
/// not claim this one: otherwise a parked watch would turn every submission
/// into a refused Watch round, and a pending kick (a new worktree's first
/// count) or a sweep would wait until some later event happened to arrive.
fn select_trigger(
    watch: bool,
    active: Option<&str>,
    gate: &super::DueGate,
    pending: &Mutex<Vec<String>>,
    debounced: impl Fn(&str) -> bool,
) -> (RoundTrigger, Option<String>) {
    let mut pending = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if watch
        && let Some(active) = active
        && !pending.iter().any(|path| path == active)
    {
        pending.push(active.to_owned());
    }
    if let Some(index) = pending.iter().position(|path| !debounced(path)) {
        (RoundTrigger::Watch, Some(pending.remove(index)))
    } else if gate.take_kick() {
        (RoundTrigger::Kick, None)
    } else {
        (RoundTrigger::Pump, None)
    }
}

fn restore_refused_trigger(
    trigger: RoundTrigger,
    admission: crate::sched::Admission,
    gate: &super::DueGate,
    pending: &Mutex<Vec<String>>,
    watch_path: Option<&str>,
) {
    if admission == crate::sched::Admission::Admitted {
        return;
    }
    if trigger == RoundTrigger::Kick {
        gate.kick();
    } else if trigger == RoundTrigger::Watch
        && let Some(path) = watch_path
    {
        let mut pending = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !pending.iter().any(|queued| queued == path) {
            pending.push(path.to_owned());
        }
    }
}

/// Background per-worktree LOC count. Initial kicks examine every path once;
/// later counts are driven by the active filesystem watcher or a new path.
///
/// `watch` marks a content-driven round (the diff filesystem watcher saw the
/// active worktree change): that one path may bypass the long TTL, bounded by
/// `[loc] watch_invalidate_secs`.
#[allow(dead_code)] // retained as the untagged/event-driven entry point
pub(crate) fn spawn_scan(
    cfg: thegn_core::config::LocConfig,
    active: Option<std::path::PathBuf>,
    watch: bool,
    waker: Option<TerminalWaker>,
) {
    spawn_scan_with_generation(cfg, active, watch, waker, None);
}

pub(crate) fn spawn_scan_with_generation(
    cfg: thegn_core::config::LocConfig,
    active: Option<std::path::PathBuf>,
    watch: bool,
    waker: Option<TerminalWaker>,
    generation: Option<(std::sync::Arc<std::sync::atomic::AtomicU64>, u64)>,
) {
    let now = thegn_core::util::now();
    let fp = loc_fingerprint(&cfg);
    let gate_revision = super::LOC_GATE.revision();
    // A pump coalesced with an eligible (not debounced) watch event is a Watch
    // round; the gate stays open, so the next pump still sweeps. Kick versus Pump is told apart by
    // the gate's kick latch, never by a new `RefreshKind` variant.
    let active = super::active_key(active.as_deref());
    // The watch pre-gate: a path counted inside its debounce window stays
    // queued without a DB open, and this submission falls through to a kick or
    // pump instead.
    let (trigger, watch_path) = {
        let memo = ACTIVE_COUNTED
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let window = watch_window_secs(&cfg);
        select_trigger(
            watch,
            active.as_deref(),
            &super::LOC_GATE,
            &WATCH_PENDING,
            |path| watch_recently_counted(&memo, path, now, window),
        )
    };
    if !super::LOC_GATE.admit(now, fp, trigger) {
        return;
    }

    let retry_watch_path = watch_path.clone();
    let admission = super::LOC_LANE.submit(Box::new(move || {
        let Some(_round) = super::begin(&INFLIGHT, "loc") else {
            return;
        };
        let Ok(db) = Db::open() else {
            return;
        };

        // Sweep before the `enabled` gate, for the same reason the size scan
        // does: reclaiming rows for worktrees that no longer exist is not part
        // of the feature you switched off. This is also what self-heals the
        // drift the cache accumulated while it had no GC at all.
        let reaped = sweep_orphans(&db);

        if !cfg.enabled {
            return;
        }

        let stamps = db.all_loc_cache_stamps().unwrap_or_default();
        let active = watch_path.clone().or_else(|| active.clone());
        let now = thegn_core::util::now();
        let Ok(mut targets) = super::targets(&db, &stamps, active.as_deref()) else {
            tracing::warn!(target: LOG, scan = "loc", "worktree registry read failed; skipping round");
            return;
        };
        // A background row examined and found unchanged was not re-counted,
        // so its DB stamp is old; the process memo says when it was last
        // looked at. On a lifecycle kick the active row is reconsidered, while
        // the Git-state sentinel still avoids tokei when its count is current.
        let memo = examined();
        apply_examined(&mut targets, &memo);
        if trigger == RoundTrigger::Kick {
            // A process's first kick examines cached background paths too.
            // The lazy Git-state check below skips unchanged counts without
            // running tokei; unseen paths cannot remain hidden behind the kick.
            for target in targets.iter_mut() {
                if target.active || !memo.contains_key(&target.path) {
                    target.measured_at = None;
                }
            }
        }
        drop(memo);
        if trigger == RoundTrigger::Watch {
            expire_watched(&mut targets, watch_path.as_deref(), now, cfg.watch_invalidate_secs);
        }
        let params = loc_params(&cfg);
        let shape = scan_sched::lane_shape(targets.len(), &params);
        if shape.ttl_secs > params.ttl_secs {
            super::log_stretched_once("loc", targets.len(), shape.ttl_secs);
        }
        let plan = scan_sched::plan_round(&targets, now, &shape, trigger);
        tracing::debug!(
            target: LOG,
            scan = "loc",
            ?trigger,
            known = targets.len(),
            due = plan.due.len(),
            examine_cap = shape.examine_cap,
            reaped,
            "planned round"
        );

        let mut counted = 0u32;
        let mut walked = 0usize;
        let mut unchanged = 0usize;
        let mut left_due = false;
        let mut processed: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for path_s in &plan.due {
            if generation.as_ref().is_some_and(|(current, expected)| {
                current.load(std::sync::atomic::Ordering::Acquire) != *expected
            }) {
                return;
            }
            let path = std::path::Path::new(path_s);
            let is_active = active.as_deref() == Some(path_s.as_str());
            let db_stamp = stamps.get(path_s.as_str()).copied();
            if !needs_walk(db_stamp, watch_path.as_deref() == Some(path_s.as_str()), || {
                thegn_core::disk::git_state_unchanged_since(path, db_stamp.unwrap_or(0))
            }) {
                remember_examined(path_s, now);
                processed.insert(path_s.as_str());
                unchanged += 1;
                continue;
            }
            // `0` = unlimited, matching the config convention.
            if shape.walk_budget > 0 && walked >= shape.walk_budget {
                left_due = true;
                continue;
            }
            walked += 1;
            // loc_scan owns the repository boundary rule: a gitlink's checked
            // out source is not part of the superproject's LOC total.
            let (did_count, still_current) =
                handle_walk_result(&db, path_s, is_active, now, generation.as_ref(), || {
                    crate::loc_scan::scan(path)
                });
            if did_count {
                counted += 1;
            }
            if !still_current {
                // A newer schedule superseded this round mid-walk and the
                // result was discarded: the newer round owns this row.
                return;
            }
            processed.insert(path_s.as_str());
        }
        tracing::debug!(
            target: LOG,
            scan = "loc",
            walked,
            unchanged,
            counted,
            left_due,
            "round complete"
        );

        // A kick leaves the gate as it found it (open): the next pump sweeps.
        if trigger != RoundTrigger::Kick {
            let next = if left_due {
                Some(now)
            } else {
                let after: Vec<scan_sched::ScanTarget> = targets
                    .iter()
                    .map(|t| scan_sched::ScanTarget {
                        path: t.path.clone(),
                        measured_at: if processed.contains(t.path.as_str()) {
                            Some(now)
                        } else {
                            t.measured_at
                        },
                        active: t.active,
                    })
                    .collect();
                scan_sched::next_due_at(&after, now, shape.ttl_secs)
            };
            // An empty registry still re-checks once a window, so a worktree
            // registered by another process is noticed without a kick.
            let fallback = now.saturating_add(i64::try_from(shape.ttl_secs).unwrap_or(i64::MAX));
            super::LOC_GATE.arm(next.or(Some(fallback)), fp, gate_revision);
        }

        if counted > 0
            && let Some(w) = &waker
        {
            let _ = w.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    }));
    restore_refused_trigger(
        trigger,
        admission,
        &super::LOC_GATE,
        &WATCH_PENDING,
        retry_watch_path.as_deref(),
    );
    crate::sched::report_replaceable(admission);
}

/// Last count time per watched worktree, for the debounce pre-gate.
static ACTIVE_COUNTED: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();

/// When each background row was last examined (probed or walked) by this
/// process. Process-local by design: the first sweep after start re-examines
/// everything, which is a few `stat`s a row.
static EXAMINED: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();

fn examined() -> std::sync::MutexGuard<'static, HashMap<String, i64>> {
    EXAMINED
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn remember_examined(path: &str, at: i64) {
    examined().insert(path.to_owned(), at);
}

/// Note a finished walk in the process memos so later rounds and the watch
/// pre-gate treat the row as fresh. Refused (`false`) once `generation` is
/// stale: `apply_scan_result` discarded that walk's result, so recording it
/// would hide a never-written row from the superseding round for a whole TTL.
fn record_walk(
    path: &str,
    is_active: bool,
    now: i64,
    generation: Option<&crate::hydrate_schedule::ScheduleFence>,
) -> bool {
    if !crate::hydrate_schedule::generation_is_current(generation) {
        return false;
    }
    if is_active {
        ACTIVE_COUNTED
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(path.to_owned(), now);
    } else {
        // Also covers an incomplete or empty walk: it is retried on the next
        // window's examination, not on every pump.
        remember_examined(path, now);
    }
    true
}

fn handle_walk_result(
    db: &Db,
    path: &str,
    is_active: bool,
    now: i64,
    generation: Option<&crate::hydrate_schedule::ScheduleFence>,
    walk: impl FnOnce() -> crate::loc_scan::ScanOutcome,
) -> (bool, bool) {
    let did_count = apply_scan_result(db, path, walk(), generation);
    let still_current = record_walk(path, is_active, now, generation);
    (did_count, still_current)
}

/// Non-active rows take `max(db stamp, examined)`; the active row keeps its DB
/// stamp. Pure over the memo snapshot so it is testable.
fn apply_examined(targets: &mut [scan_sched::ScanTarget], memo: &HashMap<String, i64>) {
    for t in targets.iter_mut().filter(|t| !t.active) {
        if let Some(&at) = memo.get(&t.path) {
            t.measured_at = Some(t.measured_at.map_or(at, |db| db.max(at)));
        }
    }
}

/// Whether a planned row costs a tokei walk. First sight and a watcher change
/// count; otherwise Git state is checked lazily and unchanged rows stay idle.
fn needs_walk(db_stamp: Option<i64>, changed: bool, unchanged: impl FnOnce() -> bool) -> bool {
    changed || db_stamp.is_none() || !unchanged()
}

/// The watch pre-gate: skip a watch submission when the same active path was
/// counted inside `window_secs`. No DB open.
fn watch_recently_counted(
    memo: &HashMap<String, i64>,
    active: &str,
    now: i64,
    window_secs: u64,
) -> bool {
    memo.get(active)
        .is_some_and(|at| thegn_core::time_policy::is_fresh(now, Some(*at), window_secs))
}

/// The debounce a watch round honours: `watch_invalidate_secs`, or the TTL when
/// content-driven recounts are off (then only the TTL can make it due).
fn watch_window_secs(cfg: &thegn_core::config::LocConfig) -> u64 {
    if cfg.watch_invalidate_secs == 0 {
        cfg.scan_interval_secs
    } else {
        cfg.watch_invalidate_secs
    }
}

fn loc_params(cfg: &thegn_core::config::LocConfig) -> scan_sched::LaneParams {
    scan_sched::LaneParams {
        ttl_secs: cfg.scan_interval_secs,
        pump_secs: scan_sched::pump_secs(
            cfg.scan_interval_secs,
            crate::hydrate::LOC_PUMP_FLOOR_SECS,
        ),
        walk_budget: cfg.max_scan_per_round as usize,
    }
}

fn loc_fingerprint(cfg: &thegn_core::config::LocConfig) -> u64 {
    super::shape_fingerprint(&[
        cfg.scan_interval_secs,
        u64::from(cfg.max_scan_per_round),
        u64::from(cfg.enabled),
        cfg.watch_invalidate_secs,
    ])
}

/// Apply one scan without allowing an incomplete report to advance the cache's
/// freshness timestamp. Returns whether the visible cache changed and should
/// wake hydration.
fn apply_scan_result(
    db: &Db,
    path: &str,
    outcome: crate::loc_scan::ScanOutcome,
    generation: Option<&crate::hydrate_schedule::ScheduleFence>,
) -> bool {
    match outcome {
        crate::loc_scan::ScanOutcome::Unavailable
        | crate::loc_scan::ScanOutcome::Complete(None) => {
            // An absent root or a completed empty walk means the old count no
            // longer describes this target. Keep the prior deletion behavior.
            if !crate::hydrate_schedule::generation_is_current(generation) {
                return false;
            }
            let _ = db.delete_loc_cache(path); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
            true
        }
        crate::loc_scan::ScanOutcome::Complete(Some(report)) => {
            if let Ok(json) = serde_json::to_string(&report) {
                if !crate::hydrate_schedule::generation_is_current(generation) {
                    return false;
                }
                let _ = db.put_loc_cache(path, report.total_code, &json); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                true
            } else {
                false
            }
        }
        crate::loc_scan::ScanOutcome::Incomplete(report) => {
            // Tokei found usable rows but at least one language read failed.
            // Do not turn a partial result into a fresh cache stamp: retain the
            // last complete row and let the normal bounded scheduler revisit
            // this target later. There is no retry loop or extra wakeup here.
            tracing::debug!(
                target: LOG,
                path,
                partial_code = report.total_code,
                "LOC scan incomplete; retaining previous cache"
            );
            false
        }
    }
}

/// Content-driven invalidation for the ACTIVE target: if its last count is
/// older than `window_secs`, clear the stamp so the planner sees it as never
/// counted — which makes it `ActiveCold`, the very first thing measured this
/// round. A count inside the window is left alone, so a save storm re-walks the
/// tree at most once per window rather than continuously.
///
/// `window_secs == 0` disables content-driven recounts (TTL alone governs).
/// Pure, so the debounce is testable without a filesystem or a DB.
fn expire_watched(
    targets: &mut [thegn_core::scan_sched::ScanTarget],
    watch_path: Option<&str>,
    now: i64,
    window_secs: u64,
) {
    if window_secs == 0 || watch_path.is_none() {
        return;
    }
    for t in targets
        .iter_mut()
        .filter(|t| Some(t.path.as_str()) == watch_path)
    {
        if t.measured_at
            .is_some_and(|at| !thegn_core::time_policy::is_fresh(now, Some(at), window_secs))
        {
            t.measured_at = None;
        }
    }
}

/// Delete LOC rows whose worktree has left the registry. Returns how many.
fn sweep_orphans(db: &Db) -> usize {
    let Ok(cached) = db.all_loc_cache_stamps() else {
        return 0;
    };
    let Ok(live) = super::live_paths(db) else {
        return 0;
    };
    let gone = scan_sched::orphans(
        cached.keys().map(String::as_str),
        live.iter().map(String::as_str),
    );
    for path in &gone {
        let _ = db.delete_loc_cache(path); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
    }
    let live: std::collections::HashSet<&str> = live.iter().map(String::as_str).collect();
    examined().retain(|path, _| live.contains(path.as_str()));
    ACTIVE_COUNTED
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|path, _| live.contains(path.as_str()));
    gone.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::scan_sched::ScanTarget;
    use thegn_core::store::CacheStore;

    const NOW: i64 = 1_000_000;

    #[test]
    fn a_refused_watch_round_keeps_its_change_trigger() {
        let gate = super::super::DueGate::new();
        let pending = Mutex::new(Vec::new());
        let (trigger, path) = select_trigger(true, Some("/wt/a"), &gate, &pending, |_| false);
        restore_refused_trigger(
            trigger,
            crate::sched::Admission::Saturated,
            &gate,
            &pending,
            path.as_deref(),
        );
        assert_eq!(
            select_trigger(false, Some("/wt/b"), &gate, &pending, |_| false),
            (RoundTrigger::Watch, Some("/wt/a".to_string()))
        );
        assert_eq!(
            select_trigger(false, Some("/wt/b"), &gate, &pending, |_| false),
            (RoundTrigger::Pump, None)
        );
    }

    #[test]
    fn saturated_watch_recounts_its_original_path_after_a_plain_pump() {
        let gate = super::super::DueGate::new();
        let pending = Mutex::new(Vec::new());
        let (trigger, path) = select_trigger(true, Some("/wt/a"), &gate, &pending, |_| false);
        restore_refused_trigger(
            trigger,
            crate::sched::Admission::Saturated,
            &gate,
            &pending,
            path.as_deref(),
        );
        let (trigger, path) = select_trigger(false, Some("/wt/b"), &gate, &pending, |_| false);
        assert_eq!(trigger, RoundTrigger::Watch);
        assert_eq!(path.as_deref(), Some("/wt/a"));

        let mut targets = vec![
            ScanTarget::measured("/wt/a", NOW).active(),
            ScanTarget::measured("/wt/b", NOW),
        ];
        expire_watched(&mut targets, path.as_deref(), NOW, 60);
        let params = scan_sched::LaneParams {
            ttl_secs: 900,
            pump_secs: 225,
            walk_budget: 2,
        };
        let shape = scan_sched::lane_shape(targets.len(), &params);
        let plan = scan_sched::plan_round(&targets, NOW, &shape, trigger);
        assert_eq!(plan.due, ["/wt/a"]);
        assert!(needs_walk(
            Some(NOW),
            path.as_deref() == Some("/wt/a"),
            || true
        ));
    }

    /// Behaviour deliberately changed: a debounced watch no longer claims the
    /// submission as a refused Watch round. It stays queued, keeps its
    /// original worktree across a tab switch, and is taken once its window
    /// has passed.
    #[test]
    fn early_watch_retry_keeps_original_worktree_through_debounce_and_switch() {
        let gate = super::super::DueGate::new();
        let pending = Mutex::new(Vec::new());
        let mut memo: HashMap<String, i64> = [("/wt/a".to_string(), NOW - 5)].into_iter().collect();
        let debounced = |memo: &HashMap<String, i64>, now: i64| {
            let memo = memo.clone();
            move |path: &str| watch_recently_counted(&memo, path, now, 60)
        };
        let (trigger, path) =
            select_trigger(true, Some("/wt/a"), &gate, &pending, debounced(&memo, NOW));
        assert_eq!((trigger, path), (RoundTrigger::Pump, None));
        memo.insert("/wt/b".to_string(), NOW);
        let (trigger, path) =
            select_trigger(false, Some("/wt/b"), &gate, &pending, debounced(&memo, NOW));
        assert_eq!((trigger, path), (RoundTrigger::Pump, None));
        let (retry, retry_path) = select_trigger(
            false,
            Some("/wt/b"),
            &gate,
            &pending,
            debounced(&memo, NOW + 60),
        );
        assert_eq!(retry, RoundTrigger::Watch);
        assert_eq!(retry_path.as_deref(), Some("/wt/a"));
    }

    /// Regression: a watch parked in its debounce window used to win every
    /// submission and be refused, so a pending kick (a new worktree's first
    /// count) was never consumed until some later event arrived.
    #[test]
    fn a_debounced_watch_does_not_starve_a_pending_kick() {
        let gate = super::super::DueGate::new();
        let pending = Mutex::new(vec!["/wt/a".to_string()]);
        gate.kick();
        let memo: HashMap<String, i64> = [("/wt/a".to_string(), NOW - 5)].into_iter().collect();
        let (trigger, path) = select_trigger(false, Some("/wt/a"), &gate, &pending, |p| {
            watch_recently_counted(&memo, p, NOW, 60)
        });
        assert_eq!((trigger, path), (RoundTrigger::Kick, None));
        assert_eq!(
            *pending.lock().unwrap(),
            ["/wt/a"],
            "the debounced watch stays queued for a later submission"
        );
        let (trigger, path) = select_trigger(false, Some("/wt/a"), &gate, &pending, |p| {
            watch_recently_counted(&memo, p, NOW + 60, 60)
        });
        assert_eq!(trigger, RoundTrigger::Watch);
        assert_eq!(path.as_deref(), Some("/wt/a"));
    }

    #[test]
    fn a_refused_kick_round_restores_the_kick_latch() {
        let gate = super::super::DueGate::new();
        let pending = Mutex::new(Vec::new());
        gate.kick();
        let (trigger, path) = select_trigger(false, None, &gate, &pending, |_| false);
        assert_eq!(trigger, RoundTrigger::Kick);
        restore_refused_trigger(
            trigger,
            crate::sched::Admission::Saturated,
            &gate,
            &pending,
            path.as_deref(),
        );

        assert_eq!(
            select_trigger(false, None, &gate, &pending, |_| false).0,
            RoundTrigger::Kick
        );
    }

    fn targets() -> Vec<ScanTarget> {
        vec![
            ScanTarget::measured("/wt/active", NOW - 300).active(),
            ScanTarget::measured("/wt/other", NOW - 300),
        ]
    }

    /// An edit to the worktree you are looking at must be able to jump the long
    /// `scan_interval_secs` — that is the whole point of watching the tree.
    #[test]
    fn a_watched_edit_expires_only_the_active_target() {
        let mut t = targets();
        expire_watched(&mut t, Some("/wt/active"), NOW, 60);
        assert!(t[0].measured_at.is_none(), "active target is recounted");
        assert!(t[1].measured_at.is_some(), "others keep their TTL");

        // …and being cold + active puts it first in the round.
        let due = scan_sched::plan(&t, NOW, 900, 0);
        assert_eq!(due.first().map(String::as_str), Some("/wt/active"));
    }

    /// A save storm must not re-walk the tree on every keystroke.
    #[test]
    fn a_recent_count_is_not_re_expired_within_the_window() {
        let mut t = vec![ScanTarget::measured("/wt/active", NOW - 5).active()];
        expire_watched(&mut t, Some("/wt/active"), NOW, 60);
        assert!(t[0].measured_at.is_some(), "inside the debounce window");
        assert!(scan_sched::plan(&t, NOW, 900, 0).is_empty());
    }

    #[test]
    fn a_zero_window_disables_content_driven_recounts() {
        let mut t = targets();
        expire_watched(&mut t, Some("/wt/active"), NOW, 0);
        assert!(t.iter().all(|t| t.measured_at.is_some()));
    }

    /// A never-counted target is already cold; expiry must not disturb it.
    #[test]
    fn expiry_is_a_noop_for_an_uncounted_target() {
        let mut t = vec![ScanTarget::cold("/wt/new").active()];
        expire_watched(&mut t, Some("/wt/new"), NOW, 60);
        assert!(t[0].measured_at.is_none());
    }

    #[test]
    fn loc_walks_only_on_first_sight_or_a_change_signal() {
        let now = NOW;
        let cached_at = now - 1;
        let unchanged = || true;
        assert!(!needs_walk(Some(cached_at), false, unchanged));
        assert!(needs_walk(Some(cached_at), true, || true));
        assert!(needs_walk(None, false, || true));
        assert!(needs_walk(Some(cached_at), false, || false));
    }

    #[test]
    fn the_watch_memo_skips_within_the_window() {
        let memo = [("/wt/a".to_string(), NOW - 30)].into_iter().collect();
        assert!(watch_recently_counted(&memo, "/wt/a", NOW, 60));
        assert!(!watch_recently_counted(&memo, "/wt/a", NOW + 31, 60));
        assert!(
            !watch_recently_counted(&memo, "/wt/b", NOW, 60),
            "a different active path is never skipped"
        );
        assert!(!watch_recently_counted(&HashMap::new(), "/wt/a", NOW, 60));
        assert!(!watch_recently_counted(&memo, "/wt/a", NOW, 0));
    }

    #[test]
    fn the_watch_window_falls_back_to_the_ttl_when_watching_is_off() {
        let mut cfg = thegn_core::config::LocConfig::default();
        assert_eq!(watch_window_secs(&cfg), 60);
        cfg.watch_invalidate_secs = 0;
        assert_eq!(watch_window_secs(&cfg), 900);
    }

    #[test]
    fn examined_stamps_apply_to_background_rows_only() {
        let mut t = vec![
            ScanTarget::measured("/wt/active", NOW - 5_000).active(),
            ScanTarget::measured("/wt/bg", NOW - 5_000),
            ScanTarget::cold("/wt/cold"),
            ScanTarget::measured("/wt/newer-db", NOW - 10),
        ];
        let memo: HashMap<String, i64> = [
            ("/wt/active".to_string(), NOW),
            ("/wt/bg".to_string(), NOW - 20),
            ("/wt/cold".to_string(), NOW - 30),
            ("/wt/newer-db".to_string(), NOW - 400),
        ]
        .into_iter()
        .collect();
        apply_examined(&mut t, &memo);
        assert_eq!(
            t[0].measured_at,
            Some(NOW - 5_000),
            "active keeps the DB stamp"
        );
        assert_eq!(t[1].measured_at, Some(NOW - 20));
        assert_eq!(t[2].measured_at, Some(NOW - 30));
        assert_eq!(t[3].measured_at, Some(NOW - 10), "max of the two");
    }

    #[test]
    fn only_changed_background_rows_cost_a_walk() {
        let probed = std::cell::Cell::new(false);
        assert!(needs_walk(Some(NOW), true, || unreachable!(
            "a change signal bypasses the probe"
        )));
        assert!(needs_walk(None, false, || unreachable!(
            "a never-counted row is cold"
        )));
        assert!(!needs_walk(Some(NOW), false, || {
            probed.set(true);
            true
        }));
        assert!(probed.get());
        assert!(needs_walk(Some(NOW), false, || false));
    }

    #[test]
    fn loc_params_use_the_real_pump_floor() {
        let cfg = thegn_core::config::LocConfig::default();
        let p = loc_params(&cfg);
        assert_eq!((p.ttl_secs, p.pump_secs, p.walk_budget), (900, 225, 2));
        let mut other = cfg.clone();
        other.max_scan_per_round = 3;
        assert_ne!(loc_fingerprint(&cfg), loc_fingerprint(&other));
    }

    /// Regression: when the schedule changes during the production walk path,
    /// neither the discarded result nor its process memos can make the next
    /// round treat the background row as warm or close the active watch gate.
    #[test]
    fn generation_change_during_walk_keeps_rows_cold_and_watchable() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicU64;
        let generation = Arc::new(AtomicU64::new(1));
        let fence = (Arc::clone(&generation), 1);
        let db = Db::open_memory().unwrap();
        let bg = "/wt/hunt-107-superseded-bg";
        let outcome =
            crate::loc_scan::ScanOutcome::Complete(Some(thegn_core::loc::LocReport::total_only(8)));
        let (_, still_current) = handle_walk_result(&db, bg, false, NOW, Some(&fence), || {
            generation.store(2, std::sync::atomic::Ordering::Release);
            outcome
        });
        assert!(!still_current, "a superseded walk must be discarded");
        assert!(db.get_loc_cache_entry(bg).unwrap().is_none());
        assert!(!examined().contains_key(bg), "discarded walk must stay due");
        assert!(needs_walk(None, false, || unreachable!(
            "a cold row does not probe"
        )));

        let active = "/wt/hunt-107-superseded-active";
        let active_generation = Arc::new(AtomicU64::new(1));
        let active_fence = (Arc::clone(&active_generation), 1);
        let (_, active_current) =
            handle_walk_result(&db, active, true, NOW, Some(&active_fence), || {
                active_generation.store(2, std::sync::atomic::Ordering::Release);
                crate::loc_scan::ScanOutcome::Complete(Some(
                    thegn_core::loc::LocReport::total_only(9),
                ))
            });
        assert!(!active_current, "active result is superseded too");
        let memo = ACTIVE_COUNTED
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            !watch_recently_counted(&memo, active, NOW, 60),
            "the watch pre-gate must not skip a discarded active count"
        );

        assert!(record_walk(bg, false, NOW, None));
        assert_eq!(examined().get(bg).copied(), Some(NOW));
    }

    #[test]
    fn loc_orphan_sweep_preserves_rows_when_registry_iteration_fails() {
        use thegn_core::store::WorkspaceStore;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("loc-row-error.db");
        let db = Db::open_at(&db_path).unwrap();
        db.put_workspace("/repo", "repo", "repo").unwrap();
        db.put_worktree("repo/a", "/repo", "/wt/a", "a", None, None)
            .unwrap();
        db.put_loc_cache("/wt/a", 10, r#"{"total_code":10}"#)
            .unwrap();
        db.put_loc_cache("/wt/gone", 10, r#"{"total_code":10}"#)
            .unwrap();
        drop(db);

        let sql = rusqlite::Connection::open(&db_path).unwrap();
        sql.execute("UPDATE workspaces SET repo_path=NULL", [])
            .unwrap();
        drop(sql);

        let db = Db::open_at(&db_path).unwrap();
        assert_eq!(sweep_orphans(&db), 0);
        assert!(db.get_loc_cache_entry("/wt/a").unwrap().is_some());
        assert!(db.get_loc_cache_entry("/wt/gone").unwrap().is_some());
    }

    #[test]
    fn incomplete_scan_retains_last_complete_cache_until_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("loc.db");
        let db = Db::open_at(&db_path).unwrap();
        let complete = thegn_core::loc::LocReport::total_only(12);
        let complete_json = serde_json::to_string(&complete).unwrap();
        assert!(apply_scan_result(
            &db,
            "/wt",
            crate::loc_scan::ScanOutcome::Complete(Some(complete.clone())),
            None,
        ));
        drop(db);
        // Move the fixture into the past so recovery must advance the stamp;
        // two fast writes can otherwise legitimately share the same second.
        let sql = rusqlite::Connection::open(&db_path).unwrap();
        sql.execute(
            "UPDATE loc_cache SET fetched_at=123 WHERE worktree='/wt'",
            [],
        )
        .unwrap();
        drop(sql);
        let db = Db::open_at(&db_path).unwrap();
        let (before_json, before_at) = db.get_loc_cache_entry("/wt").unwrap().unwrap();
        assert_eq!(before_json, complete_json);
        assert_eq!(before_at, 123);

        let partial = thegn_core::loc::LocReport::total_only(99);
        assert!(!apply_scan_result(
            &db,
            "/wt",
            crate::loc_scan::ScanOutcome::Incomplete(partial),
            None,
        ));
        drop(db);
        let db = Db::open_at(&db_path).unwrap();
        let (retained_json, retained_at) = db.get_loc_cache_entry("/wt").unwrap().unwrap();
        assert_eq!(retained_json, before_json);
        assert_eq!(retained_at, before_at);

        let recovered = thegn_core::loc::LocReport::total_only(21);
        assert!(apply_scan_result(
            &db,
            "/wt",
            crate::loc_scan::ScanOutcome::Complete(Some(recovered.clone())),
            None,
        ));
        let (recovered_json, recovered_at) = db.get_loc_cache_entry("/wt").unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<thegn_core::loc::LocReport>(&recovered_json).unwrap(),
            recovered
        );
        assert!(recovered_at > retained_at);
    }

    #[test]
    fn unavailable_or_empty_scan_keeps_the_delete_policy() {
        let db = Db::open_memory().unwrap();
        let report = thegn_core::loc::LocReport::total_only(12);
        db.put_loc_cache(
            "/wt",
            report.total_code,
            &serde_json::to_string(&report).unwrap(),
        )
        .unwrap();
        assert!(apply_scan_result(
            &db,
            "/wt",
            crate::loc_scan::ScanOutcome::Complete(None),
            None,
        ));
        assert!(db.get_loc_cache_entry("/wt").unwrap().is_none());

        let report = thegn_core::loc::LocReport::total_only(12);
        db.put_loc_cache(
            "/wt",
            report.total_code,
            &serde_json::to_string(&report).unwrap(),
        )
        .unwrap();
        assert!(apply_scan_result(
            &db,
            "/wt",
            crate::loc_scan::ScanOutcome::Unavailable,
            None,
        ));
        assert!(db.get_loc_cache_entry("/wt").unwrap().is_none());

        let fresh = Db::open_memory().unwrap();
        assert!(!apply_scan_result(
            &fresh,
            "/never-cached",
            crate::loc_scan::ScanOutcome::Incomplete(thegn_core::loc::LocReport::total_only(99),),
            None,
        ));
        assert!(
            fresh
                .get_loc_cache_entry("/never-cached")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn loc_orphan_sweep_preserves_cache_when_registry_iteration_fails() {
        use thegn_core::store::WorkspaceStore;

        let db = Db::open_memory().unwrap();
        db.put_worktree("repo/live", "/repo", "/wt/live", "live", None, None)
            .unwrap();
        let report = thegn_core::loc::LocReport::total_only(12);
        db.put_loc_cache(
            "/wt/live",
            report.total_code,
            &serde_json::to_string(&report).unwrap(),
        )
        .unwrap();
        db.conn_for_test()
            .execute(
                "UPDATE worktrees SET position='malformed' WHERE worktree='/wt/live'",
                [],
            )
            .unwrap();

        assert_eq!(sweep_orphans(&db), 0);
        assert!(db.get_loc_cache_entry("/wt/live").unwrap().is_some());
    }
}
