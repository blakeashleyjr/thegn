//! The daemon's PR queue producer (THE-2208).
//!
//! - [`tick_pr_queue`] drives every repo with queued PR rows through the same
//!   blocking body the UI uses ([`drive_blocking`]) in
//!   [`DriveMode::Daemon`]: an agent handoff happens only when
//!   `[pr_queue] agent_sandbox` is on and the agent passes the shared-kernel
//!   (or stricter) floor with a fail-closed miss; otherwise the blocker is
//!   reported, never fixed (the notify degrade).
//!
//! Both run on the producer owner's `spawn_blocking` worker: no new thread.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use thegn_core::config::Config;
use thegn_core::db::Db;

use super::{TickCtx, TickOutcome};
use crate::handlers::pr_queue::{DriveMode, PrqMsg, drive_blocking};

/// At most this many repos are driven per PR queue tick.
pub(crate) const MAX_REPOS_PER_TICK: usize = 16;

/// The last repo root a tick drove. The next tick's window starts strictly
/// after it in key order, so repos past the cap rotate in and repos leaving
/// the list do not shift who goes next (THE-3425).
static REPO_CURSOR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// One PR queue tick: each repo with active queued PR rows (DB), capped at
/// [`MAX_REPOS_PER_TICK`], driven in [`DriveMode::Daemon`].
pub(crate) fn tick_pr_queue(ctx: &TickCtx) -> TickOutcome {
    if !ctx.cfg.pr_queue.enabled {
        return TickOutcome::Skipped("pr_queue disabled");
    }
    if automation_paused() {
        return TickOutcome::Skipped("automation paused");
    }
    let db = match Db::open() {
        Ok(db) => db,
        Err(error) => {
            tracing::warn!(target: "thegn::producers", %error, "pr queue tick: db unavailable");
            return TickOutcome::Skipped("db unavailable");
        }
    };
    let rows = match thegn_core::store::WorktreeAuxStore::list_pr_queue(&db) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(target: "thegn::producers", %error, "pr queue tick: could not list rows");
            return TickOutcome::Skipped("pr queue rows unreadable");
        }
    };
    let worktrees: std::collections::HashMap<&str, &str> = rows
        .iter()
        .map(|r| (r.key.as_str(), r.worktree.as_deref().unwrap_or_default()))
        .collect();
    let repos = {
        let mut cursor = REPO_CURSOR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let repos = queued_repos(
            rows.iter()
                .map(|r| (r.repo_root.as_str(), r.status.as_str())),
            cursor.as_deref(),
        );
        remember_repo_cursor(&mut cursor, &repos);
        repos
    };
    if repos.is_empty() {
        return TickOutcome::Skipped("no queued PR rows");
    }
    for root in &repos {
        // A repository a `pr_queue.refresh` is already driving is skipped, not
        // driven twice at the same forge.
        let Some(_pass) = PassGuard::try_begin(root) else {
            continue;
        };
        run_pass(&ctx.cfg, root, &db, &worktrees);
    }
    TickOutcome::Done { work: repos.len() }
}

/// What a repository's pass slot holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// A pass is running.
    Running,
    /// The last pass ended at this instant. Kept so a manual refresh can be
    /// given a rate floor without a timer: the floor is read off the clock when
    /// the next request arrives.
    Finished(std::time::Instant),
}

/// The pass slots by canonical repository root, and the condvar a shutdown
/// waits on until none is running.
struct Passes {
    slots: std::sync::Mutex<std::collections::BTreeMap<PathBuf, Slot>>,
    idle: std::sync::Condvar,
}

/// Repositories with a headless PR queue pass in flight (the tick's, or a
/// `pr_queue.refresh`'s): one pass per repository at a time, so two never race
/// the same rows and the same forge.
static PASSES: std::sync::LazyLock<Passes> = std::sync::LazyLock::new(|| Passes {
    slots: Default::default(),
    idle: std::sync::Condvar::new(),
});

