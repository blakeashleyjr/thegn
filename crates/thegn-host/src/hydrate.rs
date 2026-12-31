//! Startup session load + background model hydration: resurrect the persisted
//! tab list, paint a cheap first frame, then rebuild the full sidebar/panel
//! model (git status, PR cache) on worker threads — with the refresh ticker
//! and the per-worktree diff fs-watcher pulsing the loop to repaint.

use std::path::Path;
use std::time::{Duration, Instant};

use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::task;

use crate::chrome::{FrameModel, LoadStep, StateDbAvailability, ZoneCatalog};
use crate::glyph_types::GlyphRow;
use crate::hydrate_tuning::{
    GlyphTtls, glyph_ttls, glyph_window, model_refresh_interval, observe_ref_generation,
    since_active_age, touched_since_scan,
};
use crate::run::now_secs;
use thegn_core::store::{
    CacheStore, IntentStore, NotificationStore, WorkspaceStore, WorktreeAuxStore,
};

/// The shipped `[watch] pr_interval_secs` default; the live cadence is
/// `ScheduleConfig::pr_every_slots`. Kept for the cadence-invariant test.
#[cfg(test)]
const PR_REFRESH_INTERVAL: Duration = Duration::from_secs(20);
/// Tracker issue-list refreshes are deliberately capped at twelve passes per
/// hour on the idle UI schedule; explicit refreshes can run sooner.
const ISSUE_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Cached git-glyph row for one worktree: `(dirty, ahead, behind, branch,
/// repo_root, typed uncommitted counts, typed branch_diff)`. Computing it runs
/// a full `git status` (50-150ms), so only the *active* worktree pays that every
/// Model tick; background worktrees reuse the last value until it goes stale (see
/// [`should_rescan_glyphs`]). `branch_diff` is the typed `(added, deleted)` total vs
/// the repo's LOCAL default branch (`thegn_svc::git::glyph_base` — not
/// `origin/HEAD`, so an unpushed trunk doesn't leak its backlog into every row),
/// `None` when no base is resolvable.
/// Process-global staleness cache for background-worktree git glyphs. Mirrors
/// the global-state pattern of the sibling `activity` subsystem, so it needs no
/// threading through `spawn_model_hydration`'s ~dozen call sites. The `Mutex`
/// covers the (rare) case of overlapping hydrations; it's just a cache, so a
/// racing miss only costs a redundant scan.
pub(crate) fn glyph_cache()
-> &'static std::sync::Mutex<std::collections::HashMap<String, (GlyphRow, Instant)>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, (GlyphRow, Instant)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(crate::warmcache::load_glyphs()))
}

fn lock_recover<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Last resolved environment badges by worktree. Resolving a dormant row can
/// probe its Git branch when `[sandbox] main_env` is configured, so only rows
/// with live activity are refreshed; dormant rows keep their last values.
type SidebarEnvironmentStatus = (
    Option<crate::sidebar::RemoteDeletePlacement>,
    Option<String>,
);

fn sidebar_environment_cache()
-> &'static std::sync::Mutex<std::collections::HashMap<String, SidebarEnvironmentStatus>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, SidebarEnvironmentStatus>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn is_active_or_live_agent(
    path: &str,
    active: Option<&str>,
    live_agents: &std::collections::HashSet<String>,
) -> bool {
    active == Some(path) || live_agents.contains(path)
}

#[derive(Clone, Copy)]
struct StaleGitMembership {
    listed: Option<bool>,
    registry_stamp: u64,
    checked_at: Instant,
}

const STALE_GIT_MEMBERSHIP_TTL: Duration = Duration::from_secs(10);

fn stale_row_git_listing_cache()
-> &'static std::sync::Mutex<std::collections::HashMap<(String, String), StaleGitMembership>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<(String, String), StaleGitMembership>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// THE-999: the diff-watch print at which the active glyph row last completed a clean scan.
static GLYPHS_SEEN: crate::diff_watch::Seen = crate::diff_watch::Seen::new();

/// Drop the cached glyph rows for `paths`, so the next hydration rescans them
/// instead of serving a row that is merely younger than its configured glyph
/// window from `crate::hydrate_tuning::glyph_ttls`.
///
/// Background worktrees are TTL-cached (a rescan is a `git status` fan-out per
/// row), which is right for ambient staleness but wrong right after an event
/// that we KNOW changed their counts — a background `git fetch` moving
/// `refs/remotes/…` under every worktree of the repo. Evicting turns the
/// badge update from "within one TTL window" into "on the next hydration".
/// Cheap (a map remove per path) and safe from any thread.
pub(crate) fn invalidate_glyphs(paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    let mut cache = lock_recover(glyph_cache());
    for p in paths {
        cache.remove(p);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GlyphPatch {
    Patched,
    Newer,
    /// No cached row for this path, or the row is for another branch.
    Missing,
}

/// Update only the upstream counts of a cached glyph row when its scan and
/// branch still match the state observed before the ref read. A fetch changes
/// remote-tracking refs, which cannot change worktree status or diff counts, so
/// preserve the scan timestamp and avoid scheduling a full glyph rescan.
pub(crate) fn patch_glyph_ahead_behind(
    path: &str,
    branch: &str,
    ahead: usize,
    behind: usize,
    read_at: Instant,
) -> GlyphPatch {
    let mut cache = lock_recover(glyph_cache());
    let Some((row, scanned_at)) = cache.get_mut(path) else {
        return GlyphPatch::Missing;
    };
    if *scanned_at > read_at {
        return GlyphPatch::Newer;
    }
    if row.branch.as_deref() != Some(branch) {
        return GlyphPatch::Missing;
    }
    row.ahead = ahead;
    row.behind = behind;
    GlyphPatch::Patched
}

/// Combine the registered-worktree paths and the known repo roots into the
/// set of glyph-cache keys that must stay resident across hydrations (repo
/// roots back dormant workspaces' *home* rows, which have no registry row).
/// The returned bool says whether the set is trustworthy for EVICTION —
/// `false` when either DB read failed, because evicting on a transient error
/// would blank every dormant workspace's glyphs until restart (the DB copy of
/// the cache is only re-read at launch). Seeding from a partial set is always
/// safe (seed only ever adds). Pure, so it's unit-tested.
pub(crate) fn glyph_keep_set(
    registry_paths: Option<Vec<String>>,
    repo_roots: Option<Vec<String>>,
) -> (Vec<String>, bool) {
    let keep_ok = registry_paths.is_some() && repo_roots.is_some();
    let set = registry_paths
        .into_iter()
        .flatten()
        .chain(repo_roots.into_iter().flatten())
        .filter(|p| !p.is_empty())
        .collect();
    (set, keep_ok)
}

/// Decide whether a worktree's git glyphs must be rescanned now, or can be
/// served from cache. Pure, so it's unit-tested.
///
/// The active worktree rescans on a short `active_floor` — it is the row the
/// user is looking at, so it must track edits closely, but it is NOT exempt from
/// staleness. It used to be (`if is_active { return true }`), justified by its
/// diff fs-watcher already forcing immediate refreshes; that is circular, since
/// the watcher is what fires, and each rescan is a git fan-out including a
/// `<base>...HEAD` three-dot diff. See `crate::hydrate_tuning::active_glyph_floor`.
/// A cached active row with an unchanged diff-watch print (`GLYPHS_SEEN`) is
/// reused instead of rescanning at that floor (THE-999).
///
/// A background worktree rescans when it has no cached row yet or the selected
/// activity-sensitive window has elapsed.
pub(crate) fn should_rescan_glyphs(cached_age: Option<Duration>, window: Duration) -> bool {
    match cached_age {
        None => true,
        Some(age) => age >= window,
    }
}

/// Partition glyph paths using only in-memory observations. Location and
/// bridge lookups are resolved before the shared cache lock is acquired.
struct GlyphPartitionConfig<'a> {
    active_path: Option<&'a str>,
    busy_paths: &'a std::collections::HashSet<String>,
    active_print_unchanged: bool,
    gate_remote_scans: bool,
    now: Instant,
    ttls: &'a GlyphTtls,
    since_active: &'a std::collections::HashMap<String, Duration>,
    fingerprint_changed: &'a std::collections::HashSet<String>,
    since_ref_move: Option<Duration>,
}

fn may_live_scan_for_location<E: std::fmt::Display>(
    path: &str,
    location: Result<Option<String>, E>,
    is_active: bool,
) -> bool {
    let location = match location {
        Ok(location) => location,
        Err(error) => {
            tracing::debug!(target: "thegn::hydrate", path = %path, %error, "worktree location lookup failed; treating location as local for glyph scan");
            None
        }
    };
    let loc = thegn_core::remote::GitLoc::from_db(path, location.as_deref());
    let remote = loc.is_remote();
    let warm = remote && thegn_svc::bridge::for_loc(&loc).is_some();
    thegn_core::lifecycle::should_live_scan(remote, warm, is_active)
}

/// Limit git glyph work to paths that can affect the current sidebar view or
/// have recent/live activity. The full registry remains available for cache
/// retention and DB-backed badges, but quiet rows must not enter the scan loop.
fn scoped_glyph_paths(
    paths: &[String],
    in_scope: &std::collections::HashSet<String>,
) -> Vec<String> {
    paths
        .iter()
        .filter(|path| in_scope.contains(*path))
        .cloned()
        .collect()
}

#[allow(clippy::type_complexity)]
fn partition_glyph_paths(
    paths: &[String],
    cache: &std::collections::HashMap<String, (GlyphRow, Instant)>,
    may_live_scan: &std::collections::HashMap<String, bool>,
    config: GlyphPartitionConfig<'_>,
) -> (
    Vec<String>,
    Vec<(String, GlyphRow)>,
    std::collections::HashMap<String, GlyphRow>,
) {
    let mut to_scan = Vec::new();
    let mut reused = Vec::new();
    let mut prior_for_scan = std::collections::HashMap::new();
    for p in paths {
        let is_active = config.active_path == Some(p.as_str());
        let cached = cache.get(p);
        if config.gate_remote_scans && !may_live_scan.get(p).copied().unwrap_or(false) {
            if let Some((row, _)) = cached {
                reused.push((p.clone(), row.clone()));
            }
            continue;
        }
        let age = cached.map(|(_, ts)| config.now.saturating_duration_since(*ts));
        let touched = age.is_some_and(|cached_age| {
            touched_since_scan(
                cached_age,
                config.since_active.get(p).copied(),
                config.since_ref_move,
                config.ttls.tick,
            )
        });
        let busy = touched || config.busy_paths.contains(p);
        let window = glyph_window(is_active, busy, std::path::Path::new(p), config.ttls);
        let window = crate::hydrate_tuning::fingerprint_adjusted_window(
            config.fingerprint_changed.contains(p),
            window,
        );
        let active_print_reusable = is_active
            && config.active_print_unchanged
            && cached.is_some()
            && !config.fingerprint_changed.contains(p);
        if active_print_reusable {
            if let Some((row, _)) = cached {
                reused.push((p.clone(), row.clone()));
            }
        } else if should_rescan_glyphs(age, window) {
            if let Some((row, _)) = cached {
                prior_for_scan.insert(p.clone(), row.clone());
            }
            to_scan.push(p.clone());
        } else if let Some((row, _)) = cached {
            reused.push((p.clone(), row.clone()));
        } else {
            to_scan.push(p.clone());
        }
    }
    (to_scan, reused, prior_for_scan)
}

/// Merge a freshly-attempted git scan against the worktree's last-known-good
/// row. Pure, so it's unit-tested. A live `gix` read (dirty / ahead-behind /
/// branch) can return `Err` when it races a concurrent `.git` mutation — the
/// user committing/fetching in the pane, or hydration's own index rewrite. That
/// transient failure must NOT collapse a real glyph to zero/clean; each errored
/// field reuses the prior cached value instead. A genuine `Ok(None)` from
/// `ahead_behind` (no upstream configured) is the real "no arrows" state and is
/// kept as `(0, 0)`. The returned `bool` is `true` only when every read
/// succeeded — a degraded row must not overwrite the cache (else it would poison
/// background reuse for up to the TTL). `Err` is modelled as `()` so the helper
/// stays free of the git backend's error type.
#[allow(clippy::type_complexity)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn merge_glyph_scan(
    prior: Option<&GlyphRow>,
    dirty: std::result::Result<bool, ()>,
    ahead_behind: std::result::Result<Option<(usize, usize)>, ()>,
    branch: std::result::Result<Option<String>, ()>,
    repo_root: String,
    uncommitted: std::result::Result<(thegn_svc::git::DiffCount, thegn_svc::git::DiffCount), ()>,
    branch_diff: std::result::Result<
        Option<(thegn_svc::git::DiffCount, thegn_svc::git::DiffCount)>,
        (),
    >,
    submodule_dirty: std::result::Result<bool, ()>,
    meta: std::result::Result<thegn_svc::git::BranchMeta, ()>,
) -> (GlyphRow, bool) {
    let mut clean = true;
    let dirty = match dirty {
        Ok(d) => d,
        Err(()) => {
            clean = false;
            prior.map(|p| p.dirty).unwrap_or(false)
        }
    };
    let (ahead, behind) = match ahead_behind {
        Ok(Some((a, b))) => (a, b),
        Ok(None) => (0, 0),
        Err(()) => {
            clean = false;
            prior.map(|p| (p.ahead, p.behind)).unwrap_or((0, 0))
        }
    };
    let branch = match branch {
        Ok(b) => b,
        Err(()) => {
            clean = false;
            prior.and_then(|p| p.branch.clone())
        }
    };
    let (add, del) = match uncommitted {
        Ok(ad) => ad,
        Err(()) => {
            clean = false;
            prior.map(|p| (p.add, p.del)).unwrap_or((
                thegn_svc::git::DiffCount::Unavailable,
                thegn_svc::git::DiffCount::Unavailable,
            ))
        }
    };
    let branch_diff = match branch_diff {
        Ok(bd) => bd,
        Err(()) => {
            clean = false;
            prior.map(|p| p.branch_diff).unwrap_or(Some((
                thegn_svc::git::DiffCount::Unavailable,
                thegn_svc::git::DiffCount::Unavailable,
            )))
        }
    };
    let submodule_dirty = match submodule_dirty {
        Ok(dirty) => dirty,
        Err(()) => {
            clean = false;
            prior.map(|p| p.submodule_dirty).unwrap_or(false)
        }
    };
    let meta = match meta {
        Ok(meta) => meta,
        Err(()) => prior.map(|p| p.meta.clone()).unwrap_or_default(),
    };
    (
        GlyphRow {
            dirty,
            ahead,
            behind,
            branch,
            repo_root,
            add,
            del,
            branch_diff,
            submodule_dirty,
            meta,
        },
        clean,
    )
}

fn keep_glyph_scan_row(clean: bool, has_prior: bool, dirty_known: bool) -> bool {
    clean || has_prior || dirty_known
}

/// A refresh request delivered to the event loop. `Model` rehydrates the
/// sidebar/panel/diff (cheap, gix-backed, off-thread); `Pr` additionally kicks
/// the GitHub PR-cache refresh; `Issues` kicks the issue-tracker cache refresh.
/// All arrive event-driven (worktree fs-watch, tab switch) and on low-frequency
/// safety-net intervals.
// Not `Copy`: the `CiDetail` variant boxes a `CiDetailPayload`. Every send is a
// literal and the loop drains by value, so `Copy` was never relied upon.
#[derive(Clone, Debug)]
pub(crate) enum RefreshKind {
    /// A request emitted by the shared scheduler. The loop rejects an older
    /// generation before starting any off-loop work; event-driven/user-forced
    /// requests remain untagged and therefore are never fenced out.
    Scheduled {
        generation: u64,
        kind: Box<RefreshKind>,
    },
    Model,
    /// The update checker changed the statusbar notice.
    UpdateNotice,
    Pr,
    /// Status-line text from an off-loop producer: a completed PR merge action,
    /// a launch-gate warning (`launch_notice`), durable worktree bookkeeping
    /// failure, or the env wizard's `create_env` result, applied to the
    /// event-loop-owned status line.
    PrActionStatus(String),
    /// The wall clock crossed a display boundary, so the `date`/`clock` bar
    /// widgets now render different text.
    ///
    /// Emitted by the ticker only when `now / period` actually changes — once a
    /// minute by default, or once a second if the configured `[bars]` formats
    /// render seconds (see [`thegn_core::config::strftime_needs_seconds`]).
    /// Before this existed, clock liveness was an accident of `StatsSnapshot`'s
    /// `uptime_secs` advancing on every stats sample, which made minute
    /// rollover land up to `[stats] refresh_secs` late and would have frozen
    /// the clock outright had that field ever stopped changing.
    ///
    /// One extra idle wake per minute — an order of magnitude fewer than the
    /// stats wakes already happening — and it only ever sets `bars_dirty`, so
    /// the frame is a two-1-row-rect recompose, never a chrome repaint.
    ClockTick,
    /// A PR-queue refresh pass: re-classify every queued pull request and act.
    /// Runs on `[pr_queue] poll_interval_secs`, and is also kicked immediately
    /// by a remote-ref move (a push) so a just-pushed fix is seen at once
    /// instead of a minute later. Inert while `[pr_queue] enabled = false`.
    PrQueue,
    Issues,
    /// CI run-history cache refresh (AV group), on its own `[ci]
    /// poll_interval_secs` cadence. `force` bypasses the `[ci] ttl_secs`
    /// skip-if-fresh guard — set by user-initiated refreshes (the `g` key,
    /// post-mutation) but not by the ticker/on-switch backstops.
    Ci {
        force: bool,
    },
    /// Per-worktree disk-size scan (off-loop `du`, cached in the DB). Slow, so
    /// it runs on a long cadence and the scan itself coalesces by `fetched_at`.
    Disk,
    /// Per-worktree LOC count (off-loop tokei, cached in the DB). Slower still
    /// than `Disk`, hence its own `[loc] scan_interval_secs` cadence; the scan
    /// coalesces by `fetched_at` the same way.
    ///
    /// `watch: true` marks the round as content-driven — the diff fs-watcher saw
    /// the ACTIVE worktree change, so that one path may bypass the long TTL
    /// (bounded by `[loc] watch_invalidate_secs`). Everything else in the round
    /// is planned normally.
    Loc {
        watch: bool,
    },
    /// A CI-run drill's async detail (jobs/steps + failing-log tail) fetched
    /// off-loop, delivered into the live modal overlay by
    /// [`crate::detail::apply_ci_detail`].
    CiDetail(Box<crate::detail::CiDetailPayload>),
    /// The Issues detail page's full issue (description, comments), fetched
    /// off-loop by `handlers::tracker::toggle_detail` and applied by
    /// `handlers::tracker::apply_detail`.
    IssueDetail(Box<crate::panel::IssueDetailLoad>),
    /// Periodic calendar sync: refresh every enabled `[[calendar.accounts]]`
    /// over the configured horizon. Runs on the shortest account interval
    /// (floored at 60s); no slot is emitted at all when nothing is configured.
    Calendar,
    /// Coarse reminder due-check over the cached events. No network, no DB
    /// write — a pure `calendar::reminders::due` call, which is why it can ride
    /// the ticker instead of needing a timer thread of its own.
    CalendarReminders,
    /// Completion acknowledgment for one off-loop reminder evaluation. The
    /// cursor advances only when `outcome` says the exact `window` was
    /// evaluated; a failure stays retryable on the next ticker slot, and an
    /// acknowledgment for a window no longer in flight is ignored.
    CalendarReminderResult {
        window: crate::hydrate_calendar::ReminderWindow,
        outcome: crate::hydrate_calendar::ReminderOutcome,
    },
    /// One month's calendar events, fetched off-loop when the popup lands on a
    /// month it has not cached, delivered by
    /// [`crate::detail::apply_calendar`]. Boxed so a page of events doesn't
    /// bloat every `RefreshKind`.
    CalendarMonth(Box<crate::detail::CalendarPayload>),
    /// The Info screen's report, built off the loop when it opens (applied iff
    /// that screen is still open).
    Info(Box<crate::detail::info::InfoPayload>),
    /// A read-only placement plan or recorded decision, built off-loop and
    /// applied only while the same worktree detail remains open.
    Placement(Box<crate::detail::placement::PlacementPayload>),
    /// A setting explanation resolved off-loop for the selected repository.
    ConfigExplain(Box<crate::detail::info::ConfigExplainPayload>),
    /// Time to consider a fleet read (the masthead `fleet` burn badge).
    /// Emitted by the ticker at [`FLEET_FIRST_SLOT`] and then every five
    /// minutes, only while `fleet` is placed in a bar AND a provider
    /// `[env.*]` exists — otherwise no slot at all. The loop further thins
    /// it with `hydrate_fleet::should_poll` (30 min while nothing runs).
    FleetPoll,
    /// A priced fleet read (`fleet_read::read`), errors folded into
    /// `view.partial`. Boxed to keep `RefreshKind` small.
    Fleet(Box<crate::fleet_read::FleetSnapshot>),
    /// A fresh agent-dispatch roster sample for the monitor's Pipeline board,
    /// read off-loop (the roster is a DB table; `Db` is not `Send`, so the read
    /// happens on its own thread and the result is sent here).
    ///
    /// Produced only while the board is the live view, plus once whenever the
    /// roster is marked stale by the pane-exit path
    /// (`monitor_pipeline::mark_roster_dirty`) — so a closed board costs
    /// nothing at all, and no timer or thread is added to the loop.
    /// Boxed: the payload is a whole table, and every other `RefreshKind`
    /// variant stays one word.
    Dispatches(Box<crate::monitor_pipeline::RosterSample>),
    /// A background reconciliation found local worktree paths that vanished
    /// outside the host. The loop only prunes the already-identified groups;
    /// probing and cache/session persistence stay off-loop.
    VanishedTabs(Box<crate::merge_lifecycle::VanishedTabs>),
    /// A finished Lead-setup background job (the Lead checks, or the daemon's
    /// live-session count before a restart): the loop reopens the flow's menu.
    LeadSetup(Box<crate::lead::setup::Async>),
    /// An onboarding-wizard probe answer (gh auth / sandbox backends / ssh
    /// host), delivered into the live wizard by
    /// `crate::handlers::onboarding::apply_probe`.
    Onboarding(Box<crate::onboarding::ProbeResult>),
    /// The repo's branch ref (e.g. `refs/heads/main`) moved out from under a
    /// checkout — an external `git update-ref` or a fold-actor CAS land in
    /// another process. Drives an off-loop, guarded fast-forward of the canonical
    /// main checkout's working tree (`crate::git_watch::spawn_main_checkout_heal`)
    /// so a running
    /// instance whose live checkout is on that branch syncs itself instead of
    /// showing the advance as pending "changes".
    MainRefMoved,
    /// Background host-heal tick (`crate::handlers::host_heal`): the handler
    /// no-ops from hydrated model state unless a Failed(retryable) host exists.
    HostHeal,
    /// Poll the remote for new upstream commits (`[git] auto_fetch`) so the
    /// sidebar's `↓behind` markers and the "updates available" notification are
    /// honest without a manual fetch — see `crate::remote_poll`. `sweep` is set
    /// by the periodic ticker (which also rotates through the background
    /// worktrees) and clear for the event-driven triggers (startup, worktree
    /// switch), which poll only the active repo.
    AutoFetch {
        sweep: bool,
    },
    /// Offline recovery re-probe: emitted ONLY while offline (throttled by
    /// `connectivity::should_probe`), so an online machine pays nothing. The
    /// handler spawns one bounded PR fetch whose success flips the holder online.
    ConnRecover,
    /// A splash-scoped animation tick (`crate::loading::ticker::SplashTicker`):
    /// repaint the visible loading splash (spinner frame / elapsed / hints).
    /// The ticker thread exists ONLY while a splash is visible — the 0%-idle
    /// contract — and a straggler tick after the splash cleared leaves damage
    /// empty, so `render_plan` still Skips.
    SplashTick,
    /// A spawn-progress tick (`crate::spawn_progress::SpawnTicker`): merge
    /// the sampler's latest `/proc` payload into the per-pane trackers and
    /// repaint the cards while any pane waits for its first shell prompt
    /// (THE-213). The ticker thread exists ONLY while a pane is waiting —
    /// the same 0%-idle contract — and a straggler tick after the last
    /// tracker retired derives an unchanged hint map, so the frame is a
    /// no-op.
    SpawnProgressTick,
    /// The transient in-app projection of a routed notification — sent from an
    /// off-loop dispatch site ([`crate::notify::record`]) when the routing
    /// decision authorizes an in-app toast (`RouteDecision.toast`). The loop
    /// pushes it onto the [`crate::toast::Toasts`] stack (colored by priority)
    /// and schedules the one-shot expiry wake, so the transient toast and the
    /// persistent inbox entry are two views of the one routed event.
    Toast {
        message: String,
        priority: thegn_core::notification::Priority,
    },
    /// Canonical repository root resolved for `b` on a blocking worker.
    IssueBranchRootResolved {
        issue_id: String,
        number: String,
        title: String,
        hint: Option<String>,
        result: Result<std::path::PathBuf, String>,
    },
    /// Canonical repository root resolved for `s` on a blocking worker.
    IssueStartRootResolved {
        tail: String,
        agent: Option<String>,
        pending: crate::handlers::tracker::PendingIssueStart,
        status: String,
        result: Result<std::path::PathBuf, String>,
    },
}

/// No periodic container work while no surface consumes the listing.
const CONTAINER_NONE_REFRESH_INTERVAL: Duration = Duration::ZERO;
/// The panel's summary row is informational, so one minute is sufficient.
const CONTAINER_SUMMARY_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
/// Detail surfaces show per-container rows and retain the existing 5s cadence.
const CONTAINER_DETAIL_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ContainerDemand {
    #[default]
    None,
    Summary,
    Detail,
}

impl ContainerDemand {
    pub(crate) fn from_signal(signal: u8) -> Self {
        match signal {
            1 => Self::Summary,
            2.. => Self::Detail,
            _ => Self::None,
        }
    }

    pub(crate) fn signal(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Summary => 1,
            Self::Detail => 2,
        }
    }

    /// The demand a set of visible surfaces implies. Detail: the monitor's
    /// Containers tab or the Sandbox section (its expanded per-container
    /// rows/stats). Other monitor tabs only need Summary to retain the
    /// Containers tab's presence. Summary also serves the panel's collapsed
    /// chip when the active worktree is OCI-backed. None: nothing consumes it.
    pub(crate) fn resolve(
        panel_open: bool,
        monitor_open: bool,
        monitor_containers_visible: bool,
        sandbox_section_open: bool,
        active_oci: bool,
    ) -> Self {
        if monitor_containers_visible || sandbox_section_open {
            Self::Detail
        } else if monitor_open || (panel_open && active_oci) {
            Self::Summary
        } else {
            Self::None
        }
    }

    pub(crate) fn interval(self) -> Duration {
        match self {
            Self::None => CONTAINER_NONE_REFRESH_INTERVAL,
            Self::Summary => CONTAINER_SUMMARY_REFRESH_INTERVAL,
            Self::Detail => CONTAINER_DETAIL_REFRESH_INTERVAL,
        }
    }
}

/// How many container ticks between aggregate-footprint (`df`) refreshes while
/// the Containers tab stays open — the most expensive op (`docker system df`
/// walks the layer stores), so it runs at a slow ~60s cadence, not every 5s.
const CONTAINER_DF_EVERY_TICKS: u64 = 12;

/// The container tick's payload: a demand-gated `ps` listing, and — only on a
/// gated slow-cadence tick — the aggregate footprint. `footprint: None` means
/// "no update this tick" (the model keeps its last value), so a closed
/// stats-surface never blanks the header and never pays the `df` cost.
pub(crate) struct ContainerRefresh {
    pub containers: Vec<thegn_core::sandbox::ContainerInfo>,
    pub footprint: Option<thegn_core::sandbox_manage::ContainerFootprint>,
}

/// Byte cap for the loop's latest-value [`ContainerRefresh`] slot. The
/// producer refuses (and logs at debug) a snapshot whose estimate exceeds it,
/// leaving the last value in place.
pub(crate) const CONTAINER_SLOT_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Daemon registry-row refresh cadence (feeds the far-right chip + modal).
const DAEMON_REFRESH_INTERVAL: Duration = Duration::from_secs(10);

/// Ticker slot (500ms each) of the one-shot startup remote poll — 3s in, well
/// clear of the launch→first-frame path so `[git] auto_fetch` can never show up
/// in the startup waterfall.
const STARTUP_FETCH_SLOT: u64 = 6;

/// Ticker slot (500ms each) of the one-shot startup measurement kick — 2s in,
/// clear of launch→first-frame, so a fresh session shows sizes and a LOC count
/// within a couple of seconds.
const STARTUP_MEASURE_SLOT: u64 = 4;

/// Disk's quiet backoff, used to shape bounded rounds as well as the ticker.
pub(crate) const DISK_PUMP_FLOOR_SECS: u64 = 600;

/// LOC round-shape cadence. The ticker does not schedule periodic LOC pumps.
pub(crate) const LOC_PUMP_FLOOR_SECS: u64 = 60;

/// Ticker slot of the one-shot first fleet poll — 15s in. A provider API round
/// trip per env (20 s budget each) rides it: the read is a provider API round trip per env (20 s budget each), and
/// nothing about a VM bill is urgent in the first seconds of a session.
const FLEET_FIRST_SLOT: u64 = 30;

/// Background ticker: emits a `Model` refresh every [`model_refresh_interval`]
/// and a `Pr` refresh every `[watch] pr_interval_secs`, pulsing the waker so an idle loop
/// wakes to service it. This is the staleness backstop; fs-watch + on-switch
/// refresh handle the common, latency-sensitive cases.
///
/// Also refreshes the container list on a 5s cadence (published to the
/// latest-value `container_slot`),
/// keeping the sandbox panel live without blocking the hydration path.
///
/// One stats sample plus the wall-clock instant it was taken.
///
/// The timestamp rides *here* and deliberately **not** on `StatsSnapshot`: the
/// loop compares `model.stats != snap` to decide whether the bars need
/// repainting, and a monotonically-increasing field would make that comparison
/// always unequal — turning a fully idle machine into a 0.5–2 Hz repaint source
/// and breaking the ~0%-idle invariant. Keeping it in the envelope preserves the
/// snapshot's value semantics.
#[derive(Debug, Clone)]
pub(crate) struct StatsTick {
    pub snap: thegn_metrics::StatsSnapshot,
    /// Unix milliseconds.
    pub at_ms: u64,
}

impl StatsTick {
    /// Stamp a sample with the current wall clock.
    fn now(snap: thegn_metrics::StatsSnapshot) -> Self {
        let at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        StatsTick { snap, at_ms }
    }
}

/// Shared `(pid, pane_id)` map for process attribution.
///
/// The inner `Arc` is swapped wholesale rather than mutated, so the sampler
/// thread's read is one pointer clone under a lock held for nanoseconds.
pub(crate) type PanePids = std::sync::Arc<std::sync::Mutex<std::sync::Arc<[(u32, u32)]>>>;

#[path = "hydrate_refresh_ticker.rs"]
mod refresh_ticker;
pub(crate) use refresh_ticker::{RefreshTicker, spawn_refresh_ticker};

/// Drop session groups whose local worktree dir has vanished (deleted/moved
/// outside thegn — including a merge-queue `on_landed = remove/detach` land)
/// **and which git no longer lists**, forgetting their registry rows so nothing
/// re-adopts them. Only git may condemn a worktree (THE-73): a missing dir alone
/// is not proof of deletion, so a group git still lists survives wherever on disk
/// it lives. Remote worktrees (a `location` in the registry) are exempt — their
/// path isn't local. Active focus is re-pinned by name and the session
/// re-persisted. Returns how many were pruned. Cheap in the steady state (one
/// checkout-presence stat per group; the git probe is reap-branch-only and
/// memoised per repo root); call on a real event, never idle.
pub(crate) fn prune_stale_worktree_groups(
    session: &mut crate::session::Session,
    db: &thegn_core::db::Db,
    session_name: &str,
    cfg: &thegn_core::config::Config,
) -> usize {
    let mut ambient_cache = std::collections::HashMap::new();
    let mut git_cache = std::collections::HashMap::new();
    // One read, two views: the remote exemption set and the `path → repo_root`
    // map the git probe needs (`WorktreeGroup` carries no repo root of its own).
    let rows = match db.worktrees() {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(
                target: "thegn::hydrate",
                %error,
                "worktree registry read failed; skipping stale-session pruning"
            );
            return 0;
        }
    };
    let remote: std::collections::HashSet<String> = rows
        .iter()
        .filter(|w| {
            row_is_remote_effective(
                db,
                cfg,
                &w.location,
                w.env_name.as_deref(),
                &w.repo_root,
                &mut ambient_cache,
            )
        })
        .map(|w| w.worktree.clone())
        .collect();
    let repo_root_by_path: std::collections::HashMap<&str, &str> = rows
        .iter()
        .filter(|w| !w.repo_root.is_empty())
        .map(|w| (w.worktree.as_str(), w.repo_root.as_str()))
        .collect();
    // Every group in a session belongs to that session's workspace, so the
    // session id IS their repo root — and unlike a registry row's recorded
    // `repo_path` (bookkeeping written by whoever registered the worktree, see
    // THE-73) it is a path THIS process resolved. Preferred over the registry
    // map, so a group whose row was already deleted still has a root to ask git
    // about; without it `row_is_git_listed` gets an empty root, fails safe, and
    // the group is kept forever instead of pruned. Only an absolute id is used
    // — a legacy non-path session name ("default") would resolve git against
    // the process cwd and answer about the wrong repo.
    let session_root = Path::new(&session.id)
        .is_absolute()
        .then(|| session.id.clone());
    let active_name = session.active_group().map(|g| g.name.clone());
    let before = session.worktrees.len();
    let dead: Vec<crate::session::WorktreeGroup> = {
        let (live, dead) = session.worktrees.drain(..).partition(
            |g: &crate::session::WorktreeGroup| {
                // `||` short-circuits, so the git probe (and the
                // `main_worktree` fallback that feeds it) is reached ONLY by a
                // group the three cheap tests have already condemned. This
                // runs before the first frame — do not restructure into an
                // eager form (a `Vec` of bools, an `any` over all tests).
                g.path.is_empty()
                    || remote.contains(&g.path)
                    || group_checkout_present(g, session_root.as_deref())
                    || {
                        let root = session_root
                            .clone()
                            .or_else(|| {
                                repo_root_by_path
                                    .get(g.path.as_str())
                                    .map(|r| (*r).to_string())
                            })
                            .or_else(|| {
                                thegn_core::repo::main_worktree(Path::new(&g.path))
                                    .map(|p| p.to_string_lossy().into_owned())
                            })
                            .unwrap_or_default();
                        let listed = row_is_git_listed(&root, &g.path, &mut git_cache);
                        if listed {
                            tracing::debug!(
                                target: "thegn::hydrate",
                                worktree = %g.path,
                                group = %g.name,
                                repo_root = %root,
                                "session group kept: dir missing but git still lists this worktree"
                            );
                        }
                        listed
                    }
            },
        );
        session.worktrees = live;
        dead
    };
    if session.worktrees.len() != before {
        for g in &dead {
            // Session resurrection is independent of the worktree registry:
            // keep the row so sidebar hydration can present a gone checkout
            // for an explicit Forget action.
            thegn_core::activity::forget(&g.path);
        }
        session.active = active_name
            .and_then(|n| session.worktrees.iter().position(|g| g.name == n))
            .unwrap_or(0);
        let _ = session.persist(db, session_name, now_secs()); // best-effort: cache write: the DB is a cache; the session rows are resurrection state
        tracing::info!(
            target: "thegn::startup",
            pruned = dead.len(),
            "stale worktrees pruned (dirs gone from disk and git no longer lists them)"
        );
    }
    dead.len()
}

/// Resurrect the persisted tab list, seeding a single Home tab for the current
/// worktree if the session is empty (and persisting it so the next launch
/// restores it). The native host owns this — it's the resurrect path that
/// replaced zellij's session serialization.
///
/// The `bool` is true when the session was freshly SEEDED (first launch / new
/// workspace) rather than resurrected — the launch splash shows only then.
#[cfg(test)]
pub(crate) fn load_or_seed_session(
    cwd: &std::path::Path,
    cfg: &thegn_core::config::Config,
) -> (crate::session::Session, bool) {
    let (session, seeded, _) = load_or_seed_session_with_db(cwd, cfg);
    (session, seeded)
}

