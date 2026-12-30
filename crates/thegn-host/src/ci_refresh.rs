//! CI run-history refresh machinery (AV group): the ttl-guarded refresh of the
//! active worktree, exponential backoff after fetch
//! failures, and the per-worktree fetch-health note the panel surfaces
//! ("CI provider API rate limited", …). The ticker cadence and the
//! `RefreshKind` plumbing stay in `crate::hydrate`; everything here runs off
//! the event loop.

use std::collections::HashMap;
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use termwiz::terminal::TerminalWaker;

use crate::ci_flight::{CiFlight, FlightAdmission, FlightKey, FlightKind, FlightToken};

/// One request's aggregate cap for the focused worktree, including run lists.
const MAX_LOG_INGEST_CALLS: usize = 32;
/// Log bytes ingested by one focused-worktree refresh request.
const MAX_LOG_INGEST_BYTES: usize = 8 * 1024 * 1024;
/// One focused-worktree request's aggregate wall-clock cap, including run lists.
pub(crate) const MAX_LOG_INGEST_WALL: Duration = Duration::from_secs(120);
const MAX_INGEST_MEMO_ENTRIES: usize = 512;
/// Failed-job logs fetched for one run in one refresh. A run with more failing
/// jobs stays incomplete in the ingest memo, so a later refresh continues with
/// the jobs this one did not reach.
const MAX_FAILED_JOB_LOG_FETCHES_PER_RUN: usize = 16;

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct IngestMemoKey {
    worktree: String,
    context: Option<String>,
    run: String,
    job: String,
    sha: String,
    started_at: Option<String>,
    finished_at: Option<String>,
}

#[derive(Clone, Debug)]
struct IngestMemoEntry {
    failures: u32,
    backoff_until: i64,
    touched: u64,
    complete: bool,
}

#[derive(Default)]
struct IngestMemo {
    entries: HashMap<IngestMemoKey, IngestMemoEntry>,
    clock: u64,
}

fn ingest_memo() -> &'static Mutex<IngestMemo> {
    static MEMO: std::sync::OnceLock<Mutex<IngestMemo>> = std::sync::OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(IngestMemo::default()))
}

impl IngestMemo {
    fn touch(&mut self, key: IngestMemoKey, now: i64, poll_secs: u64, failed: bool) {
        self.clock = self.clock.wrapping_add(1);
        let touched = self.clock;
        let entry = self.entries.entry(key).or_insert(IngestMemoEntry {
            failures: 0,
            backoff_until: 0,
            touched,
            complete: false,
        });
        entry.touched = touched;
        if failed {
            entry.failures = entry.failures.saturating_add(1);
            entry.backoff_until = thegn_core::time_policy::deadline_seconds(
                now,
                backoff_secs(entry.failures, poll_secs),
            )
            .unwrap_or(i64::MAX);
        } else {
            entry.failures = 0;
            entry.backoff_until = 0;
        }
        if self.entries.len() > MAX_INGEST_MEMO_ENTRIES
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(key, _)| key.clone())
        {
            self.entries.remove(&oldest);
        }
    }

    fn blocked(&self, key: &IngestMemoKey, now: i64) -> bool {
        self.entries
            .get(key)
            .is_some_and(|entry| !entry.complete && now < entry.backoff_until)
    }

    fn invalidate_worktree(&mut self, worktree: &str) {
        self.entries.retain(|key, _| key.worktree != worktree);
    }

    fn complete(&self, key: &IngestMemoKey) -> bool {
        self.entries.get(key).is_some_and(|entry| entry.complete)
    }

    fn mark_complete(&mut self, key: IngestMemoKey) {
        self.clock = self.clock.wrapping_add(1);
        self.entries.insert(
            key,
            IngestMemoEntry {
                failures: 0,
                backoff_until: 0,
                touched: self.clock,
                complete: true,
            },
        );
        if self.entries.len() > MAX_INGEST_MEMO_ENTRIES
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(key, _)| key.clone())
        {
            self.entries.remove(&oldest);
        }
    }
}

#[derive(Debug)]
struct CallBudget {
    remaining: usize,
    bytes_remaining: usize,
    deadline: Option<Instant>,
}

impl CallBudget {
    fn per_refresh() -> Self {
        Self {
            remaining: MAX_LOG_INGEST_CALLS,
            bytes_remaining: MAX_LOG_INGEST_BYTES,
            deadline: Some(Instant::now() + MAX_LOG_INGEST_WALL),
        }
    }

    fn exhausted(&self) -> bool {
        self.remaining == 0
            || self.bytes_remaining == 0
            || self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
    }

    fn take(&mut self) -> bool {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            tracing::debug!(target: "thegn::ci", "CI log ingestion wall-clock budget exhausted");
            false
        } else if self.remaining == 0 {
            false
        } else {
            self.remaining -= 1;
            true
        }
    }

    fn charge_bytes(&mut self, bytes: usize) -> bool {
        if bytes > self.bytes_remaining {
            self.bytes_remaining = 0;
            return false;
        }
        self.bytes_remaining -= bytes;
        true
    }
}

#[derive(Clone)]
struct RefreshRequest {
    full: thegn_core::config::Config,
    cwd: Option<std::path::PathBuf>,
    waker: Option<TerminalWaker>,
    token: FlightToken,
    generation: Option<(Arc<std::sync::atomic::AtomicU64>, u64)>,
}

struct RefreshContext<'a> {
    generation: Option<(Arc<std::sync::atomic::AtomicU64>, u64)>,
    cancel: Arc<AtomicBool>,
    budget: &'a mut CallBudget,
}

#[derive(Default)]
struct CiRefreshCoordinator {
    flight: CiFlight,
    queued: Option<RefreshRequest>,
    shut_down: bool,
    mutations: Vec<Arc<AtomicBool>>,
}

impl CiRefreshCoordinator {
    fn busy(&self) -> bool {
        self.flight.running.is_some() || !self.mutations.is_empty()
    }

    /// Rejects submissions after shutdown; this latch check is authoritative.
    /// Callers may precheck to log a refusal, but this guard remains authoritative.
    fn submit(&mut self, request: RefreshRequest) -> bool {
        if self.shut_down {
            return false;
        }
        let token = FlightToken {
            key: request.token.key.clone(),
            force: request.token.force,
            cancel: Arc::clone(&request.token.cancel),
        };
        match self.flight.submit(token) {
            FlightAdmission::Started => true,
            FlightAdmission::Busy => false,
            FlightAdmission::Queued => {
                self.queued = Some(request);
                false
            }
        }
    }
}

fn register_mutation(coordinator: &mut CiRefreshCoordinator) -> Option<Arc<AtomicBool>> {
    if coordinator.shut_down {
        return None;
    }
    if !coordinator.mutations.is_empty() {
        return None;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    coordinator.mutations.push(Arc::clone(&cancel));
    Some(cancel)
}

fn finish_mutation(coordinator: &mut CiRefreshCoordinator, cancel: &Arc<AtomicBool>) {
    coordinator
        .mutations
        .retain(|registered| !Arc::ptr_eq(registered, cancel));
}

fn ci_refresh_coordinator() -> &'static Mutex<CiRefreshCoordinator> {
    static COORDINATOR: std::sync::OnceLock<Mutex<CiRefreshCoordinator>> =
        std::sync::OnceLock::new();
    COORDINATOR.get_or_init(|| Mutex::new(CiRefreshCoordinator::default()))
}

fn ci_refresh_idle() -> &'static Condvar {
    static IDLE: Condvar = Condvar::new();
    &IDLE
}

fn cancel_coordinator_for_shutdown(coordinator: &mut CiRefreshCoordinator) {
    coordinator.shut_down = true;
    for cancel in &coordinator.mutations {
        cancel.store(true, Ordering::Relaxed);
    }
    if let Some(running) = coordinator.flight.running.as_ref() {
        running.cancel.store(true, Ordering::Relaxed);
    }
    if let Some(queued) = coordinator.flight.queued.as_ref() {
        queued.cancel.store(true, Ordering::Relaxed);
    }
    coordinator.flight.queued = None;
    coordinator.queued = None;
}

fn wait_coordinator_idle(
    lock: &Mutex<CiRefreshCoordinator>,
    idle: &Condvar,
    deadline: Instant,
) -> bool {
    let mut coordinator = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while coordinator.busy() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let (next, result) = idle
            .wait_timeout(coordinator, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        coordinator = next;
        if result.timed_out() && coordinator.busy() {
            return false;
        }
    }
    true
}

pub(crate) fn cancel_for_shutdown() {
    let mut coordinator = ci_refresh_coordinator()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cancel_coordinator_for_shutdown(&mut coordinator);
}

pub(crate) fn wait_ci_idle(deadline: Instant) -> bool {
    wait_coordinator_idle(ci_refresh_coordinator(), ci_refresh_idle(), deadline)
}

pub(crate) struct CiMutationGuard {
    lock: &'static Mutex<CiRefreshCoordinator>,
    idle: &'static Condvar,
    cancel: Arc<AtomicBool>,
}

impl CiMutationGuard {
    pub(crate) fn cancel(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }
}

impl Drop for CiMutationGuard {
    fn drop(&mut self) {
        let mut coordinator = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        finish_mutation(&mut coordinator, &self.cancel);
        self.idle.notify_all();
    }
}

fn begin_ci_mutation_in(
    lock: &'static Mutex<CiRefreshCoordinator>,
    idle: &'static Condvar,
) -> Option<CiMutationGuard> {
    let cancel = register_mutation(
        &mut lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )?;
    Some(CiMutationGuard { lock, idle, cancel })
}

pub(crate) fn begin_ci_mutation() -> Option<CiMutationGuard> {
    begin_ci_mutation_in(ci_refresh_coordinator(), ci_refresh_idle())
}

#[cfg(test)]
fn clear_ci_refresh_flight() {
    let mut coordinator = ci_refresh_coordinator()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    coordinator.flight.clear();
    coordinator.queued = None;
    ci_refresh_idle().notify_all();
}

struct FlightGuard {
    cancel: Arc<AtomicBool>,
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        let mut coordinator = ci_refresh_coordinator()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if coordinator
            .flight
            .running
            .as_ref()
            .is_some_and(|running| Arc::ptr_eq(&running.cancel, &self.cancel))
        {
            coordinator.flight.clear();
            coordinator.queued = None;
        }
        ci_refresh_idle().notify_all();
    }
}

#[path = "ci_autofix.rs"]
pub(crate) mod ci_autofix;

/// The CI ticker cadence in 500ms slots, from `[ci] poll_interval_secs`.
/// Clamped to ≥ 5s — every tick is a provider subprocess (`gh run list`), so a
/// faster cadence would thrash. Pure, so it's unit-tested.
pub(crate) fn ci_every_slots(poll_interval_secs: u64) -> u64 {
    thegn_core::time_policy::cadence_slots(poll_interval_secs, 5, 500).get()
}

/// Freshness guard for the CI run-history cache: a non-forced refresh
/// (ticker / on-switch backstop / sweep) is skipped while the cached row is
/// younger than `[ci] ttl_secs`. Forced refreshes (the `g` key, post-mutation)
/// bypass it. `ttl_secs == 0` disables the guard. Pure, so it's unit-tested.
pub(crate) fn ci_cache_is_fresh(fetched_at: Option<i64>, now: i64, ttl_secs: u64) -> bool {
    thegn_core::time_policy::is_fresh(now, fetched_at, ttl_secs)
}

/// Whether the daemon may serve a cached CI run row. The row must be fresh
/// under `[ci] ttl_secs` and belong to a known current branch; legacy rows with
/// an empty cached branch and unknown current branches are never matches.
pub(crate) fn daemon_ci_cache_usable(
    cached_branch: &str,
    current_branch: Option<&str>,
    fetched_at: i64,
    now: i64,
    ttl_secs: u64,
) -> bool {
    ci_cache_is_fresh(Some(fetched_at), now, ttl_secs)
        && thegn_core::ci::cache_branch_matches(cached_branch, current_branch)
}

/// Whether a cached row can suppress the local refresh for the current
/// branch. An unverifiable branch keeps the historical age-only behavior.
pub(crate) fn cache_row_current(
    fetched_at: Option<i64>,
    cached_branch: Option<&str>,
    current_branch: Option<&str>,
    now: i64,
    ttl_secs: u64,
) -> bool {
    ci_cache_is_fresh(fetched_at, now, ttl_secs)
        && match current_branch.filter(|branch| !branch.is_empty() && *branch != "HEAD") {
            None => true,
            Some(branch) => cached_branch
                .is_some_and(|cached| thegn_core::ci::cache_branch_matches(cached, Some(branch))),
        }
}

pub(crate) fn context_row_current(cached_context: &str, current_context: Option<&str>) -> bool {
    thegn_core::ci::cache_context_matches(cached_context, current_context)
}

/// A cached CI log is served only for its own run/job, with a known head and provider context.
pub(crate) fn served_log_cache_hit(
    entry: &thegn_core::ci_log::CiLogEntry,
    run_id: &str,
    job_id: &str,
    current_context: Option<&str>,
) -> bool {
    entry.run_id == run_id
        && entry.job_id == job_id
        && thegn_svc::ci::validate_ci_id(&entry.run_id).is_ok()
        && thegn_svc::ci::validate_ci_id(&entry.job_id).is_ok()
        && thegn_core::ci_log::cacheable_log_entry(entry)
        && context_row_current(&entry.context, current_context)
}

/// Resolve CI context for cache readers without running git on remote/provider
/// worktrees. Local origins are served by the memoised origin reader.
pub(crate) fn reader_cache_context(
    loc: &thegn_core::remote::GitLoc,
    cfg: &thegn_core::config::CiConfig,
) -> Option<String> {
    if loc.is_remote() {
        None
    } else {
        thegn_svc::ci::cache_context(loc, cfg)
    }
}

/// Decode cached runs and withhold them unless the current provider context is
/// known and matches the one that produced the cache row.
pub(crate) fn cached_runs_for_reader(
    json: &str,
    current_context: Option<&str>,
) -> Result<Option<thegn_core::ci::CiRunCache>, String> {
    let Some(cache) = thegn_core::ci::decode_run_cache(json) else {
        return Ok(None);
    };
    if let Some(note) = thegn_core::ci::foreign_context_note(&cache.context, current_context) {
        Err(note)
    } else {
        Ok(Some(cache))
    }
}

pub(crate) fn logs_need_purge(old: Option<&str>, new: Option<&str>) -> bool {
    matches!((old, new), (Some(old), Some(new)) if old != new)
}

pub(crate) fn purge_logs_on_context_change(
    db: &thegn_core::db::Db,
    key: &str,
    new_context: Option<&str>,
) {
    use thegn_core::store::CacheStore;

    match db.get_ci_cache_entry(key) {
        Ok(Some((old_json, _, _))) => {
            let old_context =
                thegn_core::ci::decode_run_cache(&old_json).map(|cache| cache.context);
            if logs_need_purge(old_context.as_deref(), new_context) {
                if let Ok(mut memo) = ingest_memo().lock() {
                    memo.invalidate_worktree(key);
                }
                if let Err(error) = db.retain_ci_logs(key, &[]) {
                    tracing::debug!(target: "thegn::ci", %error, "could not purge cached CI logs after provider context change");
                }
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::debug!(target: "thegn::ci", %error, "could not read cached CI context before log purge");
        }
    }
}

pub(crate) fn put_ci_cache_with_context(
    db: &thegn_core::db::Db,
    key: &str,
    branch: &str,
    json: &str,
    context: Option<&str>,
) -> anyhow::Result<()> {
    use thegn_core::store::CacheStore;

    purge_logs_on_context_change(db, key, context);
    db.put_ci_cache(key, branch, json)
}

pub(crate) fn daemon_ci_runs_limit(limit: usize, max_runs: usize) -> Result<usize, String> {
    match limit {
        0 => Ok(max_runs.clamp(1, thegn_core::config_ci::MAX_CI_RUNS)),
        1..=thegn_core::config_ci::MAX_CI_RUNS => Ok(limit),
        _ => Err(format!(
            "limit must be between 1 and {}",
            thegn_core::config_ci::MAX_CI_RUNS
        )),
    }
}

/// How many runs `ci.runs` asks the provider for: never fewer than the
/// configured `[ci] max_runs`, because a complete provider list replaces the
/// shared cache row. A smaller `limit` only truncates the reply.
pub(crate) fn daemon_ci_provider_limit(requested: usize, max_runs: usize) -> usize {
    requested.max(max_runs.clamp(1, thegn_core::config_ci::MAX_CI_RUNS))
}

/// A cached run list the daemon may fall back to: recorded for the same known
/// branch and the same known provider context as the request, at any age.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LastGoodRuns {
    pub(crate) cache: thegn_core::ci::CiRunCache,
    pub(crate) fetched_at: i64,
}