/// The shortest time between two passes over one repository when a person
/// asks for the second (`pr_queue.refresh`). The producer's own cadence is
/// not held to it.
pub(crate) const MANUAL_REFRESH_FLOOR: std::time::Duration = std::time::Duration::from_secs(30);

/// RAII claim on one repository's pass; released on drop.
pub(crate) struct PassGuard(PathBuf);

/// The answer to a request for a repository's pass slot.
pub(crate) enum Begin {
    /// The slot is yours.
    Started(PassGuard),
    /// A pass is already running.
    Running,
    /// A pass ended too recently for a manual request; ask again in this long.
    Cooling(std::time::Duration),
}

/// The slot key: the canonical root, so a symlinked or differently spelled
/// path cannot claim a second slot for one repository. Blocking (filesystem).
fn slot_key(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

impl PassGuard {
    /// Claim `root` for the producer tick: `None` when a pass for it is
    /// already running. Not held to the manual floor.
    pub(crate) fn try_begin(root: &Path) -> Option<PassGuard> {
        match Self::begin(root, None, std::time::Instant::now()) {
            Begin::Started(guard) => Some(guard),
            Begin::Running | Begin::Cooling(_) => None,
        }
    }

    /// Claim `root` for a manual request, held to `floor` since the last pass.
    pub(crate) fn begin_manual(root: &Path, floor: std::time::Duration) -> Begin {
        Self::begin(root, Some(floor), std::time::Instant::now())
    }

    /// [`Self::begin_manual`] with the clock passed in.
    fn begin(root: &Path, floor: Option<std::time::Duration>, now: std::time::Instant) -> Begin {
        let key = slot_key(root);
        let mut slots = PASSES
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match slots.get(&key).copied() {
            Some(Slot::Running) => return Begin::Running,
            Some(Slot::Finished(at)) => {
                if let Some(floor) = floor {
                    let since = now.saturating_duration_since(at);
                    if since < floor {
                        return Begin::Cooling(floor - since);
                    }
                }
            }
            None => {}
        }
        slots.insert(key.clone(), Slot::Running);
        Begin::Started(PassGuard(key))
    }
}

impl Drop for PassGuard {
    fn drop(&mut self) {
        PASSES
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(self.0.clone(), Slot::Finished(std::time::Instant::now()));
        PASSES.idle.notify_all();
    }
}

/// Wait, at most `deadline`, for every running pass to end; `true` when none
/// is running. A graceful shutdown calls this before it releases the
/// producer leases, so a pass is not left acting at the forge without one.
/// Blocking.
pub(crate) fn wait_for_passes_idle(deadline: std::time::Duration) -> bool {
    let end = std::time::Instant::now() + deadline;
    let mut slots = PASSES
        .slots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        if !slots.values().any(|slot| *slot == Slot::Running) {
            return true;
        }
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        slots = PASSES
            .idle
            .wait_timeout(slots, left)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
}

/// One headless pass over `root`'s queue, in [`DriveMode::Daemon`]: the body of
/// both the tick and `pr_queue.refresh`. `worktrees` maps a queue key to the
/// worktree its settled-step notification names. **Blocking** (forge and DB).
pub(crate) fn run_pass(
    cfg: &Config,
    root: &Path,
    db: &Db,
    worktrees: &std::collections::HashMap<&str, &str>,
) {
    drive_blocking(cfg, root, DriveMode::Daemon, |msg| match msg {
        PrqMsg::Failed(reason) | PrqMsg::ConfigRefused(reason) => tracing::warn!(
            target: "thegn::producers",
            repo = %root.display(),
            %reason,
            "daemon pr queue pass failed"
        ),
        PrqMsg::Step {
            key,
            number,
            branch,
            status,
            detail,
        } => {
            let wt = worktrees.get(key.as_str()).copied().unwrap_or_default();
            crate::handlers::pr_queue::record_settled_step(
                db, &key, wt, number, &branch, &status, &detail,
            );
        }
        PrqMsg::Done(out) => {
            for warning in &out.warnings {
                tracing::warn!(target: "thegn::producers", repo = %root.display(), %warning, "daemon pr queue pass");
            }
        }
        PrqMsg::Note(_)
        | PrqMsg::ActionResult(_)
        | PrqMsg::ActionFailed(_)
        | PrqMsg::Refused(_)
        | PrqMsg::ReviewTaskHeld { .. }
        | PrqMsg::ReviewTask { .. } => {}
    });
}

/// The distinct repo roots with at least one row the driver would still
/// work on (not merged, closed or needs_human), sorted, capped at
/// `MAX_REPOS_PER_TICK` starting strictly after `after` (the previous tick's
/// last repo) in key order and wrapping, so every repo is eventually driven.
fn queued_repos<'a>(
    rows: impl IntoIterator<Item = (&'a str, &'a str)>,
    after: Option<&str>,
) -> Vec<PathBuf> {
    let set: BTreeSet<&str> = rows
        .into_iter()
        .filter(|(root, status)| {
            !root.trim().is_empty() && !matches!(*status, "merged" | "closed" | "needs_human")
        })
        .map(|(root, _)| root)
        .collect();
    let all: Vec<&str> = set.into_iter().collect();
    if all.is_empty() {
        return Vec::new();
    }
    let start = after.map_or(0, |after| {
        all.iter().position(|root| *root > after).unwrap_or(0)
    });
    (0..MAX_REPOS_PER_TICK.min(all.len()))
        .map(|i| PathBuf::from(all[(start + i) % all.len()]))
        .collect()
}