/// Startup variant that keeps the DB opened for session restoration, allowing
/// the first-frame model to reuse the same migrated connection.
///
/// A remote client has no local session: it starts empty and opens nothing.
pub(crate) fn load_or_seed_session_with_db(
    cwd: &std::path::Path,
    cfg: &thegn_core::config::Config,
) -> (crate::session::Session, bool, Option<thegn_core::db::Db>) {
    if crate::remote_mode::active() {
        return (crate::session::Session::default(), false, None);
    }
    let _span = tracing::info_span!("load_or_seed_session").entered();
    use crate::session::{GroupKind, Session, WorktreeGroup};

    let sess = thegn_core::db::session();
    let base = cwd
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "workspace".into());

    let mut env_session = std::env::var("THEGN_SESSION").ok(); // best-effort: optional input: the variable may legitimately be unset
    if let Some(ref s) = env_session
        && s == "thegn"
    {
        // Ignore the old legacy default
        env_session = None;
    }

    let cwd_str = cwd.to_string_lossy().into_owned();
    // One DB handle for both the workspace lookup and the resurrect below —
    // every `open` re-runs pragmas + migration checks, so don't repeat it.
    // An explicit state root selects the DB in test/bench scenarios. The path
    // comes from the effective state root, so an instance-owned
    // `THEGN_STATE_DIR` outranks a shell-exported `XDG_STATE_HOME` (THE-4034).
    let db = if std::env::var_os("XDG_STATE_HOME").is_some()
        || std::env::var_os(thegn_core::util::THEGN_STATE_DIR_ENV).is_some()
    {
        let path = thegn_core::util::xdg_state_home().join("thegn/thegn.db");
        thegn_core::db::Db::open_at(&path)
    } else {
        thegn_core::db::Db::open()
    };

    // tg is directory-agnostic: the launch directory never selects (or
    // creates) a workspace. Resolution order:
    //   1. An inherited THEGN_SESSION (so child shells stay in the session).
    //   2. The explicit "active workspace" pointer — the workspace the user was
    //      actually in at the last switch — provided its dir still exists.
    //   3. The most-recently-active workspace by `workspaces()` (last_active
    //      DESC) as a fallback for pre-pointer state.
    //   4. A genuine first run (no env, no DB history) falls back to the cwd.
    // The pointer is separate from `last_active` on purpose: that column also
    // orders the sidebar tree, which must not reshuffle on every switch.
    let session_name = env_session
        .clone()
        .or_else(|| {
            db.as_ref().ok().and_then(|db| {
                db.active_workspace()
                    .ok()
                    .flatten()
                    .filter(|p| std::path::Path::new(p).is_dir())
            })
        })
        .or_else(|| {
            db.as_ref().ok().and_then(|db| {
                db.workspaces()
                    .ok()
                    .and_then(|ws| ws.into_iter().next())
                    .map(|w| w.repo_path)
            })
        })
        .unwrap_or(cwd_str);

    let Ok(db) = db else {
        // No DB — synthesize an ephemeral single-worktree session. Best-effort
        // slug (no DB to consult): the slugified basename matches what
        // `slug_for_repo` would assign absent a collision.
        let slug = {
            let s = thegn_core::util::slugify(&base);
            if s.is_empty() { "repo".to_string() } else { s }
        };
        return (
            Session {
                id: sess.to_string(),
                worktrees: vec![WorktreeGroup::new(
                    thegn_core::repo::home_tab(&slug),
                    GroupKind::Home,
                    cwd.to_string_lossy().into_owned(),
                )],
                active: 0,
            },
            true,
            None,
        );
    };

    // A resurrect ERROR (not an empty Ok) must not become an empty session: the
    // startup/quit persist does clear-then-insert, so an empty session from a
    // transient read failure (SQLITE_BUSY under a concurrent instance) would
    // DELETE the user's real persisted layout. Retry with a short backoff (the
    // busy-timeout usually clears it); only fall to default after logging loudly.
    let mut session = {
        let mut attempt = Session::resurrect_with_cfg(&db, &session_name, cfg);
        for _ in 0..3 {
            if attempt.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(60));
            attempt = Session::resurrect_with_cfg(&db, &session_name, cfg);
        }
        attempt.unwrap_or_else(|e| {
            tracing::error!(target: "thegn::session", session = %session_name, "resurrect failed after retries ({e}); starting empty — the layout persist may be stale");
            Session::default()
        })
    };

    // git is the source of truth for worktrees on disk: drop resurrected
    // groups whose local dir vanished (deleted/moved outside thegn). Remote
    // worktrees (non-local placement) are exempt — their tree isn't on the host.
    let _ = prune_stale_worktree_groups(&mut session, &db, &session_name, cfg);

    let mut seeded = false;
    if session.worktrees.is_empty() {
        // Key the home group by the canonical DB slug (`{slug}/home`), never
        // the raw basename — the sidebar dedupes workspaces by this prefix.
        let slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(&session_name));
        // Directory-agnostic: anchor the home group at the session's own path
        // (the resolved workspace), not the launch cwd.
        let home_path = if Path::new(&session_name).is_dir() {
            session_name.clone()
        } else {
            cwd.to_string_lossy().into_owned()
        };
        session.worktrees.push(WorktreeGroup::new(
            thegn_core::repo::home_tab(&slug),
            GroupKind::Home,
            home_path,
        ));
        session.active = 0;
        seeded = true;
        let _ = session.persist(&db, &session_name, now_secs()); // best-effort: cache write: the DB is a cache; the session rows are resurrection state
    }
    session.id = session_name; // Need to add id to session
    // Register the resolved workspace so it survives switches: without a
    // `workspaces` row it exists only as a live fallback in `workspace_list`
    // (empty repo_path) and vanishes from the sidebar the moment another
    // workspace becomes active. Unconditional — it also self-heals installs
    // whose bootstrap workspace predates this registration. Safe upsert:
    // `put_workspace` assigns `position` (sidebar order) only on first insert.
    // A workspace the user explicitly removed is tombstoned (see
    // `WorkspaceStore::tombstone_workspace`): its home checkout stays on disk
    // (git is truth), so this cold start can still resolve to its directory via
    // the cwd fallback. Honour the removal — run it only as a transient live
    // fallback, never re-registering it in `workspaces` or re-pinning it active
    // — so "remove workspace" sticks instead of resurrecting on the next launch.
    // An unreadable removal record is treated like a removal.
    let registration = startup_registration(
        db.workspace_tombstoned(&session.id),
        Path::new(&session.id).is_dir(),
    );
    if let StartupRegistration::Unknown(reason) = &registration {
        tracing::warn!(target: "thegn::session", workspace = %session.id,
            "could not read the workspace removal record ({reason}); running it as a transient workspace without re-registering it");
    }
    if registration == StartupRegistration::Register {
        let (name, kind) = crate::workspace_identity::workspace_identity(&session.id, None);
        let repo_path = session.id.clone();
        // These are cache writes; the session returned to startup does not
        // depend on them. Keep them behind the FIFO writer so a held DB write
        // lock cannot delay the first frame.
        crate::db_task::persist_critical(move |db| {
            if let Err(error) = db.put_workspace(&repo_path, &name, kind) {
                tracing::debug!(%error, "failed to register startup workspace cache row");
            }
            if let Err(error) = db.touch_repo(&repo_path, &name) {
                tracing::debug!(%error, "failed to touch startup repository cache row");
            }
            if let Err(error) = db.set_active_workspace(&repo_path) {
                tracing::debug!(%error, "failed to persist startup active workspace cache row");
            }
        });
    }
    (session, seeded, Some(db))
}

/// What the startup path may do with the resolved workspace directory.
#[derive(Debug, PartialEq, Eq)]
enum StartupRegistration {
    /// Not removed and a real directory: register it and pin it active.
    Register,
    /// The user removed it: run it as a transient live fallback only.
    Removed,
    /// Not a directory: nothing to register.
    NotADir,
    /// The removal record could not be read: treat it like `Removed` (fail closed).
    Unknown(String),
}

fn startup_registration(tombstoned: anyhow::Result<bool>, is_dir: bool) -> StartupRegistration {
    match (tombstoned, is_dir) {
        (_, false) => StartupRegistration::NotADir,
        (Ok(true), true) => StartupRegistration::Removed,
        (Ok(false), true) => StartupRegistration::Register,
        (Err(error), true) => StartupRegistration::Unknown(format!("{error:#}")),
    }
}

/// The identity the loop's switch detection and the switch cache key on.
/// Worktree groups key on their dir; a terminal group has no dir and every
/// terminal used to fall back to the process cwd — so terminal→terminal was
/// never detected as a switch (the tab bar kept the previous terminal's
/// `[ssh]`/backend chips) and two terminals shared one cached slice. Terminals
/// key on a synthetic, never-on-disk path instead. Use [`active_tab_path`]
/// when a real directory is needed (git reads, prefetch).
pub(crate) fn active_slice_key(session: &crate::session::Session) -> std::path::PathBuf {
    match session.active_group() {
        Some(g) if g.kind == crate::session::GroupKind::Terminal => {
            std::path::PathBuf::from(format!("\u{0}terminal:{}", g.name))
        }
        _ => active_tab_path(session),
    }
}

/// True when the active group is a terminal (no worktree dir of its own).
pub(crate) fn active_is_terminal(session: &crate::session::Session) -> bool {
    session
        .active_group()
        .is_some_and(|g| g.kind == crate::session::GroupKind::Terminal)
}

/// The active group's own worktree path: `None` for a terminal, a group with
/// no dir, or an empty session. Unlike [`active_tab_path`] it never falls back
/// to the process cwd, which may be an unrelated worktree.
pub(crate) fn selected_worktree_path(session: &crate::session::Session) -> Option<&str> {
    session
        .active_group()
        .filter(|g| g.kind != crate::session::GroupKind::Terminal && !g.path.is_empty())
        .map(|g| g.path.as_str())
}

pub(crate) fn active_tab_path(session: &crate::session::Session) -> std::path::PathBuf {
    session
        .active_group()
        .and_then(|g| (!g.path.is_empty()).then(|| std::path::PathBuf::from(&g.path)))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| ".".into())
}

/// The worktree dirs immediately above and below the active one in the
/// sidebar's DISPLAY order (`order`: group indices as the sidebar shows them,
/// see `run::sidebar_worktree_order`) — the prefetch targets so moving to a
/// neighbor is already warm. Alt+↑/↓ steps in display order, so session-index
/// neighbors would warm the WRONG worktrees whenever pins/sort/filter reorder
/// the tree. Wraps at the ends (the cycle wraps too); falls back to session
/// ±1 when the active group isn't in `order` (e.g. filtered away). Skips the
/// active worktree and empties; the existence check lives off-loop in
/// `spawn_panel_prefetch` (no fs stat on the loop).
pub(crate) fn neighbor_worktree_paths(
    session: &crate::session::Session,
    order: &[usize],
) -> Vec<std::path::PathBuf> {
    let active = session.active;
    let neighbors: Vec<usize> = match order.iter().position(|&g| g == active) {
        Some(p) if order.len() > 1 => {
            let n = order.len();
            vec![order[(p + n - 1) % n], order[(p + 1) % n]]
        }
        Some(_) => Vec::new(),
        None => vec![active.wrapping_sub(1), active + 1],
    };
    neighbors
        .into_iter()
        .filter(|&i| i != active)
        .filter_map(|i| session.worktrees.get(i))
        .filter(|g| !g.path.is_empty())
        .map(|g| std::path::PathBuf::from(&g.path))
        .collect()
}

/// Every worktree dir in the ACTIVE worktree's workspace, in proximity order
/// from the active one (next, prev, next+1, prev-1, … in the sidebar's
/// display order, wrapping) — the widened prefetch target set, so ANY
/// in-workspace switch lands on a warm cache, not just the two immediate
/// neighbors. Skips the active worktree itself and empty paths; existence
/// checks stay off-loop in `spawn_panel_prefetch`.
pub(crate) fn workspace_worktree_paths(
    session: &crate::session::Session,
    order: &[usize],
) -> Vec<std::path::PathBuf> {
    let active_slug = session
        .worktrees
        .get(session.active)
        .and_then(|g| crate::sidebar::split_tab(&g.name).map(|(s, _)| s));
    if active_slug.is_none() {
        return neighbor_worktree_paths(session, order);
    }
    let ring: Vec<usize> = order
        .iter()
        .copied()
        .filter(|&g| {
            session
                .worktrees
                .get(g)
                .and_then(|w| crate::sidebar::split_tab(&w.name).map(|(s, _)| s))
                == active_slug
        })
        .collect();
    let Some(p) = ring.iter().position(|&g| g == session.active) else {
        return neighbor_worktree_paths(session, order);
    };
    let n = ring.len();
    let mut out = Vec::new();
    // Proximity interleave: +1, -1, +2, -2, … (display-order distance).
    for k in 1..n {
        for idx in [(p + k) % n, (p + n - k) % n] {
            if idx == p {
                continue;
            }
            let Some(g) = session.worktrees.get(ring[idx]) else {
                continue;
            };
            if g.path.is_empty() {
                continue;
            }
            let path = std::path::PathBuf::from(&g.path);
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

/// The tabbar strip for the active worktree: (worktree label, tab chip titles,
/// active chip index).
pub(crate) fn tab_strip(session: &crate::session::Session) -> (String, Vec<String>, usize) {
    match session.active_group() {
        Some(g) => (
            g.name.clone(),
            g.tabs.iter().map(|t| t.title.clone()).collect(),
            g.active_tab,
        ),
        None => (String::new(), Vec::new(), 0),
    }
}

/// The ordered `(slug, display, kind)` workspace list backing the tree: every
/// workspace known to the DB (stable slug; `kind` = "repo" | "dir"), plus any
/// live tab's repo prefix not yet in the DB. The structured tree is then built
/// by [`crate::sidebar::build_rows`].
pub(crate) fn workspace_list(
    session: &crate::session::Session,
    db: Option<&thegn_core::db::Db>,
) -> Vec<(String, String, String, String)> {
    let mut db_backed: Vec<(String, String, String, String)> = Vec::new();
    if let Some(db) = db {
        let rows = match db.workspaces() {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(
                    target: "thegn::hydrate",
                    error = %e,
                    "workspaces read failed during sidebar hydration — every \
                     workspace degrades to a live fallback until the next \
                     successful pass"
                );
                Vec::new()
            }
        };
        for w in rows {
            let display = if w.name.trim().is_empty() {
                std::path::Path::new(&w.repo_path)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| w.repo_path.clone())
            } else {
                w.name.clone()
            };
            let base = thegn_core::util::slugify(&display);
            let slug = match db.slug_for_repo_nowait(&w.repo_path, &base) {
                Ok(slug) => slug,
                Err(error) => {
                    tracing::debug!(
                        target: "thegn::hydrate",
                        repo_path = %w.repo_path,
                        %error,
                        "repository slug unavailable during sidebar hydration; omitting unresolved row"
                    );
                    continue;
                }
            };
            if !db_backed.iter().any(|(s, _, _, _)| *s == slug) {
                db_backed.push((slug, display, w.kind.clone(), w.repo_path.clone()));
            }
        }
    }
    let mut live: Vec<(String, String, String, String)> = Vec::new();
    let known_home_slug = session
        .worktrees
        .iter()
        .find(|group| group.kind == crate::session::GroupKind::Home)
        .and_then(|group| crate::sidebar::split_tab(&group.name))
        .map(|(prefix, _)| prefix);
    let resolved_own_slug = session
        .repo_root()
        .and_then(|root| db.and_then(|db| thegn_core::repo::repo_slug_with_checked(db, root).ok()));
    // A session tab prefix is enough to keep the live row visible while the DB
    // is unavailable, but it is not enough to authorize workspace operations.
    // Only attach the repo root when its canonical slug was resolved from the
    // identity store.
    let own_slug = resolved_own_slug.as_deref().or(known_home_slug.as_deref());
    for g in &session.worktrees {
        if let Some((repo, _)) = crate::sidebar::split_tab(&g.name)
            && own_slug.is_some_and(|slug| repo == slug)
            && !live.iter().any(|(s, _, _, _)| *s == repo)
        {
            // Live worktrees always belong to a git repo workspace. The empty
            // repo_path marks this as a display-only live fallback. A row gets
            // an actionable path only when the exact repository slug was
            // resolved from the identity store above.
            let path = resolved_own_slug
                .as_ref()
                .filter(|slug| repo == **slug)
                .and_then(|_| session.repo_root())
                .map(|root| root.to_string_lossy().into_owned())
                .unwrap_or_default();
            live.push((repo.clone(), repo, "repo".to_string(), path));
        }
    }
    merge_workspace_lists(db_backed, live)
}

/// Merge DB-backed workspace entries (authoritative; order preserved) with
/// live-session fallback entries, keyed by canonical slug. Entries with an
/// empty `repo_path` in `db_backed` are live fallbacks from a previous merge —
/// they are dropped and re-derived from `live`, so a stale fallback (e.g. left
/// behind by a workspace switch) can never accumulate or duplicate.
pub(crate) fn merge_workspace_lists(
    db_backed: Vec<(String, String, String, String)>,
    live: Vec<(String, String, String, String)>,
) -> Vec<(String, String, String, String)> {
    let mut out = db_backed;
    out.retain(|(_, _, _, path)| !path.is_empty());
    for entry in live {
        if !out.iter().any(|(slug, _, _, _)| *slug == entry.0) {
            out.push(entry);
        }
    }
    out
}

/// Recover a live-fallback workspace's lost repo root from the worktree
/// registry: a matching live tab/path corroborates the slug before its repo
/// root is copied. This prevents a stale row from a different checkout from
/// poisoning recovery merely by retaining a colliding slug. Pure, no I/O —
/// hydration and the loop-side switch rebuild both run it. Idempotent; never
/// touches entries that already carry a path.
pub(crate) fn heal_workspace_paths(
    workspaces: &mut [(String, String, String, String)],
    db_worktrees: &[crate::sidebar::DbWorktree],
    session: &crate::session::Session,
) -> usize {
    let mut healed = 0usize;
    for ws in workspaces.iter_mut() {
        if !ws.3.is_empty() {
            continue;
        }
        let mut roots = db_worktrees.iter().filter_map(|r| {
            (r.slug == ws.0
                && !r.repo_path.is_empty()
                // The slug is the namespace, but the live tab/path pair
                // is the corroborating identity. A stale row from a
                // different checkout must not donate its repo root just
                // because it retained a colliding slug.
                && session
                    .worktrees
                    .iter()
                    .any(|g| g.name == r.tab_name && g.path == r.path && !g.path.is_empty()))
            .then_some(r.repo_path.as_str())
        });
        let Some(root) = roots.next() else {
            continue;
        };
        // Conflicting rows with the same live identity are ambiguous. Refuse
        // to heal rather than let DB row order choose a workspace.
        if roots.any(|candidate| candidate != root) {
            continue;
        }
        {
            ws.3 = root.to_string();
            healed += 1;
            tracing::debug!(
                target: "thegn::hydrate",
                slug = %ws.0,
                repo_path = %ws.3,
                "healed live-fallback workspace path from the worktree registry"
            );
        }
    }
    healed
}

/// Whether a registry row is a REMOTE worktree — one whose tree legitimately
/// lives off the host, so a missing local dir is NOT proof it was deleted. True
/// when the row carries a `location` (a provisioned provider), OR its env's
/// configured placement is non-local (provider/ssh/k8s). Keys off the STABLE
/// config placement, not the transient `location` string: an ssh/k8s worktree
/// never persists a `location`, and a provider worktree whose bring-up failed
/// before writing one has an empty `location` too — both would otherwise be
/// silently reaped by the local-dir reconcile the instant their host dir is
/// absent (torn down on a failed remote bring-up).
pub(crate) fn row_is_remote(
    location: &str,
    env_name: Option<&str>,
    cfg: &thegn_core::config::Config,
) -> bool {
    if !location.is_empty() {
        return true;
    }
    env_name
        .and_then(|e| cfg.env.get(e))
        .is_some_and(|e| !matches!(e.placement, thegn_core::config::PlacementMode::Local))
}

/// [`row_is_remote`], but a row with no persisted `env_name` is treated as
/// inheriting the repo's ambient env (the same precedence
/// `crate::wizard::ambient_env_name` / `effective_env` walk at launch). A
/// clean-inherit worktree persists a NULL `env_name` (the wizard only pins a
/// choice that DIFFERS from the ambient default), so when the ambient default
/// is itself a remote (ssh/k8s/provider) env the raw column is empty and the
/// bare [`row_is_remote`] would wrongly classify it local — and the local-dir
/// reconcile would silently reap the worktree the instant its (off-host) tree
/// isn't on disk. Resolving the ambient env here closes that gap and heals
/// already-registered NULL rows without a migration.
pub(crate) fn row_is_remote_effective(
    db: &thegn_core::db::Db,
    cfg: &thegn_core::config::Config,
    location: &str,
    env_name: Option<&str>,
    repo_root: &str,
    ambient_cache: &mut std::collections::HashMap<String, String>,
) -> bool {
    if !location.is_empty() {
        return true;
    }
    let effective = match env_name.map(str::trim).filter(|e| !e.is_empty()) {
        Some(e) => e.to_string(),
        None => ambient_cache
            .entry(repo_root.to_string())
            .or_insert_with(|| {
                crate::wizard::ambient_env_name(Some(db), cfg, std::path::Path::new(repo_root))
            })
            .clone(),
    };
    row_is_remote(location, Some(&effective), cfg)
}

/// Resolve whether a worktree's effective placement runs away from this host.
/// This is a blocking state/config lookup and must be called off the event loop.
pub(crate) fn worktree_is_off_host(root: &std::path::Path) -> Result<bool, String> {
    let db = thegn_core::db::Db::open().map_err(|error| error.to_string())?;
    let location =
        thegn_core::remote::GitLoc::for_worktree_op_in(&db, root, "language server start")?;
    if location.is_remote() {
        return Ok(true);
    }
    let root_text = root.to_string_lossy();
    let repo_root = thegn_core::db::retry_transient(|| db.repo_root_for(&root_text))
        .map_err(|error| error.to_string())?
        .filter(|repo| !repo.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| thegn_core::repo::main_worktree(root))
        .unwrap_or_else(|| root.to_path_buf());
    let repo_text = repo_root.to_string_lossy();
    let selected =
        thegn_core::db::retry_transient(|| db.effective_env_selection(&root_text, &repo_text))
            .map_err(|error| error.to_string())?;
    let cfg = thegn_core::config::Config::load_layered(&thegn_core::config::ProcessEnv, &[], None);
    let environment = cfg.resolve_env(&repo_root, &location, root, &selected);
    if environment.unresolved_selection {
        return Err("selected execution environment could not be resolved".into());
    }
    Ok(environment.is_remote())
}

/// Whether git still lists `worktree` as a worktree of `repo_root` — the ONLY
/// evidence that licenses reaping a local registry row. git is the source of
/// truth for worktrees; "the directory is not readable right now" is not "git no
/// longer lists this worktree", and only the second claim may destroy a row.
///
/// Consulted **only on the reap branch**, after the cheap checkout-presence stat and
/// [`row_is_remote_effective`] have already said "this looks dead". In the steady
/// state (no missing dirs) it spawns nothing, so neither the hydration pass nor
/// the pre-first-frame prune pays for it. Do NOT hoist this onto the happy path:
/// [`prune_stale_worktree_groups`] runs before the first frame, where a blocking
/// subprocess is forbidden — the reap-branch-only property is load-bearing.
///
/// `cache` memoises one `git worktree list --porcelain -z` per repo root for the
/// pass, so N missing rows in one repo cost one subprocess, not N.
///
/// Deliberately keys on git membership alone: there is no `worktrees_dir` and no
/// path-prefix test here. A worktree registered far outside the configured
/// worktrees dir is every bit as real as one inside it (THE-73).
///
/// Fail-safe: an unreadable or absent `repo_root` (`git_out` → `None`) returns
/// `true`. We could not prove deletion, so we must not destroy the row — the
/// same posture [`row_is_remote`] takes for an unknown placement.
///
/// Known consequence, deliberate: a worktree whose dir was `rm -rf`'d (rather
/// than removed via `thegn wt rm` / `git worktree remove`) is still LISTED by
/// git, tagged `prunable`, and [`thegn_core::util::parse_worktree_branches`]
/// reads only the `worktree`/`branch` lines — so such a row is kept until
/// someone runs `git worktree prune`. That is the intended trade: the same
/// "dir isn't there" signal also fires for a transiently unreadable tree (an
/// unmounted sshfs/autofs path, a profile home that briefly vanished), and
/// keeping a ghost row visible is recoverable where deleting a live one is not.
/// Reap-on-`prunable` would restore the old behaviour for the first case at the
/// cost of the second; don't flip it without deciding that trade again.
pub(crate) fn row_is_git_listed(
    repo_root: &str,
    worktree: &str,
    cache: &mut std::collections::HashMap<String, Option<Vec<String>>>,
) -> bool {
    git_listing_probe(repo_root, worktree, cache).unwrap_or(true)
}

pub(crate) fn git_listing_probe(
    repo_root: &str,
    worktree: &str,
    cache: &mut std::collections::HashMap<String, Option<Vec<String>>>,
) -> Option<bool> {
    // Nothing to ask git about / nothing to match — cannot prove deletion.
    if repo_root.is_empty() || worktree.is_empty() {
        return None;
    }
    let listed = cache.entry(repo_root.to_string()).or_insert_with(|| {
        // `None` is cached too, so a broken repo root is probed at most once
        // per pass rather than once per missing row.
        thegn_core::util::worktree_branches(Path::new(repo_root))
            .map(|worktrees| worktrees.into_iter().map(|(path, _branch)| path).collect())
    });
    listed
        .as_mut()
        .map(|paths| paths.iter().any(|p| Path::new(p) == Path::new(worktree)))
}

/// One stat in the steady state. A linked worktree is alive only while its
/// `.git` entry exists; a `.git`-less directory is the remnant of an
/// interrupted removal. The workspace root (and an unknown root) keeps the
/// plain directory test: a "dir" workspace has no `.git`.
pub(crate) fn checkout_present(worktree: &str, repo_root: &str) -> bool {
    if repo_root.is_empty() || Path::new(worktree) == Path::new(repo_root) {
        Path::new(worktree).is_dir()
    } else {
        std::fs::symlink_metadata(Path::new(worktree).join(".git")).is_ok()
    }
}

fn group_checkout_present(
    group: &crate::session::WorktreeGroup,
    session_root: Option<&str>,
) -> bool {
    match group.kind {
        crate::session::GroupKind::Branch => {
            if session_root.is_some_and(|r| Path::new(r) == Path::new(&group.path)) {
                Path::new(&group.path).is_dir()
            } else {
                std::fs::symlink_metadata(Path::new(&group.path).join(".git")).is_ok()
            }
        }
        crate::session::GroupKind::Home | crate::session::GroupKind::Terminal => {
            Path::new(&group.path).is_dir()
        }
    }
}

/// Worktrees registered in the DB, ready for the sidebar's cross-workspace
/// rows: one entry per registry row whose checkout still exists (or is remote).
///
/// Only the tests want the rows without the branch snapshot; production takes
/// both from [`db_worktree_list_with_snapshot`] so one git observation serves
/// the display and the decision paths alike.
#[cfg(test)]
pub(crate) fn db_worktree_list(
    db: &thegn_core::db::Db,
    cfg: &thegn_core::config::Config,
) -> Vec<crate::sidebar::DbWorktree> {
    db_worktree_list_with_snapshot(db, cfg).0
}

pub(crate) fn db_worktree_list_with_snapshot(
    db: &thegn_core::db::Db,
    cfg: &thegn_core::config::Config,
) -> (
    Vec<crate::sidebar::DbWorktree>,
    std::collections::HashMap<String, crate::worktree_snapshot::BranchObservation>,
) {
    db_worktree_list_with_snapshot_scoped(db, cfg, None, &std::collections::HashSet::new(), true)
}

fn db_worktree_list_with_snapshot_scoped(
    db: &thegn_core::db::Db,
    cfg: &thegn_core::config::Config,
    active_worktree: Option<&str>,
    live_agents: &std::collections::HashSet<String>,
    refresh_all_stale_rows: bool,
) -> (
    Vec<crate::sidebar::DbWorktree>,
    std::collections::HashMap<String, crate::worktree_snapshot::BranchObservation>,
) {
    let mut out = Vec::new();
    let mut ambient_cache = std::collections::HashMap::new();
    let mut git_cache = std::collections::HashMap::new();
    // `[project.<slug>] worktree_roots`, tilde-expanded once per repo root.
    let mut roots_cache: std::collections::HashMap<String, Vec<std::path::PathBuf>> =
        std::collections::HashMap::new();
    let rows_result = db.worktrees();
    let rows_ok = rows_result.is_ok();
    let rows = match rows_result {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(
                target: "thegn::hydrate",
                error = %e,
                "worktree registry read failed — sidebar recovery and \
                 registered rows unavailable this pass"
            );
            Vec::new()
        }
    };
    let mut registration_paths: std::collections::HashMap<&str, Vec<&str>> =
        std::collections::HashMap::new();
    for row in &rows {
        registration_paths
            .entry(&row.repo_root)
            .or_default()
            .push(&row.worktree);
    }
    let registration_stamps: std::collections::HashMap<String, u64> = registration_paths
        .into_iter()
        .map(|(repo, mut paths)| {
            paths.sort_unstable();
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            use std::hash::{Hash, Hasher};
            paths.hash(&mut hasher);
            (repo.to_string(), hasher.finish())
        })
        .collect();
    if rows_ok {
        let registered: std::collections::HashSet<(String, String)> = rows
            .iter()
            .map(|row| (row.repo_root.clone(), row.worktree.clone()))
            .collect();
        stale_row_git_listing_cache()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|key, _| registered.contains(key));
    }
    // Sidebar display may use cached observations, but only scoped glyph scans
    // below are allowed to perform fresh branch reads during model hydration.
    let cached_branches: std::collections::HashMap<String, String> = {
        let cache = lock_recover(glyph_cache());
        rows.iter()
            .filter_map(|row| {
                cache
                    .get(&row.worktree)
                    .and_then(|(glyph, _)| glyph.branch.clone())
                    .map(|branch| (row.worktree.clone(), branch))
            })
            .collect()
    };
    let branch_observations = crate::worktree_snapshot::observe_rows_cached(&rows, |path| {
        cached_branches.get(path).cloned()
    });
    // THE-516: legacy slugged tab names can alias distinct worktrees
    // (`feat/a` and `feat-a` both registered as `app/feat-a`). Such a tab is
    // quarantined: neither claimant is surfaced for tab-keyed routing, and the
    // rows are stamped so the startup notice and `thegn doctor` can REPORT the
    // contested worktrees — they are never opened, moved or deleted, and a
    // silent disappearance would be worse than the ambiguity.
    let ambiguous = ambiguous_registry_tabs(&rows);
    let contested: Vec<String> = rows
        .iter()
        .filter(|w| ambiguous.contains(&(w.repo_root.clone(), w.tab_name.clone())))
        .map(|w| w.worktree.clone())
        .collect();
    for (repo_root, tab) in &ambiguous {
        tracing::warn!(
            target: "thegn::hydrate",
            repo_root = %repo_root,
            tab = %tab,
            "quarantined ambiguous legacy tab: several worktrees claim it; none is routed by it"
        );
    }
    // best-effort: the stamp is a cache annotation for the report; the skip
    // below is what keeps the contested rows out of routing this pass. It is
    // reconciled every pass, so resolving the ambiguity clears it.
    reconcile_tab_quarantine(db, &contested, QUARANTINE_AMBIGUOUS_TAB);
    for w in rows {
        if ambiguous.contains(&(w.repo_root.clone(), w.tab_name.clone())) {
            continue;
        }
        // git is the source of truth: a LOCAL registry row whose folder is gone
        // and which Git no longer lists stays available as an explicitly
        // forgettable sidebar row. Remote rows (a set
        // `location` OR a non-local env placement, including one INHERITED from
        // the repo's ambient default) are exempt: their tree lives off the host,
        // so a missing local dir is not proof of deletion.
        //
        // The git probe is LAST, so it runs only for a row the cheap checks have
        // already condemned — the steady state spawns no subprocess.
        let is_remote = row_is_remote_effective(
            db,
            cfg,
            &w.location,
            w.env_name.as_deref(),
            &w.repo_root,
            &mut ambient_cache,
        );
        let has_checkout = is_remote || checkout_present(&w.worktree, &w.repo_root);
        let path_exists = is_remote || Path::new(&w.worktree).try_exists().unwrap_or(true);
        let git_listed = if is_remote || has_checkout {
            stale_row_git_listing_cache()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&(w.repo_root.clone(), w.worktree.clone()));
            true
        } else {
            let key = (w.repo_root.clone(), w.worktree.clone());
            let registry_stamp = registration_stamps.get(&w.repo_root).copied().unwrap_or(0);
            let refresh = refresh_all_stale_rows
                || is_active_or_live_agent(&w.worktree, active_worktree, live_agents);
            let now = Instant::now();
            let cached = stale_row_git_listing_cache()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&key)
                .copied();
            let reuse = !refresh
                && cached.is_some_and(|entry| {
                    entry.registry_stamp == registry_stamp
                        && entry.listed.is_some()
                        && now.saturating_duration_since(entry.checked_at)
                            < STALE_GIT_MEMBERSHIP_TTL
                });
            if reuse {
                cached.and_then(|entry| entry.listed).unwrap_or(true)
            } else {
                let listed = git_listing_probe(&w.repo_root, &w.worktree, &mut git_cache);
                stale_row_git_listing_cache()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(
                        key,
                        StaleGitMembership {
                            listed,
                            registry_stamp,
                            checked_at: now,
                        },
                    );
                listed.unwrap_or(true)
            }
        };
        let folder_gone = is_folder_gone(is_remote, has_checkout, path_exists, git_listed);
        if !is_remote && !has_checkout && git_listed {
            // An unreadable dir is not proof of deletion (THE-73): a
            // git-listed worktree keeps its row wherever on disk it lives.
            tracing::debug!(
                target: "thegn::hydrate",
                worktree = %w.worktree,
                tab = %w.tab_name,
                repo_root = %w.repo_root,
                "registry row kept: checkout missing but git still lists this worktree"
            );
        }
        let Some((slug, registry_branch)) = crate::sidebar::split_tab(&w.tab_name) else {
            continue;
        };
        // The tab name remains stable identity. Its branch projection follows
        // Git when available, with registry metadata used only as a display
        // fallback if the snapshot could not be read.
        let branch = branch_observations
            .get(&w.worktree)
            .and_then(|observation| observation.display_branch(&registry_branch))
            .unwrap_or_default()
            .to_string();
        // Degraded pin: the worktree is pinned to a managed-PROVIDER env but its
        // content resolved local (empty `location` — never provisioned, or healed
        // back after a failover). The `«env»` badge then reads `«env ✗»` so the
        // sidebar doesn't imply the pane is on the provider. Gate on provider
        // (not any non-local env): ssh/k8s with `data=sync` legitimately keep
        // content local — same discriminator as the tab-bar chip.
        //
        // A **phantom pin** — a non-default env name that isn't defined under
        // `[env.<name>]` — is also degraded: the selection was silently dropped
        // and the worktree opened local, which is exactly the failure we mark.
        let env_degraded = w.location.is_empty()
            && w.env_name.as_deref().is_some_and(|e| {
                !e.is_empty()
                    && e != "default"
                    && match cfg.env.get(e) {
                        Some(ec) => {
                            matches!(ec.placement, thegn_core::config::PlacementMode::Provider)
                        }
                        None => true,
                    }
            });
        let sandbox_profile = w.sandbox_profile.as_deref().and_then(|value| {
            match thegn_core::sandbox_pin::parse_pin(value) {
                Ok(profile) => Some(profile.as_str().to_string()),
                Err(error) => {
                    tracing::debug!(target: "thegn::hydrate", worktree = %w.worktree, %error, "worktree profile pin could not be parsed for the sidebar");
                    None
                }
            }
        });
        out.push(crate::sidebar::DbWorktree {
            slug,
            branch,
            folder_gone,
            repo_path: w.repo_root.clone(),
            tab_name: w.tab_name.clone(),
            path: w.worktree.clone(),
            folder_id: w.folder_id,
            // The OBSERVED containment — what the last launch entered. The pick
            // (`w.sandbox_backend`) is intent and must never be rendered as fact:
            // that is what let a host pane display as a container.
            sandbox_backend: w.observed_backend.clone(),
            env_name: w.env_name.clone(),
            sandbox_profile,
            env_degraded,
            external: w.location.is_empty()
                && row_is_external(
                    &w.repo_root,
                    &w.worktree,
                    w.folder_id,
                    cfg,
                    &mut roots_cache,
                ),
        });
    }
    (out, branch_observations)
}

/// Whether a local row has no usable checkout, including a `.git`-less remnant
/// left behind while Git still has a stale registration. Shared by hydration
/// and `wt list` so both surfaces use the same definition.
pub(crate) fn is_folder_gone(
    is_remote: bool,
    checkout_present: bool,
    path_exists: bool,
    git_listed: bool,
) -> bool {
    !is_remote && !checkout_present && (path_exists || !git_listed)
}

/// Confirm absence for the destructive sidebar forget action. `None` means a
/// filesystem or Git probe was inconclusive and must preserve the registry row.
pub(crate) fn confirmed_gone_forget(
    worktree: &str,
    repo_root: &str,
    git_listed: Option<bool>,
) -> bool {
    if git_listed.is_none() {
        return false;
    }
    let worktree_path = Path::new(worktree);
    let root_path = Path::new(repo_root);
    let checkout_probe = if repo_root.is_empty() || worktree_path == root_path {
        std::fs::metadata(worktree_path).map(|metadata| metadata.is_dir())
    } else {
        std::fs::symlink_metadata(worktree_path.join(".git")).map(|_| true)
    };
    match checkout_probe {
        Ok(true) => false,
        Ok(false) => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::metadata(worktree_path) {
                Ok(metadata) => metadata.is_dir(), // Git-listed directory remnant without `.git`.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    matches!(git_listed, Some(false))
                }
                Err(_) => false,
            }
        }
        Err(_) => false,
    }
}

/// Whether a LOCAL registry row is an external worktree (see
/// [`crate::sidebar::is_external`]): string and path-component comparison
/// only, with the repo's `worktree_roots` expanded once per root. A remote
/// row (set `location`) is thegn's own by construction and never asks.
pub(crate) fn row_is_external(
    repo_root: &str,
    worktree: &str,
    folder_id: Option<i64>,
    cfg: &thegn_core::config::Config,
    roots_cache: &mut std::collections::HashMap<String, Vec<std::path::PathBuf>>,
) -> bool {
    let root = std::path::Path::new(repo_root);
    let roots = roots_cache.entry(repo_root.to_string()).or_insert_with(|| {
        cfg.workspace_overlay(root)
            .overlay()
            .map(|overlay| {
                overlay
                    .worktree_roots
                    .iter()
                    .map(|r| r.trim())
                    .filter(|r| !r.is_empty())
                    .map(|r| std::path::PathBuf::from(thegn_core::util::expand_tilde(r)))
                    .collect()
            })
            .unwrap_or_default()
    });
    let repo_dir_name = thegn_core::repo::repo_name_from_path(root);
    crate::sidebar::is_external(
        worktree,
        folder_id,
        &crate::sidebar::ExternalCheck {
            root,
            repo_dir_name: &repo_dir_name,
            roots: roots.as_slice(),
            cfg,
        },
    )
}

/// Spawn-free branch observation for the ambient (hydration / sweep) paths:
/// the glyph cache's last real read first, an in-process gix read for a local
/// row with no entry, a live-bridge read only for a remote one. See
/// `crate::worktree_snapshot::observe_rows_cheap`. The cache lock is held
/// only to copy the (few) branch names out.
fn observe_rows_warm(
    rows: &[thegn_core::models::WorktreeRow],
) -> std::collections::HashMap<String, crate::worktree_snapshot::BranchObservation> {
    let cached: std::collections::HashMap<String, String> = {
        let cache = lock_recover(glyph_cache());
        rows.iter()
            .filter_map(|row| {
                let branch = cache.get(&row.worktree)?.0.branch.clone()?;
                Some((row.worktree.clone(), branch))
            })
            .collect()
    };
    crate::worktree_snapshot::observe_rows_cheap(rows, |path| cached.get(path).cloned())
}