/// A daemon reply for CI runs. `source` is `cache`, `provider`, or `stale-cache`;
/// `write_cache` is true only for a complete provider list that may replace the cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DaemonRunsReply {
    pub(crate) runs: Vec<thegn_core::ci::CiRun>,
    pub(crate) discarded_rows: usize,
    pub(crate) source: &'static str,
    pub(crate) fetched_at: i64,
    pub(crate) stale_reason: Option<String>,
    pub(crate) write_cache: bool,
}

/// Whether a cached list matches the request's known branch and provider context;
/// last-good eligibility has no age check.
pub(crate) fn daemon_ci_cache_last_good(
    cached_branch: &str,
    current_branch: Option<&str>,
    cached_context: &str,
    current_context: Option<&str>,
) -> bool {
    thegn_core::ci::cache_branch_matches(cached_branch, current_branch)
        && thegn_core::ci::cache_context_matches(cached_context, current_context)
}

/// Resolve provider outcomes: (a) complete lists are returned and cacheable;
/// (b) partial lists use last-good when available; (c) otherwise partial lists
/// are returned with their discarded count; (d) errors use last-good when
/// available; (e) errors without last-good remain errors.
pub(crate) fn daemon_runs_after_provider(
    fetched: Result<thegn_svc::ci::CiRunList, String>,
    last_good: Option<LastGoodRuns>,
    now: i64,
    requested: usize,
) -> Result<DaemonRunsReply, String> {
    fn stale_reply(
        mut last_good: LastGoodRuns,
        reason: String,
        requested: usize,
    ) -> DaemonRunsReply {
        let before = last_good.cache.runs.len();
        last_good
            .cache
            .runs
            .retain(|run| thegn_svc::ci::validate_ci_id(&run.id).is_ok());
        last_good.cache.discarded_rows += before - last_good.cache.runs.len();
        last_good.cache.runs.truncate(requested);
        DaemonRunsReply {
            runs: last_good.cache.runs,
            discarded_rows: last_good.cache.discarded_rows,
            source: "stale-cache",
            fetched_at: last_good.fetched_at,
            stale_reason: Some(reason),
            write_cache: false,
        }
    }

    match fetched {
        Ok(list) if list.discarded_rows == 0 => Ok(DaemonRunsReply {
            runs: list.runs,
            discarded_rows: 0,
            source: "provider",
            fetched_at: now,
            stale_reason: None,
            write_cache: true,
        }),
        Ok(list) => match last_good {
            Some(last_good) => Ok(stale_reply(
                last_good,
                format!(
                    "CI provider returned an incomplete run list ({} malformed row(s)); showing the last complete list",
                    list.discarded_rows
                ),
                requested,
            )),
            None => Ok(DaemonRunsReply {
                runs: list.runs,
                discarded_rows: list.discarded_rows,
                source: "provider",
                fetched_at: now,
                stale_reason: None,
                write_cache: false,
            }),
        },
        Err(error) => {
            // Provider stderr is remote-controlled text: drop OSC/CSI strings
            // and terminal controls, then collapse line breaks, tabs and bidi
            // formatting to single-line display text before it reaches the
            // reply, the API error or the daemon log.
            let error = thegn_svc::lsp::sanitize_for_terminal(&error);
            let error = thegn_core::terminal_text::display_text(&error).into_owned();
            match last_good {
                Some(last_good) => Ok(stale_reply(
                    last_good,
                    format!("{error}; showing cached runs"),
                    requested,
                )),
                None => Err(error),
            }
        }
    }
}

/// The stable machine reason the daemon CI routes report when no CI provider
/// resolves for a worktree (the same word `thegn ci runs --json` prints).
pub(crate) const NO_PROVIDER_REASON: &str = "no-provider";

/// The typed refusal for a worktree with no CI provider: a failed precondition
/// (HTTP 412), never an internal error, whose message starts `no-provider:`.
pub(crate) fn daemon_no_provider_error() -> thegn_svc::control::ControlError {
    thegn_svc::control::ControlError::FailedPrecondition(format!(
        "{NO_PROVIDER_REASON}: no CI provider for this worktree (set [ci] provider, or check the remote)"
    ))
}

/// `ci.runs` outcome: `None` means no provider resolved, which is refused and
/// never answered from a cached list; otherwise [`daemon_runs_after_provider`].
pub(crate) fn daemon_runs_outcome(
    fetched: Option<Result<thegn_svc::ci::CiRunList, String>>,
    last_good: Option<LastGoodRuns>,
    now: i64,
    requested: usize,
) -> Result<DaemonRunsReply, thegn_svc::control::ControlError> {
    let Some(fetched) = fetched else {
        return Err(daemon_no_provider_error());
    };
    daemon_runs_after_provider(fetched, last_good, now, requested)
        .map_err(|message| thegn_svc::control::ControlError::Internal(anyhow::Error::msg(message)))
}

pub(crate) fn ci_detail_warnings(detail: &thegn_svc::ci::CiRunDetail) -> Vec<String> {
    let mut warnings = Vec::new();
    if detail.discarded_jobs > 0 {
        warnings.push(format!(
            "CI provider omitted {} malformed job row(s)",
            detail.discarded_jobs
        ));
    }
    if let Some(incomplete) = detail.incomplete {
        warnings.push(format!(
            "CI job list is incomplete: {}; showing the first {} job(s)",
            incomplete.reason(),
            detail.run.jobs.len()
        ));
    }
    warnings
}

pub(crate) struct LogFillIdentity {
    pub resolved: bool,
    pub job_name: String,
    pub head_sha: String,
    pub attempt: Option<u64>,
    pub warnings: Vec<String>,
}

pub(crate) fn log_fill_identity(
    detail: &Result<thegn_svc::ci::CiRunDetail, String>,
    run_id: &str,
    job_id: &str,
) -> LogFillIdentity {
    match detail {
        Err(error) => LogFillIdentity {
            resolved: false,
            job_name: String::new(),
            head_sha: String::new(),
            attempt: None,
            warnings: vec![format!(
                "CI run {run_id} detail is unavailable ({}); the log is shown without a job name or head and is not cached",
                thegn_svc::lsp::sanitize_for_terminal(error)
            )],
        },
        Ok(detail) => {
            let mut warnings = ci_detail_warnings(detail);
            if let Some(job) = detail.run.jobs.iter().find(|job| job.id == job_id) {
                LogFillIdentity {
                    resolved: true,
                    job_name: job.name.clone(),
                    head_sha: detail.run.sha.clone(),
                    attempt: detail.run.attempt,
                    warnings,
                }
            } else {
                let message = if detail.incomplete.is_some() {
                    format!(
                        "CI job {job_id} is not among the {} job(s) listed before the job list stopped; the log is shown without a job name or head and is not cached",
                        detail.run.jobs.len()
                    )
                } else {
                    format!(
                        "CI job {job_id} is not listed in run {run_id}; the log is shown without a job name or head and is not cached"
                    )
                };
                warnings.push(message);
                LogFillIdentity {
                    resolved: false,
                    job_name: String::new(),
                    head_sha: String::new(),
                    attempt: detail.run.attempt,
                    warnings,
                }
            }
        }
    }
}

/// Resolve the local cache identity through gix regardless of the configured
/// read backend. This is used on the refresh tick and when writing local rows,
/// so neither path spawns a process and both agree for unborn or ambiguous refs.
fn local_ci_cache_branch(loc: &thegn_core::remote::GitLoc) -> Option<String> {
    if loc.is_remote() {
        return None;
    }
    let git = crate::git_handle::get();
    // `current_branch` refuses an unborn HEAD (THE-3582), but CI results are
    // keyed by the branch a fresh worktree will push, so read its symbolic ref.
    let branch = match git.current_branch(loc) {
        Ok(branch) => branch,
        Err(_) => git
            .current_branch_ref(loc)
            .ok()??
            .strip_prefix("refs/heads/")?
            .to_string(),
    };
    (!branch.is_empty() && branch != "HEAD").then_some(branch)
}

/// Stable run-list key shared by a repo's worktrees while preserving branch
/// isolation. The length prefix makes the repo/branch boundary unambiguous.
pub(crate) fn repo_branch_ci_cache_key(repo_root: &std::path::Path, branch: &str) -> String {
    let repo_key = thegn_core::remote::GitLoc::worktree_cache_key(repo_root);
    format!("repo-ci:{}:{repo_key}{branch}", repo_key.len())
}

/// The repo root a worktree's repo/branch CI key is built from: its main
/// worktree, or the worktree path itself when that cannot be resolved (a
/// remote or missing checkout).
pub(crate) fn ci_repo_root(host_path: &std::path::Path) -> std::path::PathBuf {
    thegn_core::repo::main_worktree(host_path).unwrap_or_else(|| host_path.to_path_buf())
}

pub(crate) fn get_ci_cache_entry_for_branch(
    db: &thegn_core::db::Db,
    host_path: &std::path::Path,
    branch: &str,
) -> Option<(String, String, i64)> {
    get_ci_cache_entry_for_branch_in(db, host_path, None, branch)
}

/// [`get_ci_cache_entry_for_branch`] with the worktree's [`ci_repo_root`]
/// already resolved by the caller (`None` resolves it here), so a per-row loop
/// does not re-derive the same repo root for every worktree.
pub(crate) fn get_ci_cache_entry_for_branch_in(
    db: &thegn_core::db::Db,
    host_path: &std::path::Path,
    repo_root: Option<&std::path::Path>,
    branch: &str,
) -> Option<(String, String, i64)> {
    use thegn_core::store::CacheStore;

    if branch.is_empty() || branch == "HEAD" {
        return db
            .get_ci_cache_entry(&thegn_core::remote::GitLoc::worktree_cache_key(host_path))
            .ok()
            .flatten();
    }
    let repo_root = repo_root.map_or_else(|| ci_repo_root(host_path), std::path::Path::to_path_buf);
    db.get_ci_cache_entry(&repo_branch_ci_cache_key(&repo_root, branch))
        .ok()
        .flatten()
        .or_else(|| {
            db.get_ci_cache_entry(&thegn_core::remote::GitLoc::worktree_cache_key(host_path))
                .ok()
                .flatten()
        })
        .filter(|(_, cached_branch, _)| {
            thegn_core::ci::cache_branch_matches(cached_branch, Some(branch))
        })
}

pub(crate) fn put_ci_cache_write_through(
    db: &thegn_core::db::Db,
    host_path: &std::path::Path,
    branch: &str,
    json: &str,
    context: Option<&str>,
) -> anyhow::Result<()> {
    put_ci_cache_write_through_in(db, host_path, None, branch, json, context)
}

/// [`put_ci_cache_write_through`] with the worktree's [`ci_repo_root`] already
/// resolved by the caller (`None` resolves it here).
fn put_ci_cache_write_through_in(
    db: &thegn_core::db::Db,
    host_path: &std::path::Path,
    repo_root: Option<&std::path::Path>,
    branch: &str,
    json: &str,
    context: Option<&str>,
) -> anyhow::Result<()> {
    use thegn_core::store::CacheStore;

    let worktree_key = thegn_core::remote::GitLoc::worktree_cache_key(host_path);
    if branch.is_empty() || branch == "HEAD" {
        return put_ci_cache_with_context(db, &worktree_key, branch, json, context);
    }
    let repo_root = repo_root.map_or_else(|| ci_repo_root(host_path), std::path::Path::to_path_buf);
    let repo_branch_key = repo_branch_ci_cache_key(&repo_root, branch);
    put_ci_cache_with_context(db, &repo_branch_key, branch, json, context)?;
    purge_logs_on_context_change(db, &worktree_key, context);
    db.put_ci_cache(&worktree_key, branch, json)?;
    Ok(())
}

fn cached_ci_row_is_current(
    loc: &thegn_core::remote::GitLoc,
    cfg: &thegn_core::config::CiConfig,
    cached: Option<&(String, String, i64)>,
    now: i64,
) -> bool {
    let current_branch = if cached
        .is_some_and(|(_, _, fetched_at)| ci_cache_is_fresh(Some(*fetched_at), now, cfg.ttl_secs))
    {
        local_ci_cache_branch(loc)
    } else {
        None
    };
    cached.is_some_and(|(json, branch, fetched_at)| {
        let age_is_fresh = ci_cache_is_fresh(Some(*fetched_at), now, cfg.ttl_secs);
        let current_context = if age_is_fresh {
            reader_cache_context(loc, cfg)
        } else {
            None
        };
        age_is_fresh
            && cache_row_current(
                Some(*fetched_at),
                Some(branch),
                current_branch.as_deref(),
                now,
                cfg.ttl_secs,
            )
            && thegn_core::ci::decode_run_cache(json).is_some_and(|decoded| {
                context_row_current(&decoded.context, current_context.as_deref())
            })
    })
}

// --- fetch health: the panel note + failure backoff ------------------------

/// Per-worktree CI fetch health. Process-global (same pattern as hydrate's
/// glyph cache) so it needs no threading through the hydration call sites; the
/// DB stays a cache of provider *data*, not of transient fetch health.
#[derive(Clone, Default)]
struct CiHealth {
    /// Human-readable fetch problem, surfaced as the panel's `ci_note`.
    note: Option<String>,
    /// Consecutive failed fetches (reset on success).
    failures: u32,
    /// Epoch seconds before which non-forced refetches are skipped.
    backoff_until: i64,
}