fn remember_repo_cursor(cursor: &mut Option<String>, repos: &[PathBuf]) {
    if let Some(last) = repos.last() {
        *cursor = Some(last.to_string_lossy().into_owned());
    }
}

/// The automation pause flag, fail-closed: a DB that cannot be opened or read
/// counts as paused.
pub(crate) fn automation_paused() -> bool {
    match Db::open() {
        Ok(db) => thegn_core::automation_control::paused_fail_closed(&db),
        Err(error) => {
            tracing::warn!(
                target: "thegn::autopilot",
                %error,
                "daemon autopilot pickup: db unavailable; treating automation as paused"
            );
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::config::Config;

    fn legacy_queued_repos<'a>(
        rows: impl IntoIterator<Item = (&'a str, &'a str)>,
        cursor: usize,
    ) -> (Vec<PathBuf>, usize) {
        let set: BTreeSet<&str> = rows
            .into_iter()
            .filter(|(root, status)| {
                !root.trim().is_empty() && !matches!(*status, "merged" | "closed" | "needs_human")
            })
            .map(|(root, _)| root)
            .collect();
        let all: Vec<&str> = set.into_iter().collect();
        if all.is_empty() {
            return (Vec::new(), 0);
        }
        let start = cursor % all.len();
        let take = MAX_REPOS_PER_TICK.min(all.len());
        let repos = (0..take)
            .map(|i| PathBuf::from(all[(start + i) % all.len()]))
            .collect();
        (repos, (start + take) % all.len())
    }

    #[test]
    fn one_pass_per_repository_at_a_time() {
        let a = Path::new("/guard/test/a");
        let b = Path::new("/guard/test/b");
        let first = PassGuard::try_begin(a).expect("first claim");
        assert!(PassGuard::try_begin(a).is_none(), "the same repo is busy");
        let other = PassGuard::try_begin(b).expect("another repo is independent");
        drop(first);
        let again = PassGuard::try_begin(a).expect("released on drop");
        drop((other, again));
        assert!(PassGuard::try_begin(a).is_some());
    }

    #[test]
    fn a_manual_request_is_held_to_the_floor_but_the_tick_is_not() {
        use std::time::{Duration, Instant};
        let root = Path::new("/guard/test/floor");
        let floor = Duration::from_secs(30);
        let t0 = Instant::now();
        let Begin::Started(first) = PassGuard::begin(root, Some(floor), t0) else {
            panic!("a repo never passed over starts at once");
        };
        assert!(matches!(
            PassGuard::begin(root, Some(floor), t0),
            Begin::Running
        ));
        drop(first);
        // Just finished: a manual request waits out the rest of the floor.
        match PassGuard::begin(root, Some(floor), Instant::now()) {
            Begin::Cooling(left) => assert!(left <= floor && left > Duration::from_secs(25)),
            _ => panic!("a manual request right after a pass must cool down"),
        }
        // The producer's own cadence is not held to the floor.
        drop(PassGuard::try_begin(root).expect("the tick may start at once"));
        // Past the floor a manual request starts again.
        let later = Instant::now() + floor + Duration::from_secs(1);
        assert!(matches!(
            PassGuard::begin(root, Some(floor), later),
            Begin::Started(_)
        ));
    }

    #[test]
    fn one_repository_spelled_two_ways_has_one_slot() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("repo");
        std::fs::create_dir(&real).unwrap();
        let spelled = dir.path().join("repo").join("..").join("repo");
        let first = PassGuard::try_begin(&real).expect("first claim");
        assert!(
            PassGuard::try_begin(&spelled).is_none(),
            "the same directory by another path is the same slot"
        );
        drop(first);
    }

    #[test]
    fn shutdown_waits_for_a_running_pass_and_wakes_when_it_ends() {
        use std::time::Duration;
        let root = Path::new("/guard/test/shutdown");
        let guard = PassGuard::try_begin(root).expect("claim");
        assert!(
            !wait_for_passes_idle(Duration::from_millis(30)),
            "a running pass is not idle"
        );
        let ender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(guard);
        });
        // Another test's pass may be running too, so the answer is not asserted;
        // the wait must return (woken or timed out), and ours must be over.
        wait_for_passes_idle(Duration::from_secs(10));
        ender.join().unwrap();
        let slots = PASSES.slots.lock().unwrap();
        assert!(matches!(
            slots.get(&slot_key(root)),
            Some(Slot::Finished(_))
        ));
    }

    #[test]
    fn pr_queue_tick_respects_automation_pause_fail_closed() {
        let _state = crate::daemon::support::IsolatedState::new();
        let db = Db::open().unwrap();
        assert!(!automation_paused());
        thegn_core::automation_control::set_paused(&db, true).unwrap();
        assert!(automation_paused());
        thegn_core::automation_control::set_paused(&db, false).unwrap();
        assert!(!automation_paused());
    }

    #[test]
    fn pr_queue_tick_selects_distinct_active_repos_capped() {
        let rows = [
            ("/r/b", "blocked_ci"),
            ("/r/a", "watching"),
            ("/r/a", "ready"),
            ("/r/c", "merged"),
            ("/r/d", "closed"),
            ("/r/e", "needs_human"),
            ("", "watching"),
        ];
        assert_eq!(
            queued_repos(rows, None),
            vec![PathBuf::from("/r/a"), PathBuf::from("/r/b")]
        );

        let many: Vec<String> = (0..40).map(|i| format!("/r/{i:02}")).collect();
        let picked = queued_repos(many.iter().map(|r| (r.as_str(), "watching")), None);
        assert_eq!(picked.len(), MAX_REPOS_PER_TICK);
        assert_eq!(picked[0], PathBuf::from("/r/00"));
        assert_eq!(picked.last(), Some(&PathBuf::from("/r/15")));

        let picked = queued_repos(many.iter().map(|r| (r.as_str(), "watching")), Some("/r/15"));
        assert_eq!(picked[0], PathBuf::from("/r/16"));

        let picked = queued_repos(many.iter().map(|r| (r.as_str(), "watching")), Some("/r/31"));
        assert!(picked.contains(&PathBuf::from("/r/39")));
        assert!(picked.contains(&PathBuf::from("/r/00")));
    }

    /// THE-3425: repos ahead of the cursor leaving the queue must not push
    /// back the ones still waiting for their turn.
    #[test]
    fn pr_queue_rotation_resumes_after_the_last_repo_when_earlier_repos_leave() {
        let many: Vec<String> = (0..40).map(|i| format!("/r/{i:02}")).collect();
        let first = queued_repos(many.iter().map(|r| (r.as_str(), "watching")), None);
        let after = first.last().unwrap().to_string_lossy().into_owned();
        let second = queued_repos(many.iter().map(|r| (r.as_str(), "watching")), Some(&after));
        assert_eq!(second.last(), Some(&PathBuf::from("/r/31")));
        // Ten repos before the cursor finish: 30 remain.
        let shrunk = &many[10..];
        let (legacy_third, _) =
            legacy_queued_repos(shrunk.iter().map(|r| (r.as_str(), "watching")), 32);
        assert_eq!(legacy_third[0], PathBuf::from("/r/12"));
        let third = queued_repos(
            shrunk.iter().map(|r| (r.as_str(), "watching")),
            Some("/r/31"),
        );
        let expected: Vec<PathBuf> = (32..40)
            .chain(10..18)
            .map(|i| PathBuf::from(format!("/r/{i:02}")))
            .collect();
        assert_ne!(
            legacy_third, expected,
            "the original index selector regresses"
        );
        assert_eq!(third, expected);
        // A cursor that left the list resumes at its successor; one past
        // every key wraps to the start.
        let gap = ["/r/a", "/r/c"].map(|r| (r, "watching"));
        assert_eq!(queued_repos(gap, Some("/r/b"))[0], PathBuf::from("/r/c"));
        assert_eq!(queued_repos(gap, Some("/r/z"))[0], PathBuf::from("/r/a"));
    }

    #[test]
    fn queue_cursor_survives_an_empty_tick() {
        let many: Vec<String> = (0..40).map(|i| format!("/r/{i:02}")).collect();
        let mut cursor = None;
        let first = queued_repos(
            many.iter().map(|r| (r.as_str(), "watching")),
            cursor.as_deref(),
        );
        remember_repo_cursor(&mut cursor, &first);
        let before_empty_tick = cursor.clone();
        let empty = queued_repos([("/r/00", "merged")], cursor.as_deref());
        remember_repo_cursor(&mut cursor, &empty);
        assert_eq!(cursor, before_empty_tick);
        let next = queued_repos(
            many.iter().map(|r| (r.as_str(), "watching")),
            cursor.as_deref(),
        );
        assert_eq!(next[0], PathBuf::from("/r/16"));
    }

    #[test]
    fn pr_queue_tick_skips_while_paused() {
        let _state = crate::daemon::support::IsolatedState::new();
        thegn_core::automation_control::set_paused(&Db::open().unwrap(), true).unwrap();
        let mut cfg = Config::default();
        cfg.pr_queue.enabled = true;
        let ctx = TickCtx {
            cfg: std::sync::Arc::new(cfg),
            now_ms: 0,
        };
        assert_eq!(
            tick_pr_queue(&ctx),
            TickOutcome::Skipped("automation paused")
        );
    }

    #[test]
    fn pr_queue_tick_with_no_rows_does_nothing() {
        let _state = crate::daemon::support::IsolatedState::new();
        let mut cfg = Config::default();
        cfg.pr_queue.enabled = true;
        let ctx = TickCtx {
            cfg: std::sync::Arc::new(cfg),
            now_ms: 0,
        };
        assert_eq!(
            tick_pr_queue(&ctx),
            TickOutcome::Skipped("no queued PR rows")
        );
    }

    #[test]
    fn pr_queue_tick_is_inert_when_disabled() {
        let ctx = TickCtx {
            cfg: std::sync::Arc::new(Config::default()),
            now_ms: 0,
        };
        assert_eq!(
            tick_pr_queue(&ctx),
            TickOutcome::Skipped("pr_queue disabled")
        );
    }
}