/// Best-effort legacy tab quarantine reconcile: a database error leaves stale
/// stamps (or contested rows unstamped) for `thegn doctor`, so it is logged
/// rather than dropped.
fn reconcile_tab_quarantine(db: &thegn_core::db::Db, contested: &[String], reason: &str) {
    if let Err(error) = db.reconcile_legacy_tab_quarantine(contested, reason) {
        tracing::warn!(
            target: "thegn::db",
            error = %format!("{error:#}"),
            contested = contested.len(),
            "legacy tab quarantine reconcile failed; quarantine stamps may be stale"
        );
    }
}

/// The reason string stamped on registry rows whose legacy tab name is
/// claimed by more than one worktree. Shared with the startup notice and
/// `thegn doctor` so the report and the stamp cannot drift.
pub(crate) const QUARANTINE_AMBIGUOUS_TAB: &str = "legacy tab name is claimed by several worktrees";

/// `(repo_root, tab_name)` pairs claimed by more than one registry row. Pure.
/// Rows with an empty repo root or tab name carry no legacy tab key, so they
/// never make a pair ambiguous.
pub(crate) fn ambiguous_registry_tabs(
    rows: &[thegn_core::models::WorktreeRow],
) -> std::collections::HashSet<(String, String)> {
    let mut seen = std::collections::HashSet::new();
    let mut dup = std::collections::HashSet::new();
    for w in rows {
        if w.repo_root.is_empty() || w.tab_name.is_empty() {
            continue;
        }
        let key = (w.repo_root.clone(), w.tab_name.clone());
        if !seen.insert(key.clone()) {
            dup.insert(key);
        }
    }
    dup
}

/// The worktrees in `sizes` whose recorded location is another machine.
fn remote_sized_worktrees(
    sizes: &std::collections::HashMap<String, (i64, i64)>,
    locations: &thegn_core::remote::WorktreeLocations,
) -> std::collections::BTreeSet<String> {
    sizes
        .keys()
        .filter(|path| locations.loc(std::path::Path::new(path)).is_remote())
        .cloned()
        .collect()
}

/// Gather per-worktree git/agent/activity status for every tab in the session.
/// Runs on the hydration thread (git can be slow); the event loop merges this
/// into the tree at render time. Also advances the activity FSM in-process.
fn collect_sidebar_status(
    session: &crate::session::Session,
    db: &thegn_core::db::Db,
    // Distinguishes real agents from tool drawers (yazi/lazygit/editor/diff) via
    // `tool_command`, so a tool auto-prewarmed on every worktree never surfaces as
    // that worktree's agent glyph — even for rows whose DB `agent` was clobbered
    // by an older build (self-healing, no migration needed).
    app_cfg: &thegn_core::config::Config,
    alert_kinds: &[&str],
    counted_kinds: &[&str],
    // The budget-governed warm/lifecycle policy: reconciles the warm set (drops
    // idle bridges so sandboxes suspend) and gates remote git-glyph scans so a
    // suspended sandbox is never woken just to refresh the sidebar.
    lifecycle: &thegn_core::config::LifecycleConfig,
    branch_observations: &std::collections::HashMap<
        String,
        crate::worktree_snapshot::BranchObservation,
    >,
) -> crate::sidebar::SidebarStatus {
    let mut status = crate::sidebar::SidebarStatus {
        observed_branches: git_observed_branches(branch_observations),
        ..Default::default()
    };
    let t0 = std::time::Instant::now();
    // Worktrees mid-hibernation: drives the sidebar ⏾ badge + render cache.
    status.hibernated = crate::hibernator::refresh_hibernated(db);

    // Advance the activity state machine over ALL registered worktrees,
    // then read the fresh states (keyed by tab name). This keeps background
    // agents in other workspaces ticking.
    let mut managed_map = std::collections::BTreeMap::new();
    // `worktree path -> has a real agent`, the gate that keeps a bare terminal
    // from ever showing a red "needs you" dot. Built here rather than from
    // `status.agent` (populated further down) because the FSM needs it *before*
    // the poll. A worktree absent from this map is "unknown", which keeps the
    // pre-gate behaviour — see `activity_step::Agentness`.
    let mut activity_agents = std::collections::BTreeMap::new();
    let db_worktrees_result = db.worktrees();
    let db_worktrees_ok = db_worktrees_result.is_ok();
    let db_worktrees = db_worktrees_result.unwrap_or_default();
    let locations = thegn_core::remote::WorktreeLocations::from_rows(&db_worktrees);
    let active_worktree = session.active_group().map(|group| group.path.clone());
    let live_agent_worktrees: std::collections::HashSet<String> =
        crate::agent_output::snapshot_live_agents()
            .into_iter()
            .collect();
    let mut environment_cache = sidebar_environment_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    for wt in &db_worktrees {
        if let Some((placement, devcontainer)) = environment_cache.get(&wt.worktree) {
            if let Some(placement) = placement {
                status
                    .delete_placements
                    .insert(wt.worktree.clone(), placement.clone());
            }
            if let Some(devcontainer) = devcontainer {
                status
                    .devcontainer_status
                    .insert(wt.worktree.clone(), devcontainer.clone());
            }
        }
    }
    let mut devcontainer_probe = None;
    for wt in &db_worktrees {
        if wt.worktree.is_empty() || wt.repo_root.is_empty() {
            continue;
        }
        if !is_active_or_live_agent(
            &wt.worktree,
            active_worktree.as_deref(),
            &live_agent_worktrees,
        ) {
            continue;
        }
        let approvals = crate::handlers::repo_trust::approvals_for(db, &wt.repo_root);
        let environment = match crate::handlers::repo_trust::effective_environment_for_worktree(
            app_cfg,
            Some(db),
            std::path::Path::new(&wt.repo_root),
            std::path::Path::new(&wt.worktree),
            Some(&wt.location),
            &approvals,
        ) {
            Ok(environment) => environment,
            Err(error) => {
                tracing::debug!(
                    target: "thegn::hydrate",
                    worktree = %wt.worktree,
                    error = %format!("{error:#}"),
                    "skipping sidebar devcontainer status after environment read failure"
                );
                continue;
            }
        };
        status.delete_placements.remove(&wt.worktree);
        status.devcontainer_status.remove(&wt.worktree);
        let git_loc = thegn_core::remote::GitLoc::from_db(
            &wt.worktree,
            (!wt.location.is_empty()).then_some(wt.location.as_str()),
        );
        let delete_placement = match (&environment.placement, git_loc) {
            (thegn_core::placement::Placement::Provider(provider), _) => {
                let sandbox = crate::provider_factory::provider_sandbox_name_checked(
                    app_cfg,
                    &wt.worktree,
                    &environment.name,
                )
                .ok()
                .flatten()
                .unwrap_or_else(|| provider.id.clone());
                let provider_name = app_cfg
                    .env
                    .get(&environment.name)
                    .map(|env| env.provider.provider.trim())
                    .filter(|name| !name.is_empty())
                    .unwrap_or("provider");
                Some(crate::sidebar::RemoteDeletePlacement {
                    display: format!("{provider_name} sandbox {sandbox}"),
                    unpulled: provider_name == "vercel"
                        && crate::vercel_pull_marker::is_marked_for_worktree(
                            app_cfg,
                            &wt.worktree,
                            &environment.name,
                        ),
                    provider: true,
                })
            }
            (_, thegn_core::remote::GitLoc::Remote { ssh, path }) => {
                Some(crate::sidebar::RemoteDeletePlacement {
                    display: format!("SSH {}:{path}", ssh.host),
                    unpulled: false,
                    provider: false,
                })
            }
            _ => None,
        };
        if let Some(placement) = delete_placement {
            status
                .delete_placements
                .insert(wt.worktree.clone(), placement);
        }
        if let Some(devcontainer) = crate::devcontainer_provider::status_for_worktree(
            app_cfg,
            std::path::Path::new(&wt.repo_root),
            std::path::Path::new(&wt.worktree),
            &environment,
            &approvals,
            || {
                devcontainer_probe
                    .get_or_insert_with(crate::devcontainer_provider::cached_probe)
                    .clone()
            },
        ) {
            status
                .devcontainer_status
                .insert(wt.worktree.clone(), devcontainer.token());
        }
        environment_cache.insert(
            wt.worktree.clone(),
            (
                status.delete_placements.get(&wt.worktree).cloned(),
                status.devcontainer_status.get(&wt.worktree).cloned(),
            ),
        );
    }
    if db_worktrees_ok {
        let registered_worktrees: std::collections::HashSet<&str> =
            db_worktrees.iter().map(|wt| wt.worktree.as_str()).collect();
        environment_cache.retain(|worktree, _| registered_worktrees.contains(worktree.as_str()));
        *sidebar_environment_cache()
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = environment_cache;
    }
    for wt in &db_worktrees {
        if !wt.worktree.is_empty() {
            managed_map.insert(
                wt.worktree.clone(),
                thegn_core::activity::ManagedWorktree {
                    worktree: wt.worktree.clone(),
                    tab: wt.tab_name.clone(),
                },
            );
            // Tool drawers (yazi/lazygit/…) are auto-prewarmed on every switch
            // and are not the worktree's agent, so they don't vouch for red.
            activity_agents.insert(
                wt.worktree.clone(),
                thegn_core::activity::is_real_agent(&wt.agent)
                    && app_cfg.tool_command(&wt.agent).is_none(),
            );
        }
    }
    // Overlay the active session (might have unpersisted fresh worktrees)
    for g in &session.worktrees {
        if !g.path.is_empty() {
            managed_map.insert(
                g.path.clone(),
                thegn_core::activity::ManagedWorktree {
                    worktree: g.path.clone(),
                    tab: g.name.clone(),
                },
            );
        }
    }
    let managed: Vec<_> = managed_map.into_values().collect();
    // Remote/provider worktrees: their processes run in the env, not on this
    // host, so the local /proc scan never sees them. For each that has a live
    // resident bridge, fetch its in-env jiffies via `proc.list` and inject them
    // (authoritative, overriding the local scan). Blocking RPC is fine — this is
    // the hydration thread, never the loop. Empty (zero behaviour change) when
    // no worktree is remote / no bridge is connected.
    let mut activity_extra = std::collections::BTreeMap::new();
    for w in &managed {
        let loc = locations.loc(std::path::Path::new(&w.worktree));
        if !loc.is_remote() {
            continue;
        }
        if let Some(bridge) = thegn_svc::bridge::for_loc(&loc) {
            let workdir = loc.path();
            if let Ok(m) = bridge.proc_list(std::slice::from_ref(&workdir)) {
                activity_extra.insert(w.worktree.clone(), m.get(&workdir).copied().unwrap_or(0));
            }
        }
    }
    // Second busy signal: unsolicited agent-pane output stamps published by the
    // run loop (see `agent_output`) — keeps an agent's dot `active` while it is
    // blocked on network I/O (near-zero CPU) but still redrawing its spinner.
    let output_hints = crate::agent_output::snapshot();
    // Live evidence beats the DB column: a worktree observed running an agent
    // right now counts as agent-bearing even if its row says `"shell"` (an agent
    // the user started by hand). Union, never subtract — this can only ever
    // promote a worktree to "has an agent", so it cannot silence a real alert.
    for wt in crate::agent_output::snapshot_live_agents() {
        activity_agents.insert(wt, true);
    }
    // Determinism freeze: leave the activity FSM alone so dots never decay
    // and the derived needs-you chip never appears mid-spec.
    let activity_entries = if !crate::e2e_freeze::active() {
        thegn_core::activity::poll_and_save_inputs(
            &managed,
            &thegn_core::activity::PollInputs {
                extra: &activity_extra,
                output_hints: &output_hints,
                agents: &activity_agents,
                cfg: Some(&app_cfg.activity),
            },
        )
    } else {
        thegn_core::activity::read_entries()
    };
    let now_unix = now_secs() as f64;
    let mut since_active = std::collections::HashMap::new();
    status.activity = activity_entries
        .iter()
        .map(|(path, entry)| {
            let since = entry
                .last_active_at
                .and_then(|last_active_at| since_active_age(now_unix, last_active_at));
            if let Some(age) = since {
                since_active.insert(path.clone(), age);
            }
            (
                entry.tab.clone(),
                crate::sidebar::ActivityState::from_str(&entry.state),
            )
        })
        .collect();

    // Reconcile the warm set now (after fresh activity): drop resident bridges for
    // idle, over-budget remote sandboxes so they suspend — BEFORE the glyph scan
    // below, so the just-suspended ones serve cache instead of being woken.
    crate::lifecycle::reconcile(session, app_cfg, lifecycle, &locations, &activity_entries);
    let gate_remote_scans = lifecycle.enabled && lifecycle.serve_cached_glyphs;

    // Badge counts (item 28): unread + alert notifications grouped by worktree.
    status.unread_counts = match db.get_unread_counts_by_worktree(counted_kinds) {
        Ok(counts) => counts,
        Err(error) => {
            tracing::warn!(%error, "unread notification badge query failed during hydration");
            Default::default()
        }
    };
    status.alert_counts = db
        .get_alert_counts_by_worktree(alert_kinds)
        .unwrap_or_default();
    // Per-worktree disk sizes from the off-loop scan's cache (pure DB read).
    // `show_sizes = false` is gated HERE rather than only at the scan: this map
    // is the single chokepoint every consumer reads through (sidebar badges, the
    // bottom-bar `disk` chip, the statusbar disk-warning rollup), so gating the
    // scan alone left already-cached badges on screen forever.
    status.disk_sizes = if app_cfg.disk.show_sizes {
        db.all_worktree_disk().unwrap_or_default()
    } else {
        Default::default()
    };
    // Measurement stamps ride the same gate + source, so the monitor's Disk tab
    // can show a row's age (and never shows sizes the badge gate hid).
    status.disk_stamps = if app_cfg.disk.show_sizes {
        db.all_worktree_disk_stamps().unwrap_or_default()
    } else {
        Default::default()
    };
    status.disk_remote = remote_sized_worktrees(&status.disk_sizes, &locations);

    let mut pr_maps: std::collections::HashMap<String, Option<OpenPrMaps>> = Default::default();
    // Populate agent and PR badges for ALL registered worktrees from the DB.
    // This ensures non-session workspaces still show their agent/PR status
    // when they are rendered as collapsed/switchable sidebar rows.
    // Reuses the `db_worktrees` read taken above for the activity poll — this
    // used to be a second `db.worktrees()` round-trip per hydration.
    for wt in &db_worktrees {
        // Skip tool drawers (yazi/…): they're auto-prewarmed on every switch
        // and aren't the worktree's agent. Guards stale rows too.
        if !wt.agent.is_empty() && app_cfg.tool_command(&wt.agent).is_none() {
            status.agent.insert(wt.worktree.clone(), wt.agent.clone());
        }
        let observed_branch = branch_observations
            .get(&wt.worktree)
            .and_then(|observation| observation.display_branch(&wt.branch));
        if let Some(observed_branch) = observed_branch.filter(|branch| !branch.is_empty())
            && !wt.repo_root.is_empty()
            && let Some((counts, numbers)) = pr_maps
                .entry(wt.repo_root.clone())
                .or_insert_with(|| scoped_open_pr_maps(db, &wt.repo_root))
                .as_ref()
            && let Some(&n) = counts.get(observed_branch)
            && n > 0
        {
            status.pr_counts.insert(wt.worktree.clone(), n);
            // The compact `⬡N` chip: the branch's single open PR number
            // (ambiguous multi-PR branches stay count-only).
            if let Some(&num) = numbers.get(observed_branch) {
                status.pr_numbers.insert(wt.worktree.clone(), num);
            }
        }
    }

    // git glyphs + agent + PR badge per distinct in-scope worktree path.
    // `is_dirty` does a full `git status` scan (50-150ms), so the scan set is
    // restricted to visible, recent, and live worktrees instead of growing with
    // the full registry. Scans fan out through the bounded pool; DB-keyed
    // inserts (agent, PR counts) stay on this thread since `Db` isn't `Send`.
    let active_path: Option<String> = session.active_group().map(|g| g.path.clone());
    let live_agents = crate::agent_output::snapshot_live_agents();
    // Session membership and idle panes are not evidence of live work. The
    // active row, recent activity, and live agents admit fresh Git scans.
    let visible_paths: std::collections::HashSet<String> = active_path.iter().cloned().collect();
    let live_paths: std::collections::HashSet<String> = live_agents.iter().cloned().collect();
    let mut seen = std::collections::HashSet::new();
    let candidates: Vec<String> = db_worktrees
        .iter()
        .map(|wt| wt.worktree.clone())
        .chain(live_agents.iter().cloned())
        .filter(|p| {
            crate::hydrate_tuning::include_glyph_candidate(
                p,
                visible_paths.contains(p),
                live_paths.contains(p),
                active_path.as_deref(),
                &since_active,
            ) && seen.insert(p.clone())
                && std::path::Path::new(p).is_dir()
        })
        .collect();
    // The active workspace, recent activity, and real agents are the complete
    // live scan scope. Other registered rows continue to render from the
    // retained glyph cache.
    let mut glyph_scope: std::collections::HashSet<String> = candidates
        .iter()
        .filter(|path| {
            crate::hydrate_tuning::include_glyph_path(path, active_path.as_deref(), &since_active)
        })
        .cloned()
        .collect();
    glyph_scope.extend(live_agents);
    let paths = scoped_glyph_paths(&candidates, &glyph_scope);
    let busy_glyph_paths = glyph_scope;
    // All registered worktree paths (every workspace) PLUS every known repo
    // root: the retain + seed passes below use them to keep/serve other
    // workspaces' glyphs across a switch. Repo roots matter because a dormant
    // workspace's *home* row renders by its repo path (`gather_groups`), which
    // has no `worktrees` registry row — without them the home row's glyphs
    // were evicted (and never re-seeded) on the first hydration after a
    // switch.
    let (all_wt_paths, keep_ok) = glyph_keep_set(
        db_worktrees_ok.then(|| db_worktrees.iter().map(|w| w.worktree.clone()).collect()),
        db.known_repos().ok(),
    );

    // Partition into paths that must be rescanned now vs. served from cache.
    // Read before any scan: a watcher event during the scan must leave this mark stale.
    let active_print = active_path
        .as_deref()
        .and_then(|p| crate::diff_watch::current_print(Path::new(p)));
    let active_print_unchanged = active_path
        .as_deref()
        .is_some_and(|p| GLYPHS_SEEN.matches(Path::new(p), active_print));
    let ttls = glyph_ttls();
    let now = Instant::now();
    let ref_path = active_tab_path(session);
    let ref_generation = crate::diff_watch::current_ref_generation(&ref_path);
    let since_ref_move = observe_ref_generation(&ref_path, ref_generation, now)
        .map(|changed_at| now.saturating_duration_since(changed_at));
    let fingerprints: std::collections::HashMap<
        String,
        Option<crate::hydrate_tuning::GlyphFingerprint>,
    > = paths
        .iter()
        .map(|p| {
            (
                p.clone(),
                crate::hydrate_tuning::glyph_fingerprint(p, std::path::Path::new(p)),
            )
        })
        .collect();
    let fingerprint_changed: std::collections::HashSet<String> = paths
        .iter()
        .filter(|p| {
            crate::hydrate_tuning::glyph_fingerprint_changed(
                p,
                fingerprints.get(*p).copied().flatten(),
            )
        })
        .cloned()
        .collect();
    let glyph_keep: Option<std::collections::HashSet<String>> =
        keep_ok.then(|| paths.iter().chain(all_wt_paths.iter()).cloned().collect());
    if let Some(keep) = &glyph_keep {
        crate::hydrate_tuning::retain_glyph_fingerprints(keep);
        crate::panel_git_cache::retain_registered_worktrees(keep);
        crate::panel_header_cache::retain_registered_worktrees(keep);
    }
    // Resolve DB-backed location and bridge state before taking the UI-shared
    // glyph cache mutex. Reuse this hydration's Db instead of opening/querying
    // SQLite once per path while holding the cache lock.
    let may_live_scan: std::collections::HashMap<String, bool> = if gate_remote_scans {
        paths
            .iter()
            .map(|p| {
                let may_scan = may_live_scan_for_location(
                    p,
                    db.location_for(p),
                    active_path.as_deref() == Some(p.as_str()),
                );
                (p.clone(), may_scan)
            })
            .collect()
    } else {
        std::collections::HashMap::new()
    };
    // Cache lock now protects only map lookups and cloning. Suspended remote
    // paths with no row remain absent instead of being fabricated clean.
    let (to_scan, reused, prior_for_scan) = {
        let cache = lock_recover(glyph_cache());
        partition_glyph_paths(
            &paths,
            &cache,
            &may_live_scan,
            GlyphPartitionConfig {
                active_path: active_path.as_deref(),
                busy_paths: &busy_glyph_paths,
                active_print_unchanged,
                gate_remote_scans,
                now,
                ttls: &ttls,
                since_active: &since_active,
                fingerprint_changed: &fingerprint_changed,
                since_ref_move,
            },
        )
    };
    let to_scan = crate::hydrate_tuning::bound_glyph_scans(to_scan, active_path.as_deref());
    for path in &to_scan {
        crate::hydrate_tuning::record_glyph_fingerprint(
            path,
            fingerprints.get(path).copied().flatten(),
        );
    }

    // (path, GlyphRow, clean) — git only, no DB access in the scope. `repo_root`
    // is the main-worktree root shared by every linked worktree of the repo; it
    // keys the repo-wide `pr_branch_cache` (item 28). `clean` is false when any
    // read errored (and reused its prior value) — those rows must not overwrite
    // the cache. See `merge_glyph_scan`.
    // Bounded: every scan runs on the shared `scan_pool` (THE-652), never one
    // native thread per worktree. Job inputs are resolved here (cheap) so the
    // jobs are `'static`; the active worktree is admitted first.
    // Repo-root / submodule-mode resolution (a `git rev-parse` on a cold memo)
    // happens inside each job, off the hydration thread; the config is cloned
    // once per hydration.
    // (row, clean, dirty_known) per scanned worktree.
    type GlyphScanJob = crate::scan_pool::ScanJob<(GlyphRow, bool, bool)>;
    let cfg = std::sync::Arc::new(app_cfg.clone());
    let jobs: Vec<(bool, GlyphScanJob)> = to_scan
        .iter()
        .map(|p| {
            let prior = prior_for_scan.get(p).cloned();
            let urgent = active_path.as_deref() == Some(p.as_str());
            let path = p.clone();
            let loc = locations.loc(std::path::Path::new(p));
            let cfg = std::sync::Arc::clone(&cfg);
            let job: GlyphScanJob = Box::new(move || {
                let wt = std::path::Path::new(&path);
                let repo_root =
                    thegn_core::repo::main_worktree(wt).unwrap_or_else(|| wt.to_path_buf());
                let include_submodules =
                    cfg.repo_git(&repo_root).submodules != thegn_core::config::SubmoduleMode::Off;
                // One batched round-trip for a bridged loc (status + ahead/
                // behind + branch), gix/CLI reads for a local one.
                let reads =
                    crate::git_handle::get().glyph_reads_with_submodules(&loc, include_submodules);
                let dirty_known = reads.dirty.is_ok() && reads.submodule_dirty.is_ok();
                let (row, clean) = merge_glyph_scan(
                    prior.as_ref(),
                    reads.dirty.map_err(|_| ()),
                    reads.ahead_behind.map_err(|_| ()),
                    reads.branch.map(Some).map_err(|_| ()),
                    repo_root.to_string_lossy().into_owned(),
                    reads.uncommitted.map_err(|_| ()),
                    reads.branch_diff.map_err(|_| ()),
                    reads.submodule_dirty.map_err(|_| ()),
                    reads.meta.map_err(|_| ()),
                );
                (row, clean, dirty_known)
            });
            (urgent, job)
        })
        .collect();
    // (path, GlyphRow, clean) — git only, no DB access. `clean` is false when
    // any read errored (and reused its prior value) — those rows must not
    // overwrite the cache. A scan that panicked or got no worker is an explicit
    // degraded outcome: every read errored, so it keeps the last-known row (or
    // stays absent), never a fabricated clean one.
    let outcomes = crate::scan_pool::ScanPool::global().run(jobs);
    let scanned: Vec<(String, GlyphRow, bool, bool)> = to_scan
        .iter()
        .zip(outcomes)
        .map(|(p, out)| {
            let (row, clean, dirty_known) = out.unwrap_or_else(|| {
                let wt = std::path::Path::new(p);
                let repo_root =
                    thegn_core::repo::main_worktree(wt).unwrap_or_else(|| wt.to_path_buf());
                let (row, clean) = merge_glyph_scan(
                    prior_for_scan.get(p),
                    Err(()),
                    Err(()),
                    Err(()),
                    repo_root.to_string_lossy().into_owned(),
                    Err(()),
                    Err(()),
                    Err(()),
                    Err(()),
                );
                (row, clean, false)
            });
            (p.clone(), row, clean, dirty_known)
        })
        .collect();

    // Refresh the cache with the fresh rows and drop entries for worktrees that
    // are no longer present (bounds growth across the process lifetime). A
    // degraded row (a transient read error that reused its prior value) is left
    // out so the existing cache entry is preserved rather than poisoned.
    //
    // Only the in-memory insert/retain runs inside the mutex; the per-worktree
    // SQLite upserts are collected here and flushed AFTER the lock is dropped.
    // The mutex is taken loop-side (`glyph_refresh::seed_from_global_cache`, on
    // every tab/worktree/pane switch), and `put_glyph_cache` is a real
    // INSERT..ON CONFLICT that can stall up to the 5s `busy_timeout` under WAL
    // write contention — holding those writes under the lock would freeze the
    // event loop for the duration. Serialize outside the critical section too.
    let to_persist: Vec<(String, String)> = {
        let mut cache = lock_recover(glyph_cache());
        let mut persist = Vec::new();
        let scan_completed_at = Instant::now();
        for (p, row, clean, _) in &scanned {
            if *clean {
                cache.insert(p.clone(), (row.clone(), scan_completed_at));
                if active_path.as_deref() == Some(p.as_str()) {
                    GLYPHS_SEEN.mark(Path::new(p), active_print);
                }
                persist.push(glyph_persist_entry(p, row));
            }
        }
        // Keep every registered worktree's (and repo root's) glyph resident,
        // not just the active session's — the DB copy is only re-read at
        // start, so a session-scoped retain would evict (and blank on switch)
        // other workspaces. Dead rows still get pruned — but only when the
        // registry reads succeeded, so a transient DB error can't masquerade
        // as an empty registry and flush the cache.
        if let Some(keep) = &glyph_keep {
            retain_registered_glyphs(&mut cache, keep);
        }
        persist
    };
    // best-effort: the glyph cache is a warm-start convenience; git is the source
    // of truth. These writes are now outside the mutex so a stalled WAL write
    // can never block a loop-side `seed_from_global_cache`.
    for (p, json) in &to_persist {
        let _ = db.put_glyph_cache(p, json); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
    }

    let scanned_n = scanned.len();
    let reused_n = reused.len();
    let git_rows = scanned
        .into_iter()
        // Keep first-scan degraded rows only when dirty and submodule status
        // were both read successfully; Unavailable counts then render as
        // unknown without claiming the worktree is clean. Otherwise leave the
        // row absent so delete confirmation remains fail-closed.
        .filter(|(p, _, clean, dirty_known)| {
            keep_glyph_scan_row(*clean, prior_for_scan.contains_key(p), *dirty_known)
        })
        .map(|(p, row, _clean, _dirty_known)| (p, row))
        .chain(reused);
    for (path, row) in git_rows {
        let GlyphRow {
            dirty,
            ahead,
            behind,
            branch,
            repo_root,
            add,
            del,
            branch_diff,
            submodule_dirty,
            meta,
        } = row;
        // jj colocation is a repo-level property (a `.jj/` beside `.git/`); a
        // cheap stat on the glyph-scan cadence, never a `jj` subprocess.
        let jj = thegn_core::jj::is_colocated(std::path::Path::new(&repo_root));
        crate::glyph_refresh::record_jj(&repo_root, jj);
        status.git.insert(
            path.clone(),
            crate::sidebar::GitGlyphs {
                dirty,
                ahead,
                behind,
                add,
                del,
                branch_diff,
                submodule_dirty,
                jj,
            },
        );
        status.branch_meta.insert(path.clone(), meta);
        if let Ok(Some(agent)) = db.worktree_agent(&path)
            && app_cfg.tool_command(&agent).is_none()
        {
            status.agent.insert(path.clone(), agent);
        }
        // The live HEAD branch drives the row's displayed branch — the tab name
        // is a creation-time identity and never tracks a `git checkout`.
        if let Some(branch) = &branch {
            if branch == "HEAD" {
                status.observed_branches.remove(&path);
            } else {
                status
                    .observed_branches
                    .insert(path.clone(), branch.clone());
            }
            status.branches.insert(path.clone(), branch.clone());
        } else {
            status.observed_branches.remove(&path);
        }
        // PR badge: open PRs for this worktree's current branch, joined from the
        // repo-wide `pr_branch_cache` (keyed by repo root, so every worktree of
        // the repo — not just the active one — resolves its branch's count).
        // The live HEAD is authoritative for scanned rows: clear the entry the
        // registry pass above seeded from the CREATION-time branch first, or a
        // `git checkout` inside the worktree keeps showing the old branch's
        // count forever.
        status.pr_counts.remove(&path);
        status.pr_numbers.remove(&path);
        if let Some(branch) = branch
            && let Some((counts, numbers)) = pr_maps
                .entry(repo_root.clone())
                .or_insert_with(|| scoped_open_pr_maps(db, &repo_root))
                .as_ref()
            && let Some(&n) = counts.get(&branch)
            && n > 0
        {
            status.pr_counts.insert(path.clone(), n);
            // The compact `⬡N` chip: the branch's single open PR number
            // (ambiguous multi-PR branches stay count-only).
            if let Some(&num) = numbers.get(&branch) {
                status.pr_numbers.insert(path.clone(), num);
            }
        }
    }
    // Serve other workspaces' last-known glyphs from cache (never scanning, never
    // wakes a sandbox) so a switch shows them instantly instead of blank.
    // Refresh their jj bits here, off-loop, so loop-side seeding never stats.
    crate::glyph_refresh::refresh_cached_jj();
    crate::glyph_refresh::seed_from_global_cache(
        &mut status.git,
        &mut status.branches,
        &mut status.branch_meta,
        all_wt_paths.iter().cloned(),
    );
    // Rows the glyph scan / cache did not cover (dormant, gated, never
    // scanned) fall back to the spawn-free observation; a fresher glyph branch
    // is never overwritten. Only an `Unavailable` observation may use the
    // creation-time value, and only as a last-resort display fallback.
    for wt in &db_worktrees {
        match branch_observations.get(&wt.worktree) {
            Some(crate::worktree_snapshot::BranchObservation::Branch(branch)) => {
                status
                    .branches
                    .entry(wt.worktree.clone())
                    .or_insert_with(|| branch.clone());
            }
            Some(crate::worktree_snapshot::BranchObservation::Detached)
            | Some(crate::worktree_snapshot::BranchObservation::Unborn) => {}
            Some(crate::worktree_snapshot::BranchObservation::Unavailable) | None => {
                if !wt.branch.is_empty() {
                    status
                        .branches
                        .entry(wt.worktree.clone())
                        .or_insert_with(|| wt.branch.clone());
                }
            }
        }
    }

    // Attention scores + hysteresis-stable ranks (pure DB/snapshot reads; the
    // branching lives in core). After the git pass so `dirty` is fresh.
    crate::attention_status::collect_attention_with_ci(
        session,
        db,
        &mut status,
        &activity_entries,
        &crate::attention_status::CiReader {
            cfg: &app_cfg.ci,
            locations: &locations,
            branches: branch_observations,
        },
    );

    tracing::debug!(
        target: "thegn::hydrate",
        status_ms = t0.elapsed().as_millis() as u64,
        worktrees = paths.len(),
        reused = reused_n,
        scanned = scanned_n,
        "sidebar status collected"
    );
    status
}

/// Keep the branch identity used by plugin values separate from sidebar
/// display fallbacks and Git's detached `HEAD` marker.
fn git_observed_branches(
    observations: &std::collections::HashMap<String, crate::worktree_snapshot::BranchObservation>,
) -> std::collections::BTreeMap<String, String> {
    observations
        .iter()
        .filter_map(|(path, observation)| {
            observation
                .branch()
                .filter(|branch| !branch.is_empty() && *branch != "HEAD")
                .map(|branch| (path.clone(), branch.to_string()))
        })
        .collect()
}

/// Serialize one clean glyph row into the `(worktree, json)` pair persisted to
/// the `glyph_cache` table. Split out of `collect_sidebar_status` so the DB
/// upserts can be batched and flushed *after* the process-global glyph mutex is
/// released — the mutex is also taken loop-side, so a stalled WAL write inside
/// it would freeze the event loop. Pure, so it's unit-tested.
fn glyph_persist_entry(path: &str, row: &GlyphRow) -> (String, String) {
    (
        path.to_string(),
        serde_json::to_string(row).unwrap_or_default(),
    )
}

/// Drop every cached glyph row whose worktree is not in `keep`. Called with the glyph mutex held, so the
/// membership test must stay O(1): the keep set is built BEFORE the lock (THE-656), never rebuilt or
/// scanned here.
fn retain_registered_glyphs(
    cache: &mut std::collections::HashMap<String, (GlyphRow, Instant)>,
    keep: &std::collections::HashSet<String>,
) {
    cache.retain(|path, _| keep.contains(path));
}

/// The active worktree's LOC report, read straight out of `loc_cache`.
///
/// This never runs tokei. The walk is a synchronous full-tree scan and
/// `build_model` runs under `spawn_model_hydration`'s `spawn_blocking` holding
/// the loop's `inflight_hydration_gen` gate, so counting here stalled model, PR
/// and CI refresh for seconds at a time. Worse, it was gated on the panel's
/// Files section being open, so a worktree you had never opened Files on had no
/// count at all — not after a switch, not after a restart.
///
/// `measure::loc` owns the walk, the TTL and the priority now; this is a DB
/// read. It deliberately serves the cache at ANY age — a slightly stale count
/// beats a blank chip, and the background scan is what keeps it honest.
fn worktree_loc(
    db: &thegn_core::db::Db,
    path: &std::path::Path,
    cfg: &thegn_core::config::LocConfig,
) -> Option<thegn_core::loc::LocReport> {
    if !cfg.enabled {
        return None;
    }
    let key = path.to_string_lossy().into_owned();
    let (json, _) = db.get_loc_cache_entry(&key).ok().flatten()?;
    serde_json::from_str::<thegn_core::loc::LocReport>(&json)
        .ok()
        .filter(thegn_core::loc::LocReport::is_measurable)
}

/// A cheap first-frame model: no git, no diff, no DB recents. It gives the
/// user immediate chrome/status while the expensive model hydrates in the
/// background. Sidebar workspaces are populated from the already-loaded session
/// (no DB, no git) so the tree is non-blank on frame 1.
/// Build the cheap first frame. Pass the already-open `db` from
/// `load_or_seed_session` so the sidebar workspace list is populated from
/// the DB on the very first frame — no waiting for the hydration worker.
pub(crate) fn build_initial_model(
    session: &crate::session::Session,
    db: Option<&thegn_core::db::Db>,
) -> FrameModel {
    let active_name = session
        .active_group()
        .map(|g| g.name.clone())
        .unwrap_or_else(|| "workspace/home".into());
    let cwd = active_tab_path(session);
    let (worktree, tabs, active_tab) = tab_strip(session);
    // Use the DB if available (it's already open from load_or_seed_session)
    // so the sidebar shows all registered workspaces on the very first frame
    // instead of only the live session entries.
    let sidebar_workspaces = workspace_list(session, db);
    let workspace_envs = db.map_or_else(std::collections::BTreeMap::new, |db| {
        crate::wizard::workspace_envs(
            db,
            sidebar_workspaces
                .iter()
                .map(|(_, _, _, repo)| repo.as_str()),
        )
    });
    let zone_catalog = db.map_or_else(ZoneCatalog::default, ZoneCatalog::read);
    // Policy is unknown here (no config in this seed pass): leave
    // `zones_unpoliced` empty so no `!` shows until the first full hydrate.
    let sidebar_status = crate::sidebar::SidebarStatus {
        zones: zone_catalog.clone(),
        ..Default::default()
    };
    // Seed the sidebar's dynamic (OSC) worktree titles from the DB so persisted
    // titles show on the very first frame — before any pane re-emits one. The
    // loop's live-title merge then refreshes them in place.
    let sidebar_window_titles = db
        .and_then(|d| d.all_worktree_titles().ok())
        .unwrap_or_default();
    FrameModel {
        worktree,
        tabs,
        active_tab,
        sidebar_workspaces,
        workspace_envs,
        zone_catalog,
        sidebar_status,
        sidebar_window_titles,
        active_container_name: thegn_core::sandbox::container_name_with_profile(
            &cwd.to_string_lossy(),
            Some(&thegn_core::profile::name()),
        ),
        panel: crate::panel::PanelData {
            branch: active_name,
            ..Default::default()
        },
        panel_focused: false,
        status: format!(
            "Starting thegn (build: {})… panes usable while git status hydrates",
            env!("THEGN_BUILD_TIME")
        ),
        load_steps: vec![
            LoadStep::pending("sandbox"),
            LoadStep::pending("container"),
            LoadStep::pending("shell"),
        ],
        accent: thegn_core::theme::TEAL.to_string(),
        ..Default::default()
    }
}

/// What the open panel needs from this hydration pass — lets `build_model`
/// skip work for closed sections (the git log, the file count).
#[derive(Debug, Clone)]
pub(crate) struct HydrateHints {
    pub open: crate::panel::Section,
    pub expanded: bool,
    pub scope: crate::panel::scope::PanelScope,
    /// Active profile slug for per-profile container naming (empty = default).
    pub profile: String,
    /// Pre-warm the active worktree's `git log` commit cache on a switch even
    /// with the Commits section closed, so opening it is instant. Off the ticker.
    pub warm_commits: bool,
    /// Populate the closed git-family summaries (branch count + PR badges,
    /// first commit) from cache whenever the panel is visible, so they don't
    /// read `—` until the section is opened. Reads caches always; triggers the
    /// underlying `branches_full` subprocess only on a *cold* miss (not on TTL
    /// staleness), so the periodic ticker cost stays ~0. (Stash needs no list —
    /// its summary reads the always-fetched `stash_count`.)
    pub warm_git_summaries: bool,
    /// Marks cache-seeding hydration that does not publish to the active panel.
    pub background_prefetch: bool,
}