fn health() -> &'static Mutex<HashMap<String, CiHealth>> {
    static HEALTH: std::sync::OnceLock<Mutex<HashMap<String, CiHealth>>> =
        std::sync::OnceLock::new();
    HEALTH.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The panel-visible fetch note for a worktree ("CI provider API rate
/// limited", "CI provider CLI not installed", …). `None` while healthy.
pub(crate) fn note_for(worktree: &str) -> Option<String> {
    health().lock().ok()?.get(worktree)?.note.clone()
}

/// Exponential refetch backoff after `failures` consecutive errors: the poll
/// interval doubled per extra failure, capped at 5 minutes. Zero failures =
/// no backoff. Pure, so it's unit-tested.
pub(crate) fn backoff_secs(failures: u32, poll_secs: u64) -> u64 {
    if failures == 0 {
        return 0;
    }
    let base = poll_secs.clamp(5, 300);
    base.saturating_mul(1u64 << (failures - 1).min(6)).min(300)
}

/// A health entry whose backoff expired this long ago belongs to a key that
/// has not failed (or been fetched successfully) for hours: an abandoned or
/// deleted branch. It is dropped so the map does not grow for the process
/// lifetime.
const HEALTH_STALE_SECS: i64 = 6 * 60 * 60;

/// Record a failed fetch: bump the failure count, arm the backoff window, and
/// set the panel note (with a retry hint once the provider is backing off).
fn record_failure(worktree: &str, message: &str, now: i64, poll_secs: u64) {
    if let Ok(mut map) = health().lock() {
        prune_stale_health(&mut map, worktree, now);
        let h = map.entry(worktree.to_string()).or_default();
        h.failures = h.failures.saturating_add(1);
        let backoff = backoff_secs(h.failures, poll_secs);
        h.backoff_until =
            thegn_core::time_policy::deadline_seconds(now, backoff).unwrap_or(i64::MAX);
        h.note = Some(if h.failures > 1 {
            format!("{message} — retrying in {backoff}s")
        } else {
            message.to_string()
        });
    }
}

/// Drop entries (other than `keep`) whose backoff expired more than
/// `HEALTH_STALE_SECS` before `now`.
fn prune_stale_health(map: &mut HashMap<String, CiHealth>, keep: &str, now: i64) {
    map.retain(|key, h| key == keep || h.backoff_until.saturating_add(HEALTH_STALE_SECS) > now);
}

/// Record a successful fetch: clear the note and the backoff.
fn record_success(worktree: &str, now: i64) {
    if let Ok(mut map) = health().lock() {
        prune_stale_health(&mut map, worktree, now);
        map.remove(worktree);
    }
}

fn backoff_active(worktree: &str, now: i64) -> bool {
    health()
        .lock()
        .ok()
        .and_then(|m| m.get(worktree).map(|h| now < h.backoff_until))
        .unwrap_or(false)
}

// --- the refresh itself -----------------------------------------------------

/// Everything the loop does on a CI tick, in one call (keeps `run.rs` lean):
/// kick the off-loop active-worktree cache refresh and re-poll an open live
/// drill on a still-running run so it updates in place.
pub(crate) fn on_ci_tick(
    session: &crate::session::Session,
    full: &thegn_core::config::Config,
    refresh_tx: &tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: &TerminalWaker,
    force: bool,
    bar_detail: &mut Option<crate::detail::DetailOverlay>,
    generation: Option<(std::sync::Arc<std::sync::atomic::AtomicU64>, u64)>,
) {
    spawn_ci_cache_refresh_with_generation(
        session.clone(),
        full.clone(),
        Some(waker.clone()),
        force,
        generation.clone(),
    );
    if let Some((run, origin)) = bar_detail.as_mut().and_then(|ov| ov.live_ci_repoll()) {
        crate::actions::spawn_ci_detail(origin, &full.ci, refresh_tx, waker, run, generation);
    }
}

/// Refresh the CI run-history cache for the active worktree (AV group). Off the event loop:
/// resolves the provider from `[ci]` config + the git remote, fetches recent
/// runs for the current branch via the async `CiProvider`, writes
/// `ci_runs_cache`, and pulses the waker so the panel rehydrates. Non-`force`
/// calls are coalesced by the `[ci] ttl_secs` freshness guard and by the
/// failure backoff; fetch errors surface via [`note_for`].
pub(crate) fn spawn_ci_cache_refresh(
    session: crate::session::Session,
    full: thegn_core::config::Config,
    waker: Option<TerminalWaker>,
    force: bool,
) {
    spawn_ci_cache_refresh_with_generation(session, full, waker, force, None);
}

pub(crate) fn spawn_ci_cache_refresh_with_generation(
    session: crate::session::Session,
    full: thegn_core::config::Config,
    waker: Option<TerminalWaker>,
    force: bool,
    generation: Option<(std::sync::Arc<std::sync::atomic::AtomicU64>, u64)>,
) {
    if crate::remote_mode::active() {
        return;
    }
    let cwd = session.active_group().map(|group| group.path.clone());
    let key = FlightKey {
        // `Session::repo_root` is the persisted workspace root and is loop-safe;
        // use it for admission so linked worktrees share one serialized poll.
        active_path: session
            .repo_root()
            .map(|root| root.to_string_lossy().into_owned())
            .or_else(|| cwd.clone()),
        run_id: None,
        kind: FlightKind::Refresh,
        generation: generation.as_ref().map(|(_, value)| *value),
    };
    let token = FlightToken {
        key,
        force,
        cancel: Arc::new(AtomicBool::new(false)),
    };
    let request = RefreshRequest {
        full,
        cwd: cwd.map(std::path::PathBuf::from),
        waker,
        token,
        generation,
    };
    let admission = {
        let mut coordinator = ci_refresh_coordinator()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if coordinator.shut_down {
            tracing::debug!(target: "thegn::ci", "CI cache refresh refused during shutdown");
            return;
        }
        if !coordinator.submit(request.clone()) {
            return;
        }
        let admission = crate::sched::spawn_bg(move || run_ci_refresh_worker(request));
        if admission != crate::sched::Admission::Admitted {
            coordinator.flight.clear();
            coordinator.queued = None;
            ci_refresh_idle().notify_all();
        }
        admission
    };
    if admission != crate::sched::Admission::Admitted {
        tracing::debug!(target: "thegn::ci", ?admission, "CI cache refresh admission refused");
    }
}

fn run_ci_refresh_worker(mut request: RefreshRequest) {
    let mut guard = FlightGuard {
        cancel: Arc::clone(&request.token.cancel),
    };
    loop {
        guard.cancel = Arc::clone(&request.token.cancel);
        run_ci_refresh_request(&request);
        let next = {
            let mut coordinator = ci_refresh_coordinator()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let token = coordinator.flight.finish();
            match token {
                Some(token) => coordinator.queued.take().map(|mut next| {
                    next.token = token;
                    next
                }),
                None => None,
            }
        };
        let Some(next) = next else {
            return;
        };
        request = next;
    }
}

fn run_ci_refresh_request(request: &RefreshRequest) {
    let mut budget = CallBudget::per_refresh();
    let cfg = request.full.ci.clone();
    let cwd = request
        .cwd
        .as_deref()
        .unwrap_or_else(|| std::path::Path::new(""));
    if cwd.is_dir() {
        let loc = thegn_core::remote::GitLoc::for_worktree(cwd);
        refresh_ci_cache_for(
            cwd,
            &loc,
            &cfg,
            &request.full,
            request.waker.as_ref(),
            request.token.force,
            RefreshContext {
                generation: request.generation.clone(),
                cancel: Arc::clone(&request.token.cancel),
                budget: &mut budget,
            },
        );
    }
    if budget.exhausted() {
        tracing::info!(
            target: "thegn::ci",
            remaining = budget.remaining,
            bytes_remaining = budget.bytes_remaining,
            "CI refresh budget exhausted; remaining CI work waits for the next refresh"
        );
    }
}

/// Build the refresh's provider client bound to the refresh wall: every
/// provider call clips its timeout to the time left on `budget.deadline`, so a
/// call admitted just before the wall still ends by it (a clipped call fails
/// like any other, and the cached row is kept).
fn refresh_client(
    loc: &thegn_core::remote::GitLoc,
    cfg: &thegn_core::config::CiConfig,
    cancel: Arc<AtomicBool>,
    budget: &CallBudget,
) -> Option<(thegn_svc::ci::CiClient, Option<String>)> {
    thegn_svc::ci::provider_and_context_for_deadline(loc, cfg, cancel, budget.deadline)
}

/// Branch named by `git rev-parse --abbrev-ref HEAD` output, or `None` when
/// the checkout has no branch: empty output, or `HEAD` for a detached head.
/// Matches `local_ci_cache_branch` so remote and local worktrees key the
/// cache, the backoff and the provider branch filter the same way.
fn refresh_branch_from_abbrev_ref(text: &str) -> Option<String> {
    let branch = text.trim();
    (!branch.is_empty() && branch != "HEAD").then(|| branch.to_string())
}

/// Branch to filter the refresh's run list by. Outer `None` means skip the
/// refresh (budget spent or cancelled); the remote read is cancellable.
fn remote_branch_for_refresh(
    loc: &thegn_core::remote::GitLoc,
    budget: &CallBudget,
    cancel: &std::sync::atomic::AtomicBool,
) -> Option<Option<String>> {
    if budget.exhausted() {
        return None;
    }
    let branch = if loc.is_remote() {
        match loc.git_text_cancellable(&["rev-parse", "--abbrev-ref", "HEAD"], cancel) {
            Ok(branch) => refresh_branch_from_abbrev_ref(&branch),
            Err(error) => {
                tracing::debug!(%error, "could not read remote worktree branch for CI refresh");
                None
            }
        }
    } else {
        local_ci_cache_branch(loc)
    };
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    Some(branch)
}

/// The blocking body of a CI cache refresh for one worktree location. Returns
/// whether a fetch was actually attempted (`false` when skipped by the
/// freshness/backoff guards or when no provider resolves).
///
/// `host_path` keys the cache + backoff rows — the HOST worktree path, never
/// `loc.path()`: for a provider worktree that is the in-sandbox path (usually
/// `/workspace` for every worktree of an env), so keying by it collides
/// sibling worktrees AND diverges from the host-path readers
/// (`attention_status`, the panel, `pr_clean`).
fn refresh_ci_cache_for(
    host_path: &std::path::Path,
    loc: &thegn_core::remote::GitLoc,
    cfg: &thegn_core::config::CiConfig,
    full: &thegn_core::config::Config,
    waker: Option<&TerminalWaker>,
    force: bool,
    context: RefreshContext<'_>,
) -> bool {
    let RefreshContext {
        generation,
        cancel,
        budget,
    } = context;
    use thegn_core::store::CacheStore;
    let Ok(db) = thegn_core::db::Db::open() else {
        return false;
    };
    // Read the branch before admission so sibling worktrees share only this
    // repo/branch poll. Keep the worktree row warm through write-through for
    // readers that intentionally aggregate or address worktrees individually.
    let repo_root = ci_repo_root(host_path);
    if cancel.load(Ordering::Relaxed) {
        return false;
    }
    let Some((client, provider_context)) = refresh_client(loc, cfg, Arc::clone(&cancel), budget)
    else {
        return false;
    };
    let Some(branch) = remote_branch_for_refresh(loc, budget, &cancel) else {
        return false;
    };
    let key = branch
        .as_deref()
        .map(|branch| repo_branch_ci_cache_key(&repo_root, branch))
        .unwrap_or_else(|| thegn_core::remote::GitLoc::worktree_cache_key(host_path));
    let now = thegn_core::util::now();
    if !force {
        let cached = db.get_ci_cache_entry(&key).ok().flatten();
        let row_is_current = cached_ci_row_is_current(loc, cfg, cached.as_ref(), now);
        if row_is_current || backoff_active(&key, now) {
            return false;
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return false;
    }
    if !budget.take() {
        return false;
    }
    match client.runs(
        loc,
        branch.as_deref(),
        cfg.max_runs.min(thegn_core::config_ci::MAX_CI_RUNS),
    ) {
        Ok(_) if cancel.load(Ordering::Relaxed) => return false,
        Ok(result) => {
            let runs = result.runs;
            if result.discarded_rows > 0 {
                let message = format!(
                    "CI provider returned an incomplete run list ({} malformed row(s)); keeping stale cache",
                    result.discarded_rows
                );
                tracing::warn!(target: "thegn::ci", discarded_rows = result.discarded_rows, "{message}");
                if !crate::hydrate_schedule::generation_is_current(generation.as_ref()) {
                    return false;
                }
                record_failure(&key, &message, now, cfg.poll_interval_secs);
            } else {
                if !crate::hydrate_schedule::generation_is_current(generation.as_ref()) {
                    return false;
                }
                record_success(&key, now);
                // A CI round trip got through — online evidence for the app-wide holder.
                if !crate::hydrate_schedule::generation_is_current(generation.as_ref()) {
                    return false;
                }
                thegn_core::connectivity::report_success();
                if let Ok(json) = serde_json::to_string(&thegn_core::ci::CiRunCache {
                    runs: runs.clone(),
                    discarded_rows: result.discarded_rows,
                    context: provider_context.clone().unwrap_or_default(),
                }) && crate::hydrate_schedule::generation_is_current(generation.as_ref())
                    && let Err(error) = put_ci_cache_write_through_in(
                        &db,
                        host_path,
                        Some(&repo_root),
                        branch.as_deref().unwrap_or(""),
                        &json,
                        provider_context.as_deref(),
                    )
                {
                    tracing::debug!(target: "thegn::ci", %error, "could not update cached CI runs");
                }
                ingest_failed_logs_with(IngestArgs {
                    host_path,
                    loc,
                    client: client.as_ref(),
                    context: provider_context.clone(),
                    cfg,
                    full,
                    db: &db,
                    runs: &runs,
                    budget,
                    waker,
                    generation: generation.clone(),
                    now: thegn_core::util::now(),
                    cancel: Arc::clone(&cancel),
                });
            }
        }
        Err(_) if cancel.load(Ordering::Relaxed) => return false,
        Err(e) => {
            if !crate::hydrate_schedule::generation_is_current(generation.as_ref()) {
                return false;
            }
            // The stale cache stays (better than blank), but the panel gets an
            // honest note instead of silently rendering old data as current.
            // Only a transient (network) failure is offline evidence — an
            // auth/rate-limit error means we reached the provider fine.
            if e.is_transient()
                && crate::hydrate_schedule::generation_is_current(generation.as_ref())
            {
                thegn_core::connectivity::report_failure();
            }
            if crate::hydrate_schedule::generation_is_current(generation.as_ref()) {
                record_failure(&key, &e.message(), now, cfg.poll_interval_secs);
            }
        }
    }
    if crate::hydrate_schedule::generation_is_current(generation.as_ref())
        && let Some(w) = waker
        && let Err(error) = w.wake()
    {
        tracing::debug!(target: "thegn::ci", %error, "could not wake after CI refresh");
    }
    true
}

/// Inputs for one bounded log-ingestion pass, grouped so tests exercise the
/// same provider, cache and budget path used by refreshes.
struct IngestArgs<'a> {
    host_path: &'a std::path::Path,
    loc: &'a thegn_core::remote::GitLoc,
    client: &'a dyn thegn_svc::ci::CiProvider,
    /// Provider context from the same origin snapshot as `client`.
    context: Option<String>,
    cfg: &'a thegn_core::config::CiConfig,
    full: &'a thegn_core::config::Config,
    db: &'a thegn_core::db::Db,
    runs: &'a [thegn_core::ci::CiRun],
    budget: &'a mut CallBudget,
    waker: Option<&'a TerminalWaker>,
    generation: Option<(std::sync::Arc<std::sync::atomic::AtomicU64>, u64)>,
    now: i64,
    cancel: Arc<AtomicBool>,
}

fn ingest_failed_logs_with(args: IngestArgs<'_>) {
    use thegn_core::ci::CiState;
    use thegn_core::store::CacheStore;
    let IngestArgs {
        host_path,
        loc,
        client,
        context,
        cfg,
        full,
        db,
        runs,
        budget,
        waker,
        generation,
        now,
        cancel,
    } = args;
    let log_cache_runs = cfg
        .log_cache_runs
        .min(thegn_core::config_ci::MAX_CI_LOG_CACHE_RUNS);
    if log_cache_runs == 0 {
        return;
    }
    let key = thegn_core::remote::GitLoc::worktree_cache_key(host_path);
    let terminal_ids: Vec<String> = runs
        .iter()
        .filter(|r| r.state.is_terminal())
        .map(|r| r.id.clone())
        .collect();
    let retained = thegn_core::ci_log::retained_run_ids(&terminal_ids, log_cache_runs);
    let call_budget = budget;
    let mut ordered: Vec<&thegn_core::ci::CiRun> = runs
        .iter()
        .filter(|r| retained.contains(&r.id) && r.state == CiState::Fail)
        .collect();
    ordered.sort_by_key(|run| {
        let run_key = IngestMemoKey {
            worktree: key.clone(),
            context: context.clone(),
            run: run.id.clone(),
            job: String::new(),
            sha: run.sha.clone(),
            started_at: run.started_at.clone(),
            finished_at: run.finished_at.clone(),
        };
        let memo = match ingest_memo().lock() {
            Ok(memo) => Some(memo),
            Err(error) => {
                tracing::debug!(target: "thegn::ci", %error, "could not inspect CI ingestion memo");
                None
            }
        };
        if memo.as_ref().is_some_and(|m| m.complete(&run_key)) {
            (2_u8, 0_i64)
        } else if memo.as_ref().is_some_and(|m| {
            m.entries.keys().any(|k| {
                k.worktree == key
                    && k.context == context
                    && k.run == run.id
                    && k.sha == run.sha
                    && k.started_at == run.started_at
                    && k.finished_at == run.finished_at
            })
        }) {
            (1_u8, 0_i64)
        } else {
            (0_u8, 0_i64)
        }
    });
    'runs: for run in ordered {
        if cancel.load(Ordering::Relaxed)
            || !crate::hydrate_schedule::generation_is_current(generation.as_ref())
        {
            return;
        }
        let run_key = IngestMemoKey {
            worktree: key.clone(),
            context: context.clone(),
            run: run.id.clone(),
            job: String::new(),
            sha: run.sha.clone(),
            started_at: run.started_at.clone(),
            finished_at: run.finished_at.clone(),
        };
        if ingest_memo()
            .lock()
            .ok()
            .is_some_and(|memo| memo.complete(&run_key))
        {
            continue;
        }
        // A failed or incomplete detail fetch backs this run attempt off; a run
        // cut short only by the per-run log ceiling is never backed off.
        if ingest_memo()
            .lock()
            .ok()
            .is_some_and(|memo| memo.blocked(&run_key, now))
        {
            continue;
        }
        if !call_budget.take() {
            tracing::debug!(target: "thegn::ci", budget = MAX_LOG_INGEST_CALLS, "CI log ingestion provider-call budget exhausted");
            break;
        }
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let detail = match client.run_detail(loc, &run.id) {
            Ok(detail) => detail,
            Err(_) => {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                if let Ok(mut memo) = ingest_memo().lock() {
                    memo.touch(run_key, now, cfg.poll_interval_secs, true);
                }
                continue;
            }
        };
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        if detail.discarded_jobs > 0 {
            tracing::warn!(target: "thegn::ci", discarded_rows = detail.discarded_jobs, "CI detail omitted malformed job rows");
        }
        if let Some(incomplete) = detail.incomplete {
            tracing::warn!(target: "thegn::ci", reason = %incomplete.reason(), "CI job list is incomplete");
        }
        if detail.discarded_jobs > 0 || !detail.is_complete() {
            // A partial or truncated job list is not enough evidence for log ingestion or an autofix handoff.
            if let Ok(mut memo) = ingest_memo().lock() {
                memo.touch(run_key, now, cfg.poll_interval_secs, true);
            }
            continue;
        }
        // A large matrix must not turn one refresh into an unbounded provider
        // fan-out. Four-at-a-time was the old drill policy; the cache worker
        // keeps the same finite work shape with a hard per-run ceiling on log
        // fetches. Jobs already cached cost no provider call and do not count,
        // so successive refreshes walk past the first ceiling's worth of jobs.
        let failed_jobs = detail.run.jobs.iter().filter(|j| j.state == CiState::Fail);
        let mut run_complete = true;
        let mut log_fetches = 0usize;
        for job in failed_jobs {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let job_key = IngestMemoKey {
                worktree: key.clone(),
                context: context.clone(),
                run: run.id.clone(),
                job: job.id.clone(),
                sha: run.sha.clone(),
                started_at: run.started_at.clone(),
                finished_at: run.finished_at.clone(),
            };
            if ingest_memo()
                .lock()
                .ok()
                .is_some_and(|memo| memo.blocked(&job_key, now))
            {
                run_complete = false;
                continue;
            }
            let cached = db
                .get_ci_log_for_attempt(&key, &run.id, &job.id, detail.run.attempt)
                .ok()
                .flatten();
            if cached.as_ref().is_some_and(|old| {
                thegn_core::ci_log::cached_log_is_evidence_for(
                    old,
                    &run.sha,
                    job.finished_at.as_deref(),
                ) && thegn_core::ci_log::cached_log_context_matches(old, context.as_deref())
                    && thegn_core::ci_log::cached_log_attempt_matches(old, detail.run.attempt)
            }) {
                if let Ok(mut memo) = ingest_memo().lock() {
                    memo.touch(job_key, now, cfg.poll_interval_secs, false);
                }
                continue;
            }
            if log_fetches == MAX_FAILED_JOB_LOG_FETCHES_PER_RUN {
                // The per-run ceiling cut the list short: keep the run open.
                run_complete = false;
                break;
            }
            if call_budget.bytes_remaining == 0 {
                tracing::debug!(target: "thegn::ci", budget = MAX_LOG_INGEST_BYTES, "CI log ingestion byte budget exhausted");
                break 'runs;
            }
            if !call_budget.take() {
                tracing::debug!(target: "thegn::ci", budget = MAX_LOG_INGEST_CALLS, "CI log ingestion provider-call budget exhausted");
                break 'runs;
            }
            log_fetches += 1;
            let log = match client.logs(loc, &run.id, &job.id) {
                Ok(log) => log,
                Err(_) => {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    run_complete = false;
                    if let Ok(mut memo) = ingest_memo().lock() {
                        memo.touch(job_key, now, cfg.poll_interval_secs, true);
                    }
                    continue;
                }
            };
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let within_byte_budget = call_budget.charge_bytes(log.text.len());
            if !within_byte_budget {
                tracing::debug!(target: "thegn::ci", budget = MAX_LOG_INGEST_BYTES, "CI log ingestion byte budget exhausted");
            }
            let mut entry = thegn_core::ci_log::CiLogEntry::new(
                &key,
                &run.id,
                &job.id,
                &job.name,
                &log.text,
                cfg.log_tail_lines
                    .min(thegn_core::ci_log::HARD_MAX_LOG_LINES),
                cfg.log_max_bytes
                    .min(thegn_core::ci_log::HARD_MAX_LOG_BYTES),
                thegn_core::util::now(),
            );
            entry.truncated |= log.truncated;
            entry.head_sha = run.sha.clone();
            entry.attempt = detail.run.attempt;
            entry.context = context.clone().unwrap_or_default();
            if !crate::hydrate_schedule::generation_is_current(generation.as_ref()) {
                run_complete = false;
                continue;
            }
            if thegn_core::ci_log::cacheable_log_entry(&entry) {
                match db.put_ci_log(&entry) {
                    Ok(())
                        if crate::hydrate_schedule::generation_is_current(generation.as_ref()) =>
                    {
                        ci_autofix::consider(full, db, &entry);
                        if let Ok(mut memo) = ingest_memo().lock() {
                            memo.touch(job_key, now, cfg.poll_interval_secs, false);
                        }
                    }
                    Ok(()) => run_complete = false,
                    Err(error) => {
                        tracing::debug!(target: "thegn::ci", %error, "could not cache fetched CI log");
                        run_complete = false;
                    }
                }
            } else if let Ok(mut memo) = ingest_memo().lock() {
                // This fetch cannot become cache evidence, but still bound retries by the memo.
                memo.touch(job_key, now, cfg.poll_interval_secs, false);
            }
            if !within_byte_budget {
                break 'runs;
            }
        }
        if run_complete
            && !cancel.load(Ordering::Relaxed)
            && let Ok(mut memo) = ingest_memo().lock()
        {
            memo.mark_complete(run_key);
        }
    }
    if cancel.load(Ordering::Relaxed)
        || !crate::hydrate_schedule::generation_is_current(generation.as_ref())
    {
        return;
    }
    let keep: Vec<String> = retained.into_iter().collect();
    if let Err(error) = db.retain_ci_logs(&key, &keep) {
        tracing::debug!(target: "thegn::ci", %error, "could not prune cached CI logs");
    }
    if let Some(w) = waker
        && let Err(error) = w.wake()
    {
        tracing::debug!(target: "thegn::ci", %error, "could not wake after CI log ingestion");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static FLIGHT_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct FakeCi {
        log_failures: HashSet<String>,
        job_log_failures: HashSet<String>,
        detail_failures: HashSet<String>,
        details: HashMap<String, thegn_svc::ci::CiRunDetail>,
        detail_calls: AtomicUsize,
        log_calls: Mutex<Vec<(String, String)>>,
        log_text: String,
    }

    impl FakeCi {
        fn new(log_failures: &[&str]) -> Self {
            Self {
                log_failures: log_failures.iter().map(|id| (*id).to_string()).collect(),
                job_log_failures: HashSet::new(),
                detail_failures: HashSet::new(),
                details: HashMap::new(),
                detail_calls: AtomicUsize::new(0),
                log_calls: Mutex::new(Vec::new()),
                log_text: String::new(),
            }
        }

        fn with_detail(mut self, run_id: &str, sha: &str) -> Self {
            self.details
                .insert(run_id.to_string(), ci_detail(run_id, sha));
            self
        }

        fn with_incomplete_detail(mut self, run_id: &str, sha: &str) -> Self {
            let mut detail = ci_detail(run_id, sha);
            detail.incomplete = Some(thegn_svc::ci::CiDetailIncomplete::PageBudget { pages: 50 });
            self.details.insert(run_id.to_string(), detail);
            self
        }

        fn with_log_text(mut self, text: String) -> Self {
            self.log_text = text;
            self
        }

        fn with_job_log_failures(mut self, job_ids: impl IntoIterator<Item = String>) -> Self {
            self.job_log_failures = job_ids.into_iter().collect();
            self
        }

        fn with_detail_failure(mut self, run_id: &str) -> Self {
            self.detail_failures.insert(run_id.to_string());
            self
        }
    }

    impl thegn_svc::ci::CiProvider for FakeCi {
        fn system(&self) -> thegn_core::ci::CiSystem {
            thegn_core::ci::CiSystem::GithubActions
        }

        fn runs(
            &self,
            _: &thegn_core::remote::GitLoc,
            _: Option<&str>,
            _: usize,
        ) -> Result<thegn_svc::ci::CiRunList, thegn_core::ci::CiError> {
            Ok(thegn_svc::ci::CiRunList {
                runs: Vec::new(),
                discarded_rows: 0,
            })
        }

        fn run_detail(
            &self,
            _: &thegn_core::remote::GitLoc,
            run_id: &str,
        ) -> Result<thegn_svc::ci::CiRunDetail, thegn_core::ci::CiError> {
            self.detail_calls.fetch_add(1, Ordering::Relaxed);
            if self.detail_failures.contains(run_id) {
                return Err(thegn_core::ci::CiError::Offline);
            }
            self.details
                .get(run_id)
                .cloned()
                .ok_or(thegn_core::ci::CiError::NotFound)
        }

        fn logs(
            &self,
            _: &thegn_core::remote::GitLoc,
            run_id: &str,
            job_id: &str,
        ) -> Result<thegn_core::ci::CiLog, thegn_core::ci::CiError> {
            self.log_calls
                .lock()
                .expect("log-call lock")
                .push((run_id.to_string(), job_id.to_string()));
            if self.log_failures.contains(run_id) || self.job_log_failures.contains(job_id) {
                Err(thegn_core::ci::CiError::Offline)
            } else {
                Ok(thegn_core::ci::CiLog {
                    text: self.log_text.clone(),
                    truncated: false,
                })
            }
        }

        fn workflows(
            &self,
            _: &thegn_core::remote::GitLoc,
        ) -> Result<Vec<thegn_core::ci::CiWorkflow>, thegn_core::ci::CiError> {
            Ok(Vec::new())
        }

        fn trigger(
            &self,
            _: &thegn_core::remote::GitLoc,
            _: &str,
            _: &[(String, String)],
        ) -> Result<(), thegn_core::ci::CiError> {
            Err(thegn_core::ci::CiError::NotConfigured)
        }

        fn rerun(
            &self,
            _: &thegn_core::remote::GitLoc,
            _: &str,
            _: thegn_core::ci::RerunScope,
        ) -> Result<(), thegn_core::ci::CiError> {
            Err(thegn_core::ci::CiError::NotConfigured)
        }

        fn cancel(
            &self,
            _: &thegn_core::remote::GitLoc,
            _: &str,
        ) -> Result<(), thegn_core::ci::CiError> {
            Err(thegn_core::ci::CiError::NotConfigured)
        }

        fn caps(&self) -> thegn_core::ci::CiCaps {
            thegn_core::ci::CiCaps::default()
        }
    }

    impl thegn_core::seam::Probe for FakeCi {
        fn probe(&self) -> thegn_core::seam::ProbeReport {
            thegn_core::seam::ProbeReport::new("ci", "fake", thegn_core::seam::Availability::Ready)
                .with_caps(&thegn_core::ci::CiCaps::default())
        }
    }

    fn ci_run(id: &str, sha: &str) -> thegn_core::ci::CiRun {
        thegn_core::ci::CiRun {
            id: id.to_string(),
            sha: sha.to_string(),
            state: thegn_core::ci::CiState::Fail,
            ..thegn_core::ci::CiRun::default()
        }
    }

    fn ci_detail(run_id: &str, sha: &str) -> thegn_svc::ci::CiRunDetail {
        let mut run = ci_run(run_id, sha);
        run.jobs.push(thegn_core::ci::CiJob {
            id: format!("job-{run_id}"),
            name: "failing job".to_string(),
            state: thegn_core::ci::CiState::Fail,
            ..thegn_core::ci::CiJob::default()
        });
        thegn_svc::ci::CiRunDetail {
            run,
            discarded_jobs: 0,
            incomplete: None,
        }
    }

    fn ci_detail_with_job(run_id: &str, sha: &str, job_id: &str) -> thegn_svc::ci::CiRunDetail {
        let mut detail = ci_detail(run_id, sha);
        detail.run.jobs[0].id = job_id.to_string();
        detail
    }

    /// Cached CI logs are reused only under a known, equal provider context.
    const INGEST_TEST_CONTEXT: &str = "github:github.com/o/b";

    fn ingest_test(
        temp: &tempfile::TempDir,
        client: &FakeCi,
        runs: &[thegn_core::ci::CiRun],
        budget_size: usize,
        now: i64,
    ) {
        ingest_test_with_deadline(temp, client, runs, budget_size, now, None);
    }

    fn ingest_test_with_deadline(
        temp: &tempfile::TempDir,
        client: &FakeCi,
        runs: &[thegn_core::ci::CiRun],
        budget_size: usize,
        now: i64,
        deadline: Option<Instant>,
    ) {
        let db = thegn_core::db::Db::open_at(&temp.path().join("ci.db")).expect("temp DB");
        let loc = thegn_core::remote::GitLoc::for_worktree(temp.path());
        let cfg = thegn_core::config::CiConfig::default();
        let full = thegn_core::config::Config::default();
        let mut budget = CallBudget {
            remaining: budget_size,
            bytes_remaining: MAX_LOG_INGEST_BYTES,
            deadline,
        };
        ingest_failed_logs_with(IngestArgs {
            host_path: temp.path(),
            loc: &loc,
            client,
            context: Some(INGEST_TEST_CONTEXT.into()),
            cfg: &cfg,
            full: &full,
            db: &db,
            runs,
            budget: &mut budget,
            waker: None,
            generation: None,
            now,
            cancel: Arc::new(AtomicBool::new(false)),
        });
    }

    fn ingest_in_context(
        temp: &tempfile::TempDir,
        db: &thegn_core::db::Db,
        client: &FakeCi,
        runs: &[thegn_core::ci::CiRun],
        context: Option<&str>,
        now: i64,
    ) {
        let loc = thegn_core::remote::GitLoc::for_worktree(temp.path());
        let cfg = thegn_core::config::CiConfig::default();
        let full = thegn_core::config::Config::default();
        let mut budget = CallBudget {
            remaining: MAX_LOG_INGEST_CALLS,
            bytes_remaining: MAX_LOG_INGEST_BYTES,
            deadline: None,
        };
        ingest_failed_logs_with(IngestArgs {
            host_path: temp.path(),
            loc: &loc,
            client,
            context: context.map(str::to_string),
            cfg: &cfg,
            full: &full,
            db,
            runs,
            budget: &mut budget,
            waker: None,
            generation: None,
            now,
            cancel: Arc::new(AtomicBool::new(false)),
        });
    }

    fn private_tempdir() -> tempfile::TempDir {
        let temp = tempfile::tempdir().expect("tempdir");
        thegn_core::fsperm::restrict_dir_to_owner(temp.path()).expect("restrict tempdir");
        temp
    }

    #[test]
    fn failed_log_is_backed_off_across_same_time_refreshes() {
        let temp = private_tempdir();
        let provider = FakeCi::new(&["run"]).with_detail("run", "sha");
        let runs = [ci_run("run", "sha")];
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 10_000);
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 10_000);
        assert_eq!(provider.log_calls.lock().expect("calls").len(), 1);
    }

    #[test]
    fn failing_jobs_past_the_per_run_ceiling_are_ingested_by_a_later_refresh() {
        let temp = private_tempdir();
        let jobs = MAX_FAILED_JOB_LOG_FETCHES_PER_RUN + 4;
        let mut provider = FakeCi::new(&[]).with_log_text("boom\n".into());
        let mut detail = ci_detail("wide", "sha");
        let template = detail.run.jobs[0].clone();
        detail.run.jobs = (0..jobs)
            .map(|n| thegn_core::ci::CiJob {
                id: format!("job-{n}"),
                ..template.clone()
            })
            .collect();
        provider.details.insert("wide".into(), detail);
        let runs = [ci_run("wide", "sha")];

        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 16_000);
        assert_eq!(
            provider.log_calls.lock().expect("calls").len(),
            MAX_FAILED_JOB_LOG_FETCHES_PER_RUN
        );
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 16_001);
        let fetched: std::collections::HashSet<String> = provider
            .log_calls
            .lock()
            .expect("calls")
            .iter()
            .map(|(_, job)| job.clone())
            .collect();
        assert_eq!(fetched.len(), jobs, "every failing job's log is fetched");
        assert_eq!(provider.log_calls.lock().expect("calls").len(), jobs);

        // Now complete: a further refresh makes no provider calls.
        let detail_calls = provider.detail_calls.load(Ordering::Relaxed);
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 16_002);
        assert_eq!(provider.detail_calls.load(Ordering::Relaxed), detail_calls);
        assert_eq!(provider.log_calls.lock().expect("calls").len(), jobs);
    }

    #[test]
    fn failing_logs_do_not_starve_later_jobs_after_the_per_run_ceiling() {
        use thegn_core::store::CacheStore;

        let temp = private_tempdir();
        let jobs = MAX_FAILED_JOB_LOG_FETCHES_PER_RUN + 1;
        let failures = (0..MAX_FAILED_JOB_LOG_FETCHES_PER_RUN)
            .map(|n| format!("job-{n}"))
            .collect::<Vec<_>>();
        let mut provider = FakeCi::new(&[])
            .with_job_log_failures(failures)
            .with_log_text("later job log\n".into());
        let mut detail = ci_detail("starvation", "sha");
        let template = detail.run.jobs[0].clone();
        detail.run.jobs = (0..jobs)
            .map(|n| thegn_core::ci::CiJob {
                id: format!("job-{n}"),
                ..template.clone()
            })
            .collect();
        provider.details.insert("starvation".into(), detail);
        let runs = [ci_run("starvation", "sha")];

        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 17_000);
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 17_001);

        let calls = provider.log_calls.lock().expect("log-call lock");
        assert!(calls.iter().any(|(_, job)| job == "job-16"));
        let db = thegn_core::db::Db::open_at(&temp.path().join("ci.db")).expect("temp DB");
        assert!(
            db.get_ci_log(
                &thegn_core::remote::GitLoc::worktree_cache_key(temp.path()),
                "starvation",
                "job-16"
            )
            .expect("read later log")
            .is_some()
        );
    }

    #[test]
    fn health_entries_of_long_idle_keys_are_pruned() {
        let entry = |backoff_until| CiHealth {
            note: Some("boom".into()),
            failures: 1,
            backoff_until,
        };
        let now = 100_000;
        let mut map = HashMap::from([
            ("abandoned".to_string(), entry(now - HEALTH_STALE_SECS - 1)),
            ("recent".to_string(), entry(now - 60)),
            ("backing-off".to_string(), entry(now + 60)),
            ("failing-again".to_string(), entry(0)),
        ]);
        prune_stale_health(&mut map, "failing-again", now);
        let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["backing-off", "failing-again", "recent"],
            "only an entry idle for hours is dropped; the failing key is kept"
        );
    }

    #[test]
    fn successful_refresh_prunes_a_stale_failed_health_key() {
        let suffix = std::process::id();
        let stale = format!("stale-health-{suffix}");
        let successful = format!("successful-health-{suffix}");
        let failed_at = 100_000;
        record_failure(&stale, "boom", failed_at, 5);
        assert!(note_for(&stale).is_some());

        // Stale once its backoff (armed at the failure) expired HEALTH_STALE_SECS ago.
        let backoff_until = failed_at + backoff_secs(1, 5) as i64;
        record_success(&successful, backoff_until + HEALTH_STALE_SECS + 1);

        assert!(note_for(&stale).is_none());
    }

    #[test]
    fn failed_detail_is_backed_off_across_same_time_refreshes() {
        let temp = private_tempdir();
        let provider = FakeCi::new(&[]).with_detail_failure("run");
        let runs = [ci_run("run", "sha")];
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 15_000);
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 15_000);
        assert_eq!(provider.detail_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn incomplete_detail_skips_log_ingestion() {
        let temp = private_tempdir();
        let provider = FakeCi::new(&[]).with_incomplete_detail("run", "sha");
        let runs = [ci_run("run", "sha")];
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 15_500);
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 15_500);
        assert!(provider.log_calls.lock().expect("calls").is_empty());
        assert_eq!(provider.detail_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn complete_cached_run_skips_detail_on_next_refresh() {
        let temp = private_tempdir();
        let provider = FakeCi::new(&[]).with_detail("run", "sha");
        let runs = [ci_run("run", "sha")];
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 20_000);
        let details = provider.detail_calls.load(Ordering::Relaxed);
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 20_000);
        assert_eq!(provider.detail_calls.load(Ordering::Relaxed), details);
    }

    #[test]
    fn completed_run_attempt_does_not_skip_provider_rerun() {
        let temp = private_tempdir();
        let mut provider = FakeCi::new(&[]).with_detail("run", "sha");
        let mut first = ci_run("run", "sha");
        first.finished_at = Some("2026-10-12T10:00:00Z".to_string());
        ingest_test(
            &temp,
            &provider,
            &[first.clone()],
            MAX_LOG_INGEST_CALLS,
            20_500,
        );

        provider.details.insert(
            "run".to_string(),
            ci_detail_with_job("run", "sha", "job-rerun"),
        );
        let mut rerun = first;
        rerun.finished_at = Some("2026-10-12T10:05:00Z".to_string());
        ingest_test(&temp, &provider, &[rerun], MAX_LOG_INGEST_CALLS, 20_500);

        assert_eq!(provider.detail_calls.load(Ordering::Relaxed), 2);
        assert!(
            provider
                .log_calls
                .lock()
                .expect("calls")
                .iter()
                .any(|(_, job)| job == "job-rerun")
        );
    }

    #[test]
    fn empty_head_cached_log_is_refetched() {
        use thegn_core::store::CacheStore;

        let temp = private_tempdir();
        let key = thegn_core::remote::GitLoc::worktree_cache_key(temp.path());
        let db = thegn_core::db::Db::open_at(&temp.path().join("ci.db")).expect("temp DB");
        db.put_ci_log(&thegn_core::ci_log::CiLogEntry {
            worktree: key.clone(),
            run_id: "run".into(),
            job_id: "job-run".into(),
            text: "old".into(),
            fetched_at: 10,
            ..Default::default()
        })
        .expect("seed cached log");

        let provider = FakeCi::new(&[]).with_detail("run", "");
        ingest_test(
            &temp,
            &provider,
            &[ci_run("run", "")],
            MAX_LOG_INGEST_CALLS,
            10_000,
        );

        assert!(
            provider
                .log_calls
                .lock()
                .expect("calls")
                .iter()
                .any(|call| call == &("run".into(), "job-run".into()))
        );

        let db = thegn_core::db::Db::open_at(&temp.path().join("ci.db")).expect("temp DB");
        let cached = db
            .get_ci_log(&key, "run", "job-run")
            .expect("read cached log")
            .expect("seeded cached log remains");
        assert_eq!(cached.text, "old");
    }

    #[test]
    fn job_finished_after_capture_refetches_log() {
        fn seed(temp: &tempfile::TempDir) {
            use thegn_core::store::CacheStore;

            let key = thegn_core::remote::GitLoc::worktree_cache_key(temp.path());
            let db = thegn_core::db::Db::open_at(&temp.path().join("ci.db")).expect("temp DB");
            db.put_ci_log(&thegn_core::ci_log::CiLogEntry {
                worktree: key,
                run_id: "run".into(),
                job_id: "job-run".into(),
                text: "old".into(),
                fetched_at: 100,
                head_sha: "sha".into(),
                context: INGEST_TEST_CONTEXT.into(),
                ..Default::default()
            })
            .expect("seed cached log");
        }

        let temp = private_tempdir();
        seed(&temp);
        let mut provider = FakeCi::new(&[]).with_detail("run", "sha");
        provider.details.get_mut("run").expect("detail").run.jobs[0].finished_at =
            Some("2026-10-12T10:00:00Z".into());
        ingest_test(
            &temp,
            &provider,
            &[ci_run("run", "sha")],
            MAX_LOG_INGEST_CALLS,
            10_000,
        );
        assert!(
            provider
                .log_calls
                .lock()
                .expect("calls")
                .iter()
                .any(|call| call == &("run".into(), "job-run".into()))
        );

        let temp = private_tempdir();
        seed(&temp);
        let mut provider = FakeCi::new(&[]).with_detail("run", "sha");
        provider.details.get_mut("run").expect("detail").run.jobs[0].finished_at =
            Some("1970-01-01T00:01:00Z".into());
        ingest_test(
            &temp,
            &provider,
            &[ci_run("run", "sha")],
            MAX_LOG_INGEST_CALLS,
            10_001,
        );
        assert!(provider.log_calls.lock().expect("calls").is_empty());
    }

    #[test]
    fn untouched_older_run_gets_budget_before_backed_off_newer_run() {
        let temp = private_tempdir();
        let provider = FakeCi::new(&["newest"])
            .with_detail("newest", "new-sha")
            .with_detail("older", "old-sha");
        let runs = [ci_run("newest", "new-sha"), ci_run("older", "old-sha")];
        ingest_test(&temp, &provider, &runs, 2, 30_000);
        ingest_test(&temp, &provider, &runs, 2, 30_000);
        assert!(
            provider
                .log_calls
                .lock()
                .expect("calls")
                .iter()
                .any(|(run, _)| run == "older")
        );
    }

    #[test]
    fn empty_log_is_cached_and_not_refetched() {
        let temp = private_tempdir();
        let provider = FakeCi::new(&[]).with_detail("run", "sha");
        let runs = [ci_run("run", "sha")];
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 40_000);
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 40_000);
        assert_eq!(provider.log_calls.lock().expect("calls").len(), 1);
    }

    #[test]
    fn enormous_ttl_and_clock_rollback_keep_cached_ci_quiet() {
        for ttl in [i64::MAX as u64 - 1, i64::MAX as u64 + 1, u64::MAX] {
            assert!(ci_cache_is_fresh(Some(1), 1000, ttl));
        }
        assert!(ci_cache_is_fresh(Some(i64::MAX), i64::MIN, 1));
        assert!(!ci_cache_is_fresh(Some(i64::MIN), i64::MAX, 1));
    }

    #[test]
    fn ci_cadence_honors_config_and_clamps() {
        // `[ci] poll_interval_secs` maps to 500ms ticker slots…
        assert_eq!(ci_every_slots(30), 60);
        assert_eq!(ci_every_slots(20), 40);
        // …and is clamped to ≥ 5s (a provider subprocess per tick).
        assert_eq!(ci_every_slots(0), 10);
        assert_eq!(ci_every_slots(1), 10);
    }

    #[test]
    fn log_ingestion_call_budget_stops_at_its_cap() {
        let mut budget = CallBudget {
            remaining: 2,
            bytes_remaining: MAX_LOG_INGEST_BYTES,
            deadline: None,
        };
        assert!(budget.take());
        assert!(budget.take());
        assert!(!budget.take());
        assert!(!budget.take());
    }

    #[test]
    fn refresh_budget_per_refresh_uses_the_ingest_caps() {
        let budget = CallBudget::per_refresh();
        assert_eq!(budget.remaining, MAX_LOG_INGEST_CALLS);
        assert_eq!(budget.bytes_remaining, MAX_LOG_INGEST_BYTES);
        assert!(budget.deadline.is_some());
        assert!(!budget.exhausted());
    }

    #[test]
    fn refresh_skips_the_remote_prelude_when_the_budget_is_spent() {
        let loc = thegn_core::remote::GitLoc::Local(std::path::PathBuf::from("/nonexistent"));
        let spent = CallBudget {
            remaining: 0,
            bytes_remaining: MAX_LOG_INGEST_BYTES,
            deadline: None,
        };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(remote_branch_for_refresh(&loc, &spent, &cancel), None);

        let live = CallBudget::per_refresh();
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        assert_eq!(remote_branch_for_refresh(&loc, &live, &cancelled), None);
    }

    /// A remote/provider worktree on a detached HEAD has no branch: `rev-parse
    /// --abbrev-ref HEAD` prints `HEAD`, which must not become the provider
    /// branch filter or the repo/branch cache and backoff key (the local path,
    /// and daemon cache key/write treat it as "no branch").
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture git commands build a detached-HEAD worktree"
    )]
    fn remote_refresh_treats_a_detached_head_as_no_branch() {
        let temp = tempfile::tempdir().expect("tempdir");
        let git = |args: &[&str]| {
            let status = thegn_core::util::git_cmd(temp.path())
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "feature"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let path = temp.path().to_string_lossy().into_owned();
        // Strip inherited repo-targeting variables before the provider shell
        // runs its plain `git -C` command, as a real provider does.
        let mut control_prefix = vec!["env".to_string()];
        for var in thegn_core::util::GIT_ENV_VARS {
            control_prefix.extend(["-u".to_string(), var.to_string()]);
        }
        let loc = thegn_core::remote::GitLoc::provider(control_prefix, path);
        assert!(loc.is_remote());
        let budget = CallBudget::per_refresh();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(
            remote_branch_for_refresh(&loc, &budget, &cancel),
            Some(Some("feature".to_string()))
        );

        git(&["checkout", "-q", "--detach"]);
        assert_eq!(
            remote_branch_for_refresh(&loc, &budget, &cancel),
            Some(None)
        );

        assert_eq!(refresh_branch_from_abbrev_ref(" HEAD\n"), None);
        assert_eq!(refresh_branch_from_abbrev_ref(""), None);
        assert_eq!(
            refresh_branch_from_abbrev_ref("main\n"),
            Some("main".to_string())
        );
    }

    #[test]
    fn refresh_budget_reports_exhausted_calls_bytes_and_deadline() {
        let calls = CallBudget {
            remaining: 0,
            bytes_remaining: MAX_LOG_INGEST_BYTES,
            deadline: None,
        };
        let bytes = CallBudget {
            remaining: MAX_LOG_INGEST_CALLS,
            bytes_remaining: 0,
            deadline: None,
        };
        let expired = CallBudget {
            remaining: MAX_LOG_INGEST_CALLS,
            bytes_remaining: MAX_LOG_INGEST_BYTES,
            deadline: Some(
                Instant::now()
                    .checked_sub(Duration::from_secs(1))
                    .expect("a past deadline"),
            ),
        };

        assert!(calls.exhausted());
        assert!(bytes.exhausted());
        assert!(expired.exhausted());
        assert!(!CallBudget::per_refresh().exhausted());
    }

    // The base already supports manual budget sharing in this helper; the
    // exhausted assertion fails to compile there because exhausted() is new.
    #[test]
    fn refresh_budget_is_shared_across_two_worktrees() {
        let first = private_tempdir();
        let second = private_tempdir();
        let provider = FakeCi::new(&[])
            .with_detail("run-a", "sha-a")
            .with_detail("run-b", "sha-b");
        let first_runs = [ci_run("run-a", "sha-a")];
        let second_runs = [ci_run("run-b", "sha-b")];
        let mut budget = CallBudget {
            remaining: 3,
            bytes_remaining: MAX_LOG_INGEST_BYTES,
            deadline: None,
        };

        ingest_shared(&first, &provider, &first_runs, &mut budget, 70_000);
        ingest_shared(&second, &provider, &second_runs, &mut budget, 70_001);

        assert_eq!(
            provider.detail_calls.load(Ordering::Relaxed)
                + provider.log_calls.lock().expect("calls").len(),
            3
        );
        assert!(budget.exhausted());
    }

    fn ingest_shared(
        temp: &tempfile::TempDir,
        client: &FakeCi,
        runs: &[thegn_core::ci::CiRun],
        budget: &mut CallBudget,
        now: i64,
    ) {
        let db = thegn_core::db::Db::open_at(&temp.path().join("ci.db")).expect("temp DB");
        let loc = thegn_core::remote::GitLoc::for_worktree(temp.path());
        let cfg = thegn_core::config::CiConfig::default();
        let full = thegn_core::config::Config::default();
        ingest_failed_logs_with(IngestArgs {
            host_path: temp.path(),
            loc: &loc,
            client,
            context: None,
            cfg: &cfg,
            full: &full,
            db: &db,
            runs,
            budget,
            waker: None,
            generation: None,
            now,
            cancel: Arc::new(AtomicBool::new(false)),
        });
    }

    #[test]
    fn log_ingestion_byte_budget_stops_before_fetching_later_runs() {
        let temp = private_tempdir();
        let provider = FakeCi::new(&[])
            .with_detail("run-a", "sha-a")
            .with_detail("run-b", "sha-b")
            .with_log_text("x".repeat(MAX_LOG_INGEST_BYTES + 1));
        let runs = [ci_run("run-a", "sha-a"), ci_run("run-b", "sha-b")];
        ingest_test(&temp, &provider, &runs, MAX_LOG_INGEST_CALLS, 60_000);
        ingest_test(&temp, &provider, &runs[..1], MAX_LOG_INGEST_CALLS, 60_001);
        assert_eq!(provider.log_calls.lock().expect("calls").len(), 1);
    }

    #[test]
    fn cancelled_ingestion_makes_no_provider_calls_or_failure_memo() {
        let temp = private_tempdir();
        let provider = FakeCi::new(&[]).with_detail("cancelled-run", "sha");
        let runs = [ci_run("cancelled-run", "sha")];
        let db = thegn_core::db::Db::open_at(&temp.path().join("ci.db")).expect("temp DB");
        let loc = thegn_core::remote::GitLoc::for_worktree(temp.path());
        let cfg = thegn_core::config::CiConfig::default();
        let full = thegn_core::config::Config::default();
        let cancel = Arc::new(AtomicBool::new(true));
        let mut budget = CallBudget {
            remaining: MAX_LOG_INGEST_CALLS,
            bytes_remaining: MAX_LOG_INGEST_BYTES,
            deadline: None,
        };
        ingest_failed_logs_with(IngestArgs {
            host_path: temp.path(),
            loc: &loc,
            client: &provider,
            context: None,
            cfg: &cfg,
            full: &full,
            db: &db,
            runs: &runs,
            budget: &mut budget,
            waker: None,
            generation: None,
            now: 70_000,
            cancel,
        });
        assert_eq!(provider.detail_calls.load(Ordering::Relaxed), 0);
        let worktree = thegn_core::remote::GitLoc::worktree_cache_key(temp.path());
        assert!(
            !ingest_memo()
                .lock()
                .expect("memo")
                .entries
                .keys()
                .any(|key| { key.worktree == worktree && key.run == "cancelled-run" })
        );
    }

    #[test]
    fn log_ingestion_budget_rejects_expired_deadline() {
        let mut budget = CallBudget {
            remaining: 2,
            bytes_remaining: MAX_LOG_INGEST_BYTES,
            deadline: Some(Instant::now() - Duration::from_secs(1)),
        };
        assert!(!budget.take());
        assert_eq!(budget.remaining, 2);
    }

    #[test]
    fn expired_log_ingestion_budget_makes_no_provider_log_calls() {
        let temp = private_tempdir();
        let provider = FakeCi::new(&[]).with_detail("run", "sha");
        let runs = [ci_run("run", "sha")];
        ingest_test_with_deadline(
            &temp,
            &provider,
            &runs,
            MAX_LOG_INGEST_CALLS,
            50_000,
            Some(Instant::now() - Duration::from_secs(1)),
        );
        assert!(provider.log_calls.lock().expect("calls").is_empty());
    }

    #[test]
    fn ci_cache_freshness_guard() {
        // Fresh row within the ttl → skip the refetch.
        assert!(ci_cache_is_fresh(Some(100), 120, 30));
        // Aged past the ttl → refetch.
        assert!(!ci_cache_is_fresh(Some(100), 130, 30));
        assert!(!ci_cache_is_fresh(Some(100), 131, 30));
        // No cached row yet → always fetch.
        assert!(!ci_cache_is_fresh(None, 120, 30));
        // ttl 0 disables the guard entirely.
        assert!(!ci_cache_is_fresh(Some(120), 120, 0));
        // A clock that went backwards must not wedge the guard forever
        // (saturating_sub keeps the age ≥ 0, so it reads as "just fetched").
        assert!(ci_cache_is_fresh(Some(200), 120, 30));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "initialize isolated git worktrees for the shared CI cache test"
    )]
    fn ci_run_cache_is_shared_per_repo_and_isolated_by_branch() {
        use thegn_core::store::CacheStore;

        let temp = private_tempdir();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).expect("repo directory");
        let mut init = thegn_core::util::git_cmd(&repo);
        init.args(["init", "-q", "-b", "main"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        assert!(init.status().expect("git init").success());
        std::fs::write(repo.join("tracked"), "fixture").expect("tracked file");
        let mut add = thegn_core::util::git_cmd(&repo);
        add.args(["add", "tracked"]);
        assert!(add.status().expect("git add").success());
        let mut commit = thegn_core::util::git_cmd(&repo);
        commit
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
            ])
            .args(["commit", "-q", "-m", "fixture"]);
        assert!(commit.status().expect("git commit").success());

        let worktrees =
            ["worktree-a", "worktree-b", "worktree-c"].map(|name| temp.path().join(name));
        for (index, worktree) in worktrees.iter().enumerate() {
            let branch = format!("branch-{index}");
            let mut add = thegn_core::util::git_cmd(&repo);
            add.args(["worktree", "add", "-q"])
                .arg(worktree)
                .args(["-b", &branch]);
            assert!(add.status().expect("git worktree add").success());
        }

        let db = thegn_core::db::Db::open_at(&temp.path().join("ci.db")).expect("temp DB");
        let shared_json = r#"{"runs":[],"discarded_rows":0,"context":"ctx"}"#;
        put_ci_cache_write_through(&db, &worktrees[0], "shared", shared_json, Some("ctx"))
            .expect("write shared cache");

        for worktree in &worktrees {
            let (json, branch, _) = get_ci_cache_entry_for_branch(&db, worktree, "shared")
                .expect("shared cache visible from each worktree");
            assert_eq!(branch, "shared");
            assert_eq!(json, shared_json);
            assert!(get_ci_cache_entry_for_branch(&db, worktree, "other").is_none());
        }
        let written_through = db
            .get_ci_cache_entry(&thegn_core::remote::GitLoc::worktree_cache_key(
                &worktrees[0],
            ))
            .expect("read worktree write-through")
            .expect("write-through row exists");
        assert_eq!(written_through.1, "shared");
    }

    #[test]
    fn daemon_ci_cache_usable_requires_fresh_row_for_current_branch() {
        assert!(daemon_ci_cache_usable("main", Some("main"), 100, 120, 30));
        assert!(!daemon_ci_cache_usable("main", Some("main"), 89, 120, 30));
        assert!(!daemon_ci_cache_usable("main", Some("main"), 120, 120, 0));
        assert!(!daemon_ci_cache_usable("other", Some("main"), 100, 120, 30));
    }

    #[test]
    fn daemon_ci_cache_usable_rejects_unknown_identity() {
        assert!(!daemon_ci_cache_usable("", Some("main"), 100, 120, 30));
        assert!(!daemon_ci_cache_usable("main", None, 100, 120, 30));
        assert!(!daemon_ci_cache_usable("", Some(""), 100, 120, 30));
        assert!(!daemon_ci_cache_usable("HEAD", Some("HEAD"), 100, 120, 30));
    }

    #[test]
    fn branch_switch_makes_a_fresh_row_stale() {
        assert!(!cache_row_current(Some(100), Some("b"), Some("a"), 120, 30));
        assert!(cache_row_current(Some(100), Some("a"), Some("a"), 120, 30));
        assert!(!cache_row_current(Some(100), Some(""), Some("a"), 120, 30));
    }

    #[test]
    fn unknown_or_detached_branch_keeps_age_only_freshness() {
        for current_branch in [None, Some("HEAD"), Some("")] {
            assert_eq!(
                cache_row_current(Some(100), Some("b"), current_branch, 120, 30),
                ci_cache_is_fresh(Some(100), 120, 30)
            );
            assert_eq!(
                cache_row_current(Some(100), Some("b"), current_branch, 131, 30),
                ci_cache_is_fresh(Some(100), 131, 30)
            );
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: initialize an isolated Git repository"
    )]
    #[test]
    fn cached_ci_row_with_changed_origin_is_not_current() {
        use thegn_core::store::CacheStore;

        let temp = private_tempdir();
        let worktree = temp.path().join("repo");
        std::fs::create_dir(&worktree).expect("create fixture repo");
        let status = thegn_core::util::git_cmd(&worktree)
            .args(["init", "-q", "-b", "topic"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("initialize fixture repo");
        assert!(status.success(), "git init failed for fixture repo");
        let status = thegn_core::util::git_cmd(&worktree)
            .args(["remote", "add", "origin", "https://github.com/o/b.git"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("add fixture origin");
        assert!(status.success(), "adding fixture origin failed");

        let loc = thegn_core::remote::GitLoc::for_worktree(&worktree);
        let branch = local_ci_cache_branch(&loc).expect("resolve fixture branch");
        let db = thegn_core::db::Db::open_at(&temp.path().join("ci.db")).expect("temp DB");
        let key = thegn_core::remote::GitLoc::worktree_cache_key(&worktree);
        let cached_json = serde_json::to_string(&thegn_core::ci::CiRunCache {
            context: "github:github.com/o/a".into(),
            ..Default::default()
        })
        .expect("encode old context");
        db.put_ci_cache(&key, &branch, &cached_json)
            .expect("seed fresh cache row");
        let cached = db.get_ci_cache_entry(&key).expect("read cache row");

        assert!(!cached_ci_row_is_current(
            &loc,
            &thegn_core::config::CiConfig {
                ttl_secs: 30,
                ..Default::default()
            },
            cached.as_ref(),
            thegn_core::util::now()
        ));
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: initialize an isolated Git repository"
    )]
    #[test]
    fn refresh_call_admitted_near_the_wall_ends_by_the_wall() {
        let temp = private_tempdir();
        let worktree = temp.path().join("repo");
        std::fs::create_dir(&worktree).expect("create fixture repo");
        let status = thegn_core::util::git_cmd(&worktree)
            .args(["init", "-q", "-b", "topic"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("initialize fixture repo");
        assert!(status.success(), "git init failed for fixture repo");
        let status = thegn_core::util::git_cmd(&worktree)
            .args(["remote", "add", "origin", "https://github.com/o/b.git"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("add fixture origin");
        assert!(status.success(), "adding fixture origin failed");
        let loc = thegn_core::remote::GitLoc::for_worktree(&worktree);
        let cfg = thegn_core::config::CiConfig::default();
        // A sentinel `gh` first on PATH proves the spent wall never spawns it.
        // The rest of PATH stays so the fixture's `git` origin read still works.
        let sentinel_bin = temp.path().join("bin");
        std::fs::create_dir(&sentinel_bin).expect("create sentinel provider path");
        let spawned = temp.path().join("gh-spawned");
        let gh = sentinel_bin.join("gh");
        std::fs::write(
            &gh,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", spawned.display()),
        )
        .expect("write sentinel gh");
        if thegn_core::fsperm::make_executable_for_test(&gh).is_err() {
            return;
        }
        let path = format!(
            "{}:{}",
            sentinel_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);

        // The wall has been reached by the time the provider call runs: the
        // client carries the refresh's deadline, so the call ends at once with
        // the deadline error instead of spawning `gh` for its full timeout.
        let budget = CallBudget {
            remaining: 1,
            bytes_remaining: MAX_LOG_INGEST_BYTES,
            deadline: Some(Instant::now()),
        };
        let (client, context) =
            refresh_client(&loc, &cfg, Arc::new(AtomicBool::new(false)), &budget)
                .expect("GitHub origin resolves a provider");
        assert!(
            context.is_none(),
            "spent deadline cannot resolve an account"
        );
        let error = client
            .run_detail(&loc, "123")
            .map(|_| ())
            .expect_err("a spent wall fails the call");
        assert_eq!(
            error,
            thegn_core::ci::CiError::Other("CI operation deadline reached".into())
        );
        assert!(!spawned.exists(), "a spent wall must not spawn gh");
    }

    #[test]
    fn reader_runs_from_another_provider_context_are_withheld() {
        let json = serde_json::to_string(&thegn_core::ci::CiRunCache {
            context: "github:github.com/o/a".into(),
            runs: vec![thegn_core::ci::CiRun::default()],
            ..Default::default()
        })
        .expect("encode cached run");

        let foreign = cached_runs_for_reader(&json, Some("github:github.com/o/b"));
        assert!(matches!(
            foreign,
            Err(ref note) if note.contains("github:github.com/o/a")
        ));
        let equal = cached_runs_for_reader(&json, Some("github:github.com/o/a"));
        assert!(matches!(equal, Ok(Some(cache)) if cache.runs.len() == 1));
        let unknown = cached_runs_for_reader(&json, None);
        assert!(matches!(unknown, Err(ref note) if note.contains("context")));
        assert!(matches!(cached_runs_for_reader("not json", None), Ok(None)));
    }

    #[test]
    fn reader_withholds_rows_after_account_switch_on_the_same_project() {
        let account_a = thegn_svc::ci::cache_context_for_account(
            thegn_core::ci::CiSystem::GithubActions,
            "https://github.com/o/r.git",
            "alice",
        )
        .expect("known account context");
        let account_b = thegn_svc::ci::cache_context_for_account(
            thegn_core::ci::CiSystem::GithubActions,
            "https://github.com/o/r.git",
            "bob",
        )
        .expect("known account context");
        let json = serde_json::to_string(&thegn_core::ci::CiRunCache {
            context: account_a.clone(),
            runs: vec![thegn_core::ci::CiRun::default()],
            ..Default::default()
        })
        .expect("encode account A cache");

        assert!(matches!(
            cached_runs_for_reader(&json, Some(&account_a)),
            Ok(Some(cache)) if cache.runs.len() == 1
        ));
        assert!(matches!(
            cached_runs_for_reader(&json, Some(&account_b)),
            Err(ref note) if note.contains(&account_a)
        ));
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: initialize an isolated Git repository"
    )]
    #[test]
    fn reader_cache_context_includes_the_authenticated_account() {
        let temp = private_tempdir();
        let worktree = temp.path().join("repo");
        std::fs::create_dir(&worktree).expect("create fixture repo");
        let status = thegn_core::util::git_cmd(&worktree)
            .args(["init", "-q", "-b", "topic"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("initialize fixture repo");
        assert!(status.success(), "git init failed for fixture repo");
        let status = thegn_core::util::git_cmd(&worktree)
            .args(["remote", "add", "origin", "https://github.com/o/b.git"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("add fixture origin");
        assert!(status.success(), "adding fixture origin failed");

        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).expect("create fake provider bin");
        let gh = bin.join("gh");
        std::fs::write(&gh, "#!/bin/sh\nprintf '41\\n'\n").expect("write fake gh");
        if thegn_core::fsperm::make_executable_for_test(&gh).is_err() {
            return;
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);

        let loc = thegn_core::remote::GitLoc::for_worktree(&worktree);
        assert_eq!(
            reader_cache_context(&loc, &thegn_core::config::CiConfig::default()).as_deref(),
            Some("github:github.com/o/b#account:41")
        );
        assert_eq!(
            reader_cache_context(
                &loc,
                &thegn_core::config::CiConfig {
                    provider: thegn_core::config_ci::CiProviderKind::None,
                    ..Default::default()
                }
            ),
            None
        );
    }

    #[test]
    fn ci_runs_writer_purges_logs_before_stamping_changed_context() {
        use thegn_core::store::CacheStore;

        let db = thegn_core::db::Db::open_memory().expect("in-memory DB");
        let key = "/wt/repo";
        let old_json = serde_json::to_string(&thegn_core::ci::CiRunCache {
            context: "github:github.com/o/a".into(),
            ..Default::default()
        })
        .expect("encode old context");
        db.put_ci_cache(key, "main", &old_json)
            .expect("seed old cache row");
        let log = thegn_core::ci_log::CiLogEntry::new(
            key,
            "colliding-run",
            "colliding-job",
            "job",
            "old provider log",
            20,
            1024,
            123,
        );
        db.put_ci_log(&log).expect("seed old provider log");

        let new_json = serde_json::to_string(&thegn_core::ci::CiRunCache {
            context: "github:github.com/o/b".into(),
            ..Default::default()
        })
        .expect("encode new context");
        put_ci_cache_with_context(&db, key, "main", &new_json, Some("github:github.com/o/b"))
            .expect("write new provider cache row");

        assert!(db.list_ci_logs(key).expect("read cached logs").is_empty());
        let written = db.get_ci_cache_entry(key).expect("read written cache row");
        assert_eq!(
            thegn_core::ci::decode_run_cache(&written.expect("cache row").0)
                .expect("decode cache")
                .context,
            "github:github.com/o/b"
        );
    }

    #[test]
    fn cached_log_from_another_provider_context_is_refetched_and_restamped() {
        use thegn_core::store::CacheStore;

        let old_temp = private_tempdir();
        let old_db = thegn_core::db::Db::open_at(&old_temp.path().join("ci.db")).unwrap();
        let key = thegn_core::remote::GitLoc::worktree_cache_key(old_temp.path());
        let old = thegn_core::ci_log::CiLogEntry {
            worktree: key.clone(),
            run_id: "run".into(),
            job_id: "job-run".into(),
            text: "old".into(),
            fetched_at: 100,
            head_sha: "sha".into(),
            context: "github:github.com/o/old".into(),
            ..Default::default()
        };
        old_db.put_ci_log(&old).unwrap();
        let provider = FakeCi::new(&[]).with_detail("run", "sha");
        let loc = thegn_core::remote::GitLoc::for_worktree(old_temp.path());
        let cfg = thegn_core::config::CiConfig::default();
        let full = thegn_core::config::Config::default();
        let mut budget = CallBudget {
            remaining: MAX_LOG_INGEST_CALLS,
            bytes_remaining: MAX_LOG_INGEST_BYTES,
            deadline: None,
        };
        let runs = [ci_run("run", "sha")];
        ingest_failed_logs_with(IngestArgs {
            host_path: old_temp.path(),
            loc: &loc,
            client: &provider,
            context: Some("github:github.com/o/new".into()),
            cfg: &cfg,
            full: &full,
            db: &old_db,
            runs: &runs,
            budget: &mut budget,
            waker: None,
            generation: None,
            now: 80_000,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        assert!(
            provider
                .log_calls
                .lock()
                .unwrap()
                .contains(&("run".into(), "job-run".into()))
        );
        assert_eq!(
            old_db
                .get_ci_log(&key, "run", "job-run")
                .unwrap()
                .unwrap()
                .context,
            "github:github.com/o/new"
        );

        let current_temp = private_tempdir();
        let current_db = thegn_core::db::Db::open_at(&current_temp.path().join("ci.db")).unwrap();
        let current_key = thegn_core::remote::GitLoc::worktree_cache_key(current_temp.path());
        current_db
            .put_ci_log(&thegn_core::ci_log::CiLogEntry {
                worktree: current_key,
                run_id: "run".into(),
                job_id: "job-run".into(),
                text: "current".into(),
                fetched_at: 100,
                head_sha: "sha".into(),
                context: "github:github.com/o/new".into(),
                ..Default::default()
            })
            .unwrap();
        let current_provider = FakeCi::new(&[]).with_detail("run", "sha");
        let current_loc = thegn_core::remote::GitLoc::for_worktree(current_temp.path());
        let mut current_budget = CallBudget {
            remaining: MAX_LOG_INGEST_CALLS,
            bytes_remaining: MAX_LOG_INGEST_BYTES,
            deadline: None,
        };
        ingest_failed_logs_with(IngestArgs {
            host_path: current_temp.path(),
            loc: &current_loc,
            client: &current_provider,
            context: Some("github:github.com/o/new".into()),
            cfg: &cfg,
            full: &full,
            db: &current_db,
            runs: &runs,
            budget: &mut current_budget,
            waker: None,
            generation: None,
            now: 80_001,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        assert!(current_provider.log_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn provider_context_switch_reopens_completed_run_ingestion() {
        use thegn_core::store::CacheStore;

        let temp = private_tempdir();
        let key = thegn_core::remote::GitLoc::worktree_cache_key(temp.path());
        let db = thegn_core::db::Db::open_at(&temp.path().join("ci.db")).expect("temp DB");
        let context_a = "github:github.com/o/r#account:a";
        let context_b = "github:github.com/o/r#account:b";
        let runs = [ci_run("run", "sha")];

        let seed_run_cache = |context: &str| {
            let json = serde_json::to_string(&thegn_core::ci::CiRunCache {
                context: context.to_string(),
                ..Default::default()
            })
            .expect("encode cache row");
            put_ci_cache_with_context(&db, &key, "main", &json, Some(context))
                .expect("write run cache row");
        };

        seed_run_cache(context_a);
        let provider_a = FakeCi::new(&[])
            .with_detail("run", "sha")
            .with_log_text("account a log\n".into());
        ingest_in_context(&temp, &db, &provider_a, &runs, Some(context_a), 90_000);
        assert_eq!(provider_a.log_calls.lock().expect("calls").len(), 1);
        let stored_a = db
            .get_ci_log(&key, "run", "job-run")
            .expect("read log")
            .expect("cached A log");
        assert_eq!(stored_a.context, context_a);

        // A provider-context switch purges cached logs through the real run-cache
        // write path; completed ingestion state must not suppress the new account.
        seed_run_cache(context_b);
        assert!(db.list_ci_logs(&key).expect("logs").is_empty());
        let provider_b = FakeCi::new(&[])
            .with_detail("run", "sha")
            .with_log_text("account b log\n".into());
        ingest_in_context(&temp, &db, &provider_b, &runs, Some(context_b), 90_001);
        assert_eq!(provider_b.log_calls.lock().expect("calls").len(), 1);
        let stored_b = db
            .get_ci_log(&key, "run", "job-run")
            .expect("read log")
            .expect("cached B log");
        assert_eq!(stored_b.context, context_b);
        assert!(stored_b.text.contains("account b log"));

        // Switching back must refetch too: the earlier purge deleted A's logs
        // even if A's context-keyed memo entry still existed in the process.
        seed_run_cache(context_a);
        assert!(db.list_ci_logs(&key).expect("logs").is_empty());
        let provider_a_again = FakeCi::new(&[])
            .with_detail("run", "sha")
            .with_log_text("account a again\n".into());
        ingest_in_context(
            &temp,
            &db,
            &provider_a_again,
            &runs,
            Some(context_a),
            90_002,
        );
        assert_eq!(provider_a_again.log_calls.lock().expect("calls").len(), 1);
        let stored_a_again = db
            .get_ci_log(&key, "run", "job-run")
            .expect("read log")
            .expect("cached A log again");
        assert_eq!(stored_a_again.context, context_a);
        assert!(stored_a_again.text.contains("account a again"));
    }

    #[test]
    fn completed_run_does_not_suppress_ingestion_for_unknown_context() {
        use thegn_core::store::CacheStore;

        let temp = private_tempdir();
        let key = thegn_core::remote::GitLoc::worktree_cache_key(temp.path());
        let db = thegn_core::db::Db::open_at(&temp.path().join("ci.db")).expect("temp DB");
        let runs = [ci_run("run", "sha")];

        let known = FakeCi::new(&[])
            .with_detail("run", "sha")
            .with_log_text("known context log\n".into());
        ingest_in_context(
            &temp,
            &db,
            &known,
            &runs,
            Some("github:github.com/o/r#account:a"),
            91_000,
        );
        assert_eq!(known.log_calls.lock().expect("calls").len(), 1);

        let unknown = FakeCi::new(&[])
            .with_detail("run", "sha")
            .with_log_text("unknown context log\n".into());
        ingest_in_context(&temp, &db, &unknown, &runs, None, 91_001);
        assert_eq!(unknown.log_calls.lock().expect("calls").len(), 1);
        let stored = db
            .get_ci_log(&key, "run", "job-run")
            .expect("read log")
            .expect("cached log");
        assert_eq!(stored.context, "");
        assert!(stored.text.contains("unknown context log"));
    }

    #[test]
    fn provider_context_switch_makes_a_fresh_row_stale() {
        assert!(!context_row_current(
            "github:github.com/o/a",
            Some("github:github.com/o/b")
        ));
        assert!(context_row_current(
            "github:github.com/o/a",
            Some("github:github.com/o/a")
        ));
        assert!(!context_row_current("", Some("github:github.com/o/a")));
    }

    #[test]
    fn unknown_current_context_cannot_make_a_cache_row_current() {
        assert!(!context_row_current("github:github.com/o/a", None));
        assert!(!context_row_current("", None));
    }

    fn served_log(context: &str) -> thegn_core::ci_log::CiLogEntry {
        thegn_core::ci_log::CiLogEntry {
            worktree: "/wt/a".into(),
            run_id: "11".into(),
            job_id: "22".into(),
            head_sha: "abc".into(),
            text: "log".into(),
            context: context.into(),
            ..Default::default()
        }
    }

    #[test]
    fn served_log_cache_hit_withholds_another_known_context() {
        let entry = served_log("github:github.com/o/a");
        assert!(!served_log_cache_hit(
            &entry,
            "11",
            "22",
            Some("github:github.com/o/b")
        ));
        assert!(served_log_cache_hit(
            &entry,
            "11",
            "22",
            Some("github:github.com/o/a")
        ));
    }

    #[test]
    fn served_log_cache_hit_rejects_unknown_contexts() {
        assert!(!served_log_cache_hit(&served_log(""), "11", "22", None));
        assert!(!served_log_cache_hit(
            &served_log("github:github.com/o/a"),
            "11",
            "22",
            None
        ));
        assert!(!served_log_cache_hit(
            &served_log(""),
            "11",
            "22",
            Some("github:github.com/o/a")
        ));
    }

    #[test]
    fn served_log_cache_hit_still_requires_the_requested_ids_and_a_head() {
        let entry = served_log("");
        assert!(!served_log_cache_hit(&entry, "wrong", "22", None));
        let no_head = thegn_core::ci_log::CiLogEntry {
            head_sha: String::new(),
            ..entry
        };
        assert!(!served_log_cache_hit(&no_head, "11", "22", None));
    }

    #[test]
    fn context_change_purges_cached_logs() {
        for (old, new, expected) in [
            (Some("a"), Some("b"), true),
            (Some(""), Some("b"), true),
            (Some("a"), Some("a"), false),
            (None, Some("b"), false),
            (Some("a"), None, false),
        ] {
            assert_eq!(logs_need_purge(old, new), expected);
        }
    }

    #[test]
    fn daemon_ci_runs_limit_refuses_over_the_cli_cap() {
        assert_eq!(daemon_ci_runs_limit(0, 250), Ok(200));
        assert_eq!(daemon_ci_runs_limit(0, 0), Ok(1));
        assert_eq!(daemon_ci_runs_limit(1, 200), Ok(1));
        assert_eq!(daemon_ci_runs_limit(200, 200), Ok(200));
        assert_eq!(
            daemon_ci_runs_limit(201, 200),
            Err("limit must be between 1 and 200".into())
        );
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: create an isolated unborn Git worktree"
    )]
    #[test]
    fn unborn_head_fresh_cached_row_is_not_refetched() {
        use thegn_core::store::CacheStore;

        let temp = private_tempdir();
        let worktree = temp.path().join("unborn");
        std::fs::create_dir(&worktree).expect("create unborn worktree");
        let status = thegn_core::util::git_cmd(&worktree)
            .args(["init", "-q", "-b", "topic"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("initialize unborn worktree");
        assert!(status.success(), "git init failed for unborn worktree");
        // A known provider context is required for a cached row to be current.
        let status = thegn_core::util::git_cmd(&worktree)
            .args(["remote", "add", "origin", "https://github.com/o/b.git"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("add origin");
        assert!(
            status.success(),
            "git remote add failed for unborn worktree"
        );

        // The provider context carries the authenticated account, so a fake
        // `gh` answers the account probe the reader makes.
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).expect("create fake provider bin");
        let gh = bin.join("gh");
        std::fs::write(&gh, "#!/bin/sh\nprintf '41\\n'\n").expect("write fake gh");
        if thegn_core::fsperm::make_executable_for_test(&gh).is_err() {
            return;
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);

        let loc = thegn_core::remote::GitLoc::for_worktree(&worktree);
        let branch = local_ci_cache_branch(&loc).expect("gix resolves unborn branch name");
        assert_eq!(branch, "topic");

        let db = thegn_core::db::Db::open_at(&temp.path().join("ci.db")).expect("temp DB");
        let key = thegn_core::remote::GitLoc::worktree_cache_key(&worktree);
        db.put_ci_cache(
            &key,
            &branch,
            r#"{"runs":[],"discarded_rows":0,"context":"github:github.com/o/b#account:41"}"#,
        )
        .expect("seed fresh CI cache row");
        let cached = db.get_ci_cache_entry(&key).expect("read cache row");
        assert!(cached_ci_row_is_current(
            &loc,
            &thegn_core::config::CiConfig {
                ttl_secs: 30,
                ..Default::default()
            },
            cached.as_ref(),
            thegn_core::util::now()
        ));
    }

    #[test]
    fn failure_backoff_doubles_and_caps() {
        assert_eq!(backoff_secs(0, 30), 0);
        assert_eq!(backoff_secs(1, 30), 30);
        assert_eq!(backoff_secs(2, 30), 60);
        assert_eq!(backoff_secs(3, 30), 120);
        assert_eq!(backoff_secs(4, 30), 240);
        // Capped at 5 minutes, however long the streak…
        assert_eq!(backoff_secs(5, 30), 300);
        assert_eq!(backoff_secs(100, 30), 300);
        // …and a degenerate poll interval is clamped into the sane band.
        assert_eq!(backoff_secs(1, 0), 5);
        assert_eq!(backoff_secs(1, 100_000), 300);
    }

    #[test]
    fn health_notes_lifecycle() {
        let wt = format!("/tmp/ci-health-test-{}", std::process::id());
        // Real-clock base: a concurrent real-time failure elsewhere in the
        // process prunes entries idle for hours, which a tiny epoch would be.
        let base = thegn_core::util::now();
        assert_eq!(note_for(&wt), None);
        record_failure(&wt, "CI provider API rate limited", base, 30);
        assert_eq!(
            note_for(&wt).as_deref(),
            Some("CI provider API rate limited")
        );
        assert!(backoff_active(&wt, base + 10));
        assert!(!backoff_active(&wt, base + 1000));
        // A second consecutive failure notes the retry horizon.
        record_failure(&wt, "CI provider API rate limited", base + 1000, 30);
        assert_eq!(
            note_for(&wt).as_deref(),
            Some("CI provider API rate limited — retrying in 60s")
        );
        // Success clears note + backoff.
        record_success(&wt, base + 1001);
        assert_eq!(note_for(&wt), None);
        assert!(!backoff_active(&wt, base + 1001));
    }

    fn flight_token(path: &str, generation: Option<u64>, force: bool) -> FlightToken {
        FlightToken {
            key: FlightKey {
                active_path: Some(path.to_string()),
                run_id: None,
                kind: FlightKind::Refresh,
                generation,
            },
            force,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn ci_flight_coalesces_same_key_and_keeps_force_sticky() {
        let mut flight = CiFlight::default();
        assert_eq!(
            flight.submit(flight_token("/wt", Some(4), false)),
            FlightAdmission::Started
        );
        assert_eq!(
            flight.submit(flight_token("/wt", Some(4), true)),
            FlightAdmission::Queued
        );
        let queued = flight.finish().expect("coalesced queued refresh");
        assert!(queued.force);
        assert_eq!(
            queued.key,
            FlightKey {
                active_path: Some("/wt".into()),
                run_id: None,
                kind: FlightKind::Refresh,
                generation: Some(4),
            }
        );
        assert!(flight.finish().is_none());
    }

    #[test]
    fn ci_flight_cancels_running_request_when_path_or_generation_changes() {
        let mut flight = CiFlight::default();
        let first = flight_token("/wt-a", Some(4), false);
        let cancel = Arc::clone(&first.cancel);
        assert_eq!(flight.submit(first), FlightAdmission::Started);
        assert_eq!(
            flight.submit(flight_token("/wt-b", Some(4), false)),
            FlightAdmission::Queued
        );
        assert!(cancel.load(Ordering::Relaxed));
        let queued = flight.finish().expect("changed path refresh is queued");
        assert_eq!(queued.key.active_path.as_deref(), Some("/wt-b"));

        let second = flight_token("/wt-a", Some(4), false);
        let cancel = Arc::clone(&second.cancel);
        assert_eq!(flight.submit(second), FlightAdmission::Queued);
        assert_eq!(
            flight.submit(flight_token("/wt-a", Some(5), false)),
            FlightAdmission::Queued
        );
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn ci_shutdown_cancels_local_running_and_queued_flights_and_waits() {
        let lock = Arc::new(Mutex::new(CiRefreshCoordinator::default()));
        let idle = Arc::new(Condvar::new());
        let running = flight_token("/running", None, false);
        let running_cancel = Arc::clone(&running.cancel);
        let queued = flight_token("/queued", None, true);
        let queued_cancel = Arc::clone(&queued.cancel);
        {
            let mut coordinator = lock.lock().expect("local coordinator");
            assert_eq!(coordinator.flight.submit(running), FlightAdmission::Started);
            coordinator.flight.queued = Some(queued.clone());
            coordinator.queued = Some(RefreshRequest {
                full: thegn_core::config::Config::default(),
                cwd: None,
                waker: None,
                token: queued.clone(),
                generation: None,
            });
            cancel_coordinator_for_shutdown(&mut coordinator);
            assert!(coordinator.shut_down);
            assert!(coordinator.queued.is_none());
            assert!(coordinator.flight.queued.is_none());
            assert!(!coordinator.submit(RefreshRequest {
                full: thegn_core::config::Config::default(),
                cwd: None,
                waker: None,
                token: flight_token("/later", None, false),
                generation: None,
            }));
            assert!(
                coordinator
                    .flight
                    .running
                    .as_ref()
                    .is_some_and(|token| Arc::ptr_eq(&token.cancel, &running_cancel))
            );
            assert!(coordinator.queued.is_none());
            assert!(coordinator.flight.queued.is_none());
        }
        assert!(running_cancel.load(Ordering::Relaxed));
        assert!(queued_cancel.load(Ordering::Relaxed));
        assert!(!wait_coordinator_idle(&lock, &idle, Instant::now()));

        let worker_lock = Arc::clone(&lock);
        let worker_idle = Arc::clone(&idle);
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let mut coordinator = worker_lock.lock().expect("local coordinator");
            coordinator.flight.clear();
            worker_idle.notify_all();
        });
        assert!(wait_coordinator_idle(
            &lock,
            &idle,
            Instant::now() + Duration::from_secs(1),
        ));
        worker.join().expect("local flight completion");
    }

    #[test]
    fn ci_shutdown_cancels_in_flight_mutations_and_refuses_new_ones() {
        let mut coordinator = CiRefreshCoordinator::default();
        let cancel = register_mutation(&mut coordinator).expect("mutation admitted");
        assert!(!cancel.load(Ordering::Relaxed));

        cancel_coordinator_for_shutdown(&mut coordinator);

        assert!(cancel.load(Ordering::Relaxed));
        assert!(register_mutation(&mut coordinator).is_none());
    }

    #[test]
    fn ci_idle_wait_covers_in_flight_mutations() {
        let lock = Arc::new(Mutex::new(CiRefreshCoordinator::default()));
        let idle = Arc::new(Condvar::new());
        let cancel = register_mutation(&mut lock.lock().expect("local coordinator"))
            .expect("mutation admitted");
        assert!(!wait_coordinator_idle(&lock, &idle, Instant::now()));

        let worker_lock = Arc::clone(&lock);
        let worker_idle = Arc::clone(&idle);
        let worker_cancel = Arc::clone(&cancel);
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let mut coordinator = worker_lock.lock().expect("local coordinator");
            finish_mutation(&mut coordinator, &worker_cancel);
            worker_idle.notify_all();
        });
        assert!(wait_coordinator_idle(
            &lock,
            &idle,
            Instant::now() + Duration::from_secs(1),
        ));
        worker.join().expect("local mutation completion");
    }

    #[test]
    fn ci_mutation_guard_unregisters_on_drop() {
        let lock: &'static Mutex<CiRefreshCoordinator> =
            Box::leak(Box::new(Mutex::new(CiRefreshCoordinator::default())));
        let idle: &'static Condvar = Box::leak(Box::new(Condvar::new()));
        let guard = begin_ci_mutation_in(lock, idle).expect("mutation admitted");
        assert_eq!(lock.lock().expect("local coordinator").mutations.len(), 1);

        drop(guard);

        assert!(lock.lock().expect("local coordinator").mutations.is_empty());
        cancel_coordinator_for_shutdown(&mut lock.lock().expect("local coordinator"));
        assert!(begin_ci_mutation_in(lock, idle).is_none());
    }

    #[test]
    fn ci_mutation_admission_serializes_concurrent_provider_calls() {
        let lock: &'static Mutex<CiRefreshCoordinator> =
            Box::leak(Box::new(Mutex::new(CiRefreshCoordinator::default())));
        let idle: &'static Condvar = Box::leak(Box::new(Condvar::new()));
        std::thread::scope(|scope| {
            let first = scope.spawn(|| begin_ci_mutation_in(lock, idle));
            let second = scope.spawn(|| begin_ci_mutation_in(lock, idle));
            let first = first.join().expect("first mutation admission");
            let second = second.join().expect("second mutation admission");
            assert_eq!(
                [first.is_some(), second.is_some()]
                    .into_iter()
                    .filter(|admitted| *admitted)
                    .count(),
                1
            );
            drop(first);
            drop(second);
        });
    }

    #[test]
    fn ci_refresh_latch_clears_after_refused_admission() {
        let _lock = FLIGHT_TEST_LOCK.lock().expect("flight test lock");
        clear_ci_refresh_flight();
        spawn_ci_cache_refresh_with_generation(
            crate::session::Session::default(),
            thegn_core::config::Config::default(),
            None,
            false,
            None,
        );
        let coordinator = ci_refresh_coordinator().lock().expect("coordinator");
        assert!(coordinator.flight.running.is_none());
        assert!(coordinator.queued.is_none());
    }

    #[test]
    fn ci_refresh_latch_clears_when_worker_unwinds() {
        let _lock = FLIGHT_TEST_LOCK.lock().expect("flight test lock");
        clear_ci_refresh_flight();
        let token = flight_token("/panic", None, false);
        let cancel = Arc::clone(&token.cancel);
        {
            let mut coordinator = ci_refresh_coordinator().lock().expect("coordinator");
            assert_eq!(coordinator.flight.submit(token), FlightAdmission::Started);
        }
        let panic = std::panic::catch_unwind(|| {
            let _guard = FlightGuard { cancel };
            panic!("fixture worker panic");
        });
        assert!(panic.is_err());
        assert!(
            ci_refresh_coordinator()
                .lock()
                .expect("coordinator")
                .flight
                .running
                .is_none()
        );
    }

    #[test]
    fn log_fill_identity_reports_an_unavailable_detail() {
        let identity = log_fill_identity(&Err("boom".into()), "run", "job");

        assert!(!identity.resolved);
        assert!(identity.job_name.is_empty());
        assert!(identity.head_sha.is_empty());
        assert_eq!(identity.warnings.len(), 1);
        assert!(identity.warnings[0].contains("detail is unavailable"));
        assert!(identity.warnings[0].contains("boom"));
        assert!(identity.warnings[0].contains("not cached"));
    }

    #[test]
    fn log_fill_identity_reports_a_job_missing_from_a_complete_list() {
        let detail = thegn_svc::ci::CiRunDetail {
            run: thegn_core::ci::CiRun {
                jobs: vec![thegn_core::ci::CiJob {
                    id: "1".into(),
                    ..thegn_core::ci::CiJob::default()
                }],
                ..thegn_core::ci::CiRun::default()
            },
            discarded_jobs: 0,
            incomplete: None,
        };

        let identity = log_fill_identity(&Ok(detail), "run", "2");

        assert!(!identity.resolved);
        assert!(identity.job_name.is_empty());
        assert!(identity.head_sha.is_empty());
        assert_eq!(identity.warnings.len(), 1);
        assert!(identity.warnings[0].contains("is not listed in run"));
    }

    #[test]
    fn log_fill_identity_reports_a_job_beyond_an_incomplete_list() {
        let detail = thegn_svc::ci::CiRunDetail {
            run: thegn_core::ci::CiRun {
                jobs: vec![thegn_core::ci::CiJob {
                    id: "1".into(),
                    ..thegn_core::ci::CiJob::default()
                }],
                ..thegn_core::ci::CiRun::default()
            },
            discarded_jobs: 0,
            incomplete: Some(thegn_svc::ci::CiDetailIncomplete::PageBudget { pages: 5 }),
        };

        let identity = log_fill_identity(&Ok(detail), "run", "2");

        assert!(identity.job_name.is_empty());
        assert!(identity.head_sha.is_empty());
        assert_eq!(identity.warnings.len(), 2);
        assert!(identity.warnings[0].contains("incomplete"));
        assert!(identity.warnings[1].contains("is not among the 1 job(s) listed"));
    }

    #[test]
    fn log_fill_identity_names_a_listed_job() {
        let detail = thegn_svc::ci::CiRunDetail {
            run: thegn_core::ci::CiRun {
                sha: "abc".into(),
                jobs: vec![thegn_core::ci::CiJob {
                    id: "1".into(),
                    name: "build".into(),
                    ..thegn_core::ci::CiJob::default()
                }],
                ..thegn_core::ci::CiRun::default()
            },
            discarded_jobs: 0,
            incomplete: None,
        };

        let identity = log_fill_identity(&Ok(detail), "run", "1");

        assert!(identity.resolved);
        assert_eq!(identity.job_name, "build");
        assert_eq!(identity.head_sha, "abc");
        assert!(identity.warnings.is_empty());
    }

    #[test]
    fn log_fill_identity_resolves_successful_provider_without_attempt_metadata() {
        let detail = thegn_svc::ci::CiRunDetail {
            run: thegn_core::ci::CiRun {
                sha: "abc".into(),
                attempt: None,
                jobs: vec![thegn_core::ci::CiJob {
                    id: "job".into(),
                    name: "build".into(),
                    ..thegn_core::ci::CiJob::default()
                }],
                ..thegn_core::ci::CiRun::default()
            },
            discarded_jobs: 0,
            incomplete: None,
        };

        let identity = log_fill_identity(&Ok(detail), "run", "job");

        assert!(identity.resolved);
        assert_eq!(identity.attempt, None);
        assert_eq!(identity.head_sha, "abc");
    }

    fn daemon_last_good(ids: &[&str], discarded_rows: usize) -> LastGoodRuns {
        LastGoodRuns {
            cache: thegn_core::ci::CiRunCache {
                runs: ids.iter().map(|id| ci_run(id, "sha")).collect(),
                discarded_rows,
                context: "github:github.com/o/r".into(),
            },
            fetched_at: 100,
        }
    }

    #[test]
    fn daemon_runs_complete_provider_list_replaces_the_cache() {
        let reply = daemon_runs_after_provider(
            Ok(thegn_svc::ci::CiRunList {
                runs: vec![ci_run("1", "sha")],
                discarded_rows: 0,
            }),
            Some(daemon_last_good(&["old"], 0)),
            120,
            10,
        )
        .expect("complete provider list");

        assert_eq!(reply.runs, vec![ci_run("1", "sha")]);
        assert_eq!(reply.source, "provider");
        assert_eq!(reply.fetched_at, 120);
        assert_eq!(reply.stale_reason, None);
        assert!(reply.write_cache);
    }

    #[test]
    fn daemon_runs_partial_list_never_replaces_the_cache_and_serves_last_good() {
        let last_good = daemon_last_good(&["1"], 3);
        let reply = daemon_runs_after_provider(
            Ok(thegn_svc::ci::CiRunList {
                runs: vec![ci_run("2", "sha")],
                discarded_rows: 2,
            }),
            Some(last_good.clone()),
            120,
            10,
        )
        .expect("last good cache");

        assert_eq!(reply.source, "stale-cache");
        assert_eq!(reply.runs, last_good.cache.runs);
        assert_eq!(reply.fetched_at, 100);
        assert!(
            reply
                .stale_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("2 malformed row(s)"))
        );
        assert!(!reply.write_cache);
    }

    #[test]
    fn daemon_runs_partial_list_without_last_good_is_returned_marked() {
        let reply = daemon_runs_after_provider(
            Ok(thegn_svc::ci::CiRunList {
                runs: vec![ci_run("2", "sha")],
                discarded_rows: 2,
            }),
            None,
            120,
            10,
        )
        .expect("partial provider list");

        assert_eq!(reply.runs, vec![ci_run("2", "sha")]);
        assert_eq!(reply.discarded_rows, 2);
        assert_eq!(reply.source, "provider");
        assert_eq!(reply.fetched_at, 120);
        assert_eq!(reply.stale_reason, None);
        assert!(!reply.write_cache);
    }

    #[test]
    fn daemon_runs_provider_error_serves_labelled_last_good() {
        let reply = daemon_runs_after_provider(
            Err("CI provider: HTTP 502".into()),
            Some(daemon_last_good(&["1"], 0)),
            120,
            10,
        )
        .expect("last good cache");

        assert_eq!(reply.source, "stale-cache");
        assert!(
            reply
                .stale_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("CI provider: HTTP 502"))
        );
        assert_eq!(reply.fetched_at, 100);
        assert!(!reply.write_cache);
    }

    #[test]
    fn daemon_runs_provider_error_without_last_good_stays_an_error() {
        assert_eq!(
            daemon_runs_after_provider(Err("CI provider: HTTP 502".into()), None, 120, 10),
            Err("CI provider: HTTP 502".into())
        );
    }

    /// A hostile forge controls the provider CLI's stderr, which becomes the
    /// `ci.runs` stale reason or error: terminal controls never pass through.
    #[test]
    fn daemon_runs_provider_error_text_carries_no_terminal_controls() {
        let hostile = "CI provider: \u{1b}]52;c;ZXZpbA==\u{7}boom\nsecond\tline\u{202e}rtl\u{2028}sep\u{1b}[2J\r\u{8}";

        let reply = daemon_runs_after_provider(
            Err(hostile.into()),
            Some(daemon_last_good(&["1"], 0)),
            120,
            10,
        )
        .expect("last good cache");
        let reason = reply.stale_reason.expect("stale reason");
        assert!(reason.contains("CI provider"), "{reason:?}");
        assert!(reason.contains("boom"), "{reason:?}");
        assert!(reason.contains("second"), "{reason:?}");
        assert!(reason.contains("line"), "{reason:?}");
        assert!(!reason.contains("52;c"), "{reason:?}");
        assert!(
            !reason
                .chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive),
            "{reason:?}"
        );

        let error = daemon_runs_after_provider(Err(hostile.into()), None, 120, 10)
            .expect_err("no last good cache");
        assert!(error.contains("CI provider"), "{error:?}");
        assert!(error.contains("boom"), "{error:?}");
        assert!(error.contains("second"), "{error:?}");
        assert!(error.contains("line"), "{error:?}");
        assert!(!error.contains("52;c"), "{error:?}");
        assert!(
            !error
                .chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive),
            "{error:?}"
        );
    }

    #[test]
    fn daemon_runs_stale_list_drops_malformed_ids_and_truncates() {
        let reply = daemon_runs_after_provider(
            Err("provider unavailable".into()),
            Some(daemon_last_good(&["01", "1", "2", "3"], 4)),
            120,
            2,
        )
        .expect("last good cache");

        assert_eq!(
            reply
                .runs
                .iter()
                .map(|run| run.id.as_str())
                .collect::<Vec<_>>(),
            vec!["1", "2"]
        );
        assert_eq!(reply.discarded_rows, 5);
    }

    #[test]
    fn daemon_runs_no_provider_is_a_typed_precondition() {
        let error = daemon_runs_outcome(None, None, 120, 10)
            .expect_err("missing provider is a failed precondition");
        assert!(matches!(
            error,
            thegn_svc::control::ControlError::FailedPrecondition(message)
                if message.starts_with("no-provider:")
        ));
        assert_eq!(
            daemon_no_provider_error().code(),
            thegn_core::control_error::ControlErrorCode::FailedPrecondition
        );
    }

    #[test]
    fn daemon_runs_no_provider_never_serves_last_good() {
        let error = daemon_runs_outcome(None, Some(daemon_last_good(&["1"], 0)), 120, 10)
            .expect_err("missing provider must not fall back to the last-good list");
        assert!(matches!(
            error,
            thegn_svc::control::ControlError::FailedPrecondition(message)
                if message.starts_with("no-provider:")
        ));
    }

    #[test]
    fn daemon_runs_outcome_keeps_provider_paths() {
        let complete = daemon_runs_outcome(
            Some(Ok(thegn_svc::ci::CiRunList {
                runs: vec![ci_run("1", "sha")],
                discarded_rows: 0,
            })),
            None,
            120,
            10,
        )
        .expect("complete provider list");
        assert_eq!(complete.source, "provider");
        assert!(complete.write_cache);

        let provider_error =
            daemon_runs_outcome(Some(Err("CI provider: HTTP 502".into())), None, 120, 10);
        assert!(matches!(
            provider_error,
            Err(thegn_svc::control::ControlError::Internal(error))
                if error.to_string() == "CI provider: HTTP 502"
        ));

        let stale = daemon_runs_outcome(
            Some(Err("CI provider: HTTP 502".into())),
            Some(daemon_last_good(&["1"], 0)),
            120,
            10,
        )
        .expect("provider error keeps the labelled last-good path");
        assert_eq!(stale.source, "stale-cache");
    }

    #[test]
    fn daemon_runs_last_good_requires_known_branch_and_context() {
        assert!(daemon_ci_cache_last_good(
            "main",
            Some("main"),
            "github:github.com/o/r",
            Some("github:github.com/o/r")
        ));
        for (cached_branch, current_branch, cached_context, current_context) in [
            (
                "",
                Some("main"),
                "github:github.com/o/r",
                Some("github:github.com/o/r"),
            ),
            (
                "other",
                Some("main"),
                "github:github.com/o/r",
                Some("github:github.com/o/r"),
            ),
            (
                "main",
                None,
                "github:github.com/o/r",
                Some("github:github.com/o/r"),
            ),
            (
                "main",
                Some("HEAD"),
                "github:github.com/o/r",
                Some("github:github.com/o/r"),
            ),
            ("main", Some("main"), "", Some("github:github.com/o/r")),
            (
                "main",
                Some("main"),
                "github:github.com/o/r",
                Some("github:github.com/o/other"),
            ),
            ("main", Some("main"), "github:github.com/o/r", None),
            ("main", Some("main"), "github:github.com/o/r", Some("")),
        ] {
            assert!(!daemon_ci_cache_last_good(
                cached_branch,
                current_branch,
                cached_context,
                current_context
            ));
        }
    }
}