impl Default for HydrateHints {
    fn default() -> Self {
        Self {
            open: crate::panel::Section::default(),
            expanded: false,
            scope: crate::panel::scope::PanelScope::current(String::new()),
            profile: String::new(),
            warm_commits: false,
            warm_git_summaries: false,
            background_prefetch: false,
        }
    }
}

impl HydrateHints {
    /// The Commits list is genuinely on screen (open section or the full git
    /// frame) — drives the TTL refresh + loading spinner. A `warm_git_summaries`
    /// pass reads the cache for the closed-row summary but does NOT count here,
    /// so warming never forces a per-tick `git log` (see `build_panel`).
    fn wants_commits(&self) -> bool {
        self.open == crate::panel::Section::Commits || (self.expanded && self.open.is_git_family())
    }

    /// The hints every switch-time hydration/prefetch builds identically: open
    /// section, expanded width, active profile (`warm_commits` stays per-call).
    pub(crate) fn for_switch(ui: &crate::panel::PanelUi, cfg: &thegn_core::config::Config) -> Self {
        HydrateHints {
            open: ui.open,
            expanded: ui.width.is_expanded(),
            profile: cfg.profile.clone(),
            scope: crate::panel::scope::PanelScope::current(String::new()),
            ..Default::default()
        }
    }
}

// Short TTL: the Commits list is only built while a commits / expanded-git
// section is on screen, and a `git log -80` is cheap, so a tight window keeps
// the list close behind pane-driven commits without re-running git every wake.
// (Working-tree fields refresh every tick already; commits had lagged a further
// 30s on top — the most visible half of the "panel out of sync" report.)
const COMMIT_CACHE_TTL_SECS: i64 = 3;

fn commit_cache_needs_refresh(cache: Option<&(String, i64)>) -> bool {
    let Some((json, fetched_at)) = cache else {
        return true;
    };
    serde_json::from_str::<Vec<crate::panel::CommitRow>>(json).is_err()
        || thegn_core::util::now().saturating_sub(*fetched_at) >= COMMIT_CACHE_TTL_SECS
}

// Closed-summary staleness bound: the collapsed `commits` row shows the latest
// sha + subject from this cache; refreshing it only on a COLD miss left that
// row unboundedly stale (a commit made in a terminal pane never appeared until
// the section was opened). One `git log -80` a minute is cheap.
const COMMIT_SUMMARY_TTL_SECS: i64 = 60;

/// Whether to (re)build the commit list this pass. An on-screen Commits section
/// refreshes on the TTL; a `warm_git_summaries` pass (closed summary) reloads
/// on a cold miss or once its own (longer) TTL lapses. Pure — unit-tested.
fn commit_load_needed(commits_open: bool, cache: Option<&(String, i64)>) -> bool {
    if commits_open {
        commit_cache_needs_refresh(cache)
    } else {
        match cache {
            None => true,
            Some((_, fetched_at)) => {
                thegn_core::util::now().saturating_sub(*fetched_at) >= COMMIT_SUMMARY_TTL_SECS
            }
        }
    }
}

/// Whether to run the repo-global `branches_full` subprocess this pass. Same
/// shape as `commit_load_needed`: TTL refresh when the Branches section is on
/// screen, cold-miss-only when merely warming a closed summary. Pure.
fn branch_fetch_needed(
    want: bool,
    branches_open: bool,
    cached_age: Option<std::time::Duration>,
    ttl: std::time::Duration,
    last_failure_age: Option<std::time::Duration>,
) -> bool {
    if !want {
        return false;
    }
    if last_failure_age.is_some_and(|age| age < ttl) {
        return false;
    }
    if branches_open {
        crate::branch_cache::should_refetch(cached_age, ttl)
    } else {
        cached_age.is_none()
    }
}

const BRANCH_FAILURE_CACHE_CAPACITY: usize = 256;

fn branch_failure_cache()
-> &'static std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, Instant>> {
    static FAILURES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, Instant>>,
    > = std::sync::OnceLock::new();
    FAILURES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn branch_failure_age(root: &Path, now: Instant) -> Option<Duration> {
    branch_failure_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(root)
        .map(|failed_at| now.saturating_duration_since(*failed_at))
}

fn record_branch_failure(root: &Path, now: Instant) {
    let mut failures = branch_failure_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    failures.retain(|_, failed_at| {
        now.saturating_duration_since(*failed_at) < crate::branch_cache::BRANCH_CACHE_TTL
    });
    if !failures.contains_key(root)
        && failures.len() >= BRANCH_FAILURE_CACHE_CAPACITY
        && let Some(oldest) = failures
            .iter()
            .min_by_key(|(_, failed_at)| **failed_at)
            .map(|(path, _)| path.clone())
    {
        failures.remove(&oldest);
    }
    failures.insert(root.to_path_buf(), now);
}

fn clear_branch_failure(root: &Path) {
    branch_failure_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(root);
}

fn branch_refs_failure_cache()
-> &'static std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, Instant>> {
    static FAILURES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, Instant>>,
    > = std::sync::OnceLock::new();
    FAILURES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn branch_refs_in_backoff(root: &Path, now: Instant) -> bool {
    branch_refs_failure_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(root)
        .is_some_and(|failed_at| {
            now.saturating_duration_since(*failed_at) < crate::branch_cache::BRANCH_CACHE_TTL
        })
}

fn record_branch_refs_failure(root: &Path, now: Instant) {
    let mut failures = branch_refs_failure_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    failures.retain(|_, failed_at| {
        now.saturating_duration_since(*failed_at) < crate::branch_cache::BRANCH_CACHE_TTL
    });
    if failures.len() >= BRANCH_FAILURE_CACHE_CAPACITY
        && !failures.contains_key(root)
        && let Some(oldest) = failures
            .iter()
            .min_by_key(|(_, failed_at)| **failed_at)
            .map(|(path, _)| path.clone())
    {
        failures.remove(&oldest);
    }
    failures.insert(root.to_path_buf(), now);
}

fn clear_branch_refs_failure(root: &Path) {
    branch_refs_failure_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(root);
}

/// Resolve the visible load state for the demand-fetched branch list.
pub(crate) fn branch_list_load(
    need_fetch: bool,
    fetched: Option<&Result<Vec<thegn_core::gitrefs::BranchInfo>, String>>,
    has_cache: bool,
    in_backoff: bool,
) -> crate::panel::gitui::DocLoad {
    use crate::panel::gitui::DocLoad;

    if has_cache || matches!(fetched, Some(Ok(_))) {
        DocLoad::Ready
    } else if let Some(Err(error)) = fetched {
        DocLoad::Failed(
            error
                .lines()
                .next()
                .unwrap_or("branch list failed")
                .to_string(),
        )
    } else if !need_fetch && in_backoff {
        DocLoad::Failed("branch list unavailable; retrying".to_string())
    } else {
        DocLoad::Pending
    }
}

pub(crate) fn branch_refs_load(failed: Option<&String>) -> Option<crate::panel::gitui::DocLoad> {
    failed.map(|error| {
        crate::panel::gitui::DocLoad::Failed(
            error
                .lines()
                .next()
                .unwrap_or("typed ref list failed")
                .to_string(),
        )
    })
}

/// Apply a repo-wide branch refresh, preserving last-known-good shared cache
/// contents on failure and throttling repeated failed subprocesses per repo.
fn apply_branch_refresh(
    root: Option<&Path>,
    need_fetch: bool,
    fetch_generation: Option<u64>,
    fetched: Option<std::result::Result<Vec<thegn_core::gitrefs::BranchInfo>, String>>,
    cached: Option<Vec<thegn_core::gitrefs::BranchInfo>>,
) -> Vec<thegn_core::gitrefs::BranchInfo> {
    if need_fetch {
        match fetched {
            Some(Ok(branches)) => {
                if let Some(root) = root {
                    if let Some(generation) = fetch_generation {
                        crate::branch_cache::put_if_current(root, branches.clone(), generation);
                    } else {
                        crate::branch_cache::put(root, branches.clone());
                    }
                    clear_branch_failure(root);
                }
                branches
            }
            Some(Err(error)) => {
                tracing::debug!(target: "thegn::hydrate", %error, "branch refresh failed; keeping cached observation");
                if let Some(root) = root {
                    record_branch_failure(root, Instant::now());
                }
                cached.unwrap_or_default()
            }
            None => cached.unwrap_or_default(),
        }
    } else {
        cached.unwrap_or_default()
    }
}

/// The change print at which each worktree's commit cache last refreshed (see
/// the gate in `build_panel`).
static COMMITS_SEEN: crate::diff_watch::Seen = crate::diff_watch::Seen::new();

fn refresh_commit_cache(db: &thegn_core::db::Db, session: &crate::session::Session) -> bool {
    let cwd = active_tab_path(session);
    // Read BEFORE the `git log`: an event during it leaves the mark stale, so the
    // next pass refreshes again.
    let print = crate::diff_watch::current_print(&cwd);
    let refreshed = refresh_commit_cache_inner(db, session);
    if refreshed {
        COMMITS_SEEN.mark(&cwd, print);
    }
    refreshed
}

fn refresh_commit_cache_inner(db: &thegn_core::db::Db, session: &crate::session::Session) -> bool {
    use thegn_core::remote::GitLoc;
    use thegn_svc::git::{CliGit, GitBackend};

    let cwd = active_tab_path(session);
    if !cwd.is_dir() {
        return false;
    }
    let loc = git_loc_from_hydration_db(db, &cwd);
    let rows = match CliGit.log_commits(&loc, 80) {
        Ok(rows) => rows,
        Err(_) => {
            // Distinguish "no commits yet" (unborn HEAD — `git log` exits 128
            // on a fresh `git init`) from a transient failure: write an EMPTY
            // cache row for the former so the section renders "no commits"
            // instead of spinning "loading commits…" forever while respawning
            // a doomed `git log` every tick. A transient failure leaves the
            // cache alone (stale beats blank).
            let unborn = loc
                .git_out(&["rev-parse", "--verify", "HEAD"])
                .is_none_or(|s| s.trim().is_empty());
            if unborn {
                return db
                    .put_commit_cache(&GitLoc::worktree_cache_key(&cwd), "[]")
                    .is_ok();
            }
            return false;
        }
    };
    let mut rows: Vec<crate::panel::CommitRow> = rows
        .into_iter()
        .map(|c| crate::panel::CommitRow {
            sha: c.sha,
            short: c.short,
            subject: c.subject,
            author: c.author,
            date: c.date,
            refs: c.refs,
            parents: c.parents,
        })
        .collect();
    if let Ok(Some((json, _))) = db.get_commit_cache(&GitLoc::worktree_cache_key(&cwd))
        && let Ok(cached) = serde_json::from_str::<Vec<crate::panel::CommitRow>>(&json)
        && cached.first().map(|row| &row.sha) == rows.first().map(|row| &row.sha)
        && cached.len() > rows.len()
    {
        let mut known: std::collections::HashSet<String> =
            rows.iter().map(|row| row.sha.clone()).collect();
        rows.extend(
            cached
                .into_iter()
                .filter(|row| known.insert(row.sha.clone())),
        );
    }
    serde_json::to_string(&rows)
        .ok()
        .and_then(|json| {
            db.put_commit_cache(&GitLoc::worktree_cache_key(&cwd), &json)
                .ok()
        })
        .is_some()
}

/// Whether a freshly-fetched PR panel state is DEFINITIVE — i.e. an authoritative
/// answer worth persisting to the `pr_cache`, as opposed to a transient failure
/// (`Error`/`Offline`/`RateLimited`) that must never overwrite a good cached row.
/// `Pr`/`NoPr`/`NotAuthenticated`/`NoGh` are all real answers about the PR/auth
/// state; the transient trio are network/quota blips. Pure, so it's unit-tested.
fn pr_state_is_definitive(state: &thegn_core::forge::model::PanelState) -> bool {
    use thegn_core::forge::model::PanelState;
    !matches!(
        state,
        PanelState::Error { .. } | PanelState::Offline | PanelState::RateLimited
    )
}

/// Whether a cached `PrPanel` still describes this worktree's checkout. The
/// row is keyed by worktree only, so it is checked against:
/// - the worktree it was fetched for (drops rows written under the old
///   colliding sandbox-path key);
/// - the branch — a checkout leaves the old branch's PR in the row until the
///   next successful fetch;
/// - the repo `origin` names now — a changed remote leaves the old repo's PR.
///
/// Missing origin, branch, or source stamp is a cache miss. Pure.
fn cached_pr_applies(
    cached: &thegn_core::forge::model::PrPanel,
    cache_key: &str,
    loc_path: &str,
    branch: &str,
    current: Option<&thegn_core::forge::checkout::ForgeCheckoutScope>,
) -> bool {
    let Some(current) = current else {
        return false;
    };
    let same_worktree = cached.worktree == cache_key || cached.worktree == loc_path;
    same_worktree
        && cached.branch == branch
        && branch == current.branch
        && cached.source_scope.as_ref() == Some(current)
        && match &cached.state {
            thegn_core::forge::model::PanelState::Pr(pr) => {
                pr.head_ref_name == branch
                    && thegn_core::forge::model::pr_url_in_repo_identity(&pr.url, &current.base)
            }
            _ => true,
        }
}

#[cfg(test)]
mod canonical_pr_hydration_tests {
    use super::cached_pr_applies;
    use thegn_core::forge::model::{PanelState, PrPanel, PrStatus};
    use thegn_core::remote::GitLoc;

    #[test]
    #[expect(clippy::disallowed_methods, reason = "test fixture git command")]
    fn matching_pr_published_for_canonical_branch_passes_hydration_checks() {
        let root = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let status = thegn_core::util::git_cmd(root.path())
                .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed: {status}");
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "hydrate-test"]);
        git(&["config", "user.email", "hydrate@example.invalid"]);
        std::fs::write(root.path().join("README"), "topic\n").unwrap();
        git(&["add", "README"]);
        git(&["commit", "-qm", "topic"]);
        git(&["branch", "-M", "topic"]);
        git(&["tag", "topic"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/fork/widget.git",
        ]);
        git(&[
            "remote",
            "add",
            "upstream",
            "https://github.com/org/widget.git",
        ]);
        git(&["config", "branch.topic.remote", "upstream"]);
        git(&["config", "branch.topic.pushRemote", "origin"]);
        let loc = GitLoc::Local(root.path().to_path_buf());
        let scope = thegn_core::forge::checkout::checkout_scope(&loc).unwrap();
        assert_eq!(scope.branch, "topic");
        let panel = PrPanel {
            state: PanelState::Pr(Box::new(PrStatus {
                number: 7,
                state: "OPEN".into(),
                url: "https://github.com/org/widget/pull/7".into(),
                head_ref_name: "topic".into(),
                ..Default::default()
            })),
            worktree: GitLoc::worktree_cache_key(root.path()),
            branch: scope.branch.clone(),
            fetched_at: 0,
            threads: Vec::new(),
            issues: Vec::new(),
            source_scope: Some(scope.clone()),
        };

        assert!(cached_pr_applies(
            &panel,
            &GitLoc::worktree_cache_key(root.path()),
            &loc.path(),
            &scope.branch,
            Some(&scope),
        ));
    }
}

/// Map the typed PR cache into the panel's pr/checks/threads/issues fields.
fn apply_pr_cache(panel: &mut crate::panel::PanelData, cached: thegn_core::forge::model::PrPanel) {
    use thegn_core::forge::model::{Bucket, PanelState, check_bucket};
    let now = thegn_core::util::now();
    match cached.state {
        PanelState::Pr(pr) => {
            panel.pr = Some(crate::panel::PrSummary {
                number: pr.number,
                title: pr.title.clone(),
                state: pr.state.clone(),
                url: pr.url.clone(),
                is_draft: pr.is_draft,
                review_decision: pr.review_decision.clone(),
            });
            panel.pr_base = pr.base_ref_name.clone();
            panel.pr_head_oid = pr.head_ref_oid.clone();
            panel.pr_mergeable = pr.mergeable.clone();
            panel.pr_merge_state = pr.merge_state_status.clone();
            panel.checks = pr
                .status_check_rollup
                .iter()
                .map(|c| crate::panel::CheckLine {
                    name: c.name.clone(),
                    state: match check_bucket(c) {
                        Bucket::Pass => crate::panel::CheckState::Pass,
                        Bucket::Fail => crate::panel::CheckState::Fail,
                        Bucket::Pending => crate::panel::CheckState::Pending,
                    },
                    duration_secs: c.duration_secs(now),
                    details_url: c.details_url.clone(),
                })
                .collect();
        }
        PanelState::NoGh => panel.pr_note = Some("gh CLI not installed".into()),
        PanelState::NotAuthenticated => panel.pr_note = Some("gh not authenticated".into()),
        PanelState::NoPr => panel.pr_note = Some("no pull request".into()),
        PanelState::RateLimited => panel.pr_note = Some("GitHub rate limited".into()),
        PanelState::Offline => panel.pr_note = Some("GitHub unreachable".into()),
        PanelState::Error { message } => panel.pr_note = Some(message),
    }
    panel.threads = cached.threads;
    panel.issues = cached.issues;
}

/// The header's "resolved X/Y" denominator: the first-seen unresolved count
/// of the current merge, persisted per worktree and cleared when the merge
/// ends. `None` (no bar) until a count is known.
fn merge_total(
    db: &thegn_core::db::Db,
    worktree: &str,
    in_merge: bool,
    unresolved: usize,
) -> Option<usize> {
    let key = format!("merge_total:{worktree}");
    if !in_merge {
        let _ = db.set_ui_state("panel", &key, ""); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
        return None;
    }
    let stored = db
        .get_ui_state("panel", &key)
        .ok()
        .flatten()
        .and_then(|v| v.parse::<usize>().ok());
    match stored {
        Some(total) if total >= unresolved.max(1) => Some(total),
        _ if unresolved > 0 => {
            let _ = db.set_ui_state("panel", &key, &unresolved.to_string()); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
            Some(unresolved)
        }
        other => other,
    }
}

/// The first-frame status line: a few orienting chords plus the build stamp.
///
/// Chords resolve through the keymap registry (each action's `hint` supplies
/// the label), so a rebind is reflected here instead of leaving a wrong chord
/// on the very first thing a user reads. An action with no binding is dropped
/// rather than rendered stale.
pub(crate) fn startup_status_line(cfg: &thegn_core::config::Config) -> String {
    let mut parts: Vec<String> = Vec::new();
    for id in ["palette", "new-worktree", "switch-project", "quit"] {
        let (Some(chord), Some(spec)) = (
            crate::keymap::chord_hint_for(cfg, id),
            crate::keymap::action_spec(id),
        ) else {
            continue;
        };
        parts.push(format!("{chord} {}", spec.hint));
    }
    format!(
        "{}  [build {}]",
        parts.join("   "),
        crate::e2e_freeze::build_stamp()
    )
}

/// The tab-bar chip triple `(placement kind, placement label, backend)` shown
/// while the active worktree's environment selection cannot be read. `None`
/// when the read succeeded, or when no non-local `[env.*]` is configured (the
/// only possible environment is then local, so the default chips are true).
pub(crate) fn unreadable_env_chips(
    cfg: &thegn_core::config::Config,
    error: Option<&str>,
) -> Option<(Option<String>, Option<String>, String)> {
    let error = error?;
    if !cfg
        .env
        .values()
        .any(|e| e.placement != thegn_core::config::PlacementMode::Local)
    {
        return None;
    }
    Some((
        Some("env?".to_string()),
        Some(format!("environment selection unreadable: {error}")),
        String::new(),
    ))
}

/// Build the chrome model from the resurrected session + the current worktree's
/// git state (best-effort — the host stays up even with no repo / no DB). This
/// is the in-process data flow the chrome relies on: read core + svc directly,
/// no daemon round-trip. This can be slow on large repos, so launch calls it on a background
/// worker after the first frame is already possible.
pub(crate) fn build_model(
    session: &crate::session::Session,
    db: &thegn_core::db::Db,
    hints: HydrateHints,
) -> FrameModel {
    use thegn_core::remote::GitLoc;

    // Every complete model build is covered, including the post-commit resend.
    // Scoped child threads have a distinct ledger; no parent CPU is double-counted.
    let _cpu = crate::perf::measure(crate::perf::Subsys::Hydrate);
    let t0 = std::time::Instant::now();
    let cwd = active_tab_path(session);
    let loc = git_loc_from_hydration_db(db, &cwd);
    // Keep the worktree tag with this model instead of publishing it through a
    // process-wide value that another pane's hydration could overwrite.
    let mut hints = hints;
    hints.scope.active_wt_tag = thegn_core::log_trace::wt_slug(&cwd);

    // Single layered-config load reused for notification priority + tasks below
    // (CLI overrides + DB-defined hosts included — see `load_hydration_config`).
    let config_t0 = crate::perf::enabled().then(std::time::Instant::now);
    let app_cfg = load_hydration_config();
    let config_us = config_t0.map(|t| t.elapsed().as_micros() as u64);
    // Mirror the active repo's merged-worktree grace period for the merge
    // section's countdown. Resolved per-repo (so a `[workspace.<slug>]` override
    // counts) and zeroed under any `on_landed` without a grace period, which the
    // renderer reads as "no countdown".
    crate::panel::scope::set_merged_ttl_secs(
        crate::integrate::main_checkout(&cwd)
            .map(|root| app_cfg.repo_merge_queue(&root))
            .filter(|mq| mq.on_landed == thegn_core::config::OnLanded::Expire)
            .map_or(0, |mq| mq.merged_ttl_secs),
    );
    let alert_kinds = app_cfg.notifications.alert_kind_names();
    let counted_kinds = app_cfg.notifications.counted_unread_kind_names();

    let sidebar_t0 = crate::perf::enabled().then(std::time::Instant::now);
    let mut sidebar_workspaces = workspace_list(session, Some(db));
    let active_sidebar_worktree = session.active_group().map(|group| group.path.clone());
    let live_sidebar_agents: std::collections::HashSet<String> =
        crate::agent_output::snapshot_live_agents()
            .into_iter()
            .collect();
    let (sidebar_db_worktrees, branch_observations) = db_worktree_list_with_snapshot_scoped(
        db,
        &app_cfg,
        active_sidebar_worktree.as_deref(),
        &live_sidebar_agents,
        false,
    );
    // Recover lost repo paths before querying folders: folder rows are keyed by
    // the same repo root and otherwise remain hidden for this pass.
    heal_workspace_paths(&mut sidebar_workspaces, &sidebar_db_worktrees, session);
    let workspace_envs = crate::wizard::workspace_envs(
        db,
        sidebar_workspaces
            .iter()
            .map(|(_, _, _, repo)| repo.as_str()),
    );
    let zone_catalog = ZoneCatalog::read(db);
    let sidebar_db_terminals = crate::hydrate_terminal::sidebar_terminals(db);
    // One-shot at process start: collapse any stale running/active activity dot
    // (a session killed mid-run) to a settled state before the sidebar first
    // paints, so a phantom forever-running dot never survives resurrection. The
    // live FSM re-derives the true state from fresh CPU deltas on the next poll.
    {
        use std::sync::Once;
        static RESTORE_COERCE: Once = Once::new();
        RESTORE_COERCE.call_once(|| {
            let grace_ms = app_cfg.session.restore_grace_secs.saturating_mul(1000);
            thegn_core::activity::coerce_stale_states(grace_ms);
        });
    }
    let sidebar_status = collect_sidebar_status(
        session,
        db,
        &app_cfg,
        &alert_kinds,
        &counted_kinds,
        &app_cfg.lifecycle,
        &branch_observations,
    );
    let mut sidebar_status = sidebar_status;
    sidebar_status.zones = zone_catalog.clone();
    sidebar_status.zones_unpoliced = zone_catalog
        .by_repo
        .values()
        .filter(|name| !app_cfg.zone.contains_key(name.as_str()))
        .cloned()
        .collect();
    sidebar_status.lead_local = crate::lead::status::gather_local(&app_cfg, session);
    sidebar_status.lead = sidebar_status.lead_local.as_ref().map(|local| {
        thegn_core::lead_bar::bar_from_view(None, local, thegn_core::util::now_ms() / 1000)
    });
    let sidebar_us = sidebar_t0.map(|t| t.elapsed().as_micros() as u64);
    // Self-throttled housekeeping (network/DB on own threads): VPS leak reaper
    // + placement engine + hibernator (snapshot-then-destroy for idle VMs).
    let daemon_owns_maintenance =
        app_cfg.daemon.enabled && crate::daemon::daemon_socket_usable(&app_cfg.daemon);
    if !daemon_owns_maintenance {
        crate::vps_reaper::tick(&app_cfg);
        crate::fly_reaper::tick(&app_cfg);
        crate::vercel_reaper::tick(&app_cfg);
        crate::sprites_reaper::tick(&app_cfg);
        crate::worker_reaper::tick(&app_cfg);
    }
    crate::remote_health_sampler::tick(&app_cfg);
    crate::placement_flow::maintain_tick(&app_cfg);
    crate::hibernator::tick(session, &app_cfg);
    let loc_count = worktree_loc(db, &cwd, &app_cfg.loc);

    // Terse placement kind (ssh/mosh/k8s/<provider>) for the active worktree's
    // tab bar; pure config resolve, canonical repo_root from the sidebar list.
    // Key the DB lookups by the HOST worktree path (`cwd`), NOT `loc.path()`:
    // for a provider worktree `loc.path()` is the in-sandbox path, so the
    // host-path-keyed `worktrees` row (env pin, repo root) never matched and
    // the chip fell through to the local default env — rendering a bogus
    // `(bwrap)` backend chip on a machine0/sprite worktree.
    let active_path = cwd.to_string_lossy().into_owned();
    // Resolve the repo root the SAME way the loading splash + launch path do
    // (`db.repo_root_for` → `main_worktree`), not just the sidebar list: a
    // worktree that isn't in `sidebar_db_worktrees` yet (freshly created, still
    // provisioning) fell back to the worktree PATH as the repo root, so the
    // `effective_env`/workspace lookup below missed → env resolved to the LOCAL
    // default → a bogus `(bwrap)` backend chip on a provider (sprites/machine0)
    // worktree, diverging from the splash. Match the splash's resolution.
    let active_repo = sidebar_db_worktrees
        .iter()
        .find(|w| w.path == active_path)
        .map(|w| w.repo_path.clone())
        .or_else(|| db.repo_root_for(&active_path).ok().flatten())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            thegn_core::repo::main_worktree(std::path::Path::new(&active_path))
                .map(|p| p.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| active_path.clone());
    // Use the EFFECTIVE env selection (per-worktree override, else the
    // workspace default) — the same source the loading splash's
    // `agent::loading_context` uses. Reading raw `worktree_env` here missed the
    // workspace-default case: a worktree created under a workspace whose default
    // env is a provider (e.g. `sprites`) has no per-worktree row, so the tab bar
    // resolved it as Local — no `[sprites]` chip and a bogus `(bwrap)` chip —
    // while the splash correctly showed the provider placement. An unreadable
    // selection shows the `env?` chip, see `unreadable_env_chips`.
    let selection = db.effective_env_selection(&active_path, &active_repo);
    let selection_error: Option<String> =
        selection.as_ref().err().map(|error| format!("{error:#}"));
    let selected = selection.unwrap_or_default();
    let mut active_env = app_cfg.resolve_env(
        std::path::Path::new(&active_repo),
        &loc,
        std::path::Path::new(&active_path),
        &selected,
    );
    if selection_error.is_none() {
        // Display only: an unreadable zone leaves the chips un-zoned, and the
        // launch path refuses on the same read.
        if let Err(error) =
            crate::handlers::repo_trust::apply_zone(db, &app_cfg, &active_path, &mut active_env)
        {
            tracing::warn!(target: "thegn::config_trust", "{error:#}");
        }
    }
    // A provider env whose CONTENT resolved local has degraded to the host
    // (provider unavailable + `failover`, or a stale remote location healed back
    // to local — see the `should_heal_degraded_location` heal on open). A healthy
    // provider always persists a `GitLoc::Provider`, so `loc == Local` for a
    // provider env is the durable "runs on the host" signal. Suppress the
    // placement chip entirely: don't claim the pane is on the provider when it is
    // really on the host. (ssh/k8s with `data=sync`/sshfs also keep content local
    // yet run remote, so gate on `is_provider()` — not "any non-local placement".)
    let loc_is_local = matches!(loc, GitLoc::Local(_));
    let degraded_to_host = active_env.placement.is_provider() && loc_is_local;
    let show_placement = !active_env.placement.is_local() && !degraded_to_host;
    let active_placement_kind = show_placement.then(|| active_env.placement.kind());
    let active_placement_label = show_placement.then(|| active_env.placement.label());
    let active_preview_ssh = match &active_env.placement {
        thegn_core::placement::Placement::Ssh(ssh) if show_placement => Some(ssh.clone()),
        _ => None,
    };

    let panel_t0 = crate::perf::enabled().then(std::time::Instant::now);
    let panel = build_panel_with_loc(&cwd, &loc, db, &hints, &app_cfg);
    let panel_us = panel_t0.map(|t| t.elapsed().as_micros() as u64);

    // Decorate the tab-bar placement chip with the backing host's readiness
    // (hosts-as-resources): `[ssh]` stays clean when the host is ready,
    // `[ssh ~<step>]` mid-provision, `[ssh !]` when it failed.
    let active_placement_kind = active_placement_kind.map(|kind| {
        let status = crate::host_ui::env_host_status(&app_cfg, &active_env.name, &panel.hosts);
        crate::host_ui::decorate_placement_kind(&kind, status.as_deref())
    });

    // Sandbox backend for the tab-bar `(backend)` chip; see `hydrate_terminal`.
    // For a REMOTE/provider placement the host `SandboxConfig` backend (e.g.
    // `bwrap`) is irrelevant — the sprite/provider IS the environment — and the
    // fallback that reads it produced a misleading `(bwrap)` chip next to the
    // sprite. The `[kind]` placement chip carries the environment instead.
    // Gate on the loc too: a worktree whose CONTENT lives remote (persisted
    // provider/ssh location) must never show a local backend chip, even when
    // env resolution degrades to Local (missing `[env.*]`, config drift).
    // (`loc_is_local` was bound above for the placement-chip degrade check.)
    if selection_error.is_none() && active_env.placement.is_local() && !loc_is_local {
        tracing::warn!(
            worktree = %active_path,
            env = %active_env.name,
            "worktree has a remote/provider location but its env resolved to a \
             local placement — check the worktree's env pin / [env.*] config"
        );
    }
    // A provider env that DEGRADED to the host runs in the host sandbox, so its
    // backend chip is the truthful one to show (the placement chip is already
    // suppressed above); blanking both left the degraded worktree
    // indistinguishable from a plain unsandboxed local one.
    let runs_on_host = (active_env.placement.is_local() || degraded_to_host) && loc_is_local;
    let active_sandbox_backend = if runs_on_host {
        crate::hydrate_terminal::active_backend(db, &loc.path(), active_env.sandbox.backend)
    } else {
        String::new()
    };
    let (active_placement_kind, active_placement_label, active_sandbox_backend) =
        match unreadable_env_chips(&app_cfg, selection_error.as_deref()) {
            Some(chips) => chips,
            None => (
                active_placement_kind,
                active_placement_label,
                active_sandbox_backend,
            ),
        };

    // A TERMINAL tab has no worktree path, so the `resolve_env` above resolved the
    // launch cwd's workspace/global `[sandbox] default_env` — which wrongly labeled
    // a plain local shell with the workspace's default provider env (e.g.
    // `machine0`). A terminal's env is its own connection + sandbox, so override
    // the tab-bar chip triple from its DB row.
    let (active_placement_kind, active_placement_label, active_sandbox_backend) = if session
        .active_group()
        .is_some_and(|g| g.kind == crate::session::GroupKind::Terminal)
    {
        let name = session.active_group().map(|g| g.name.as_str());
        let row = name.and_then(|n| sidebar_db_terminals.iter().find(|t| t.name == n));
        crate::hydrate_terminal::terminal_env(row)
    } else {
        (
            active_placement_kind,
            active_placement_label,
            active_sandbox_backend,
        )
    };

    tracing::debug!(
        target: "thegn::hydrate",
        build_model_ms = t0.elapsed().as_millis() as u64,
        config_us,
        sidebar_us,
        panel_us,
        diff_files = panel.files.len(),
        changes = panel.changes.len(),
        merging = panel.merge.is_some(),
        tracker_issues = panel.tracker_issues.len(),
        "model hydrated"
    );
    let (worktree, tabs, active_tab) = tab_strip(session);
    let container_key = thegn_core::remote::GitLoc::worktree_cache_key(&cwd);
    let (container_events, timeline) = active_container_views(|limit| {
        db.container_events(&container_key, limit)
            .unwrap_or_default()
    });
    FrameModel {
        worktree,
        tabs,
        active_tab,
        sidebar_workspaces,
        workspace_envs,
        zone_catalog,
        // The view feed owns the sidebar's registry rows and folders. Keep
        // these tree inputs empty until its first complete daemon snapshot;
        // the DB rows above remain local hydration inputs for status and
        // workspace recovery only.
        sidebar_db_worktrees: Vec::new(),
        sidebar_db_folders: Vec::new(),
        sidebar_db_terminals,
        disk_warn_threshold_gb: app_cfg.disk.warn_threshold_gb,
        procs_disabled: !app_cfg.monitor.processes,
        layout_hints_off: !app_cfg.panel.layout_hints,
        context_hints_off: !app_cfg.panel.context_hints,
        active_worktree_disk: sidebar_status
            .disk_sizes
            .get(cwd.to_string_lossy().as_ref())
            .map(|&(total, _)| total.max(0) as u64),
        sidebar_status,
        loc: loc_count,
        // Host-path identity, never `loc.path()`: a provider worktree's
        // in-sandbox path (`/workspace`) is shared by every provider worktree,
        // so both the container name and the audit-event key collided.
        active_container_name: thegn_core::sandbox::container_name_for_config_profile(
            &thegn_core::remote::GitLoc::worktree_cache_key(&cwd),
            &hints.profile,
        ),
        active_sandbox_backend,
        active_sandbox_profile_pin: selected.profile.map(|profile| profile.as_str().to_string()),
        active_sandbox_profile: session
            .active_group()
            .filter(|group| group.kind != crate::session::GroupKind::Terminal)
            .map(|_| active_env.sandbox.profile),
        active_placement_kind,
        active_placement_label,
        active_preview_ssh: active_preview_ssh.filter(|_| {
            session
                .active_group()
                .is_some_and(|g| g.kind != crate::session::GroupKind::Terminal)
        }),
        // containers is populated by the dedicated container refresh ticker
        // (run.rs) rather than inline here, to avoid blocking model hydration
        // on `podman ps` subprocess calls.
        containers: vec![],
        container_events,
        // Unified timeline: sandbox audit events, newest-first. A small
        // off-loop read on the hydration thread (never the event loop).
        timeline,
        panel,
        panel_focused: false,
        // `thegn open` mailbox: claim-and-delete on this hydration pass;
        // tolerates a DB missing the table (unmerged parallel-branch schema).
        intents: db.take_intents("focus_workspace").unwrap_or_default(),
        // `open --preset` mailbox: same claim-and-delete + missing-table tolerance.
        preset_intents: db.take_intents("launch_preset").unwrap_or_default(),
        // `sessions.open --adopt` mailbox: claim-and-delete every pending row
        // (drain-all, NOT last-wins — a fan-out expects one pane per row). The
        // loop applies the fresh ones and drops anything stale; see
        // `run.rs`'s adopt drain for the age cutoff and why it exists.
        adopt_intents: db.take_intents("adopt_session").unwrap_or_default(),
        // `editor.open` mailbox: claim every queued handoff off-loop. The
        // compositor revalidates each target against the fresh sidebar model
        // before dispatching it; malformed/stale rows are deliberately dropped.
        open_editor_intents: db.take_intents("open_editor").unwrap_or_default(),
        // `status` is loop-owned (`handlers::status_line`); never seeded here.
        accent: thegn_core::theme::TEAL.to_string(),
        connectivity: thegn_core::connectivity::current(),
        ..Default::default()
    }
}

/// Container events the panel lists for the active worktree.
const ACTIVE_CONTAINER_EVENT_ROWS: usize = 10;
/// Sandbox audit events folded into the active worktree's timeline.
const ACTIVE_TIMELINE_ROWS: usize = 20;

/// The active worktree's recent container events and its timeline, from ONE
/// newest-first read. `container_events` orders by `(ts, id)` descending, so
/// the shorter list is a prefix of the longer read; querying the table twice
/// per model build fetched the same rows again.
fn active_container_views(
    read: impl FnOnce(usize) -> Vec<thegn_core::models::ContainerEvent>,
) -> (
    Vec<thegn_core::models::ContainerEvent>,
    Vec<thegn_core::models::TimelineEvent>,
) {
    let mut events = read(ACTIVE_TIMELINE_ROWS.max(ACTIVE_CONTAINER_EVENT_ROWS));
    let timeline = thegn_core::models::merge_timeline(&events, ACTIVE_TIMELINE_ROWS);
    events.truncate(ACTIVE_CONTAINER_EVENT_ROWS);
    (events, timeline)
}

fn cache_panel_git_snapshot(
    cwd: &std::path::Path,
    key: Option<crate::panel_git_cache::PanelKey>,
    cached_reads: bool,
    reads_ok: bool,
    mut reads: crate::panel_git_cache::GitReads,
    stash_count: anyhow::Result<usize>,
) -> usize {
    reads.stash_count = match stash_count {
        Ok(count) => Some(count),
        Err(error) => {
            tracing::debug!(%error, "stash count unavailable for panel snapshot");
            None
        }
    };
    let stash_count = reads.stash_count.unwrap_or_default();
    if let Some(key) = key
        && !cached_reads
        && reads_ok
    {
        crate::panel_git_cache::put(cwd, key, reads);
    }
    stash_count
}

/// Build change rows; `None` means the diff read failed, so non-submodule rows use `DiffCount::Unavailable`.
fn change_rows(
    status: &[thegn_svc::git::FileStatus],
    diff: Option<&[thegn_svc::git::DiffEntry]>,
    incoming: &std::collections::HashSet<String>,
) -> Vec<crate::panel::ChangeRow> {
    let Some(diff) = diff else {
        let mut rows = crate::panel::build_change_rows(status, &[], incoming);
        for row in &mut rows {
            if row.submodule.is_none() {
                row.count = thegn_svc::git::DiffCount::Unavailable;
            }
        }
        return rows;
    };
    crate::panel::build_change_rows(status, diff, incoming)
}

fn diff_read_unavailable(diff: &anyhow::Result<Vec<thegn_svc::git::DiffEntry>>) -> bool {
    diff.is_err()
}

fn stash_read_unknown(stash_count: &anyhow::Result<usize>) -> bool {
    stash_count.is_err()
}

fn reused_stash_count(stash_count: Option<usize>) -> anyhow::Result<usize> {
    stash_count.ok_or_else(|| anyhow::anyhow!("stash count unavailable in reused panel snapshot"))
}

#[cfg(test)]
thread_local! {
    /// Status rows `panel_diff_files` examined on this thread; pins the join
    /// to one pass over the porcelain list instead of one pass per diff entry.
    static PANEL_DIFF_STATUS_ROWS_VISITED: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Build diff files using the porcelain letter, `B` for binary, and `M` as the fallback.
///
/// The status list is indexed by path lazily, once the first non-binary entry
/// needs it (the first row for a path wins, as the old linear `find` did), so a
/// worktree with thousands of changed files costs O(entries + status) per panel
/// build instead of O(entries × status), and a binary-only or empty diff
/// allocates nothing and visits no status rows.
fn panel_diff_files(
    entries: &[thegn_svc::git::DiffEntry],
    status: &[thegn_svc::git::FileStatus],
) -> Vec<crate::panel::DiffFile> {
    let mut by_path: Option<std::collections::HashMap<&str, &thegn_svc::git::FileStatus>> = None;
    entries
        .iter()
        .map(|entry| {
            let status = if entry.binary {
                'B'
            } else {
                let by_path = by_path.get_or_insert_with(|| {
                    let mut index = std::collections::HashMap::with_capacity(status.len());
                    for file in status {
                        #[cfg(test)]
                        PANEL_DIFF_STATUS_ROWS_VISITED
                            .with(|visited| visited.set(visited.get() + 1));
                        index.entry(file.path.as_str()).or_insert(file);
                    }
                    index
                });
                if let Some(file) = by_path.get(entry.path.as_str()) {
                    if file.staged != ' ' && file.staged != '?' {
                        file.staged
                    } else if file.unstaged != ' ' {
                        file.unstaged
                    } else {
                        'M'
                    }
                } else {
                    'M'
                }
            };
            crate::panel::DiffFile {
                status,
                path: entry.path.clone(),
                added: entry.added,
                deleted: entry.deleted,
            }
        })
        .collect()
}

/// First line of `text`, capped at 120 chars (single-line reason for the UI).
fn first_line_capped(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(120)
        .collect()
}

fn ls_files_spawn_error(error: &str) -> String {
    format!("git ls-files failed: {}", first_line_capped(error))
}

/// Listing state from the fan-out result: `None` = not requested.
fn files_load_from(result: Option<Result<(), &String>>) -> crate::panel::gitui::DocLoad {
    use crate::panel::gitui::DocLoad;
    match result {
        None => DocLoad::Pending,
        Some(Ok(())) => DocLoad::Ready,
        Some(Err(reason)) => DocLoad::Failed(reason.clone()),
    }
}

fn ls_files_args(_remote: bool) -> &'static [&'static str] {
    &["ls-files", "-z", "--deduplicate"]
}

const MAX_TRACKED_FILE_RECORDS: usize = 100_000;
const MAX_TRACKED_FILE_PATH_BYTES: usize = 32 * 1024;
const MAX_TRACKED_FILE_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// Parse `git ls-files -z`. This panel currently exposes paths as UTF-8 JSON
/// strings, so reject unsupported native paths instead of replacing bytes and
/// accidentally joining two distinct files under one display identity.
fn tracked_files_from_ls_files(stdout: &[u8]) -> anyhow::Result<Vec<String>> {
    anyhow::ensure!(
        stdout.len() <= MAX_TRACKED_FILE_OUTPUT_BYTES,
        "git ls-files output exceeds the path-list byte limit"
    );
    if stdout.is_empty() {
        return Ok(Vec::new());
    }
    anyhow::ensure!(
        stdout.last() == Some(&0),
        "git ls-files returned a truncated NUL-framed path list"
    );

    let mut paths = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for record in stdout[..stdout.len() - 1].split(|byte| *byte == 0) {
        anyhow::ensure!(!record.is_empty(), "git ls-files returned an empty path");
        anyhow::ensure!(
            record.len() <= MAX_TRACKED_FILE_PATH_BYTES,
            "git ls-files path exceeds the path byte limit"
        );
        anyhow::ensure!(
            paths.len() < MAX_TRACKED_FILE_RECORDS,
            "git ls-files returned too many paths"
        );
        anyhow::ensure!(
            seen.insert(record),
            "git ls-files returned a duplicate path"
        );
        let path = std::str::from_utf8(record).map_err(|_| {
            anyhow::anyhow!(
                "git ls-files returned a non-UTF-8 path; this panel cannot represent it losslessly"
            )
        })?;
        paths.push(path.to_owned());
    }
    Ok(paths)
}

/// Run `git ls-files` through the shared process supervisor. It bounds process
/// lifetime and descendant pipe cleanup as well as captured stdout.
fn bounded_ls_files_output(loc: &thegn_core::remote::GitLoc) -> anyhow::Result<Vec<u8>> {
    let mut policy = thegn_core::git_run::GitPolicy::read(thegn_core::remote::GITLOC_READ_DEADLINE);
    policy.stdout_cap = MAX_TRACKED_FILE_OUTPUT_BYTES + 1;
    let cancel = std::sync::atomic::AtomicBool::new(false);
    match loc.git_run(ls_files_args(loc.is_remote()), &policy, &cancel) {
        thegn_core::git_run::GitOutcome::Ok(bytes)
            if bytes.len() <= MAX_TRACKED_FILE_OUTPUT_BYTES =>
        {
            Ok(bytes)
        }
        thegn_core::git_run::GitOutcome::Ok(_)
        | thegn_core::git_run::GitOutcome::OutputLimit(_) => {
            anyhow::bail!("git ls-files output exceeds the path-list byte limit")
        }
        thegn_core::git_run::GitOutcome::EmptyOk => Ok(Vec::new()),
        outcome => Err(anyhow::anyhow!(outcome.to_string())),
    }
}

/// Build just the right-side panel for a worktree directory. This is the
/// path-keyed core of model hydration: it touches only `cwd`/`db`/`hints`,
/// never the session, so a background task can warm a not-yet-focused
/// worktree's panel into the switch cache before the user lands on it.
pub(crate) fn build_panel(
    cwd: &std::path::Path,
    db: &thegn_core::db::Db,
    hints: &HydrateHints,
    app_cfg: &thegn_core::config::Config,
) -> crate::panel::PanelData {
    let loc = git_loc_from_hydration_db(db, cwd);
    build_panel_with_loc(cwd, &loc, db, hints, app_cfg)
}

fn git_loc_from_hydration_db(
    db: &thegn_core::db::Db,
    path: &std::path::Path,
) -> thegn_core::remote::GitLoc {
    let path = path.to_string_lossy();
    let location = db.location_for(path.as_ref()).ok().flatten();
    thegn_core::remote::GitLoc::from_db(path.as_ref(), location.as_deref())
}

fn build_panel_with_loc(
    cwd: &std::path::Path,
    loc: &thegn_core::remote::GitLoc,
    db: &thegn_core::db::Db,
    hints: &HydrateHints,
    app_cfg: &thegn_core::config::Config,
) -> crate::panel::PanelData {
    use thegn_core::remote::GitLoc;

    let panel_started = Instant::now();

    // A plain terminal has no Git metadata to read. Classify it once on the
    // blocking hydration worker so the many normal Git reads below do not turn
    // a non-repository into a wall of unavailable rows.
    if matches!(loc, GitLoc::Local(_)) && !local_repo_presence(cwd) {
        return crate::panel::PanelData {
            repo_presence: crate::panel::RepoPresence::NotARepo,
            ..Default::default()
        };
    }

    // Section-gate flags precomputed as plain `Copy` values so the fan-out
    // closures below never capture `&HydrateHints` (keeps them trivially `Send`).
    let want_log = hints.open == crate::panel::Section::Pr;
    let log_n = if hints.expanded { 12 } else { 6 };
    // The Full git frame shows every list, so any open git-family section at
    // Full hydrates branches + stashes too.
    let git_family_full = hints.expanded && hints.open.is_git_family();
    // The Branches summary (count + PR badges) needs the branch list, so warming
    // pulls it in too — but only from cache (see `need_branch_fetch` below, which
    // restricts the subprocess to a cold miss when merely warming).
    let want_branches = hints.open == crate::panel::Section::Branches
        || git_family_full
        || hints.warm_git_summaries;
    let want_stashes = hints.open == crate::panel::Section::Stash || git_family_full;
    let want_lsfiles = hints.open == crate::panel::Section::Files;
    // When the Branches section is actually open (or the full git frame is up),
    // keep the TTL refresh; when only warming a closed summary, fetch solely on a
    // cold cache miss so the ticker never re-runs `branches_full` every 5s.
    let branches_open = hints.open == crate::panel::Section::Branches || git_family_full;

    // Branches are repo-global (all worktrees share the same ref store), so the
    // heavy `branches_full` subprocess runs at most once per repo and is shared
    // across every tab via `branch_cache`. Only compute the repo root / consult
    // the cache when a section actually needs the list. The one per-worktree
    // field, `is_head`, is recomputed below from this worktree's canonical HEAD ref.
    let repo_root = want_branches
        .then(|| thegn_core::repo::main_worktree(cwd).unwrap_or_else(|| cwd.to_path_buf()));
    let cached_branches = repo_root.as_deref().and_then(crate::branch_cache::get);
    let cached_branch_refs = repo_root.as_deref().and_then(crate::branch_cache::get_refs);
    let failure_age = repo_root
        .as_deref()
        .and_then(|root| branch_failure_age(root, Instant::now()));
    let need_branch_fetch = branch_fetch_needed(
        want_branches,
        branches_open,
        cached_branches.as_ref().map(|(_, age)| *age),
        crate::branch_cache::BRANCH_CACHE_TTL,
        failure_age,
    );
    let need_branch_refs_fetch = branches_open
        && crate::branch_cache::should_refetch(
            cached_branch_refs.as_ref().map(|(_, age)| *age),
            crate::branch_cache::BRANCH_CACHE_TTL,
        )
        && repo_root
            .as_deref()
            .is_none_or(|root| !branch_refs_in_backoff(root, Instant::now()));
    let branch_fetch_generation = need_branch_fetch.then(crate::branch_cache::generation);

    // THE-718: `status`, `diff HEAD` (+ its entity summary) and the stash count
    // are a pure function of the worktree and its git dir. While a live diff
    // watcher vouches for this path (`diff_watch::current_print`), the last
    // snapshot is reused until its change print moves instead of forking git on
    // every tick. The print is read BEFORE the reads, so an event landing during
    // them leaves the stored snapshot stale and the next pass re-derives it.
    // No watcher for the path (background warm, remote loc, incomplete or
    // withdrawn registration) means no print and exactly today's behaviour.
    // The watcher covers the repo, not `$HOME`: the global layer (system/global
    // config, the global excludes file) is folded into the key, and a layer that
    // cannot be fingerprinted means no snapshot at all.
    let watch_print = matches!(loc, GitLoc::Local(_))
        .then(|| crate::diff_watch::current_print(cwd))
        .flatten()
        .zip(thegn_core::git_memo::global_git_print(cwd));
    let cached_reads = watch_print.and_then(|k| crate::panel_git_cache::get(cwd, k));
    let reads_ok = std::sync::atomic::AtomicBool::new(true);
    let diff_files_calls = std::sync::atomic::AtomicUsize::new(0);

    // Fan the independent, read-only git reads out across scoped threads: each
    // clones the shared read-engine handle, borrows `&loc` (read-only; `git -C` so
    // no chdir hazard) and applies the SAME error fallback inline, so a join
    // yields an already-defaulted value and `PanelData` is field-for-field
    // identical to the serial version. This collapses the sum of the git
    // subprocess latencies to roughly the slowest single one. No DB access in
    // here (`Db` is not `Send`); the DB-backed joins run after the scope.
    let t_git = std::time::Instant::now();
    let (
        branch,
        head_ref,
        diff_entries,
        diff_ok,
        entities,
        status,
        ahead_behind,
        merge_info,
        stash_count,
        log,
        fetched_branches,
        fetched_branch_refs,
        stashes_raw,
        ls_files,
        incoming,
    ) = std::thread::scope(|s| {
        // Raw `Result`s (branch/ahead/merge) merged post-scope: `panel_header_cache`.
        let h_branch = s.spawn(|| {
            let _cpu = crate::perf::measure(crate::perf::Subsys::HydrateChild);
            let git = crate::git_handle::get();
            (
                git.current_branch(loc).map_err(|_| ()),
                want_branches
                    .then(|| git.current_branch_ref(loc).ok().flatten())
                    .flatten(),
            )
        });
        // diff + the semantic entity summary share the diff result and need only
        // `loc`, so they ride one thread (entity parsing is CPU, kept off the rest).
        let h_diff = s.spawn(|| {
            if let Some(c) = &cached_reads {
                return (c.diff_entries.clone(), c.entities.clone(), true);
            }
            let _cpu = crate::perf::measure(crate::perf::Subsys::HydrateChild);
            diff_files_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let diff = crate::git_handle::get().diff_files(loc, "HEAD");
            if diff.is_err() {
                reads_ok.store(false, std::sync::atomic::Ordering::Relaxed);
            }
            let diff_ok = !diff_read_unavailable(&diff);
            let mut entries = diff.unwrap_or_default();
            if matches!(loc, GitLoc::Local(_)) {
                entries.retain(|entry| !crate::git_watch::is_panel_excluded_rel(&entry.path));
            }
            let entities = crate::hydrate_semantic::compute_entity_summary(loc, &entries);
            (entries, entities, diff_ok)
        });
        let h_status = s.spawn(|| {
            if let Some(c) = &cached_reads {
                return Ok(c.status.clone());
            }
            let _cpu = crate::perf::measure(crate::perf::Subsys::HydrateChild);
            let status = crate::git_handle::get().status(loc);
            if status.is_err() {
                reads_ok.store(false, std::sync::atomic::Ordering::Relaxed);
            }
            let mut status = status.map_err(|_| ())?;
            if matches!(loc, GitLoc::Local(_)) {
                status.retain(|entry| !crate::git_watch::is_panel_excluded_rel(&entry.path));
            }
            Ok(status)
        });
        let h_ahead = s.spawn(|| {
            let _cpu = crate::perf::measure(crate::perf::Subsys::HydrateChild);
            crate::git_handle::get().ahead_behind(loc).map_err(|_| ())
        });
        // While a merge/rebase is live, the working tree/index carries the whole
        // incoming diff staged, so the changes list is dominated by files the
        // *merge* brings in, not the user's own edits. Compute the incoming path
        // set (files that differ on the incoming side since the merge base:
        // `git diff HEAD...<HEAD-ref>`) so `build_change_rows` can tag and group
        // them apart. Empty (and near-free) outside a merge. One `merge_state`
        // probe feeds both the banner and the incoming set (THE-718: it used to
        // run twice per hydration).
        let h_merge = s.spawn(|| {
            let _cpu = crate::perf::measure(crate::perf::Subsys::HydrateChild);
            let merge = crate::git_handle::get().merge_state(loc);
            let incoming = match &merge {
                Ok(Some(mi)) => {
                    diff_files_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    crate::git_handle::get()
                        .diff_files(loc, &format!("HEAD...{}", mi.kind.head_ref()))
                        .map(|entries| {
                            entries
                                .into_iter()
                                .map(|entry| entry.path)
                                .collect::<std::collections::HashSet<String>>()
                        })
                        .map_err(|_| ())
                }
                Ok(None) => Ok(std::collections::HashSet::new()),
                Err(_) => Err(()),
            };
            (merge.map_err(|_| ()), incoming)
        });
        let h_stash_count = s.spawn(|| {
            if let Some(c) = &cached_reads {
                return reused_stash_count(c.stash_count);
            }
            let _cpu = crate::perf::measure(crate::perf::Subsys::HydrateChild);
            crate::git_handle::get().stash_count(loc)
        });
        // Section-gated heavy reads: spawned only when their section is open, so
        // an idle panel pays nothing. The branch PR-badge join is DB-backed and
        // stays on the main thread below; only the raw `branches_full` runs here.
        let h_log = want_log.then(|| {
            s.spawn(|| {
                let _cpu = crate::perf::measure(crate::perf::Subsys::HydrateChild);
                crate::git_handle::get()
                    .log_graph(loc, log_n)
                    .map_err(|_| ())
            })
        });
        // Only re-run the subprocess on a repo-cache miss/stale; a warm entry
        // from another tab (or an earlier hydration) is reused verbatim below.
        let h_branches = need_branch_fetch.then(|| {
            s.spawn(|| {
                let _cpu = crate::perf::measure(crate::perf::Subsys::HydrateChild);
                crate::git_handle::get()
                    .branches_full(loc)
                    .map_err(|error| error.to_string())
            })
        });
        let h_branch_refs = need_branch_refs_fetch.then(|| {
            s.spawn(|| {
                let _cpu = crate::perf::measure(crate::perf::Subsys::HydrateChild);
                crate::git_handle::get()
                    .branch_refs(loc)
                    .map_err(|error| error.to_string())
            })
        });
        let h_stashes = want_stashes.then(|| {
            s.spawn(|| {
                let _cpu = crate::perf::measure(crate::perf::Subsys::HydrateChild);
                crate::git_handle::get().stash_list(loc).map_err(|error| {
                    error
                        .to_string()
                        .lines()
                        .next()
                        .unwrap_or("stash list failed")
                        .to_string()
                })
            })
        });
        // off-loop: build_panel only runs on hydration workers
        // (spawn_model_hydration / spawn_panel_prefetch spawn_blocking).
        let h_ls = want_lsfiles.then(|| {
            s.spawn(|| {
                let _cpu = crate::perf::measure(crate::perf::Subsys::HydrateChild);
                match bounded_ls_files_output(loc) {
                    Err(error) => {
                        let message = error.to_string();
                        if message == "git ls-files output exceeds the path-list byte limit" {
                            Err(message)
                        } else {
                            Err(ls_files_spawn_error(&message))
                        }
                    }
                    Ok(out) => tracked_files_from_ls_files(&out).map_err(|error| error.to_string()),
                }
            })
        });

        let (diff_entries, entities, diff_ok) = h_diff.join().unwrap();
        let (merge_res, incoming_set) = h_merge.join().unwrap();
        let (branch, head_ref) = h_branch.join().unwrap();
        (
            branch,
            head_ref,
            diff_entries,
            diff_ok,
            entities,
            h_status.join().unwrap(),
            h_ahead.join().unwrap(),
            merge_res,
            h_stash_count.join().unwrap(),
            h_log.map(|h| h.join().unwrap()),
            h_branches.map(|h| h.join().unwrap()),
            h_branch_refs.map(|h| h.join().unwrap()),
            h_stashes
                .map(|h| h.join().unwrap())
                .unwrap_or(Ok(Vec::new())),
            h_ls.map(|h| h.join().unwrap()),
            incoming_set,
        )
    });
    tracing::debug!(
        target: "thegn::hydrate",
        panel_git_ms = t_git.elapsed().as_millis() as u64,
        panel_git_cache_hit = cached_reads.is_some(),
        reused_snapshot = cached_reads.is_some(),
        "panel git fan-out done"
    );
    // Remember status and diff under the print taken before them. A stash
    // count failure remains unknown but does not invalidate this snapshot; a
    // status or diff failure still prevents caching the partial answer.
    let stash_unknown = stash_read_unknown(&stash_count);
    let stash_count = cache_panel_git_snapshot(
        cwd,
        watch_print,
        cached_reads.is_some(),
        reads_ok.load(std::sync::atomic::Ordering::Relaxed),
        crate::panel_git_cache::GitReads {
            diff_entries: diff_entries.clone(),
            entities: entities.clone(),
            status: match &status {
                Ok(rows) => rows.clone(),
                Err(()) => Vec::new(),
            },
            stash_count: None,
        },
        stash_count,
    );

    // Resolve the branch list: a fresh fetch refreshes the shared repo cache;
    // otherwise reuse the warm entry populated by this (or a sibling) worktree.
    let mut branches_load = branch_list_load(
        need_branch_fetch,
        fetched_branches.as_ref(),
        cached_branches.is_some(),
        failure_age.is_some(),
    );
    let branches_raw = apply_branch_refresh(
        repo_root.as_deref(),
        need_branch_fetch,
        branch_fetch_generation,
        fetched_branches,
        cached_branches.map(|(branches, _)| branches),
    );
    let branch_refs_raw = match fetched_branch_refs {
        Some(Ok(refs)) => {
            if let Some(root) = repo_root.as_deref() {
                crate::branch_cache::put_refs(root, refs.clone());
                clear_branch_refs_failure(root);
            }
            refs
        }
        Some(Err(error)) => {
            if let Some(root) = repo_root.as_deref() {
                record_branch_refs_failure(root, Instant::now());
            }
            branches_load = branch_refs_load(Some(&error)).unwrap_or(branches_load);
            cached_branch_refs.map(|(refs, _)| refs).unwrap_or_default()
        }
        _ => cached_branch_refs.map(|(refs, _)| refs).unwrap_or_else(|| {
            branches_raw
                .iter()
                .map(|branch| thegn_svc::git::BranchRef {
                    kind: thegn_svc::git::BranchRefKind::Local,
                    full_ref: format!("refs/heads/{}", branch.name),
                    name: branch.name.clone(),
                    sha: branch.sha.clone(),
                    date: branch.date,
                    subject: branch.subject.clone(),
                })
                .collect()
        }),
    };

    // Per-worktree cache key: the HOST path, never `loc.path()` (which
    // collides across sandboxed worktrees — see `worktree_cache_key`).
    let cache_key = thegn_core::remote::GitLoc::worktree_cache_key(cwd);

    let merge_unknown = merge_info.is_err();

    // Retain last-known-good header on transient git-read failure (never "—").
    // Keyed by the HOST worktree path, not `loc.path()` — the in-sandbox path
    // is `/workspace` for every provider worktree of an env, so keying by it
    // shares one last-known row across siblings (worktree B's failed read
    // would fall back to A's branch + ahead/behind).
    let crate::panel_header_cache::HeaderMerge {
        branch,
        ahead_behind,
        upstream: upstream_read,
        merge: merge_info,
    } = crate::panel_header_cache::merge_header(&cache_key, branch, ahead_behind, merge_info);
    let lists = crate::panel_header_cache::merge_lists(&cache_key, status, log, incoming);
    let mut panel = crate::panel::PanelData {
        branch,
        scope: hints.scope.clone(),
        ..Default::default()
    };

    // The repo `origin` names NOW. Every forge cache below was fetched against
    // whatever origin was at the time; a changed remote must not keep showing
    // the old repo's PRs (those rows never expire and survive failed refreshes).
    let origin_repo = thegn_core::forge::model::repo_identity_from_remote_url(
        &loc.origin_url().unwrap_or_default(),
    );

    let checkout_scope = thegn_core::forge::checkout::checkout_scope(loc).ok();
    // The typed PR cache: summary + checks + review threads + issues.
    if let Ok(Some((json, _))) = db.get_pr_cache(&cache_key)
        && let Ok(cached) = serde_json::from_str::<thegn_core::forge::model::PrPanel>(&json)
        && cached_pr_applies(
            &cached,
            &cache_key,
            &loc.path(),
            &panel.branch,
            checkout_scope.as_ref(),
        )
    {
        apply_pr_cache(&mut panel, cached);
    }

    // The deep review cache is identity-checked before it reaches either
    // renderer. A branch/head switch must never make old comments look
    // anchored to the current PR; keep the row visible only as an explicit
    // stale status until the off-loop refresh replaces it.
    if let Ok(Some(snapshot)) = db.get_pr_review_cache(&cache_key) {
        let matches_current = panel.pr.as_ref().is_some_and(|pr| {
            snapshot.worktree_key == cache_key
                && snapshot.branch == panel.branch
                && snapshot.pr_number == pr.number
                && snapshot.head_oid == panel.pr_head_oid
        });
        if matches_current {
            panel.review_snapshot = Some(snapshot);
        } else {
            panel.review_snapshot_status = Some("stale PR review snapshot".into());
        }
    }

    // The CI run-history cache feeds the `Ci` section rollup (AV group), with
    // its fetch age (the summary's "Ns ago" stamp) and any fetch-health note.
    let mut discarded_cached_ci_rows = 0;
    let mut foreign_ci_note = None;
    let cached_ci_entry = crate::ci_refresh::get_ci_cache_entry_for_branch(db, cwd, &panel.branch);
    let ci_note_key = if !panel.branch.is_empty() && panel.branch != "HEAD" {
        let repo_root = thegn_core::repo::main_worktree(cwd).unwrap_or_else(|| cwd.to_path_buf());
        crate::ci_refresh::repo_branch_ci_cache_key(&repo_root, &panel.branch)
    } else {
        cache_key.clone()
    };
    if let Some((json, cached_branch, fetched_at)) = cached_ci_entry {
        foreign_ci_note = thegn_core::ci::foreign_cache_note(&cached_branch, &panel.branch);
        if foreign_ci_note.is_none() {
            let current_ci_context = crate::ci_refresh::reader_cache_context(loc, &app_cfg.ci);
            match crate::ci_refresh::cached_runs_for_reader(&json, current_ci_context.as_deref()) {
                Ok(Some(mut cache)) => {
                    cache.runs.retain(|run| {
                        let valid = thegn_svc::ci::validate_ci_id(&run.id).is_ok();
                        if !valid {
                            discarded_cached_ci_rows += 1;
                        }
                        valid
                    });
                    discarded_cached_ci_rows += cache.discarded_rows;
                    panel.ci_runs = cache.runs;
                    panel.ci_fetched_at = Some(fetched_at);
                }
                Err(note) => foreign_ci_note = Some(note),
                Ok(None) => {}
            }
        }
    }
    panel.ci_note = crate::ci_refresh::note_for(&ci_note_key)
        .or_else(|| {
            (discarded_cached_ci_rows > 0).then(|| {
                format!("omitted {discarded_cached_ci_rows} malformed cached CI run row(s)")
            })
        })
        .or(foreign_ci_note);
    // A cache row fetched for a *different* branch (the fetcher queries the
    // branch that was checked out at fetch time) must not read as current
    // right after a branch switch — say so until the next refresh lands.
    if panel.ci_note.is_none()
        && !panel.branch.is_empty()
        && !panel.ci_runs.is_empty()
        && panel
            .ci_runs
            .iter()
            .all(|r| !r.branch.is_empty() && r.branch != panel.branch)
    {
        panel.ci_note = Some(format!(
            "showing runs for '{}' — refresh pending (g)",
            panel.ci_runs[0].branch
        ));
    }

    // The local merge queue (fold-actor) — a tiny table, read every model build
    // (no dedicated RefreshKind). Feeds the `MergeQueue` section + statusbar
    // badge. The table spans every workspace; scope the view to the active
    // repo's worktrees unless the section's all-workspaces toggle is on.
    let scope_repo_root = thegn_core::repo::main_worktree(cwd).unwrap_or_else(|| cwd.to_path_buf());
    panel.merge_queue = db.list_merge_queue().unwrap_or_default();
    if !crate::panel::scope::merge_all() {
        let repo_paths = repo_worktree_paths(db, &scope_repo_root);
        panel
            .merge_queue
            .retain(|r| repo_paths.contains(&r.worktree));
    }
    let (claims, claim_error) = crate::merge_ops::collect_claims(db, &panel.merge_queue);
    panel.merge_claims = claims;
    panel.merge_claim_error = claim_error;

    // The PR queue — same deal: a tiny table read every model build, feeding the
    // `PrQueue` section + statusbar badge. Scoped to THIS repo, because the queue
    // is per-repo (a shared state DB holds several repos' rows) and the section
    // must show what `pr queue drain` would act on.
    panel.pr_queue = match crate::integrate::main_checkout(std::path::Path::new(&loc.path())) {
        Some(root) => {
            let root_s = root.to_string_lossy().into_owned();
            db.list_pr_queue()
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.repo_root == root_s)
                .collect()
        }
        None => Vec::new(),
    };

    // Cross-worktree attention stream (the `Across` section): every worktree's
    // failing CI, from the CI cache. Cheap DB reads only, off the event loop.
    // Scoped to the active repo's worktrees unless its toggle says otherwise.
    panel.across = build_across(
        db,
        (!crate::panel::scope::across_all()).then_some(scope_repo_root.as_path()),
        &app_cfg.ci,
    );

    // Hosts-as-resources: per-[host.*] display snapshots for the System ▸ Hosts
    // section and the wizard badges (hosts live in the panel, not the
    // sidebar). Small DB reads;
    // empty (and free) when no [host.*] is configured. The loop live-merges
    // HostRuntime progress on top after each drain.
    panel.hosts = crate::host_ui::host_snapshots(app_cfg, db);
    // Per-[env.*] display snapshots for the System ▸ Environments section (kind,
    // region/size, token presence, effective binding). Skip the DB read if empty.
    let (environments, environments_error) = crate::env_ui::env_panel(app_cfg, || {
        db.effective_env_checked(&cwd.to_string_lossy(), &scope_repo_root.to_string_lossy())
    });
    let mut environments = environments;
    crate::env_ui::mark_unpulled(&mut environments, app_cfg, &cwd.to_string_lossy());
    crate::env_ui::mark_uncopied(&mut environments, db, &cwd.to_string_lossy());
    panel.environments = environments;
    panel.environments_error = environments_error;
    let toolchain_root = thegn_core::repo::main_worktree(cwd).unwrap_or_else(|| cwd.to_path_buf());
    panel.toolchain = Some(crate::toolchain_ui::worktree_status(
        app_cfg,
        cwd,
        &toolchain_root,
        Some(db),
    ));

    panel.files = panel_diff_files(&diff_entries, &lists.status);

    // Changes section: porcelain status joined with the diffstat, with
    // merge-incoming files tagged for the "incoming from <onto>" grouping.
    panel.changes = change_rows(
        &lists.status,
        diff_ok.then_some(diff_entries.as_slice()),
        &lists.incoming,
    );
    panel.dir_changes = crate::panel::dir_change_counts(&panel.changes);
    // Semantic git layer (items 311/313/317): entity-level view of the changes.
    // Blast-radius (313/316): enrich with the persisted caller→callee graph when
    // it has data (else `None` → the footer keeps its intra-diff summary).
    panel.entities = entities.map(|mut s| {
        s.blast = crate::blast_radius::read_blast(cwd, &s, db);
        s
    });

    // Header zone: upstream divergence + merge-in-progress banner.
    panel.ahead_behind = ahead_behind;
    panel.upstream_read = upstream_read;
    // One indexed read; Err is surfaced as `zone ?`, never as "unzoned".
    panel.zone = match thegn_core::store::ZoneStore::zone_of_worktree(db, &cwd.to_string_lossy()) {
        Ok(Some(z)) => crate::panel::ZoneChip::Named(z.name),
        Ok(None) => crate::panel::ZoneChip::Unzoned,
        Err(_) => crate::panel::ZoneChip::Unknown,
    };
    let unresolved = lists.conflicts;
    // Host-path key (never `loc.path()` — see `worktree_cache_key`): two
    // provider worktrees sharing `/workspace` cross-contaminated each other's
    // "N/M resolved" merge banner through this row.
    let total = merge_total(db, &cache_key, merge_info.is_some(), unresolved);
    panel.merge = merge_info.map(|m| crate::panel::MergeBanner {
        label: m.kind.label().to_string(),
        onto: m.onto,
        unresolved,
        total,
    });
    panel.merge_unknown = merge_unknown;
    panel.diff_unavailable = !diff_ok;
    panel.stash_unknown = stash_unknown;
    panel.stash_count = stash_count;
    panel.status_unavailable = lists.status_unavailable;
    panel.log = lists.log;
    panel.log_unavailable = lists.log_unavailable;
    panel.incoming_unavailable = lists.incoming_unavailable;

    let commits_open = hints.wants_commits();
    if commits_open || hints.warm_git_summaries {
        let cached = db.get_commit_cache(&cache_key).ok().flatten();
        if let Some((json, _)) = cached.as_ref()
            && let Ok(rows) = serde_json::from_str::<Vec<crate::panel::CommitRow>>(json)
        {
            // The FULL cached window (80), untruncated: the `/` filter and the
            // interactive-rebase planner both consume `panel.commits`, and the
            // old 20-row Normal-width truncation made a filter for commit #35
            // report "0 matches" while the cache held it. Display cost is
            // bounded by the frame's row budget, not the list length.
            panel.commits = rows;
        }
        // Open section: refresh on the TTL. Warm-only (closed summary):
        // refresh on a cold miss or the (longer) summary TTL.
        panel.commits_loading = commit_load_needed(commits_open, cached.as_ref());
        // THE-718: ...unless a live watcher says nothing under the worktree or
        // its git dir moved since the last completed refresh, in which case the
        // cached list is current whatever its age. A missing or unparseable
        // cache is never excused.
        if panel.commits_loading
            && cached.as_ref().is_some_and(|(json, _)| {
                serde_json::from_str::<Vec<crate::panel::CommitRow>>(json).is_ok()
            })
            && COMMITS_SEEN.check(cwd).1
        {
            panel.commits_loading = false;
        } else if !panel.commits_loading
            && crate::diff_watch::current_print(cwd).is_some()
            && !COMMITS_SEEN.marked(cwd)
            && cached.as_ref().is_some_and(|(json, _)| {
                serde_json::from_str::<Vec<crate::panel::CommitRow>>(json).is_ok()
            })
        {
            // First refresh under a live print: catch-up for the print-less
            // startup refresh, whatever the TTL says (see `Seen::marked`).
            panel.commits_loading = true;
        }
    }
    // The per-repo open-PR cache: the `pr` section's OPEN PRS block, and the
    // branch-row badges (joined by head ref). The cache is keyed by the REPO
    // ROOT (that's what the writer uses — see `spawn_pr_cache_refresh`), not
    // the worktree path; reading with `loc.path()` always missed in linked
    // worktrees, blanking every PR badge there.
    let pr_cache_repo_root = thegn_core::repo::main_worktree(cwd)
        .map(|r| r.to_string_lossy().into_owned())
        .unwrap_or_else(|| loc.path());
    if let Ok(Some((json, fetched_at))) = db.get_pr_branch_cache(&pr_cache_repo_root) {
        let (cached_repo, rows) = thegn_core::forge::model::parse_pr_branch_cache(&json);
        panel.open_prs = rows;
        // A row fetched before `origin` changed lists the old repo's PRs.
        if let Some(expected) = origin_repo.as_ref() {
            panel.open_prs.retain(|p| {
                cached_repo
                    .as_ref()
                    .is_some_and(|cached| cached.matches(expected))
                    && thegn_core::forge::model::pr_url_in_repo_identity(&p.url, expected)
            });
        } else {
            panel.open_prs.clear();
        }
        // Keep the age: an unaged row rendered a PR merged days ago (offline,
        // gh broken) as a live green badge, indistinguishable from fresh data.
        panel.open_prs_fetched_at = Some(fetched_at);
    }
    if want_branches {
        panel.branches_load = branches_load;
        let badges = panel.open_prs.clone();
        // Sibling holders feed only the OPEN branch list (merge/delete gating),
        // so the `git worktree list` runs only then, never on the ticker's warm
        // pass that merely wants the closed summary's count and PR badges.
        // Git prints realpaths, so compare against the raw and the (once)
        // canonicalised cwd rather than canonicalising every entry.
        let current_canon = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        // Cached per repo with the branch list's TTL/invalidation: the
        // `git worktree list` runs only when the section is open AND the cache
        // is cold or past `BRANCH_CACHE_TTL`, not on every hydration.
        let all_holders: crate::branch_cache::Holders =
            match repo_root.as_deref().filter(|_| branches_open) {
                None => Vec::new(),
                Some(root) => {
                    let cached = crate::branch_cache::get_holders(root);
                    if crate::branch_cache::should_refetch(
                        cached.as_ref().map(|(_, age)| *age),
                        crate::branch_cache::BRANCH_CACHE_TTL,
                    ) {
                        let fresh: crate::branch_cache::Holders =
                            thegn_svc::git::GitBackend::worktrees(&*crate::git_handle::get(), root)
                                .map(|list| {
                                    list.into_iter()
                                        .filter_map(|wt| match wt.head {
                                            thegn_svc::git::WorktreeHead::Branch(branch) => {
                                                Some((branch, wt.path))
                                            }
                                            thegn_svc::git::WorktreeHead::Detached
                                            | thegn_svc::git::WorktreeHead::Unborn => None,
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                        crate::branch_cache::put_holders(root, fresh.clone());
                        fresh
                    } else {
                        cached.map(|(h, _)| h).unwrap_or_default()
                    }
                }
            };
        let holders: std::collections::HashMap<String, Vec<String>> = all_holders
            .into_iter()
            .filter(|(_, path)| {
                let path = std::path::Path::new(path);
                path != cwd && path != current_canon
            })
            .fold(
                std::collections::HashMap::new(),
                |mut map, (branch, path)| {
                    map.entry(branch).or_insert_with(Vec::new).push(path);
                    map
                },
            );
        panel.branches = branch_refs_raw
            .into_iter()
            .map(|reference| {
                let local = (reference.kind == thegn_svc::git::BranchRefKind::Local)
                    .then(|| {
                        branches_raw
                            .iter()
                            .find(|b| reference.full_ref == format!("refs/heads/{}", b.name))
                    })
                    .flatten();
                let is_head = reference.kind == thegn_svc::git::BranchRefKind::Local
                    && head_ref.as_deref() == Some(reference.full_ref.as_str());
                let pr = (reference.kind == thegn_svc::git::BranchRefKind::Local)
                    .then(|| badges.iter().find(|p| p.head_ref == reference.name))
                    .flatten()
                    .map(|p| crate::panel::PrBadge {
                        number: p.number,
                        state: p.state.clone(),
                        is_draft: p.is_draft,
                        url: p.url.clone(),
                    });
                crate::panel::BranchRow {
                    kind: reference.kind,
                    full_ref: reference.full_ref,
                    name: reference.name.clone(),
                    is_head,
                    held_by: if reference.kind == thegn_svc::git::BranchRefKind::Local {
                        holders.get(&reference.name).cloned().unwrap_or_default()
                    } else {
                        Vec::new()
                    },
                    upstream: local.and_then(|b| b.upstream.clone()),
                    ahead: local.map_or(0, |b| b.ahead),
                    behind: local.map_or(0, |b| b.behind),
                    upstream_gone: local.is_some_and(|b| b.upstream_gone),
                    sha: local.map_or(reference.sha, |b| b.sha.clone()),
                    date: local.map_or(reference.date, |b| b.date),
                    subject: local.map_or(reference.subject, |b| b.subject.clone()),
                    pr,
                }
            })
            .collect();
    }
    if want_stashes {
        match stashes_raw {
            Ok(stashes) => {
                panel.stashes = stashes
                    .into_iter()
                    .map(|s| crate::panel::StashRow {
                        index: s.index,
                        sha: s.sha,
                        date: s.date,
                        message: s.message,
                    })
                    .collect();
                panel.stashes_load = crate::panel::gitui::DocLoad::Ready;
            }
            Err(error) => {
                panel.stashes.clear();
                panel.stashes_load = crate::panel::gitui::DocLoad::Failed(error);
            }
        }
    }

    // Tests section snapshot from the cache (summary + failures + history).
    if let Ok(Some((json, _))) = db.get_test_cache(&cache_key)
        && let Ok(cache) = serde_json::from_str::<crate::testkit::model::TestCache>(&json)
    {
        panel.tests = Some(crate::panel::tests_lite(&cache));
    }

    // Tracked-file list for the Files accordion — fetched in the fan-out above
    // (only while Files is open; `git ls-files` isn't free on big repos every 2s).
    panel.files_load = files_load_from(ls_files.as_ref().map(|r| r.as_ref().map(|_| ())));
    if let Some(Ok(mut files)) = ls_files {
        panel.file_count = Some(files.len() as u64);
        // Bounded: an unbounded monorepo listing made every tree rebuild a
        // visible stall. 50k rows is far past what the panel can usefully
        // browse; the count above still reports the true total.
        const MAX_FILES: usize = 50_000;
        files.truncate(MAX_FILES);
        // Pre-build the display tree HERE (off-loop) so the renderer and key
        // handlers never re-sort the listing on the event loop.
        panel.file_tree = crate::panel::build_file_tree(&files);
        panel.all_files = files;
    }

    // Issue tracker caches come from the DB; configured state also reads this
    // repo's overlay and the live plugin registry off-loop (see
    // `hydrate_tracker.rs`). Caches are shared across the active repo's
    // worktrees, with links still loaded for this specific worktree.
    let issue_repo_root = thegn_core::repo::main_worktree(cwd).unwrap_or_else(|| cwd.to_path_buf());
    crate::hydrate_tracker::populate_tracker(
        db,
        &issue_repo_root.to_string_lossy(),
        cwd,
        app_cfg,
        &mut panel,
    );
    // The active worktree's repo root — the default scoping unit for the panel's
    // otherwise-global sections (My Work, notifications).
    let repo_root = thegn_core::repo::main_worktree(cwd).unwrap_or_else(|| cwd.to_path_buf());
    // Unified "My Work" feed. Default: the active repo's scoped cache row (keyed
    // by repo root); under the Mine "all repos" toggle: the cross-repo
    // `ALL_SCOPE` row.
    let mine_all = hints.scope.mine_all;
    let my_work_scope = if mine_all {
        thegn_core::work::ALL_SCOPE.to_string()
    } else {
        repo_root.to_string_lossy().into_owned()
    };
    if let Ok(Some((json, _))) = db.get_my_work_cache(&my_work_scope)
        && let Some(feed) = thegn_core::work::MyWorkFeed::from_cache_json(&json)
    {
        let feed = feed.for_scope(origin_repo.as_ref(), mine_all);
        panel.my_work = feed.rows;
        panel.my_work_note = feed.note;
    }
    crate::hydrate_feed::populate_notifications(db, &repo_root, app_cfg, &hints.scope, &mut panel);
    populate_review_tasks(db, &mut panel);
    // Tasks section: populate task specs from config + auto-discovery (reusing the
    // single layered-config load above). Configured tasks win by name; discovered
    // tasks from manifests fill gaps.
    {
        let configured = app_cfg.tasks.clone();
        let discovered = crate::task::discover_all_tasks(cwd);
        panel.task_specs = crate::task::merge_tasks(configured, discovered);
    }

    // Logs section: tail the thegn log file.
    // Historically this `read`+parsed the WHOLE file every pass (up to the 5 MB
    // rotation cap) just to (a) count ERRORs and (b) build a bounded tail — on
    // every 5s tick + every fs-watch/prefetch pass, self-amplifying since
    // hydration itself logs. Now: the running ERROR total is tracked
    // incrementally (only the appended suffix is scanned each pass, resetting on
    // rotation), and the tails are built from a fixed-size END read, so cost is
    // bounded by the *appended* bytes, not the file size. See `plan_log_scan`.
    // Honor `[log] dir` — the hardcoded XDG path made the summary, the ERROR
    // notifications, and the drilldown read a file that doesn't exist when the
    // user relocated the log dir (the live tailer already used the config).
    let log_path = app_cfg.log.dir_path().join("thegn.log");
    if let Ok(meta) = std::fs::metadata(&log_path)
        && meta.is_file()
    {
        let cur_len = meta.len();
        // Incremental ERROR count: scan only the newly-appended suffix and fold
        // its error count into the process-global running total (reset on a
        // shrink or file identity change = log rotation). Kept correct for
        // `maybe_emit_log_error`, which
        // fires only when the *total* grows.
        let error_count = update_log_error_total(&log_path);
        crate::hydrate_feed::maybe_emit_log_error(
            db,
            &panel.notifications,
            error_count,
            app_cfg.notifications.surface_self_log_errors,
        );

        // Bounded END read (~256 KB) for the tails — never the whole 5 MB file.
        // Snap to the first full line so a mid-line start doesn't yield a
        // corrupt row; parse just this window.
        let tail_lines = read_log_tail_lines(&log_path, cur_len, LOG_TAIL_BYTES);

        // Always keep a bounded tail so the notification → log drilldown modal
        // has data without new blocking I/O.
        // The drilldown opens error-gated, and errors are sparse, so a plain last-N
        // slice usually held none of them ("no matching log lines"). Fold the recent
        // ERRORs back in — see `error_inclusive_tail`. Built from the same bounded
        // tail window (errors older than ~256 KB back have long scrolled out).
        panel.log_tail = thegn_core::log_view::error_inclusive_tail(&tail_lines, 400, 200);
    }
    tracing::debug!(
        target: "thegn::hydrate",
        panel_publish_ms = panel_started.elapsed().as_millis() as u64,
        panel_diff_files_calls = diff_files_calls.load(std::sync::atomic::Ordering::Relaxed),
        panel_git_cache_hit = cached_reads.is_some(),
        git_backend = %crate::git_handle::get().probe().id,
        panel_refresh_kind = if hints.background_prefetch {
            "background-prefetch"
        } else {
            "active"
        },
        "panel refresh assembled"
    );
    panel
}

/// Cached local repository-presence probe. Walking `.git` markers handles
/// nested terminal directories and linked worktrees without launching Git.
/// Negative results expire so `git init` in an already-open terminal is seen.
const LOCAL_REPO_PRESENCE_CACHE_TTL: Duration = Duration::from_secs(5);

fn prune_local_repo_presence_cache(
    cache: &mut std::collections::HashMap<std::path::PathBuf, (Instant, bool)>,
    now: Instant,
) {
    cache.retain(|_, (checked, _)| {
        now.saturating_duration_since(*checked) < LOCAL_REPO_PRESENCE_CACHE_TTL
    });
}

fn local_repo_presence(cwd: &std::path::Path) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    static CACHE: OnceLock<Mutex<HashMap<std::path::PathBuf, (Instant, bool)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut cache) = cache.lock() {
        return local_repo_presence_cached(cwd, Instant::now(), &mut cache, || {
            local_repo_presence_from(cwd, None)
        });
    }
    local_repo_presence_from(cwd, None)
}

fn local_repo_presence_cached(
    cwd: &std::path::Path,
    now: Instant,
    cache: &mut std::collections::HashMap<std::path::PathBuf, (Instant, bool)>,
    probe: impl FnOnce() -> bool,
) -> bool {
    prune_local_repo_presence_cache(cache, now);
    if let Some((checked, found)) = cache.get(cwd)
        && now.saturating_duration_since(*checked) < LOCAL_REPO_PRESENCE_CACHE_TTL
    {
        return *found;
    }
    let found = probe();
    cache.insert(cwd.to_path_buf(), (now, found));
    found
}

fn local_repo_presence_from(cwd: &std::path::Path, boundary: Option<&std::path::Path>) -> bool {
    let mut found = false;
    let mut path = cwd;
    loop {
        match std::fs::symlink_metadata(path.join(".git")) {
            Ok(_) => {
                found = true;
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            // An inaccessible marker must not be misreported as NotARepo.
            Err(_) => {
                found = true;
                break;
            }
        }
        if boundary == Some(path) {
            break;
        }
        let Some(parent) = path.parent() else {
            break;
        };
        if parent == path {
            break;
        }
        path = parent;
    }
    found
}

/// Join durable review-task lifecycle rows with THE-27's cached provider
/// identity. This runs on the hydration worker and is scoped by the explicit PR
/// queue rows already loaded into `panel`.
fn populate_review_tasks(db: &thegn_core::db::Db, panel: &mut crate::panel::PanelData) {
    let Ok(tasks) = db.list_review_tasks() else {
        return;
    };
    for task in tasks {
        let Some((forge, host, repository, pr_number)) = parse_review_issue_id(&task.issue_id)
        else {
            continue;
        };
        let Some(queue_row) = panel.pr_queue.iter().find(|row| {
            row.number == pr_number
                && row.forge == forge
                && host.is_none_or(|host| row.forge_host.as_deref() == Some(host))
                && (task.worktree_path.is_empty()
                    || row.worktree.as_deref() == Some(task.worktree_path.as_str())
                    || row.repo_root == task.worktree_path)
        }) else {
            continue;
        };

        // Number-only tasks deliberately have no cache/worktree identity. Do
        // not probe the empty key: a legacy or unrelated empty-key row must
        // never hydrate identity for a human-only task.
        let cached = (!task.worktree_path.is_empty())
            .then(|| db.get_pr_review_cache(&task.worktree_path).ok().flatten())
            .flatten()
            .filter(|snapshot| snapshot.pr_number == pr_number);
        let identity = cached.as_ref().and_then(|snapshot| {
            let context = thegn_core::pr_review_tasks::PrReviewTaskContext {
                forge,
                repository,
                pr_url: queue_row.pr_url.as_deref().unwrap_or_default(),
                pr_title: "",
                base: queue_row.base_branch.as_str(),
                worktree_path: task.worktree_path.as_str(),
                role: task.role.as_str(),
                prompt_template: "",
            };
            snapshot
                .conversation
                .threads
                .iter()
                .find(|thread| {
                    thegn_core::pr_review_tasks::thread_source_key(&context, pr_number, &thread.id)
                        == task.source_key
                })
                .map(|thread| (thread.id.clone(), thread.path.clone(), thread.line))
                .or_else(|| {
                    (thegn_core::pr_review_tasks::decision_source_key(&context, pr_number)
                        == task.source_key)
                        .then(|| ("review_decision".into(), "PR-level".into(), None))
                })
        });
        let identity = identity.or_else(|| {
            panel
                .notifications
                .iter()
                .find(|note| {
                    note.kind == thegn_core::notification::NotificationKind::PrReviewTaskQueued
                        && note.source_ref == task.source_key
                })
                .and_then(|note| {
                    parse_review_task_notification(&note.message, &task.source_revision)
                })
        });
        let (thread_id, path, line) = identity.unwrap_or_else(|| {
            (
                task.source_key.clone(),
                "anchor unavailable (refresh pending)".into(),
                None,
            )
        });
        panel.review_tasks.push(crate::panel::ReviewTaskRow {
            id: task.id,
            pr_number,
            repository: repository.to_string(),
            thread_id,
            path,
            line,
            role: task.role,
            status: task.status,
            source_revision: task.source_revision,
            worktree_path: task.worktree_path,
            hold_detail: None,
        });
    }
}

fn parse_review_issue_id(issue_id: &str) -> Option<(&str, Option<&str>, &str, u64)> {
    let rest = issue_id.strip_prefix("pr:")?;
    let (forge, host, repo_pr) = match rest.split_once('|') {
        Some((forge_host, repo_pr)) => {
            let (forge, host) = forge_host.split_once('@')?;
            if forge.is_empty() || host.is_empty() {
                return None;
            }
            (forge, Some(host), repo_pr)
        }
        None => {
            let (forge, repo_pr) = rest.split_once(':')?;
            (forge, None, repo_pr)
        }
    };
    let (repository, number) = repo_pr.rsplit_once('#')?;
    Some((forge, host, repository, number.parse().ok()?))
}

fn parse_review_task_notification(
    message: &str,
    revision: &str,
) -> Option<(String, String, Option<u64>)> {
    let (_, body) = message.split_once(": ")?;
    let suffix = format!("; rev {revision}]");
    let body = body.strip_suffix(&suffix)?;
    let (location, identity) = body.rsplit_once(" [")?;
    let (thread_id, _) = identity.rsplit_once(" @ ")?;
    let (path, line) = match location.rsplit_once(':') {
        Some((path, line)) if line.parse::<u64>().is_ok() => (path.to_string(), line.parse().ok()),
        _ if location == "unanchored" => (String::new(), None),
        _ => (location.to_string(), None),
    };
    Some((thread_id.to_string(), path, line))
}

/// Size of the fixed END-of-file read used to build the Logs drilldown payload.
/// 256 KB is thousands of log lines — far more than the 400-line `log_tail`
/// window ever shows — while bounding the per-pass read regardless of the
/// file's (up to 5 MB) size.
const LOG_TAIL_BYTES: u64 = 256 * 1024;

/// Process-global incremental log-scan state: `(last_scanned_len, error_total,
/// file_identity)`. The identity detects replacement even when the new file is
/// larger or begins with the same record; the scan length comes from that same
/// open file handle.
/// `error_total` is the running count of ERROR lines seen across the whole file;
/// each pass folds in only the ERRORs from the bytes appended since
/// `last_scanned_len`, so the O(file) full re-parse is gone. Reset when the file
/// shrinks or its identity changes (rotation). Mirrors the `glyph_cache`
/// global-state pattern so it needs no threading through `build_panel`'s many
/// call sites.
fn log_scan_state() -> &'static std::sync::Mutex<(u64, usize, Option<LogFileIdentity>)> {
    static STATE: std::sync::OnceLock<std::sync::Mutex<(u64, usize, Option<LogFileIdentity>)>> =
        std::sync::OnceLock::new();
    STATE.get_or_init(|| std::sync::Mutex::new((0, 0, None)))
}

/// What to (re)scan given the previously-scanned length and the current file
/// length. Pure, so it's unit-tested — it encodes the rotation/append logic
/// without touching the filesystem.
#[derive(Debug, PartialEq, Eq)]
enum LogScanPlan {
    /// File unchanged since last pass — no new bytes, reuse the running total.
    Unchanged,
    /// File grew — scan only the bytes in `[offset, cur_len)`.
    Append { offset: u64 },
    /// File shrank, changed identity, or is first scan — reset and scan all.
    FromStart,
}

fn plan_log_scan(prev_len: u64, cur_len: u64, identity_changed: bool) -> LogScanPlan {
    if identity_changed || cur_len < prev_len {
        LogScanPlan::FromStart // rotation/truncation/replacement
    } else if cur_len == prev_len {
        LogScanPlan::Unchanged
    } else if prev_len == 0 {
        LogScanPlan::FromStart // first scan of this process
    } else {
        LogScanPlan::Append { offset: prev_len }
    }
}

/// Count ERROR lines in complete log records only. A logger may append while
/// this bounded read is in progress, so an unterminated tail is retained for
/// the next pass rather than advancing the scan offset into that record.
fn count_error_lines(bytes: &[u8]) -> usize {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(thegn_core::log_view::parse_log_line)
        .filter(|l| l.level == thegn_core::log_view::LogLevel::Error)
        .count()
}

/// Device and inode (or the Windows file index) of the scanned log, so a
/// replaced log restarts the scan even when it is not shorter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LogFileIdentity {
    device: u64,
    inode: u64,
}

fn log_file_identity(file: &mut std::fs::File) -> std::io::Result<LogFileIdentity> {
    let identity = crate::platform::cleanup_file_identity(file)?;
    Ok(LogFileIdentity {
        device: identity.device,
        inode: identity.inode,
    })
}

fn commit_log_scan(
    state: &std::sync::Mutex<(u64, usize, Option<LogFileIdentity>)>,
    snapshot: (u64, usize, Option<LogFileIdentity>),
    updated: (u64, usize, Option<LogFileIdentity>),
) -> bool {
    let mut current = state.lock().unwrap_or_else(|e| e.into_inner());
    if *current != snapshot {
        return false;
    }
    *current = updated;
    true
}

/// Fold complete ERROR records into a caller-owned scan state. The mutex only
/// protects snapshot/commit; file I/O and parsing run without it. A competing
/// scan wins by changing the snapshot, in which case this result is discarded.
fn update_log_error_total_in(
    state: &std::sync::Mutex<(u64, usize, Option<LogFileIdentity>)>,
    log_path: &std::path::Path,
) -> usize {
    use std::io::{Read, Seek, SeekFrom};
    let snapshot = *state.lock().unwrap_or_else(|e| e.into_inner());
    let (prev_len, total, prev_identity) = snapshot;
    let Ok(mut file) = std::fs::File::open(log_path) else {
        return state.lock().unwrap_or_else(|e| e.into_inner()).1;
    };
    let Ok(identity) = log_file_identity(&mut file) else {
        return state.lock().unwrap_or_else(|e| e.into_inner()).1;
    };
    let Ok(cur_len) = file.metadata().map(|metadata| metadata.len()) else {
        return state.lock().unwrap_or_else(|e| e.into_inner()).1;
    };
    let identity_changed = prev_identity != Some(identity);
    match plan_log_scan(prev_len, cur_len, identity_changed) {
        LogScanPlan::Unchanged => total,
        plan => {
            let (offset, base) = match plan {
                LogScanPlan::Append { offset } => (offset, total),
                _ => (0, 0), // FromStart: reset the running total
            };
            let bytes = file.seek(SeekFrom::Start(offset)).and_then(|_| {
                let mut buf = Vec::new();
                file.take(cur_len.saturating_sub(offset))
                    .read_to_end(&mut buf)?;
                Ok(buf)
            });
            let Ok(bytes) = bytes else {
                return state.lock().unwrap_or_else(|e| e.into_inner()).1;
            };
            let complete_len = bytes
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |index| index as u64 + 1);
            let complete = &bytes[..complete_len as usize];
            let new_total = base + count_error_lines(complete);
            let new_len = offset + complete_len;
            if !commit_log_scan(state, snapshot, (new_len, new_total, Some(identity))) {
                return state.lock().unwrap_or_else(|e| e.into_inner()).1;
            }
            new_total
        }
    }
}

/// Fold ERROR lines appended since the last pass into the process-wide total.
/// Only the small state snapshot/commit is mutex-protected; reading and parsing
/// the file happens unlocked. Failed reads leave the stored offset untouched.
fn update_log_error_total(log_path: &std::path::Path) -> usize {
    update_log_error_total_in(log_scan_state(), log_path)
}

/// Read the last `max_bytes` of the log and parse them into lines, snapping to
/// the first full line so a mid-line start never yields a corrupt row. Bounded
/// regardless of the file's size — the whole point of the change.
fn read_log_tail_lines(
    log_path: &std::path::Path,
    cur_len: u64,
    max_bytes: u64,
) -> Vec<thegn_core::log_view::LogLine> {
    use std::io::{Read, Seek, SeekFrom};
    let start = cur_len.saturating_sub(max_bytes);
    // Read one byte before the window when starting mid-file: if that byte is
    // the newline ending the previous record, the window begins on a whole
    // line, which must be kept rather than dropped as "partial".
    let read_from = start.saturating_sub(1);
    let buf = std::fs::File::open(log_path)
        .and_then(|mut f| {
            f.seek(SeekFrom::Start(read_from))?;
            let mut buf = Vec::new();
            f.take(cur_len.saturating_sub(read_from))
                .read_to_end(&mut buf)?;
            Ok(buf)
        })
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&buf);
    // When we started mid-file, drop everything up to and including the first
    // newline: the partial first line, or just the lead-in byte when the
    // window already starts on a line boundary.
    let body = if start > 0 {
        text.find('\n').map(|i| &text[i + 1..]).unwrap_or("")
    } else {
        text.as_ref()
    };
    body.lines()
        .filter_map(thegn_core::log_view::parse_log_line)
        .collect()
}

/// Whether `spawn_model_hydration` must emit a fallback model to release the
/// loop's `inflight_hydration_gen` gate. `Ok(Some(()))` = the body ran and sent
/// a model normally; `Ok(None)` = a handled early return (e.g. `Db::open`
/// failure) that sent nothing; `Err(_)` = a caught panic that sent nothing. Only
/// the first case has already signalled the loop. Pure, so it's unit-tested — it
/// locks the invariant that any non-normal exit still releases the gate.
fn needs_fallback_send<T>(outcome: &std::thread::Result<Option<T>>) -> bool {
    !matches!(outcome, Ok(Some(_)))
}

/// Preserve the schema-specific refusal across the worker boundary without
/// parsing its operator-facing message. All unrelated open failures remain a
/// distinct generic-unavailable state.
fn classify_db_open_error(error: &anyhow::Error) -> StateDbAvailability {
    match error.downcast_ref::<thegn_core::db::MigrationAccessError>() {
        Some(thegn_core::db::MigrationAccessError::NewerSchema {
            observed,
            supported,
        }) => StateDbAvailability::SchemaRefused {
            observed: *observed,
            build: *supported,
        },
        _ if crate::stale_daemon::detect(error).is_some() => StateDbAvailability::OldDaemonRunning,
        _ => StateDbAvailability::Unavailable {
            detail: error.to_string(),
        },
    }
}

/// The one door to a local model build. Every refresh of the terminal UI goes
/// through here, so a remote client, whose model comes from the server's view
/// stream, builds none: no database, no git, no glyph scan. Arguments are those
/// of [`spawn_model_hydration`].
pub(crate) fn request_model_refresh(
    tx: tokio_mpsc::UnboundedSender<(u64, FrameModel)>,
    generation: u64,
    session: crate::session::Session,
    waker: Option<std::sync::Arc<dyn thegn_ui_core::Waker>>,
    hints: HydrateHints,
    heal_gate: Option<std::sync::Arc<crate::startup_heal::HealGate>>,
) {
    if crate::remote_mode::active() {
        tracing::trace!(target: "thegn::remote", generation, "model refresh skipped in remote mode");
        return;
    }
    spawn_model_hydration(tx, generation, session, waker, hints, heal_gate);
}

/// `gen` tags the result so the event loop can drop models that were spawned
/// before a workspace/worktree switch but land after it (spawn_blocking tasks
/// complete out of order; a stale model would resurrect the old sidebar).
/// `heal_gate` is `Some` only for STARTUP hydration. Startup hydration waits
/// off-loop until the first successful frame has admitted healing and the heal
/// has completed; runtime refreshes pass `None`.
pub(crate) fn spawn_model_hydration(
    tx: tokio_mpsc::UnboundedSender<(u64, FrameModel)>,
    generation: u64,
    session: crate::session::Session,
    waker: Option<std::sync::Arc<dyn thegn_ui_core::Waker>>,
    mut hints: HydrateHints,
    heal_gate: Option<std::sync::Arc<crate::startup_heal::HealGate>>,
) {
    if hints.scope.active_wt_tag.is_empty() {
        hints.scope.active_wt_tag = thegn_core::log_trace::wt_slug(&active_tab_path(&session));
    }
    task::spawn_blocking(move || {
        // `Utility`, not `Background`: the user WILL notice this land (it is the
        // sidebar/panel content) but is never blocked on it — the first-frame
        // model is already on screen. Declared per-task rather than per-thread
        // because tokio's blocking pool reuses threads across both classes.
        let _qos = crate::platform::qos::scoped(crate::platform::qos::Qos::Utility);
        // The loop gates every subsequent ticker/watcher hydration on THIS task
        // sending a model tagged with `generation` (run.rs: `inflight_hydration_gen`
        // is cleared only by an arriving model with that exact generation). If the
        // task ever exits WITHOUT sending — a transient `Db::open` failure, or a
        // panic inside `build_model`'s git/DB fan-outs — the gate strands `Some(gen)`
        // forever and periodic model/PR/CI refresh dies for the rest of the session
        // with nothing surfaced. So guarantee a completion signal on every exit path:
        // catch panics, and on any failure fall back to the cheap first-frame model
        // (still tagged `generation`) so the gate clears and the UI degrades to
        // last-known/cached data instead of freezing.
        let mut db_failure = None;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // THE-78: startup hydration is held on its worker until the first
            // successful frame admits the heal. A stray `core.worktree` in the
            // shared `.git/config` makes every git call in the repo abort, so
            // hydration must not time out and read Git before repair completes.
            if let Some(g) = heal_gate.as_deref() {
                g.wait();
            }
            let db = match thegn_core::db::Db::open() {
                Ok(db) => db,
                Err(error) => {
                    tracing::warn!(
                        target: "thegn::hydrate",
                        error = %error,
                        "Db::open failed during model hydration — preserving typed availability"
                    );
                    db_failure = Some(classify_db_open_error(&error));
                    return None;
                }
            };
            crate::worktree_discovery::discover_registered(&db);
            let first = build_model(&session, &db, hints.clone());
            // `commits_loading` = the open Commits section needs a fresh list;
            // `warm_commits` (set on a switch) also pre-warms a *closed* section.
            let show_commits = first.panel.commits_loading;
            let warm = hints.warm_commits;
            if tx.send((generation, first)).is_ok()
                && let Some(w) = &waker
            {
                w.wake();
            }

            // `git log` can be expensive; run it only after the cache-backed model
            // landed. Resend a refreshed model only when the list is on screen; a
            // closed-section warm just leaves the DB cache fresh for the next open.
            // Generation tagging drops the resend if the user switched meanwhile.
            if show_commits || warm {
                // Refresh the DB cache for both the on-screen and warm cases;
                // only *resend* a model when the list is actually visible.
                let refreshed = refresh_commit_cache(&db, &session);
                if refreshed
                    && show_commits
                    && tx
                        .send((generation, build_model(&session, &db, hints)))
                        .is_ok()
                    && let Some(w) = &waker
                {
                    w.wake();
                }
            }
            Some(())
        }));

        // Every non-`Some(())` outcome (Db::open failure OR a caught panic) means
        // no model was sent for `generation`. Emit a fallback so the loop's gate
        // clears — the cheap model needs no DB and carries the session's sidebar,
        // so the UI keeps its last-known/cached data rather than freezing.
        if outcome.is_err() {
            tracing::warn!(
                target: "thegn::hydrate",
                "model hydration panicked — sending fallback model to release the loop gate"
            );
        }
        if needs_fallback_send(&outcome) {
            let mut fallback = build_initial_model(&session, None);
            fallback.state_db = db_failure.unwrap_or_else(|| StateDbAvailability::Unavailable {
                detail: "model hydration panicked".into(),
            });
            if tx.send((generation, fallback)).is_ok()
                && let Some(w) = &waker
            {
                w.wake();
            }
        }
        // After the model landed, so it never delays the screen: the jump key
        // reads these facts from memory instead of probing on the loop.
        crate::lead::setup::refresh_on_hydration();
    });
}

/// Most background panel prefetches that may hold a state-DB handle at once.
/// Each holds a connection (a main-file, WAL and shm descriptor) for the whole
/// of its git reads; with every one of the eight background slots prefetching
/// on a large roster the descriptor count depended on scheduling (the
/// `bench-idle` `db_fds` ceiling flaked on it). Prefetch only seeds the switch
/// cache, so queueing behind three costs warm-up latency, never correctness.
const PREFETCH_DB_SLOTS: usize = 3;

static PREFETCH_SLOTS: (std::sync::Mutex<usize>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());

/// A held prefetch slot; released on drop.
struct PrefetchDbSlot;

impl PrefetchDbSlot {
    /// Wait for a free slot. Runs on a blocking worker, so parking is fine.
    fn take() -> Self {
        let (held, free) = &PREFETCH_SLOTS;
        let mut held = held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *held >= PREFETCH_DB_SLOTS {
            held = free
                .wait(held)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *held += 1;
        Self
    }
}

impl Drop for PrefetchDbSlot {
    fn drop(&mut self) {
        let (held, free) = &PREFETCH_SLOTS;
        *held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) -= 1;
        free.notify_one();
    }
}

/// Warm a not-yet-focused worktree's panel into the switch cache. Builds only
/// the path-keyed [`build_panel`] data (no sidebar/tab work, no `git log`
/// refresh) on a blocking worker, plus that worktree's cached LOC/disk numbers,
/// and ships them back so the event loop can serve the whole slice instantly
/// when the user switches to that worktree. Unlike [`spawn_model_hydration`]
/// this is fire-and-forget background warming — the result never replaces the
/// live frame, only seeds the cache.
pub(crate) fn spawn_panel_prefetch(
    tx: tokio_mpsc::UnboundedSender<crate::handlers::switch_cache::PrefetchResult>,
    cwd: std::path::PathBuf,
    generation: u64,
    mut hints: HydrateHints,
    waker: Option<std::sync::Arc<dyn thegn_ui_core::Waker>>,
) -> crate::sched::Admission {
    if crate::remote_mode::active() {
        return crate::sched::Admission::Unavailable;
    }
    if hints.scope.active_wt_tag.is_empty() {
        hints.scope.active_wt_tag = thegn_core::log_trace::wt_slug(&cwd);
    }
    // Prefetch is background warming — ride the background lane so it never
    // starves the active worktree's (ungated) interactive hydration.
    crate::sched::spawn_bg(move || {
        let mut completion = PanelPrefetchCompletion {
            tx: tx.clone(),
            path: cwd.clone(),
            generation,
            waker: waker.clone(),
            sent: false,
        };
        if !cwd.is_dir() {
            return;
        }
        // The prefetch holds its connection across the git reads `build_panel`
        // does, so the number of prefetches holding one at once is bounded.
        // Taken before the shared background slot: a prefetch queued here holds
        // no background slot, so it cannot starve the other background workers.
        let _slot = PrefetchDbSlot::take();
        let _db_slot = crate::sched::bg_db_slot();
        let Ok(db) = thegn_core::db::Db::open() else {
            return;
        };
        let app_cfg = load_hydration_config();
        let mut hints = hints;
        hints.background_prefetch = true;
        let panel = build_panel(&cwd, &db, &hints, &app_cfg);
        let (loc, disk) = crate::handlers::switch_cache::cached_measurements(&db, &cwd, &app_cfg);
        if tx
            .send(crate::handlers::switch_cache::PrefetchResult {
                path: cwd,
                generation: Some(generation),
                panel,
                loc,
                disk,
                successful: true,
                error: None,
            })
            .is_ok()
        {
            completion.sent = true;
            if let Some(w) = &waker {
                w.wake();
            }
        }
    })
}

/// Guarantees a terminal prefetch result on early return or panic, releasing
/// only the marker generation that dispatched this worker.
struct PanelPrefetchCompletion {
    tx: tokio_mpsc::UnboundedSender<crate::handlers::switch_cache::PrefetchResult>,
    path: std::path::PathBuf,
    generation: u64,
    waker: Option<std::sync::Arc<dyn thegn_ui_core::Waker>>,
    sent: bool,
}

impl Drop for PanelPrefetchCompletion {
    fn drop(&mut self) {
        if self.sent {
            return;
        }
        if self
            .tx
            .send(crate::handlers::switch_cache::PrefetchResult {
                path: self.path.clone(),
                generation: Some(self.generation),
                panel: crate::panel::PanelData::default(),
                loc: None,
                disk: None,
                successful: false,
                error: Some("Panel prefetch failed. Switch away and back to retry.".into()),
            })
            .is_ok()
            && let Some(waker) = &self.waker
        {
            waker.wake();
        }
    }
}

pub(crate) fn spawn_pr_cache_refresh(
    cwd: std::path::PathBuf,
    cfg: thegn_core::config::Config,
    waker: Option<TerminalWaker>,
) {
    spawn_pr_cache_refresh_with_generation(cwd, cfg, waker, None);
}

pub(crate) fn spawn_pr_cache_refresh_with_generation(
    cwd: std::path::PathBuf,
    cfg: thegn_core::config::Config,
    waker: Option<TerminalWaker>,
    generation: Option<(std::sync::Arc<std::sync::atomic::AtomicU64>, u64)>,
) {
    if crate::remote_mode::active() {
        return;
    }
    // Takes the worktree path, NOT the Session: the refreshers only ever read
    // the active tab's path, and a by-value Session is a String-heavy deep
    // clone on the loop thread at every call site (4× per worktree switch).
    let branch_cwd = cwd.clone();
    let branch_waker = waker.clone();
    let branch_generation = generation.clone();
    let disk_cfg = cfg.disk.clone();
    let poll_ttl_secs = cfg
        .watch
        .pr_interval_secs
        .max(crate::hydrate_schedule::PR_FLOOR_SECS);
    crate::sched::spawn_bg_replaceable(move || {
        let outcome = pr_refresh_blocking_fenced(&cwd, &cfg, PrSite::Ui, generation.as_ref());
        // A fetched PR cache, or (yielded) the daemon's cache, surfaces via a
        // model rehydrate; pulse the waker so an idle loop repaints promptly.
        if matches!(
            outcome,
            PrRefreshOutcome::Fetched | PrRefreshOutcome::Yielded
        ) && let Some(w) = &waker
        {
            let _ = w.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
    spawn_pr_branch_feed(
        branch_cwd,
        branch_waker,
        branch_generation,
        disk_cfg,
        poll_ttl_secs,
    );
}

/// Where a PR refresh runs (THE-2210). Lane-local on purpose: the tracker's
/// `RefreshSite` is a separate type, so neither lane depends on the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrSite {
    /// The interactive UI's `sched::spawn_bg` refresh.
    Ui,
    /// The daemon's headless PR poll (`daemon/producers/pr.rs`).
    Daemon,
}

/// What one [`pr_refresh_blocking`] pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrRefreshOutcome {
    /// Nothing ran to completion: no dir, no DB, the checkout moved under the
    /// fetch, or the pass was superseded.
    Skipped,
    /// The UI yielded to the daemon's live lease: no forge call was made, and
    /// the panel reloads from the PR cache the daemon writes.
    Yielded,
    /// The forge was asked and the pass completed (cache, review snapshot and
    /// events as applicable).
    Fetched,
}

/// Whether a PR (or mentions) pass at `site` makes its forge calls. Pure.
///
/// - The daemon always fetches: it holds the lease and is the only poller.
/// - The UI yields only when the daemon holds the live lease (`daemon_owns`)
///   AND the daemon actually polls this target (`daemon_covers`: a local
///   worktree whose cached PR is OPEN). A worktree with no cached PR, or a
///   closed/merged one, is not polled by the daemon, so the UI keeps
///   fetching it; that is how a PR opened outside thegn first appears.
/// - The UI never yields while its own connectivity holder is offline: the
///   PR refresh doubles as the offline recovery probe, and yielding would
///   leave the UI's offline chip latched while the daemon is online.
pub(crate) fn should_fetch(
    site: PrSite,
    daemon_owns: bool,
    daemon_covers: bool,
    ui_offline: bool,
) -> bool {
    match site {
        PrSite::Daemon => true,
        PrSite::Ui => ui_offline || !(daemon_owns && daemon_covers),
    }
}

/// True when the daemon's PR poll selects a worktree with this cached PR
/// state at this location: an OPEN PR on a local checkout. The UI yield and
/// the daemon's selection (`daemon/producers/pr.rs`) share this predicate so
/// a worktree is never left with no poller.
pub(crate) fn daemon_polls_pr(cached_state: Option<&str>, local: bool) -> bool {
    local && cached_state.is_some_and(|s| s.eq_ignore_ascii_case("OPEN"))
}

/// One blocking PR-panel refresh of `cwd`: snapshot the cached PR, fetch the
/// full feed, write the cache and review snapshot, and emit the PR events
/// (`pr_state_changed`, `pr_checks`, `pr_review_requested`, `merge_landed`,
/// `move_on_merge`). Shared by the UI refresh and the daemon's PR poll
/// (THE-2210). At [`PrSite::Ui`] it yields to the daemon's live `PrPoll`
/// lease (see [`should_fetch`]). Off-loop only: it blocks on git and the forge.
pub(crate) fn pr_refresh_blocking(
    cwd: &Path,
    cfg: &thegn_core::config::Config,
    site: PrSite,
) -> PrRefreshOutcome {
    pr_refresh_blocking_fenced(cwd, cfg, site, None)
}

fn pr_refresh_blocking_fenced(
    cwd: &Path,
    cfg: &thegn_core::config::Config,
    site: PrSite,
    generation: Option<&crate::hydrate_schedule::ScheduleFence>,
) -> PrRefreshOutcome {
    {
        if !cwd.is_dir() {
            return PrRefreshOutcome::Skipped;
        }
        let loc = thegn_core::remote::GitLoc::for_worktree(cwd);
        let _db_slot = crate::sched::bg_db_slot();
        let Ok(db) = thegn_core::db::Db::open() else {
            return PrRefreshOutcome::Skipped;
        };

        // Per-worktree cache key: the HOST path, never `loc.path()` (which
        // collides across sandboxed worktrees — see `worktree_cache_key`).
        let cache_key = thegn_core::remote::GitLoc::worktree_cache_key(cwd);
        let Ok(scope_before) = thegn_core::forge::checkout::checkout_scope(&loc) else {
            return PrRefreshOutcome::Skipped;
        };

        // Snapshot the old PR state BEFORE overwriting the cache. The raw
        // `(json, fetched_at)` row is kept as the CAS expectation for the
        // definitive write below (THE-2214 lease handover).
        let old_row: Option<(String, i64)> = db.get_pr_cache(&cache_key).ok().flatten();
        if thegn_core::connectivity::current() != thegn_core::connectivity::Connectivity::Offline
            && old_row.as_ref().is_some_and(|(_, fetched_at)| {
                cache_ttl_is_fresh(*fetched_at, thegn_core::util::now(), cfg.pr.ttl_secs)
            })
        {
            return PrRefreshOutcome::Skipped;
        }
        let old_pr: Option<Box<thegn_core::forge::model::PrStatus>> = old_row
            .as_ref()
            .and_then(|(json, _)| {
                serde_json::from_str::<thegn_core::forge::model::PrPanel>(json).ok()
            })
            .and_then(|p| {
                if !cached_pr_applies(
                    &p,
                    &cache_key,
                    &loc.path(),
                    &scope_before.branch,
                    Some(&scope_before),
                ) {
                    return None;
                }
                match p.state {
                    thegn_core::forge::model::PanelState::Pr(pr) => Some(pr),
                    _ => None,
                }
            });
        let old_pr_state = old_pr.as_ref().map(|pr| pr.state.clone());

        // UI yield (THE-2210): while the daemon holds the live PrPoll lease
        // and polls this worktree, make no forge call; the panel reloads from
        // the cache the daemon writes. Lease read only when it could matter.
        if site == PrSite::Ui {
            let covers = daemon_polls_pr(
                old_pr_state.as_deref(),
                matches!(loc, thegn_core::remote::GitLoc::Local(_)),
            );
            let ui_offline = thegn_core::connectivity::current()
                == thegn_core::connectivity::Connectivity::Offline;
            if covers
                && !ui_offline
                && !should_fetch(
                    site,
                    crate::producer_yield::daemon_owns(
                        thegn_core::producer_lease::ProducerKind::PrPoll,
                    ),
                    covers,
                    ui_offline,
                )
            {
                return PrRefreshOutcome::Yielded;
            }
        }

        // The full feed: PR + checks + review threads + issues (extras are
        // best-effort and never fail the panel).
        let forges = crate::forge_handle::get();
        let mut panel = forges.for_loc(&loc).pr_panel(
            &loc,
            thegn_core::forge::PrRef::Current,
            thegn_core::forge::PrDepth::Full,
        );
        let scope_after = thegn_core::forge::checkout::checkout_scope(&loc).ok();
        if scope_after.as_ref() != Some(&scope_before) {
            return PrRefreshOutcome::Skipped;
        }
        panel.source_scope = scope_after;
        if !cached_pr_applies(
            &panel,
            &cache_key,
            &loc.path(),
            &scope_before.branch,
            Some(&scope_before),
        ) {
            return PrRefreshOutcome::Skipped;
        }
        if generation.is_some_and(|(current, expected)| {
            current.load(std::sync::atomic::Ordering::Acquire) != *expected
        }) {
            return PrRefreshOutcome::Skipped;
        }
        // Feed the app-wide connectivity holder (this CLI path is the 20s PR
        // backstop + the offline recovery probe).
        if !crate::hydrate_schedule::generation_is_current(generation) {
            return PrRefreshOutcome::Skipped;
        }
        crate::connectivity_gate::report_pr_panel(&panel.state);
        let Ok(json) = serde_json::to_string(&panel) else {
            return PrRefreshOutcome::Skipped;
        };
        // Only overwrite the cache for DEFINITIVE states. A transient
        // Error/Offline/RateLimited (a network blip) must NOT clobber a good
        // cached PrPanel: doing so drops the cached PR/checks/threads (the panel
        // then renders only the error note) AND resets `old_pr_state` to `None`,
        // so a later OPEN→MERGED transition through the blip would miss its
        // notification + `move_on_merge` automation. Keeping the last-known row
        // preserves both the displayed data and the transition diff. See
        // `pr_state_is_definitive` and `github.rs`'s Offline doc ("Stale cached
        // data may still be shown").
        //
        // UI and daemon may both fetch at the lease handover; the CAS makes
        // exactly one of them the emitter. The write only lands while the row
        // still holds the `(json, fetched_at)` this pass diffed against; a
        // loser (another producer moved the row, or the write failed) stops
        // here, BEFORE the review-cache write and every event below, so a
        // transition is announced once. Non-definitive states write nothing
        // and behave as before.
        if pr_state_is_definitive(&panel.state)
            && crate::hydrate_schedule::generation_is_current(generation)
        {
            let expected = old_row.as_ref().map(|(j, at)| (j.as_str(), *at));
            let worktree = cwd.to_string_lossy().into_owned();
            match persist_pr_transition(
                &db,
                &cache_key,
                &panel.branch,
                &json,
                expected,
                old_pr_state.as_deref(),
                &panel,
                &worktree,
                crate::automation_runtime::submit,
            ) {
                Ok(true) => {}
                Ok(false) => return PrRefreshOutcome::Skipped,
                Err(error) => {
                    tracing::debug!(target: "thegn::pr", %error, "pr_cache CAS write failed; skipping emit");
                    return PrRefreshOutcome::Skipped;
                }
            }
        }

        // Deep review data is a separate complete snapshot. Fetching either
        // half failing leaves the previous snapshot untouched, so an outage
        // cannot turn a useful cached conversation into a partial one.
        if generation.is_some_and(|(current, expected)| {
            current.load(std::sync::atomic::Ordering::Acquire) != *expected
        }) {
            return PrRefreshOutcome::Skipped;
        }
        if let thegn_core::forge::model::PanelState::Pr(pr) = &panel.state
            && let Some((owner, repo)) = thegn_core::forge::model::owner_repo_from_url(&pr.url)
        {
            let deep_forge = forges.for_loc(&loc);
            if let (Ok(conversation), Ok(diff)) = (
                deep_forge.conversation(
                    &loc,
                    &thegn_core::forge::RepoRef { owner, repo },
                    pr.number,
                ),
                deep_forge.pr_diff(&loc, thegn_core::forge::PrRef::Current),
            ) {
                if thegn_core::forge::checkout::checkout_scope(&loc)
                    .ok()
                    .as_ref()
                    != Some(&scope_before)
                {
                    return PrRefreshOutcome::Skipped;
                }
                let snapshot = thegn_core::review::PrReviewSnapshot {
                    worktree_key: cache_key.clone(),
                    // Review-cache identity follows the checked-out local
                    // branch, just like pr_cache. The PR head ref may use a
                    // different name for fork/remote workflows.
                    branch: panel.branch.clone(),
                    pr_number: pr.number,
                    head_oid: pr.head_ref_oid.clone(),
                    fetched_at: thegn_core::util::now(),
                    conversation,
                    diff,
                };
                // Complete payload only; DB failures are cache misses on the
                // next hydrate and do not affect the primary PR refresh.
                if crate::hydrate_schedule::generation_is_current(generation) {
                    let _ = db.put_pr_review_cache(&snapshot);
                }
            }
        }

        if !crate::hydrate_schedule::generation_is_current(generation) {
            return PrRefreshOutcome::Skipped;
        }

        // Typed automation edges come from authoritative old/new forge cache
        // facts, never notification prose. First fetch is a baseline only.
        if let (Some(old), thegn_core::forge::model::PanelState::Pr(pr)) =
            (old_pr.as_deref(), &panel.state)
        {
            let (checks_edge, review_requested_edge) = pr_automation_edges(old, pr);
            let wt = cwd.to_string_lossy().into_owned();
            if let Some(new_passed) = checks_edge {
                crate::automation_events::submit_fact(
                    thegn_core::automation::AutomationEventKind::PrChecks,
                    format!("pr:{}:checks:{}:{new_passed}", pr.number, pr.head_ref_oid),
                    Some(wt.clone()),
                    Some(format!(
                        "PR #{} checks {}",
                        pr.number,
                        if new_passed { "passed" } else { "not passed" }
                    )),
                    crate::automation_events::EventFacts {
                        branch: Some(panel.branch.clone()),
                        pr_checks_passed: Some(new_passed),
                        ..Default::default()
                    },
                );
            }
            if review_requested_edge {
                crate::automation_events::submit_fact(
                    thegn_core::automation::AutomationEventKind::PrReviewRequested,
                    format!("pr:{}:review_requested:{}", pr.number, pr.head_ref_oid),
                    Some(wt),
                    Some(format!("PR #{} review requested", pr.number)),
                    crate::automation_events::EventFacts {
                        branch: Some(panel.branch.clone()),
                        pr_review_requested: Some(true),
                        ..Default::default()
                    },
                );
            }
        }

        // Lifecycle automation runs only when this pass observed a PR state edge.
        if let thegn_core::forge::model::PanelState::Pr(ref pr) = panel.state
            && let Some(old) = &old_pr_state
            && old != &pr.state
        {
            let wt = cwd.to_string_lossy();

            // Lifecycle automation: on merge, move this worktree's linked
            // issue(s) to Done on their tracker (opt-in via `[issues].move_on_merge`).
            if cfg.issues.move_on_merge
                && pr.state == "MERGED"
                && let Ok(linked) = db.linked_issue_refs(&wt)
                && !linked.is_empty()
            {
                let local_cwd = matches!(loc, thegn_core::remote::GitLoc::Local(_)).then_some(cwd);
                let issues_cfg = crate::repo_issues::for_merge_refresh(cfg, local_cwd);
                let mut router = thegn_svc::issue::IssueRouter::from_config(&issues_cfg);
                // Provider-as-plugin: append live plugin issue providers.
                crate::plugin_providers::extend_issue_router(&mut router, &issues_cfg);
                if router.is_configured() {
                    for (id, error) in
                        crate::handlers::tracker::move_linked_issues_done(&router, &linked)
                    {
                        let message =
                            crate::hydrate_tracker::move_on_merge_failure_message(&id, &error);
                        if let Err(error) = crate::automation_events::emit_once(
                            &db,
                            "automation_failed",
                            &id,
                            &message,
                            &wt,
                        ) {
                            tracing::debug!(target: "thegn::issues", issue = %id, %error, "could not persist move-on-merge failure notification");
                        }
                    }
                }
            }
        }

        PrRefreshOutcome::Fetched
    }
}

/// A stamp from the future (the wall clock stepped backwards since it was
/// written) is stale, not fresh: otherwise the refresh would be skipped until
/// the clock caught up again, however far back it jumped.
fn cache_ttl_is_fresh(fetched_at: i64, now: i64, ttl_secs: u64) -> bool {
    let age = now.saturating_sub(fetched_at);
    (0..thegn_core::time_policy::saturating_i64(u128::from(ttl_secs))).contains(&age)
}

#[cfg(test)]
mod cache_ttl_tests {
    use super::cache_ttl_is_fresh;

    #[test]
    fn provider_cache_ttl_bounds_repeated_refreshes() {
        assert!(cache_ttl_is_fresh(100, 129, 30));
        assert!(!cache_ttl_is_fresh(100, 130, 30));
        assert!(!cache_ttl_is_fresh(100, 101, 0));
    }

    /// After the wall clock steps backwards, a stamp written before the step
    /// lies in the future; it must not keep the cache "fresh" until the clock
    /// catches up.
    #[test]
    fn provider_cache_ttl_treats_a_future_stamp_as_stale() {
        assert!(!cache_ttl_is_fresh(10_000, 100, 30));
        assert!(!super::pr_branch_feed_fresh(10_000, 100, 30));
        assert!(cache_ttl_is_fresh(100, 100, 30));
    }
}

/// Whether a PR pass whose definitive `pr_cache` CAS write returned `cas`
/// owns the transition's events. Pure. Only a write that actually landed
/// (`Ok(true)`) emits: `Ok(false)` means another producer (UI or daemon at
/// the lease handover) moved the row first and emits instead; an `Err` left
/// the row untouched, so the next pass re-diffs the same old row and emits.
pub(crate) fn pr_cas_should_emit(cas: &anyhow::Result<bool>) -> bool {
    matches!(cas, Ok(true))
}

#[expect(
    clippy::too_many_arguments,
    reason = "the transition seam binds the cache observation, panel payload, and event subscriber"
)]
fn persist_pr_transition(
    db: &thegn_core::db::Db,
    cache_key: &str,
    branch: &str,
    json: &str,
    expected: Option<(&str, i64)>,
    old_state: Option<&str>,
    panel: &thegn_core::forge::model::PrPanel,
    worktree: &str,
    mut submit: impl FnMut(thegn_core::automation::AutomationEvent),
) -> anyhow::Result<bool> {
    use thegn_core::store::CacheStore;

    let cas = db.put_pr_cache_if(cache_key, branch, json, expected);
    if !pr_cas_should_emit(&cas) {
        return cas;
    }

    if let (Some(old), thegn_core::forge::model::PanelState::Pr(pr)) = (old_state, &panel.state)
        && old != pr.state
    {
        let pr_ref = format!("pr:{}", pr.number);
        let message = format!("PR #{} {} → {}", pr.number, old, pr.state);
        let merged = pr.state == "MERGED";
        if let Err(error) = crate::automation_events::emit_with_facts_using(
            db,
            "pr_state_changed",
            &pr_ref,
            &message,
            worktree,
            crate::automation_events::EventFacts {
                branch: Some(panel.branch.clone()),
                pr_merged: Some(merged),
                ..Default::default()
            },
            &mut submit,
        ) {
            tracing::debug!(target: "thegn::pr", %error, "could not persist PR state notification");
        }
        if merged {
            let origin = crate::automation_events::take_merge_origin(db, worktree);
            crate::automation_events::submit_fact_using(
                thegn_core::automation::AutomationEventKind::MergeLanded,
                format!("{pr_ref}:merged"),
                Some(worktree.to_string()),
                Some(message),
                crate::automation_events::EventFacts {
                    branch: Some(panel.branch.clone()),
                    pr_merged: Some(true),
                    origin,
                    ..Default::default()
                },
                submit,
            );
        }
    }
    Ok(true)
}

#[cfg(test)]
mod pr_cas_tests {
    use super::{persist_pr_transition, pr_cas_should_emit};
    use thegn_core::store::CacheStore;

    #[test]
    fn pr_cas_only_a_landed_write_emits() {
        assert!(pr_cas_should_emit(&Ok(true)));
        assert!(!pr_cas_should_emit(&Ok(false)));
        assert!(!pr_cas_should_emit(&Err(anyhow::anyhow!("busy"))));
    }

    /// UI and daemon both diff against the same old row at the lease
    /// handover: exactly one of them is the emitter.
    #[test]
    fn pr_cas_two_passes_over_one_old_row_emit_once() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_pr_cache("/wt/a", "br", "{\"old\":1}").unwrap();
        let old = db.get_pr_cache("/wt/a").unwrap().unwrap();
        let expected = Some((old.0.as_str(), old.1));
        let emits = [
            db.put_pr_cache_if("/wt/a", "br", "{\"new\":1}", expected),
            db.put_pr_cache_if("/wt/a", "br", "{\"new\":1}", expected),
        ]
        .iter()
        .filter(|cas| pr_cas_should_emit(cas))
        .count();
        assert_eq!(emits, 1);
    }

    /// A UI/daemon handover may outlive one process and leave an old read in
    /// flight. Only the pass that advances the persisted revision records the
    /// transition; a later revision can still record its own transition.
    #[test]
    fn overlapping_pr_passes_persist_one_event_per_revision_across_restart() {
        use thegn_core::automation::AutomationEventKind;
        use thegn_core::forge::model::PrPanel;
        use thegn_core::store::NotificationStore;

        fn fixture(state: &str, revision: &str) -> (String, PrPanel) {
            let json = serde_json::json!({
                "kind": "pr",
                "number": 42,
                "title": "Sample PR",
                "state": state,
                "url": "https://example.com/acme/repo/pull/42",
                "headRefName": "feature",
                "headRefOid": revision,
                "baseRefName": "main",
                "worktree": "/wt/a",
                "branch": "feature",
                "fetched_at": 1,
                "threads": [],
                "issues": [],
                "source_scope": null
            })
            .to_string();
            let panel = serde_json::from_str::<PrPanel>(&json).unwrap();
            (json, panel)
        }

        fn apply(
            db: &thegn_core::db::Db,
            panel: &PrPanel,
            json: &str,
            expected: Option<(&str, i64)>,
            old_state: &str,
            subscriber: &std::sync::mpsc::Sender<thegn_core::automation::AutomationEvent>,
        ) -> anyhow::Result<bool> {
            persist_pr_transition(
                db,
                "/wt/a",
                "feature",
                json,
                expected,
                Some(old_state),
                panel,
                "/wt/a",
                {
                    let subscriber = subscriber.clone();
                    move |event| {
                        subscriber
                            .send(event)
                            .expect("isolated subscriber receiver");
                    }
                },
            )
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let (open_json, _) = fixture("OPEN", "r0");
        let (merged_json, merged) = fixture("MERGED", "r0");
        let (stale_json, stale) = fixture("CLOSED", "r0");
        let (next_json, next) = fixture("CLOSED", "r1");
        let initial = thegn_core::db::Db::open_at(&path).unwrap();
        initial
            .put_pr_cache("/wt/a", "feature", &open_json)
            .unwrap();
        let ui_observation = initial.get_pr_cache("/wt/a").unwrap().unwrap();
        let daemon = thegn_core::db::Db::open_at(&path).unwrap();
        let daemon_observation = daemon.get_pr_cache("/wt/a").unwrap().unwrap();
        assert_eq!(ui_observation, daemon_observation);
        let (subscriber, received) = std::sync::mpsc::channel();

        let expected = Some((ui_observation.0.as_str(), ui_observation.1));
        assert!(matches!(
            apply(
                &initial,
                &merged,
                &merged_json,
                expected,
                "OPEN",
                &subscriber,
            ),
            Ok(true)
        ));
        drop(initial);
        let restarted = thegn_core::db::Db::open_at(&path).unwrap();
        let winner = restarted.get_pr_cache("/wt/a").unwrap().unwrap();
        assert_eq!(winner.0, merged_json);
        let persisted = restarted.get_all_notifications(10).unwrap();
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].kind.as_str(), "pr_state_changed");
        assert_eq!(persisted[0].source_ref, "pr:42");
        assert_eq!(persisted[0].message, "PR #42 OPEN → MERGED");
        let first_delivery: Vec<_> = received.try_iter().collect();
        assert_eq!(first_delivery.len(), 2);
        assert!(first_delivery.iter().any(|event| {
            event.kind == AutomationEventKind::Notification
                && event.source_ref.as_deref() == Some("pr:42")
                && event.message.as_deref() == Some("PR #42 OPEN → MERGED")
                && event.pr_merged == Some(true)
        }));
        assert!(first_delivery.iter().any(|event| {
            event.kind == AutomationEventKind::MergeLanded && event.pr_merged == Some(true)
        }));

        // The daemon still holds its old observation after restart. Its CAS
        // loses cleanly and cannot replace the winner or submit another event.
        let stale_expected = Some((daemon_observation.0.as_str(), daemon_observation.1));
        assert!(matches!(
            apply(
                &daemon,
                &stale,
                &stale_json,
                stale_expected,
                "OPEN",
                &subscriber,
            ),
            Ok(false)
        ));
        let after_stale = restarted.get_pr_cache("/wt/a").unwrap().unwrap();
        assert_eq!(after_stale.0, merged_json);
        assert_eq!(restarted.get_all_notifications(10).unwrap().len(), 1);
        assert_eq!(received.try_iter().count(), 0);

        let next_expected = Some((winner.0.as_str(), winner.1));
        assert!(matches!(
            apply(
                &restarted,
                &next,
                &next_json,
                next_expected,
                "MERGED",
                &subscriber,
            ),
            Ok(true)
        ));
        let events = restarted.get_all_notifications(10).unwrap();
        assert_eq!(events.len(), 2);
        assert_ne!(events[0].id, events[1].id);
        assert_ne!(events[0].message, events[1].message);
        let second_delivery: Vec<_> = received.try_iter().collect();
        assert_eq!(second_delivery.len(), 1);
        assert_eq!(second_delivery[0].kind, AutomationEventKind::Notification);
        assert_eq!(
            second_delivery[0].message.as_deref(),
            Some("PR #42 MERGED → CLOSED")
        );
    }

    /// Source-order pin: the refresh calls the shared transition helper before
    /// review-cache writes and later event producers; inside the helper the CAS
    /// gate precedes both notification and merge-fact submission.
    #[test]
    fn pr_cas_precedes_every_emit_in_refresh_body() {
        let src = include_str!("hydrate.rs");
        let start = src
            .find("fn pr_refresh_blocking_fenced(")
            .expect("refresh body");
        let end = start
            + src[start..]
                .find("PrRefreshOutcome::Fetched")
                .expect("body end");
        let body = &src[start..end];
        let gate = body
            .find("match persist_pr_transition(")
            .expect("transition gate in refresh body");
        assert!(
            !body.contains("db.put_pr_cache(&"),
            "the definitive write must be the CAS"
        );
        assert!(
            gate < body
                .find("put_pr_review_cache(")
                .expect("review cache write")
        );
        for later in ["submit_fact(", "move_linked_issues_done("] {
            let first = body
                .find(later)
                .unwrap_or_else(|| panic!("{later} in body"));
            assert!(gate < first, "{later} must follow the CAS gate");
        }
        let helper_start = src
            .find("fn persist_pr_transition(")
            .expect("transition helper");
        let helper_end = src[helper_start..]
            .find("#[cfg(test)]\nmod pr_cas_tests")
            .expect("helper end")
            + helper_start;
        let helper = &src[helper_start..helper_end];
        let cas = helper.find("put_pr_cache_if(").expect("CAS write");
        let cas_gate = helper
            .find("pr_cas_should_emit(&cas)")
            .expect("CAS result gate");
        assert!(cas < cas_gate);
        for later in ["emit_with_facts_using(", "submit_fact_using("] {
            assert!(cas_gate < helper.find(later).expect("transition emission"));
        }
    }
}

struct RepoPrBranchPolls(std::sync::Mutex<std::collections::BTreeMap<String, Instant>>);

impl RepoPrBranchPolls {
    const fn new() -> Self {
        Self(std::sync::Mutex::new(std::collections::BTreeMap::new()))
    }

    fn claim(&self, repo_root: &str, now: Instant, ttl_secs: u64) -> bool {
        let mut polls = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let ttl = Duration::from_secs(ttl_secs);
        polls.retain(|_, last| now.saturating_duration_since(*last) < ttl);
        if polls
            .get(repo_root)
            .is_some_and(|last| now.saturating_duration_since(*last) < ttl)
        {
            return false;
        }
        polls.insert(repo_root.to_owned(), now);
        true
    }
}

static PR_BRANCH_FEED_POLLS: RepoPrBranchPolls = RepoPrBranchPolls::new();

fn pr_branch_feed_fresh(fetched_at: i64, now: i64, ttl_secs: u64) -> bool {
    cache_ttl_is_fresh(fetched_at, now, ttl_secs)
}

fn claim_pr_branch_feed_poll(
    polls: &RepoPrBranchPolls,
    repo_root: &str,
    cached_at: Option<i64>,
    wall_now: i64,
    monotonic_now: Instant,
    ttl_secs: u64,
) -> bool {
    !cached_at.is_some_and(|fetched_at| pr_branch_feed_fresh(fetched_at, wall_now, ttl_secs))
        && polls.claim(repo_root, monotonic_now, ttl_secs)
}

/// Sibling feed: repo-wide open-PR headers join onto branch rows as badges
/// and back the branches view's open-in-browser. It also runs on-merge
/// auto-clean, the `pr_linked` producer and the mentions producer. The forge
/// ladder is a blocking seam, so it runs on a background worker. UI-only: the
/// daemon does not poll the open-PR list (THE-2210).
fn spawn_pr_branch_feed(
    branch_cwd: std::path::PathBuf,
    branch_waker: Option<TerminalWaker>,
    branch_generation: Option<crate::hydrate_schedule::ScheduleFence>,
    disk_cfg: thegn_core::config::DiskConfig,
    poll_ttl_secs: u64,
) {
    crate::sched::spawn_bg_replaceable(move || {
        if branch_generation
            .as_ref()
            .is_some_and(|(current, expected)| {
                current.load(std::sync::atomic::Ordering::Acquire) != *expected
            })
        {
            return;
        }
        let cwd = branch_cwd;
        if !cwd.is_dir() {
            return;
        }
        // This cache is keyed by the root checkout, so fetch that repository's
        // origin rather than an active worktree's possibly overridden remote.
        let root_path = thegn_core::repo::main_worktree(&cwd).unwrap_or_else(|| cwd.clone());
        let repo_root = root_path.to_string_lossy().into_owned();
        let loc = thegn_core::remote::GitLoc::Local(root_path);
        let forges = crate::forge_handle::get();
        let forge = forges.for_loc(&loc);
        let Ok(db) = thegn_core::db::Db::open() else {
            return;
        };
        let now = thegn_core::util::now();
        let cached_at = db
            .get_pr_branch_cache(&repo_root)
            .ok()
            .flatten()
            .map(|(_, fetched_at)| fetched_at);
        if !claim_pr_branch_feed_poll(
            &PR_BRANCH_FEED_POLLS,
            &repo_root,
            cached_at,
            now,
            Instant::now(),
            poll_ttl_secs,
        ) {
            mentions_poll(&db, &repo_root, &loc, forge, PrSite::Ui, || {
                load_hydration_config().notifications.github_mentions
            });
            return;
        }
        let origin_before = thegn_core::forge::model::repo_identity_from_remote_url(
            &loc.origin_url().unwrap_or_default(),
        );
        // Newest-first, paged: a repo with more open PRs than one page (100)
        // used to be silently truncated to an arbitrary 100.
        let prs = forge.pr_list(&loc, 300);
        let origin_after = thegn_core::forge::model::repo_identity_from_remote_url(
            &loc.origin_url().unwrap_or_default(),
        );
        if let Ok(prs) = prs
            && origin_before.is_some()
            && origin_before == origin_after
            && let Ok(json) = serde_json::to_string(&prs)
        {
            // On-merge auto-clean (background worktrees only): a branch that had
            // an open PR last round but is gone from the open set now has
            // transitioned (merged or closed). Resolve the precise state and, if
            // it matches the configured policy, reclaim that worktree's
            // `target/`. The active worktree is never touched (you may still be
            // working in it), nor one with a thegn-spawned build in flight.
            if (disk_cfg.auto_clean_on_merge || disk_cfg.clean_on_pr_closed)
                && let Some(source_repo) = origin_after.as_ref()
            {
                maybe_clean_merged_worktrees(&db, &cwd, &repo_root, &prs, source_repo, &disk_cfg);
            }

            // pr_linked producer: a PR newly entering the open set whose head
            // branch belongs to a linked worktree (or matches a linked
            // issue's branch_hint) notifies that worktree. Snapshot the OLD
            // open set before the cache overwrite below; a missing prior
            // cache emits nothing (first-fetch guard).
            let old_open: Option<std::collections::HashSet<String>> = db
                .get_pr_branch_cache(&repo_root)
                .ok()
                .flatten()
                .and_then(|(old_json, _)| {
                    thegn_core::forge::model::pr_headers_for_repo(
                        &old_json,
                        origin_before.as_ref()?,
                    )
                })
                .map(|rows| {
                    rows.into_iter()
                        .filter(|p| p.state.eq_ignore_ascii_case("OPEN"))
                        .map(|p| p.head_ref)
                        .collect()
                });
            if let Some(old_open) = old_open {
                let rows = pr_linked_notifications_lazy(&old_open, &prs, || {
                    use thegn_core::store::WorkspaceStore;
                    let wts: Vec<(String, String, Vec<String>)> = db
                        .worktrees()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|w| w.repo_root == repo_root)
                        .map(|w| {
                            let linked = db.linked_issues(&w.worktree).unwrap_or_default();
                            (w.worktree, w.branch, linked)
                        })
                        .collect();
                    let mut hints: Vec<(String, String, String)> = Vec::new();
                    for (path, _branch, linked) in &wts {
                        if linked.is_empty() {
                            continue;
                        }
                        if let Ok(cached) = db.get_all_issue_cache(path) {
                            for (_provider, cache_json) in cached {
                                let Some(issues) =
                                    thegn_core::issue::IssueCacheEntry::parse(&cache_json)
                                        .map(|entry| entry.issues)
                                else {
                                    continue;
                                };
                                for i in issues {
                                    if let Some(h) = i.branch_hint
                                        && linked.contains(&i.id)
                                    {
                                        hints.push((i.number, h, path.clone()));
                                    }
                                }
                            }
                        }
                    }
                    (wts, hints)
                });
                for (source_ref, msg, wt) in rows {
                    let _ =
                        crate::automation_events::emit(&db, "pr_linked", &source_ref, &msg, &wt); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                }
            }

            if let Some(source_repo) = origin_after {
                let cache = thegn_core::forge::model::PrBranchCache {
                    rows: thegn_core::forge::model::parse_pr_headers(&json),
                    source_repo,
                };
                if let Ok(stamped) = serde_json::to_string(&cache)
                    && crate::hydrate_schedule::generation_is_current(branch_generation.as_ref())
                {
                    let _ = db.put_pr_branch_cache(&repo_root, &stamped); // best-effort cache write
                }
            }

            // Mentioned producer (see [`mentions_poll`]); the UI yields it to
            // the daemon's live Mentions lease (THE-2210).
            mentions_poll(&db, &repo_root, &loc, forge, PrSite::Ui, || {
                load_hydration_config().notifications.github_mentions
            });

            if let Some(w) = &branch_waker {
                let _ = w.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
            }
        }
    });
}

#[cfg(test)]
mod pr_branch_feed_poll_tests {
    use super::RepoPrBranchPolls;
    use std::time::{Duration, Instant};

    #[test]
    fn worktrees_in_one_repo_share_the_repo_poll_ttl() {
        let polls = RepoPrBranchPolls::new();
        let repo_root = "/repo/root";
        let worktrees = ["/repo/root", "/repo/wt-a", "/repo/wt-b", "/repo/wt-c"];
        let first_at = Instant::now();
        let first = worktrees
            .iter()
            .filter(|_| polls.claim(repo_root, first_at, 30))
            .count();
        let within_at = first_at + Duration::from_secs(29);
        let within_ttl = worktrees
            .iter()
            .filter(|_| polls.claim(repo_root, within_at, 30))
            .count();
        let after_at = first_at + Duration::from_secs(30);
        let after_ttl = worktrees
            .iter()
            .filter(|_| polls.claim(repo_root, after_at, 30))
            .count();

        assert_eq!(first, 1);
        assert_eq!(within_ttl, 0);
        assert_eq!(after_ttl, 1);
    }

    #[test]
    fn future_persisted_stamp_does_not_bypass_recent_monotonic_claim() {
        let polls = RepoPrBranchPolls::new();
        let first_claim = Instant::now();

        assert!(super::claim_pr_branch_feed_poll(
            &polls,
            "/repo/root",
            None,
            100,
            first_claim,
            30
        ));
        assert!(!super::claim_pr_branch_feed_poll(
            &polls,
            "/repo/root",
            Some(100),
            99,
            first_claim + Duration::from_secs(1),
            30
        ));
        assert!(super::claim_pr_branch_feed_poll(
            &polls,
            "/repo/root",
            Some(100),
            99,
            first_claim + Duration::from_secs(30),
            30
        ));
    }
}

/// One mentions poll of `repo_root` from the daemon (THE-2210): the same
/// throttled, emit-once body the UI's branch feed runs. Returns the number of
/// mentions the forge returned (0 when throttled, disabled or failed).
/// Blocking: it calls the forge.
pub(crate) fn mentions_blocking(repo_root: &Path, cfg: &thegn_core::config::Config) -> usize {
    if !repo_root.is_dir() {
        return 0;
    }
    let Ok(db) = thegn_core::db::Db::open() else {
        return 0;
    };
    let root = repo_root.to_string_lossy().into_owned();
    let loc = thegn_core::remote::GitLoc::Local(repo_root.to_path_buf());
    let forges = crate::forge_handle::get();
    let forge = forges.for_loc(&loc);
    let enabled = cfg.notifications.github_mentions;
    mentions_poll(&db, &root, &loc, forge, PrSite::Daemon, || enabled)
}

/// Most repo roots the daemon's mentions poll covers per tick.
pub(crate) const DAEMON_MENTION_ROOTS: usize = 32;

/// The repo roots the daemon's mentions poll lists: the most recently opened
/// registered repos, at most [`DAEMON_MENTION_ROOTS`]. Shared with the UI
/// yield so a repo outside the cap is never left with no poller.
pub(crate) fn daemon_mention_roots(db: &thegn_core::db::Db) -> Vec<String> {
    let limit = i64::try_from(DAEMON_MENTION_ROOTS).unwrap_or(i64::MAX);
    let mut roots = db.recent_repos(limit).unwrap_or_default();
    roots.truncate(DAEMON_MENTION_ROOTS);
    roots
}

/// The mentions throttle: one forge call per repo per this many seconds.
/// Seconds, like the `gh_mentions` stamp (`util::now()`); the pre-THE-2210
/// block compared the seconds stamp against a millisecond constant, which
/// throttled to ~3.5 days instead of the documented 5 minutes.
pub(crate) const MENTION_POLL_SECS: i64 = 5 * 60;

/// True when the `gh_mentions` stamp (`last`, unix seconds as written by
/// [`mentions_poll`]) allows another poll at `now` (unix seconds). Pure.
pub(crate) fn mention_poll_due(last: Option<i64>, now: i64) -> bool {
    last.is_none_or(|last| now.saturating_sub(last) >= MENTION_POLL_SECS)
}

/// [`mention_poll_due`] for `repo_root`'s stored stamp.
pub(crate) fn mention_root_due(db: &thegn_core::db::Db, repo_root: &str, now: i64) -> bool {
    let last = db
        .get_ui_state("gh_mentions", repo_root)
        .ok()
        .flatten()
        .and_then(|v| v.parse::<i64>().ok());
    mention_poll_due(last, now)
}

/// Mentioned producer: poll GitHub's notifications API for @mentions in this
/// repo (`reason == "mention"`). Throttled to one REST call per repo per 5
/// minutes via a `gh_mentions` ui_state stamp shared by the UI and the daemon
/// (checked before the config load, so the steady-state cost is one SELECT);
/// the `ghn:<thread>:<updated_at>` ref + store-side emit-once keeps it to one
/// row per mention event even across the UI→daemon handover. Chosen over
/// scanning review-thread bodies for `@login`: the API covers issues AND PRs
/// repo-wide with GitHub's own mention detection, while thread snippets are
/// truncated and per-PR only. At [`PrSite::Ui`] it yields to the daemon's
/// live Mentions lease (no stamp, no forge call).
fn mentions_poll(
    db: &thegn_core::db::Db,
    repo_root: &str,
    loc: &thegn_core::remote::GitLoc,
    forge: &dyn thegn_core::forge::Forge,
    site: PrSite,
    enabled: impl FnOnce() -> bool,
) -> usize {
    let now = thegn_core::util::now();
    if !mention_root_due(db, repo_root, now) {
        return 0;
    }
    if site == PrSite::Ui {
        let ui_offline =
            thegn_core::connectivity::current() == thegn_core::connectivity::Connectivity::Offline;
        let owns =
            crate::producer_yield::daemon_owns(thegn_core::producer_lease::ProducerKind::Mentions);
        // The daemon polls only the roots it lists; any other repo stays the
        // UI's to poll.
        let covers = owns && daemon_mention_roots(db).iter().any(|r| r == repo_root);
        if !should_fetch(site, owns, covers, ui_offline) {
            return 0;
        }
    }
    if !enabled() {
        return 0;
    }
    let Some(repo) = forge.repo_ref(loc) else {
        return 0;
    };
    // Stamp before the fetch so a failing fetch can't retry hot.
    let _ = db.set_ui_state("gh_mentions", repo_root, &now.to_string()); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
    let Ok(mentions) = forge.mentions(loc, &repo) else {
        return 0;
    };
    // Reached the forge — online evidence for the app-wide holder.
    thegn_core::connectivity::report_success();
    let n = mentions.len();
    for (source_ref, msg) in mentions {
        // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
        let _ = crate::automation_events::emit_once(db, "mentioned", &source_ref, &msg, repo_root);
    }
    n
}

fn pr_checks_passed(pr: &thegn_core::forge::model::PrStatus) -> bool {
    pr.checks.total > 0 && pr.checks.failed == 0 && pr.checks.pending == 0
}

fn pr_review_requested(pr: &thegn_core::forge::model::PrStatus) -> bool {
    pr.review_decision.as_deref() == Some("REVIEW_REQUIRED")
}

pub(crate) fn pr_automation_edges(
    old: &thegn_core::forge::model::PrStatus,
    new: &thegn_core::forge::model::PrStatus,
) -> (Option<bool>, bool) {
    let old_passed = pr_checks_passed(old);
    let new_passed = pr_checks_passed(new);
    (
        (old_passed != new_passed).then_some(new_passed),
        !pr_review_requested(old) && pr_review_requested(new),
    )
}

/// The pure diff behind the `pr_linked` producer: for each PR whose head
/// branch is NEW to the repo's open set, emit one `(source_ref, message,
/// worktree_path)` row when the branch belongs to a worktree with linked
/// issues, or matches a linked issue's provider `branch_hint`. Worktree-branch
/// matches win over hint matches; one emit per PR. Pure so the emit-once
/// semantics are unit-testable without a DB.
///
/// `worktrees`: `(path, branch, linked issue ids)` for this repo's worktrees.
/// `hints`: `(issue number, branch_hint, worktree path)` for linked issues.
pub(crate) fn pr_linked_notifications(
    old_open: &std::collections::HashSet<String>,
    prs: &[thegn_core::forge::model::PrHeader],
    worktrees: &[(String, String, Vec<String>)],
    hints: &[(String, String, String)],
) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for pr in prs {
        if old_open.contains(&pr.head_ref) {
            continue;
        }
        let source_ref = format!("pr:{}", pr.number);
        if let Some((path, _, linked)) = worktrees
            .iter()
            .find(|(_, b, linked)| *b == pr.head_ref && !linked.is_empty())
        {
            out.push((
                source_ref,
                format!(
                    "PR #{} opened for {} (linked: {})",
                    pr.number,
                    pr.head_ref,
                    linked.join(", ")
                ),
                path.clone(),
            ));
        } else if let Some((number, _, path)) =
            hints.iter().find(|(_, hint, _)| *hint == pr.head_ref)
        {
            out.push((
                source_ref,
                format!(
                    "PR #{} opened for {} (issue {})",
                    pr.number, pr.head_ref, number
                ),
                path.clone(),
            ));
        }
    }
    out
}

/// The linked-worktree and branch-hint inputs `pr_linked_notifications`
/// joins against.
type PrLinkedInputs = (
    Vec<(String, String, Vec<String>)>,
    Vec<(String, String, String)>,
);

/// `pr_linked_notifications`, loading its inputs only when some PR head is
/// new to the open set. Gathering them costs a `linked_issues` read per repo
/// worktree plus a parse of every linked worktree's issue cache, and on a
/// steady-state feed poll every PR was already open, so nothing can emit.
pub(crate) fn pr_linked_notifications_lazy(
    old_open: &std::collections::HashSet<String>,
    prs: &[thegn_core::forge::model::PrHeader],
    load: impl FnOnce() -> PrLinkedInputs,
) -> Vec<(String, String, String)> {
    if prs.iter().all(|pr| old_open.contains(&pr.head_ref)) {
        return Vec::new();
    }
    let (worktrees, hints) = load();
    pr_linked_notifications(old_open, prs, &worktrees, &hints)
}

type OpenPrMaps = (
    std::collections::BTreeMap<String, usize>,
    std::collections::BTreeMap<String, u64>,
);

/// Read a repo-rooted cache against the root checkout's origin. Callers memoize
/// it per repository per hydration. No remote worktree is contacted to paint
/// a background badge, and a missing/legacy cache performs no git operation.
fn scoped_open_pr_maps(db: &thegn_core::db::Db, repo_root: &str) -> Option<OpenPrMaps> {
    let json = db.get_pr_branch_cache(repo_root).ok().flatten()?.0;
    let (cached, rows) = thegn_core::forge::model::parse_pr_branch_cache(&json);
    let cached = cached?;
    let loc = thegn_core::remote::GitLoc::Local(std::path::PathBuf::from(repo_root));
    let expected = thegn_core::forge::model::repo_identity_from_remote_url(&loc.origin_url()?)?;
    if !cached.matches(&expected) {
        return None;
    }
    let mut counts = std::collections::BTreeMap::new();
    let mut numbers: std::collections::BTreeMap<String, Option<u64>> = Default::default();
    for pr in rows.into_iter().filter(|pr| {
        pr.state.eq_ignore_ascii_case("open")
            && thegn_core::forge::model::pr_url_in_repo_identity(&pr.url, &expected)
    }) {
        *counts.entry(pr.head_ref.clone()).or_insert(0) += 1;
        numbers
            .entry(pr.head_ref)
            .and_modify(|number| *number = None)
            .or_insert(Some(pr.number));
    }
    Some((
        counts,
        numbers
            .into_iter()
            .filter_map(|(b, n)| n.map(|n| (b, n)))
            .collect(),
    ))
}

/// Policy decision for auto-cleaning a worktree whose PR left the open set,
/// given the freshly-resolved PR `state`. Returns `(merged, should_clean)`.
/// ONLY a definitive `MERGED`/`CLOSED` acts: `None` (a `gh`/network error) and
/// `OPEN`/anything-else never clean, because deleting a worktree's build
/// artifacts on a transient failure or a still-open PR is unrecoverable.
fn pr_clean_decision(state: Option<&str>, cfg: &thegn_core::config::DiskConfig) -> (bool, bool) {
    match state {
        Some("MERGED") => (true, cfg.auto_clean_on_merge),
        Some("CLOSED") => (false, cfg.clean_on_pr_closed),
        _ => (false, false),
    }
}

/// Auto-clean `target/` for worktrees whose open PR has just transitioned away
/// (merged / closed-without-merge), gated by `[disk]` policy. Compares the
/// previously-cached open branches against the current open set; for each
/// branch that dropped out and maps to a known *background* worktree (not the
/// active one, no running build), resolves the precise PR state via a targeted
/// `gh pr view` and cleans on a policy match. Best-effort and silent on error.
fn maybe_clean_merged_worktrees(
    db: &thegn_core::db::Db,
    active: &std::path::Path,
    repo_root: &str,
    open_now: &[thegn_core::forge::model::PrHeader],
    source_repo: &thegn_core::forge::model::ForgeRepoIdentity,
    cfg: &thegn_core::config::DiskConfig,
) {
    maybe_clean_merged_worktrees_with_state(
        db,
        active,
        repo_root,
        open_now,
        source_repo,
        cfg,
        |loc, branch| {
            crate::forge_handle::get()
                .for_loc(loc)
                .pr_state_for_branch(loc, branch)
                .ok()
                .flatten()
        },
    );
}

fn maybe_clean_merged_worktrees_with_state(
    db: &thegn_core::db::Db,
    active: &std::path::Path,
    repo_root: &str,
    open_now: &[thegn_core::forge::model::PrHeader],
    source_repo: &thegn_core::forge::model::ForgeRepoIdentity,
    cfg: &thegn_core::config::DiskConfig,
    mut resolve_state: impl FnMut(&thegn_core::remote::GitLoc, &str) -> Option<String>,
) {
    use std::collections::HashSet;

    // Branches with an open PR in the prior cache.
    let prev_open: HashSet<String> = db
        .get_pr_branch_cache(repo_root)
        .ok()
        .flatten()
        .and_then(|(json, _)| thegn_core::forge::model::pr_headers_for_repo(&json, source_repo))
        .into_iter()
        .flatten()
        .filter(|p| p.state == "OPEN")
        .map(|p| p.head_ref)
        .collect();
    if prev_open.is_empty() {
        return; // first fetch — nothing to diff against
    }
    let open_now: HashSet<&str> = open_now
        .iter()
        .filter(|p| p.state == "OPEN")
        .map(|p| p.head_ref.as_str())
        .collect();

    // Map branch → worktree path for this repo's worktrees.
    let Ok(rows) = db.worktrees() else {
        return;
    };
    // This repo's rows only, observed spawn-free. The observation merely widens
    // recall (a worktree whose checkout moved onto the merged branch); the
    // decision itself is re-verified against the live checkout below
    // (`checkout_scope`), so an unreadable observation falls back to the
    // registry's recorded branch rather than skipping the row.
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|row| row.repo_root == repo_root)
        .collect();
    let live_branches = observe_rows_warm(&rows);
    let active = active.to_string_lossy();
    for row in rows {
        let branch = match live_branches.get(&row.worktree) {
            Some(crate::worktree_snapshot::BranchObservation::Branch(branch)) => branch.as_str(),
            Some(crate::worktree_snapshot::BranchObservation::Unavailable) | None => {
                row.branch.as_str()
            }
            Some(
                crate::worktree_snapshot::BranchObservation::Detached
                | crate::worktree_snapshot::BranchObservation::Unborn,
            ) => continue,
        };
        if branch.is_empty() {
            continue;
        }
        // Dropped out of the open set since last round?
        if !prev_open.contains(branch) || open_now.contains(branch) {
            continue;
        }
        let path = std::path::PathBuf::from(&row.worktree);
        if !path.is_dir() || row.worktree == active || crate::task::slot_active(&path) {
            continue;
        }
        // Resolve the precise outcome against policy. Only a DEFINITIVE MERGED or
        // CLOSED state may trigger cleaning: `pr_state_for_branch` returns None on
        // any `gh`/network failure, and the PR may also have reopened since the
        // cache diff. Treating None/OPEN/unknown as "closed" (the old `!merged`
        // branch did) deletes the worktree's build artifacts on a transient error
        // or a still-open PR — unrecoverable. When unsure, do nothing.
        let target_loc =
            match thegn_core::remote::GitLoc::for_worktree_op(&path, "merged-worktree clean") {
                Ok(loc) => loc,
                Err(error) => {
                    tracing::debug!(
                        target: "thegn::hydrate",
                        path = %path.display(),
                        %error,
                        "merged-worktree clean skipped: worktree location unreadable"
                    );
                    continue;
                }
            };
        let Ok(target_scope) = thegn_core::forge::checkout::checkout_scope(&target_loc) else {
            continue;
        };
        if !target_scope.origin.matches(source_repo) || target_scope.branch != branch {
            continue;
        }
        let state = resolve_state(&target_loc, branch);
        let (merged, should) = pr_clean_decision(state.as_deref(), cfg);
        if !should
            || thegn_core::forge::checkout::checkout_scope(&target_loc)
                .ok()
                .as_ref()
                != Some(&target_scope)
        {
            continue;
        }
        if let Ok(reclaimed) = thegn_core::worktree::clean_target(&path)
            && reclaimed > 0
        {
            let _ = db.delete_worktree_disk(&row.worktree); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
            let verb = if merged { "merged" } else { "closed" };
            let msg = format!(
                "{} cleaned ({} reclaimed)",
                verb,
                thegn_core::disk::human(reclaimed)
            );
            let _ = crate::automation_events::emit(db, "disk_cleaned", branch, &msg, &row.worktree); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
        }
    }
}

/// Refresh the issue-tracker cache for the active worktree's repo.  Runs
/// entirely off-thread (no event-loop contact); writes the fresh JSON into
/// `issue_cache` and pulses the waker so the loop rehydrates promptly.
fn pr_search_row(
    p: thegn_core::forge::model::PrSearchRow,
    group: thegn_core::work::WorkGroup,
) -> thegn_core::work::WorkRow {
    thegn_core::work::WorkRow {
        group,
        kind: thegn_core::work::WorkKind::Pr,
        provider: "github".into(),
        number: format!("#{}", p.number),
        title: p.title,
        repo: p.repository.name_with_owner,
        url: p.url,
        urgency: 2,
        issue_id: None,
        integration_urls: Vec::new(),
        branch_hint: None,
        worktree_path: None,
        repo_root: None,
        account: None,
    }
}

/// The CLI config source (`--config` path + `--set` overrides), captured once
/// at startup so OFF-LOOP config loads (hydration, neighbor prefetch, cold-
/// switch fast-fill) build the same config the event loop runs with. Without
/// it those loads used the default path with no overrides — so `--config`-
/// declared hosts/envs and runtime-added (DB) hosts never appeared in the
/// System ▸ Hosts / Environments sections.
static CONFIG_SOURCE: std::sync::OnceLock<(Vec<String>, Option<std::path::PathBuf>)> =
    std::sync::OnceLock::new();

/// Record the CLI config source (called once from startup).
pub(crate) fn set_config_source(overrides: Vec<String>, config: Option<std::path::PathBuf>) {
    let _ = CONFIG_SOURCE.set((overrides, config)); // best-effort: first-set-wins: the first config source serves for the process
}

/// The `--config` path this process started with (`None` = the default path).
pub(crate) fn config_source_path() -> Option<std::path::PathBuf> {
    CONFIG_SOURCE.get().and_then(|(_, path)| path.clone())
}

/// The `--set` overrides this process started with (empty before startup).
pub(crate) fn config_source_overrides() -> Vec<String> {
    CONFIG_SOURCE
        .get()
        .map(|(overrides, _)| overrides.clone())
        .unwrap_or_default()
}

/// The one config every off-loop hydration path uses. In a process that ran
/// startup admission this is the latest **admitted** generation — the exact
/// snapshot the loop published (hosts included), with no reparse and no
/// silent default: a failed reload keeps the last admitted generation for
/// display. Hydration is a display projection; authority-bearing actions
/// must re-check the store (`config_startup::store()`), not trust this copy.
///
/// Only a process without startup admission (unit tests) falls back to the
/// legacy tolerant layered load.
pub(crate) fn load_hydration_config() -> thegn_core::config::Config {
    if let Some(admitted) = crate::config_startup::display() {
        return crate::channel_state::runtime_config(
            admitted.config().clone(),
            crate::channel_state::current(),
        );
    }
    let mut cfg = load_config_source().unwrap_or_default();
    thegn_core::host_config::merge_db_hosts(&mut cfg);
    crate::channel_state::runtime_config(cfg, crate::channel_state::current())
}

/// The effective config parsed from disk now (every layer, before the channel
/// clamp), for a worker that just changed the file and cannot wait for the
/// reload. Blocking.
pub(crate) fn load_config_source() -> Result<thegn_core::config::Config, String> {
    let (overrides, path) = CONFIG_SOURCE.get().cloned().unwrap_or_default();
    thegn_core::config::Config::try_load_layered(&thegn_core::config::ProcessEnv, &overrides, path)
}

/// The set of worktree paths belonging to a repo (`repo_root`), from the DB
/// registry. Used to scope the "My Work" feed's notifications to the current
/// repo — a notification for a sibling worktree of the same repo is relevant;
/// one for an unrelated repo (often on another host) is not.
pub(crate) fn repo_worktree_paths(
    db: &thegn_core::db::Db,
    repo_root: &std::path::Path,
) -> std::collections::HashSet<String> {
    let rr = repo_root.to_string_lossy();
    db.worktrees()
        .map(|wts| {
            wts.into_iter()
                .filter(|w| w.repo_root == rr)
                .map(|w| w.worktree)
                .collect()
        })
        .unwrap_or_default()
}

/// Refresh the unified "My Work" feed for a scope: assigned issues (all
/// configured providers), review-requested / authored PRs, and high-priority
/// unread notifications. By default (`all == false`) everything is scoped to the
/// **active worktree's repo** — GitHub via `--repo owner/repo`, Linear/Jira via
/// the repo-overlaid team/project, notifications to the repo's own worktrees —
/// and written to the `my_work_cache` row keyed by the repo root. With
/// `all == true` the fetch is cross-repo and written to the `ALL_SCOPE` row (the
/// panel's "all repos" toggle). Pulses the waker when done.
pub(crate) fn spawn_my_work_refresh(
    cwd: std::path::PathBuf,
    cfg: thegn_core::config::Config,
    all: bool,
    waker: Option<TerminalWaker>,
) {
    if crate::remote_mode::active() {
        return;
    }
    crate::sched::spawn_bg_replaceable(move || {
        use thegn_core::work::{ALL_SCOPE, WorkGroup, WorkKind, WorkRow};

        if !cwd.is_dir() {
            return;
        }
        let loc = thegn_core::remote::GitLoc::for_worktree(&cwd);
        let repo_root = thegn_core::repo::main_worktree(&cwd).unwrap_or_else(|| cwd.clone());
        let origin_before = thegn_core::forge::model::repo_identity_from_remote_url(
            &loc.origin_url().unwrap_or_default(),
        );
        // Repo scope (unless `all`): `owner/repo` for GitHub, the repo `[issues]`
        // overlay for Linear/Jira, and the cache key.
        let forges = crate::forge_handle::get();
        let forge = forges.for_loc(&loc);
        let nwo = if all {
            None
        } else {
            forge.repo_ref(&loc).map(|r| r.nwo())
        };
        let issues_cfg = if all {
            cfg.issues.clone()
        } else {
            cfg.repo_issues(Some(&repo_root))
        };
        let explicit_issue_selection = !all && cfg.repo_has_explicit_issue_selection(&repo_root);
        let explicit_scope_accounts = if all {
            std::collections::HashSet::new()
        } else {
            cfg.repo_explicit_issue_scope_accounts(&repo_root)
        };
        let scope_key = if all {
            ALL_SCOPE.to_string()
        } else {
            repo_root.to_string_lossy().into_owned()
        };

        let mut rows: Vec<WorkRow> = Vec::new();

        // 1) Issues assigned to me, aggregated across configured providers.
        let mut router = thegn_svc::issue::IssueRouter::from_config_at(&issues_cfg, Some(&cwd));
        // Provider-as-plugin: append live plugin issue providers.
        crate::plugin_providers::extend_issue_router(&mut router, &issues_cfg);
        if router.is_configured() {
            let mut filter = thegn_core::issue::IssueFilter::my_open(issues_cfg.max_issues.max(1));
            filter.repo = nwo.clone(); // GitHub repo scope; other providers ignore it.
            if let Ok(Ok(issues)) = thegn_svc::issue::block_on_tracker(router.list_issues(&filter))
            {
                for i in issues {
                    // Tag GitHub issues with the repo for display; Linear/Jira
                    // scope by team/project, so leave their repo blank.
                    let repo = if i.provider == "github" {
                        nwo.clone().unwrap_or_default()
                    } else {
                        String::new()
                    };
                    rows.push(WorkRow {
                        group: WorkGroup::Assigned,
                        kind: WorkKind::Issue,
                        provider: i.provider,
                        number: i.number,
                        title: i.title,
                        repo,
                        url: i.url,
                        urgency: crate::hydrate_feed::issue_urgency(i.priority),
                        issue_id: Some(i.id),
                        integration_urls: i.integration_urls,
                        branch_hint: i.branch_hint,
                        worktree_path: None,
                        repo_root: None,
                        account: i.account,
                    });
                }
            }
        }

        // 2) PRs via `gh search` — scoped to `nwo` unless `all`. When the feed
        // is repo-scoped but the repo has no `origin` remote to derive
        // `owner/repo` from, SKIP the searches instead of running them
        // unscoped: an unscoped `gh search prs` spans every repo, and caching
        // that under the repo-scoped key made "mine · this repo" silently show
        // other workspaces' items. Surface why via the feed note instead.
        let mut note = String::new();
        let issue_scope = if all || explicit_issue_selection {
            None
        } else {
            inferred_issue_refs(&repo_root, &loc, &rows, &explicit_scope_accounts)
        };
        if all || nwo.is_some() {
            let mut search_errors: Vec<String> = Vec::new();
            match forge.search_prs(
                &loc,
                thegn_core::forge::PrRole::ReviewRequested,
                nwo.as_deref(),
                30,
            ) {
                Ok(prs) => rows.extend(
                    prs.into_iter()
                        .map(|p| pr_search_row(p, WorkGroup::ReviewRequested)),
                ),
                Err(e) => search_errors.push(e.describe()),
            }
            match forge.search_prs(&loc, thegn_core::forge::PrRole::Author, nwo.as_deref(), 30) {
                Ok(prs) => rows.extend(
                    prs.into_iter()
                        .map(|p| pr_search_row(p, WorkGroup::NeedsAttention)),
                ),
                Err(e) => search_errors.push(e.describe()),
            }
            // A failed search must not read as "nothing waiting on you".
            if let Some(first) = search_errors.first() {
                note = format!("PR search failed: {first}");
            }
        } else {
            note = "no `origin` remote — PR search needs it for repo scope (a = all repos)"
                .to_string();
        }
        if !all && !explicit_issue_selection && issue_scope.is_none() {
            note = append_feed_note(
                &note,
                "issues from all accounts · set [issues] accounts in .thegn.toml",
            );
        }

        // 3) High-priority unread notifications (mentions / blockers / pr-linked),
        //    scoped to this repo's own worktrees unless `all`.
        if let Ok(db) = thegn_core::db::Db::open()
            && let Ok(notes) = db.get_all_notifications(50)
        {
            use thegn_core::notification::NotificationKind as K;
            let repo_paths = (!all).then(|| repo_worktree_paths(&db, &repo_root));
            for n in notes.into_iter().filter(|n| !n.read) {
                if !matches!(n.kind, K::Mentioned | K::BlockerResolved | K::PrLinked) {
                    continue;
                }
                // Repo-scoped: drop notifications that don't belong to one of this
                // repo's worktrees (untagged/global ones only surface under `all`).
                if let Some(paths) = &repo_paths
                    && (n.worktree_path.is_empty() || !paths.contains(&n.worktree_path))
                {
                    continue;
                }
                rows.push(WorkRow {
                    group: WorkGroup::NeedsAttention,
                    kind: WorkKind::Notification,
                    title: n.message,
                    urgency: 1,
                    worktree_path: if n.worktree_path.is_empty() {
                        None
                    } else {
                        Some(n.worktree_path)
                    },
                    ..Default::default()
                });
            }
        }

        // Repo-local links and roots are display/action metadata, sampled off
        // the event loop alongside the feed itself.
        if let Ok(db) = thegn_core::db::Db::open() {
            match db.worktrees() {
                Ok(worktrees) => {
                    let live_paths: std::collections::HashSet<String> = worktrees
                        .iter()
                        .map(|worktree| worktree.worktree.clone())
                        .collect();
                    match db.issue_link_worktrees() {
                        Ok(links) => {
                            let mut newest = std::collections::HashMap::new();
                            for (issue_id, path) in links
                                .into_iter()
                                .filter(|(_, path)| live_paths.contains(path))
                            {
                                newest.entry(issue_id).or_insert(path);
                            }
                            for row in &mut rows {
                                if let Some(path) =
                                    row.issue_id.as_ref().and_then(|id| newest.get(id))
                                {
                                    row.worktree_path = Some(path.clone());
                                }
                            }
                        }
                        Err(error) => {
                            tracing::debug!(target: "thegn::db", %error, "issue link lookup failed")
                        }
                    }
                    let roots: std::collections::HashMap<String, String> = worktrees
                        .into_iter()
                        .filter(|wt| Path::new(&wt.repo_root).is_dir())
                        .map(|wt| (wt.worktree, wt.repo_root))
                        .collect();
                    for row in &mut rows {
                        if let Some(root) =
                            row.worktree_path.as_ref().and_then(|path| roots.get(path))
                        {
                            row.repo_root = Some(root.clone());
                        }
                    }
                }
                Err(error) => {
                    tracing::debug!(target: "thegn::db", %error, "worktree repo lookup failed")
                }
            }
            if all {
                match db.workspaces() {
                    Ok(workspaces) => {
                        let local: Vec<(String, thegn_core::forge::model::ForgeRepoIdentity)> =
                            workspaces
                                .into_iter()
                                .filter(|ws| ws.kind == "repo" && Path::new(&ws.repo_path).is_dir())
                                .filter_map(|ws| {
                                    let origin = thegn_core::remote::GitLoc::for_worktree(
                                        Path::new(&ws.repo_path),
                                    )
                                    .origin_url()
                                    .unwrap_or_default();
                                    let identity =
                                        thegn_core::forge::model::repo_identity_from_remote_url(
                                            &origin,
                                        )?;
                                    Some((ws.repo_path, identity))
                                })
                                .collect();
                        for row in &mut rows {
                            let expected = match row.kind {
                                WorkKind::Pr => {
                                    thegn_core::forge::model::repo_identity_from_pr_url(&row.url)
                                }
                                WorkKind::Issue if row.provider == "github" => {
                                    thegn_core::forge::model::repo_identity_from_pr_url(&row.url)
                                }
                                _ => None,
                            };
                            if row.repo_root.is_none()
                                && let Some(expected) = expected
                            {
                                let mut matches = local
                                    .iter()
                                    .filter(|(_, identity)| identity.matches(&expected));
                                if let Some((path, _)) = matches.next()
                                    && matches.next().is_none()
                                {
                                    row.repo_root = Some(path.clone());
                                }
                            }
                        }
                    }
                    Err(error) => {
                        tracing::debug!(target: "thegn::db", %error, "workspace lookup failed")
                    }
                }
            }
        }
        if !all {
            for row in &mut rows {
                row.repo_root = Some(repo_root.to_string_lossy().into_owned());
            }
        }

        // Always write — an emptied feed must clear the scope's cache row, not
        // keep stale rows.
        let source_repo_after = (!all)
            .then(|| {
                thegn_core::forge::model::repo_identity_from_remote_url(
                    &loc.origin_url().unwrap_or_default(),
                )
            })
            .flatten();
        if all || origin_before == source_repo_after {
            let feed = thegn_core::work::MyWorkFeed {
                rows,
                note,
                source_repo: source_repo_after,
                cache_version: 2,
                issue_scope,
                issue_scope_accounts: explicit_scope_accounts.into_iter().collect(),
            };
            if let Ok(db) = thegn_core::db::Db::open()
                && let Ok(json) = serde_json::to_string(&feed)
            {
                let _ = db.put_my_work_cache(&scope_key, &json); // best-effort cache write
            }
        }
        if let Some(w) = &waker {
            let _ = w.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
}

fn inferred_issue_refs(
    repo_root: &Path,
    loc: &thegn_core::remote::GitLoc,
    rows: &[thegn_core::work::WorkRow],
    explicit_scope_accounts: &std::collections::HashSet<String>,
) -> Option<Vec<thegn_core::issue::IssueRef>> {
    let mut issue_ids = std::collections::HashSet::new();
    if let Ok(db) = thegn_core::db::Db::open()
        && let (Ok(worktrees), Ok(links)) = (db.worktrees(), db.issue_link_worktrees())
    {
        let repo_root_string = repo_root.to_string_lossy();
        let paths: std::collections::HashSet<_> = worktrees
            .iter()
            .filter(|worktree| worktree.repo_root == repo_root_string.as_ref())
            .map(|worktree| worktree.worktree.as_str())
            .collect();
        for (issue_id, path) in links {
            if paths.contains(path.as_str()) {
                issue_ids.insert(issue_id);
            }
        }
    }
    let branches = loc
        .git_text(&["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .unwrap_or_default();
    let origin = thegn_core::forge::model::repo_identity_from_remote_url(
        &loc.origin_url().unwrap_or_default(),
    );
    let mut refs = std::collections::HashSet::new();
    for row in rows
        .iter()
        .filter(|row| row.kind == thegn_core::work::WorkKind::Issue)
    {
        let Some(issue_id) = row.issue_id.as_deref() else {
            continue;
        };
        let Some(account) = row.account.as_deref() else {
            continue;
        };
        let explicitly_scoped = explicit_scope_accounts.contains(account);
        let linked = issue_ids.contains(issue_id);
        let branch_match = branches
            .lines()
            .any(|branch| branch_names_issue(branch, &row.number));
        let integration_match = origin.as_ref().is_some_and(|origin| {
            row.integration_urls.iter().any(|url| {
                thegn_core::forge::model::repo_identity_from_pr_url(url)
                    .or_else(|| thegn_core::forge::model::repo_identity_from_remote_url(url))
                    .is_some_and(|identity| identity.matches(origin))
            })
        });
        if (explicitly_scoped || linked || branch_match || integration_match)
            && let Ok(issue_ref) = thegn_core::issue::IssueRef::new(
                row.provider.clone(),
                account.to_string(),
                issue_id.to_string(),
            )
        {
            refs.insert(issue_ref);
        }
    }
    (!refs.is_empty()).then(|| refs.into_iter().collect())
}

fn branch_names_issue(branch: &str, issue_number: &str) -> bool {
    let Some((prefix, digits)) = issue_number.split_once('-') else {
        return false;
    };
    if prefix.is_empty()
        || digits.is_empty()
        || !prefix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return false;
    }
    let branch = branch.to_ascii_lowercase();
    let issue_number = issue_number.to_ascii_lowercase();
    branch.match_indices(&issue_number).any(|(start, _)| {
        let end = start + issue_number.len();
        let left_bounded = start == 0
            || branch
                .as_bytes()
                .get(start - 1)
                .is_some_and(|previous| matches!(previous, b'-' | b'/'));
        let right_bounded = branch
            .as_bytes()
            .get(end)
            .is_none_or(|next| matches!(next, b'-' | b'/'));
        left_bounded && right_bounded
    })
}

fn append_feed_note(current: &str, addition: &str) -> String {
    if current.is_empty() {
        addition.to_string()
    } else {
        format!("{current} · {addition}")
    }
}

/// Toggle the Mine feed between the active repo (default) and all repos, kick off
/// a scoped refresh, and return the status line. Extracted from the panel key
/// handler so the god-file `run.rs` stays under the keep-god-files-flat guidance.
pub(crate) fn toggle_mine_scope(
    session: &crate::session::Session,
    cfg: &thegn_core::config::Config,
    waker: &TerminalWaker,
) -> String {
    let all = crate::panel::scope::toggle_mine_all();
    spawn_my_work_refresh(
        active_tab_path(session),
        cfg.clone(),
        all,
        Some(waker.clone()),
    );
    if all {
        "My Work: all repos".into()
    } else {
        "My Work: this repo".into()
    }
}

/// Toggle between this repo (default) and every worktree, rehydrate the active
/// model so the scoped views refresh, and return the status line. Extracted from
/// the panel key handler for the ratchet.
///
/// This is the single "widen everything" escape hatch: it governs the System
/// tab's notification list *and* the needs-you nag surfaces (the `✋` badge, the
/// "Needs you" popup, the `Alt a` ring), which read it through
/// `handlers::attention::in_scope`.
pub(crate) fn toggle_system_scope(
    tx: &tokio_mpsc::UnboundedSender<(u64, FrameModel)>,
    generation: u64,
    session: &crate::session::Session,
    waker: &TerminalWaker,
    open: crate::panel::Section,
    expanded: bool,
) -> String {
    let all = crate::panel::scope::toggle_system_all();
    request_model_refresh(
        tx.clone(),
        generation,
        session.clone_for_hydrate(),
        Some(crate::ui_waker::shared(waker.clone())),
        HydrateHints {
            open,
            expanded,
            ..Default::default()
        },
        None,
    );
    // Lead with the section the user pressed `g` in — the toggle is shared
    // (it widens notifications + needs-you + containers + logs together), but
    // answering a Sandbox keypress with a status line about notifications
    // read as the wrong key having fired.
    let subject = match open {
        crate::panel::Section::Sandbox => "Containers, notifications & needs-you",
        crate::panel::Section::Logs => "Logs, notifications & needs-you",
        _ => "Notifications & needs-you",
    };
    if all {
        format!("{subject}: all worktrees")
    } else {
        format!("{subject}: this repo")
    }
}

/// Toggle the Attention (Across) section between the active workspace (default) and every
/// workspace, rehydrate so the aggregation rebuilds under the new scope, and
/// return the status line. Same shape as [`toggle_system_scope`].
pub(crate) fn toggle_across_scope(
    tx: &tokio_mpsc::UnboundedSender<(u64, FrameModel)>,
    generation: u64,
    session: &crate::session::Session,
    waker: &TerminalWaker,
    open: crate::panel::Section,
    expanded: bool,
) -> String {
    let all = crate::panel::scope::toggle_across_all();
    request_model_refresh(
        tx.clone(),
        generation,
        session.clone(),
        Some(crate::ui_waker::shared(waker.clone())),
        HydrateHints {
            open,
            expanded,
            ..Default::default()
        },
        None,
    );
    if all {
        "Attention: all projects".into()
    } else {
        "Attention: this project".into()
    }
}

/// Toggle the Merge-queue section between the active workspace (default) and
/// every workspace, rehydrate, and return the status line.
pub(crate) fn toggle_merge_scope(
    tx: &tokio_mpsc::UnboundedSender<(u64, FrameModel)>,
    generation: u64,
    session: &crate::session::Session,
    waker: &TerminalWaker,
    open: crate::panel::Section,
    expanded: bool,
) -> String {
    let all = crate::panel::scope::toggle_merge_all();
    request_model_refresh(
        tx.clone(),
        generation,
        session.clone(),
        Some(crate::ui_waker::shared(waker.clone())),
        HydrateHints {
            open,
            expanded,
            ..Default::default()
        },
        None,
    );
    if all {
        "Merge queue: all projects".into()
    } else {
        "Merge queue: this project".into()
    }
}

/// Bind (or re-bind) the diff fs-watcher to the active worktree path. A no-op if
/// the active worktree is unchanged. On a debounced filesystem event under the
/// worktree, pushes `RefreshKind::Model` and pulses the waker so the loop
/// rehydrates the diff panel promptly. The previous watcher (if any) is dropped,
/// which unregisters its watch. Event classification + the ref-move self-heal it
/// drives live in `crate::git_watch`.
pub(crate) fn retarget_diff_watcher(
    session: &crate::session::Session,
    watched: &mut Option<std::path::PathBuf>,
    watcher: &mut Option<notify::RecommendedWatcher>,
    watcher_tx: &tokio_mpsc::UnboundedSender<crate::diff_watch::WatcherDelivery>,
    refresh_tx: &tokio_mpsc::UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
) {
    if crate::remote_mode::active() {
        return; // the active worktree is on the server
    }
    let cwd = active_tab_path(session);
    if !cwd.is_dir() {
        return;
    }
    if watched.as_deref() == Some(cwd.as_path()) {
        return; // already watching this worktree
    }
    *watched = Some(cwd.clone());
    // Pending revives belong to the previous binding (THE-726).
    crate::diff_watch::cancel_revives();

    // Build + register the watcher off-thread. On LINUX the dominant cost is
    // inotify: recursive registration walks every directory (~1s on this repo)
    // and dropping the old watcher removes thousands of watches, neither of
    // which may block startup or a tab switch.
    //
    // Those two costs do NOT exist on macOS — FSEvents registers one recursive
    // stream in O(1), and dropping it stops one stream — but this stays
    // off-thread there regardless: it also runs two `git rev-parse` calls and
    // builds a gitignore matcher, which are the same subprocess-and-IO shape on
    // every platform. Said explicitly because the inotify numbers above read
    // like the whole justification, and someone measuring on a Mac would
    // reasonably conclude this could move back onto the loop.
    //
    // The finished watcher comes back via `watcher_tx`; the loop adopts it if
    // the user hasn't switched away again. Until it lands, the 2s safety-net
    // tick covers diff refresh.
    let old = watcher.take();
    let tx = refresh_tx.clone();
    let wtx = watcher_tx.clone();
    let revive = crate::diff_watch::Reviver::new(wtx.clone());
    let w = waker.clone();
    thegn_core::thread_name::spawn_named("thegn-watch-reg", move || {
        // Watcher (re)registration + two `git rev-parse` calls. Off the render
        // path by construction — the 2s safety-net tick covers the gap until
        // this lands — so it has no claim on a performance core.
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        drop(old);
        let wake = {
            let w = w.clone();
            std::sync::Arc::new(move || {
                let _ = w.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
            })
        };
        // Registration, event filtering and the change generation live in
        // `diff_watch` (moved out of this file, THE-718).
        if let Some((registration, nw)) = crate::diff_watch::build_diff_watcher_ordered(
            &cwd,
            crate::diff_watch::RefreshSink {
                tx,
                wake,
                revive: Some(revive),
            },
        ) && wtx.send((cwd, registration, nw)).is_ok()
        {
            let _ = w.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
}

/// Build the cross-worktree attention stream from every worktree's cached CI:
/// each worktree's failing runs become excerpts, grouped + sorted by
/// [`thegn_core::aggregate`]. Pure DB reads (the CI cache), so it is cheap and
/// safe to run on the model-hydration `spawn_blocking`. As dirty-file / content
/// producers land they append their excerpts here too.
/// Build the Across aggregation from the CI caches of the registered
/// worktrees. `repo_root = Some(_)` keeps only that repo's worktrees (the
/// default, workspace-scoped view); `None` spans every workspace (the `a`
/// all-workspaces toggle).
fn build_across(
    db: &thegn_core::db::Db,
    repo_root: Option<&std::path::Path>,
    ci: &thegn_core::config::CiConfig,
) -> thegn_core::aggregate::Aggregation {
    let rr = repo_root.map(|r| r.to_string_lossy().into_owned());
    let rows = db.worktrees().unwrap_or_default();
    let observation_rows = rows
        .iter()
        .filter(|row| {
            rr.as_deref()
                .is_none_or(|repo_root| row.repo_root == repo_root)
        })
        .cloned()
        .collect::<Vec<_>>();
    let observed = observe_rows_warm(&observation_rows);
    across_from_rows(db, &rows, rr.as_deref(), ci, &observed)
}

fn across_from_rows(
    db: &thegn_core::db::Db,
    rows: &[thegn_core::models::WorktreeRow],
    repo_root: Option<&str>,
    ci: &thegn_core::config::CiConfig,
    observed: &std::collections::HashMap<String, crate::worktree_snapshot::BranchObservation>,
) -> thegn_core::aggregate::Aggregation {
    use thegn_core::aggregate::{Aggregation, ci_failure_excerpts};
    let mut excerpts = Vec::new();
    let locations = thegn_core::remote::WorktreeLocations::from_rows(rows);
    for w in rows {
        if let Some(repo_root) = repo_root
            && w.repo_root != repo_root
        {
            continue;
        }
        let label = if w.branch.is_empty() {
            w.tab_name.clone()
        } else {
            w.branch.clone()
        };
        let current_branch = observed.get(&w.worktree).and_then(|branch| branch.branch());
        if let Some((json, cached_branch, _)) = current_branch
            .and_then(|branch| {
                crate::ci_refresh::get_ci_cache_entry_for_branch(
                    db,
                    std::path::Path::new(&w.worktree),
                    branch,
                )
            })
            .or_else(|| db.get_ci_cache_entry(&w.worktree).ok().flatten())
            && !observed
                .get(&w.worktree)
                .and_then(|branch| branch.branch())
                .is_some_and(|current| {
                    thegn_core::ci::foreign_cache_note(&cached_branch, current).is_some()
                })
        {
            let loc = locations.loc(std::path::Path::new(&w.worktree));
            let current_context = crate::ci_refresh::reader_cache_context(&loc, ci);
            if let Ok(Some(cache)) =
                crate::ci_refresh::cached_runs_for_reader(&json, current_context.as_deref())
            {
                let runs = cache
                    .runs
                    .into_iter()
                    .filter(|run| thegn_svc::ci::validate_ci_id(&run.id).is_ok())
                    .collect::<Vec<_>>();
                excerpts.extend(ci_failure_excerpts(&w.worktree, &label, &runs));
            }
        }
    }
    Aggregation::from_excerpts(excerpts)
}

#[cfg(test)]
#[path = "hydrate_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "hydrate_mentions_tests.rs"]
mod mentions_tests;

#[cfg(test)]
mod prefetch_slot_tests {
    use super::{PREFETCH_DB_SLOTS, PrefetchDbSlot};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn at_most_the_configured_number_of_prefetches_hold_a_slot() {
        static NOW: AtomicUsize = AtomicUsize::new(0);
        static PEAK: AtomicUsize = AtomicUsize::new(0);
        let workers: Vec<_> = (0..12)
            .map(|_| {
                std::thread::spawn(|| {
                    let _slot = PrefetchDbSlot::take();
                    let now = NOW.fetch_add(1, Ordering::SeqCst) + 1;
                    PEAK.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    NOW.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for worker in workers {
            worker.join().expect("worker finished");
        }
        assert!(PEAK.load(Ordering::SeqCst) <= PREFETCH_DB_SLOTS);
        assert!(PEAK.load(Ordering::SeqCst) >= 1);
        // Every slot was released: a full set can be taken again at once.
        let held: Vec<_> = (0..PREFETCH_DB_SLOTS)
            .map(|_| PrefetchDbSlot::take())
            .collect();
        assert_eq!(held.len(), PREFETCH_DB_SLOTS);
    }
}
