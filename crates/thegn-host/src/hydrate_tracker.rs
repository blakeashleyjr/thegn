//! Tracker (issue) hydration: the off-loop issue-cache refresh and the
//! panel-side cache loads. Extracted from the ratchet-pinned `hydrate.rs`
//! (mirroring the `hydrate_feed.rs` split).
//!
//! Threading contract: `spawn_issue_cache_refresh` runs its network + DB work
//! on `sched::spawn_bg` and pulses the waker once at the end;
//! `populate_tracker` runs on the hydration thread, reads the DB cache and
//! repo issue overlay, and checks the live plugin registry (no network).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use termwiz::terminal::TerminalWaker;
use thegn_core::issue::{IssueCacheEntry, IssueCachePartial};
use thegn_core::store::{CacheStore, WorktreeAuxStore};

const BUSY_RETRY_DELAY: Duration = Duration::from_secs(2);

fn partial_cache_entry(
    last_good: Option<IssueCacheEntry>,
    partial_rows: Vec<thegn_core::issue::Issue>,
    account: &str,
    reason: &str,
    now_ms: i64,
) -> IssueCacheEntry {
    let (issues, showing_last_good) = match last_good.filter(|entry| !entry.issues.is_empty()) {
        Some(entry) => {
            let showing_last_good = match entry.partial.as_ref() {
                Some(partial) => partial.showing_last_good,
                None => Some(true),
            };
            (entry.issues, showing_last_good)
        }
        None => (partial_rows, Some(false)),
    };
    IssueCacheEntry {
        issues,
        partial: Some(IssueCachePartial {
            account: account.to_owned(),
            reason: reason.to_owned(),
            checked_at_ms: now_ms,
            showing_last_good,
        }),
    }
}

struct BusyRetry {
    pending: Mutex<Option<(PathBuf, Instant)>>,
}

impl BusyRetry {
    fn new() -> Self {
        Self {
            pending: Mutex::new(None),
        }
    }

    fn record(&self, path: PathBuf, now: Instant) {
        *self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((path, now));
    }

    fn take(&self, now: Instant) -> Option<PathBuf> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.as_ref().is_some_and(|(_, recorded)| {
            now.saturating_duration_since(*recorded) >= BUSY_RETRY_DELAY
        }) {
            pending.take().map(|(path, _)| path)
        } else {
            None
        }
    }
}

fn busy_retry() -> &'static BusyRetry {
    static RETRY: OnceLock<BusyRetry> = OnceLock::new();
    RETRY.get_or_init(BusyRetry::new)
}

pub(crate) fn take_busy_retry(now: Instant) -> Option<PathBuf> {
    busy_retry().take(now)
}

fn tracker_failures() -> &'static Mutex<HashMap<String, String>> {
    static FAILURES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    FAILURES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_tracker_failure(cwd: &std::path::Path, message: &str, waker: Option<&TerminalWaker>) {
    tracker_failures()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            cwd.to_string_lossy().into_owned(),
            safe_report_text(message),
        );
    if let Some(w) = waker
        && let Err(error) = w.wake()
    {
        tracing::debug!(target: "thegn::tracker", %error, "tracker failure waker pulse failed");
    }
}

fn tracker_load(rows: Result<usize, ()>, failure: Option<&str>) -> crate::panel::gitui::DocLoad {
    use crate::panel::gitui::DocLoad;

    match rows {
        Err(()) => DocLoad::Failed("issue cache unreadable".to_string()),
        Ok(count) if count > 0 => DocLoad::Ready,
        Ok(_) => failure.map_or(DocLoad::Pending, |message| {
            DocLoad::Failed(message.to_string())
        }),
    }
}

/// A refresh request waiting behind the currently admitted pass for one repo.
struct RefreshRequest {
    seq: u64,
    cwd: std::path::PathBuf,
    app_cfg: thegn_core::config::Config,
    waker: Option<TerminalWaker>,
    report: Option<RefreshReportTarget>,
}

fn next_refresh_seq() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Keep the newest request by arrival order; preserve a user report target
/// when a newer background request replaces it.
fn merge_refresh_request(previous: RefreshRequest, latest: RefreshRequest) -> RefreshRequest {
    let (older, mut newer) = if previous.seq > latest.seq {
        (latest, previous)
    } else {
        (previous, latest)
    };
    if newer.report.is_none() {
        newer.report = older.report;
    }
    newer
}

#[derive(Clone)]
pub(crate) struct RefreshReportTarget {
    pub(crate) tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    pub(crate) waker: TerminalWaker,
}

/// One active refresh per resolved key, with only the newest overlapping
/// request kept. Provisional keys (a cwd not yet resolved to its repository)
/// alias into the active resolved slot once a worker resolves them.
struct CoalescerState<R> {
    pending: HashMap<String, Option<R>>,
    aliases: HashMap<String, String>,
}

struct RefreshCoalescer<R> {
    state: Mutex<CoalescerState<R>>,
}

enum RefreshRebind<R> {
    Active { key: String, request: R },
    Queued,
}

impl<R> RefreshCoalescer<R> {
    fn new() -> Self {
        Self {
            state: Mutex::new(CoalescerState {
                pending: HashMap::new(),
                aliases: HashMap::new(),
            }),
        }
    }

    fn canonical_key(state: &CoalescerState<R>, key: &str) -> String {
        state
            .aliases
            .get(key)
            .cloned()
            .unwrap_or_else(|| key.to_owned())
    }

    fn queue_slot(slot: &mut Option<R>, req: R, merge: impl FnOnce(R, R) -> R) {
        *slot = Some(match slot.take() {
            Some(previous) => merge(previous, req),
            None => req,
        });
    }

    #[cfg(test)]
    fn begin(&self, key: &str, req: R) -> Option<R> {
        self.begin_with(key, req, |_, new| new)
    }

    fn begin_with(&self, key: &str, req: R, merge: impl FnOnce(R, R) -> R) -> Option<R> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let canonical = Self::canonical_key(&state, key);
        if let Some(slot) = state.pending.get_mut(&canonical) {
            Self::queue_slot(slot, req, merge);
            None
        } else {
            state.aliases.remove(key);
            state.pending.insert(key.to_owned(), None);
            Some(req)
        }
    }

    /// Called by an admitted worker once it has resolved its repository root
    /// off-loop. If another pass is already active for `resolved_key`, merge
    /// this request (plus anything queued under the provisional key) into that
    /// slot's pending request and report `Queued`; otherwise re-key this
    /// worker's slot to `resolved_key` and keep the provisional key aliased to
    /// it so later triggers from the same cwd join it.
    fn rebind_or_queue(
        &self,
        provisional_key: &str,
        resolved_key: &str,
        request: R,
        mut merge: impl FnMut(R, R) -> R,
    ) -> RefreshRebind<R> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old_canonical = Self::canonical_key(&state, provisional_key);
        let resolved_canonical = Self::canonical_key(&state, resolved_key);
        if resolved_canonical != old_canonical && state.pending.contains_key(&resolved_canonical) {
            let existing_pending = state.pending.remove(&resolved_canonical).flatten();
            let old_pending = state.pending.remove(&old_canonical).flatten();
            for target in state.aliases.values_mut() {
                if *target == old_canonical {
                    *target = resolved_canonical.clone();
                }
            }
            if provisional_key != resolved_canonical {
                state
                    .aliases
                    .insert(provisional_key.to_owned(), resolved_canonical.clone());
            }
            if old_canonical != resolved_canonical && old_canonical != provisional_key {
                state
                    .aliases
                    .insert(old_canonical, resolved_canonical.clone());
            }
            let mut incoming = request;
            if let Some(queued) = old_pending {
                incoming = merge(incoming, queued);
            }
            let pending = Some(match existing_pending {
                Some(previous) => merge(previous, incoming),
                None => incoming,
            });
            state.pending.insert(resolved_canonical, pending);
            return RefreshRebind::Queued;
        }
        let old_pending = state.pending.remove(&old_canonical).flatten();
        state.aliases.remove(resolved_key);
        for target in state.aliases.values_mut() {
            if *target == old_canonical {
                *target = resolved_key.to_owned();
            }
        }
        if old_canonical != resolved_key {
            state.aliases.remove(&old_canonical);
        }
        state.pending.insert(resolved_key.to_owned(), old_pending);
        if provisional_key != resolved_key {
            state
                .aliases
                .insert(provisional_key.to_owned(), resolved_key.to_owned());
        }
        if old_canonical != resolved_key && old_canonical != provisional_key {
            state.aliases.insert(old_canonical, resolved_key.to_owned());
        }
        RefreshRebind::Active {
            key: resolved_key.to_owned(),
            request,
        }
    }

    fn next(&self, key: &str) -> Option<R> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let canonical = Self::canonical_key(&state, key);
        let request = state.pending.get_mut(&canonical)?.take();
        if request.is_none() {
            state.pending.remove(&canonical);
            state.aliases.retain(|_, target| target != &canonical);
        }
        request
    }

    fn abandon(&self, key: &str) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let canonical = Self::canonical_key(&state, key);
        state.pending.remove(&canonical);
        state.aliases.retain(|_, target| target != &canonical);
    }
}

fn refresh_coalescer() -> &'static RefreshCoalescer<RefreshRequest> {
    static COALESCER: OnceLock<RefreshCoalescer<RefreshRequest>> = OnceLock::new();
    COALESCER.get_or_init(RefreshCoalescer::new)
}

struct RefreshGuard<'a, R> {
    coalescer: &'a RefreshCoalescer<R>,
    key: String,
}

impl<R> Drop for RefreshGuard<'_, R> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.coalescer.abandon(&self.key);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RefreshStart {
    Started,
    Coalesced,
    Busy,
}

/// Refresh the per-repo issue cache off-thread: fetch every configured
/// provider, diff old vs new per `(repo_root, provider)` key for
/// status-change notifications on linked issues, and rewrite the cache. A
/// failing provider leaves its prior cache intact.
///
/// Takes the full app `Config` so the fetch honors the repo's own `[issues]`
/// overlay (`Config::repo_issues`), and scopes GitHub to the active repo via
/// `--repo owner/repo` — without that, `gh issue list` resolves against the
/// **process cwd's** repo and every workspace's Issues section shows that one
/// repo's issues.
pub(crate) fn spawn_issue_cache_refresh(
    cwd: std::path::PathBuf,
    app_cfg: thegn_core::config::Config,
    waker: Option<TerminalWaker>,
) {
    if crate::remote_mode::active() {
        return;
    }
    let retry_path = cwd.clone();
    match request_issue_refresh(cwd, app_cfg, waker, None) {
        RefreshStart::Started | RefreshStart::Coalesced => {}
        RefreshStart::Busy => {
            busy_retry().record(retry_path, Instant::now());
            tracing::debug!(target: "thegn::tracker", "issue cache refresh admission refused");
        }
    }
}

/// Request a user-visible or background refresh. Overlapping requests for the
/// same repository keep only the newest config/waker and share one admitted
/// pass once the worker resolves the repository key off-loop. If admission is
/// refused, cleanup also drops any request coalesced between `begin` and the
/// refusal; those callers already received `Coalesced` and have no separate
/// notification that their queued pass was discarded.
pub(crate) fn request_issue_refresh(
    cwd: std::path::PathBuf,
    app_cfg: thegn_core::config::Config,
    waker: Option<TerminalWaker>,
    report: Option<RefreshReportTarget>,
) -> RefreshStart {
    // Cache and coalescing scope are repository-wide: one active repo refresh
    // serves every linked worktree, while `cwd` remains the selected checkout
    // used to resolve provider context and worktree-local issue links.
    let key = issue_refresh_key(&cwd);
    let request = RefreshRequest {
        seq: next_refresh_seq(),
        cwd,
        app_cfg,
        waker,
        report,
    };
    let Some(first) = refresh_coalescer().begin_with(&key, request, merge_refresh_request) else {
        return RefreshStart::Coalesced;
    };
    let worker_key = key.clone();
    let admission = crate::sched::spawn_bg(move || {
        let mut key = worker_key;
        let mut guard = RefreshGuard {
            coalescer: refresh_coalescer(),
            key: key.clone(),
        };
        // Resolve the repository identity off-loop before provider fetch,
        // diff, or cache write, then coalesce under the resolved cache key.
        let repo_root = resolve_refresh_repo_root(&first.cwd);
        let resolved_key = repo_root.to_string_lossy().into_owned();
        let first = match refresh_coalescer().rebind_or_queue(
            &key,
            &resolved_key,
            first,
            merge_refresh_request,
        ) {
            RefreshRebind::Queued => return,
            RefreshRebind::Active {
                key: active_key,
                request,
            } => {
                key = active_key;
                guard.key = key.clone();
                request
            }
        };
        let mut current = Some(first);
        while let Some(request) = current {
            run_once(request, &repo_root);
            current = refresh_coalescer().next(&key);
        }
    });
    match admission {
        crate::sched::Admission::Admitted => RefreshStart::Started,
        crate::sched::Admission::Saturated | crate::sched::Admission::Unavailable => {
            refresh_coalescer().abandon(&key);
            RefreshStart::Busy
        }
    }
}

/// The loop-safe coalescing key for `cwd`. Computed on the caller's thread,
/// which is normally the host event loop (handlers and ticks) and sometimes an
/// already-blocking worker handler, so it must neither spawn git nor block. It
/// peeks the memo once and, on a miss, answers only from the pure `.git` file
/// reader (`repo::main_worktree_from_files`), which never runs git. A path that
/// reader cannot resolve (no `.git`, a repo subdirectory, an unresolved `.git`
/// layout) keys on itself; the worker resolves the repository root off-loop
/// and rebinds/coalesces the request under that resolved cache key before any
/// provider fetch, diff, or cache write.
fn issue_refresh_key(cwd: &std::path::Path) -> String {
    let root = match thegn_core::repo::main_worktree_memoised(cwd) {
        Some(answer) => answer,
        None => thegn_core::repo::main_worktree_from_files(cwd),
    };
    root.unwrap_or_else(|| cwd.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Resolve the repository root on the blocking worker that owns the refresh.
fn resolve_refresh_repo_root(cwd: &std::path::Path) -> std::path::PathBuf {
    thegn_core::repo::main_worktree(cwd).unwrap_or_else(|| cwd.to_path_buf())
}

fn run_once(request: RefreshRequest, repo_root: &std::path::Path) {
    let RefreshRequest {
        seq: _,
        cwd,
        app_cfg,
        waker,
        report,
    } = request;
    // The UI pass reports through `report` and the waker; the summary is
    // for the daemon tick.
    refresh_repo_inner(
        &cwd,
        &app_cfg,
        waker.as_ref(),
        RefreshSite::Ui,
        report.as_ref(),
        &ListMemo::default(),
        Some(repo_root),
    );
}

/// Who runs a tracker refresh. `Ui` is the interactive process (reports,
/// toasts, the local autopilot driver, and yielding to the daemon's lease);
/// `Daemon` is the headless producer tick (THE-2209): no reports or toasts,
/// and autopilot pickup goes through the daemon's queues producer.
#[allow(
    dead_code,
    reason = "the daemon tracker tick drives it once the b161 lane 5 owner arms it"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RefreshSite {
    Ui,
    Daemon,
}

/// What one `refresh_repo` pass did.
#[allow(
    dead_code,
    reason = "the daemon tracker tick drives it once the b161 lane 5 owner arms it"
)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct RefreshSummary {
    /// Accounts whose list call returned every row this pass asked for.
    pub(crate) accounts_ok: usize,
    /// Accounts that failed or returned a partial list.
    pub(crate) accounts_failed: usize,
    /// Notification events written by this pass (diff + overdue emits).
    pub(crate) events: usize,
    /// The UI pass yielded to the daemon's live tracker lease: no fetch ran.
    pub(crate) yielded: bool,
    /// This pass dispatched a request to a tracker.
    pub(crate) dispatched: bool,
}

impl RefreshSummary {
    /// The UI yielded to the daemon: nothing was fetched.
    pub(crate) const YIELDED: Self = Self {
        accounts_ok: 0,
        accounts_failed: 0,
        events: 0,
        yielded: true,
        dispatched: false,
    };
}

/// One account's list outcome in a cloneable form, so a tick memo can hand
/// the same answer to every repo that shares the account.
#[derive(Clone, Debug)]
pub(crate) enum ListOutcome {
    /// Every matching row, or the full `max_issues` window this pass asked for.
    Ok(Vec<thegn_core::issue::Issue>),
    /// The provider or transport stopped the listing early; never cached as
    /// complete.
    Partial {
        issues: Vec<thegn_core::issue::Issue>,
        reason: &'static str,
    },
    /// The list call failed. `transient` is a dropped link (offline evidence).
    Failed {
        message: String,
        transient: bool,
    },
}

impl ListOutcome {
    fn from_result(
        result: Result<Vec<thegn_core::issue::Issue>, thegn_svc::issue::IssueError>,
    ) -> Self {
        match result {
            Ok(issues) => Self::Ok(issues),
            // The refresh chose this limit. The diffs only walk the new rows,
            // so an id that fell outside the window raises nothing.
            Err(thegn_svc::issue::IssueError::PartialList { issues, reason })
                if reason == thegn_svc::issue::LIST_LIMIT_REASON =>
            {
                Self::Ok(issues)
            }
            Err(thegn_svc::issue::IssueError::PartialList { issues, reason }) => {
                Self::Partial { issues, reason }
            }
            Err(error) => Self::Failed {
                message: error.to_string(),
                transient: error.is_transient(),
            },
        }
    }

    fn issues(&self) -> &[thegn_core::issue::Issue] {
        match self {
            Self::Ok(issues) | Self::Partial { issues, .. } => issues,
            Self::Failed { .. } => &[],
        }
    }
}

/// One account's list result plus the provider id that produced it.
#[derive(Clone, Debug)]
pub(crate) struct ProviderListResult {
    pub(crate) provider: String,
    pub(crate) outcome: ListOutcome,
}

/// Per-tick memo of list results, keyed by account name + provider + a digest
/// of the account's config entry + the filter (see `list_memo_key`). The
/// daemon tick shares one across every repo it refreshes, so N repos sharing a
/// tracker account make one list call per tick instead of N. Errors are
/// memoized too: one failing account is not retried once per repo.
#[derive(Default)]
pub(crate) struct ListMemo(Mutex<HashMap<String, ProviderListResult>>);

impl ListMemo {
    fn get(&self, key: &str) -> Option<ProviderListResult> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    fn put(&self, key: String, value: ProviderListResult) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, value);
    }
}

/// The memo key for one account under one filter. The account's config entry
/// (token included) is folded into an in-memory digest, never written out.
/// A GitHub account with no explicit repo scope resolves against the worktree
/// (`gh` runs in `cwd`), so its key includes `cwd`.
fn list_memo_key(
    account: &thegn_core::config::IssueAccount,
    filter: &thegn_core::issue::IssueFilter,
    cwd: &std::path::Path,
) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(account)
        .unwrap_or_else(|_| format!("{account:?}"))
        .hash(&mut hasher);
    let mut keyed_filter = filter.clone();
    if account.provider != thegn_core::config::IssueProviderKind::Github {
        keyed_filter.repo = None;
    }
    let filter_json =
        serde_json::to_string(&keyed_filter).unwrap_or_else(|_| format!("{keyed_filter:?}"));
    let anchor = if account.provider == thegn_core::config::IssueProviderKind::Github
        && filter.repo.is_none()
    {
        cwd.to_string_lossy().into_owned()
    } else {
        String::new()
    };
    format!(
        "{}\u{0}{}\u{0}{:016x}\u{0}{filter_json}\u{0}{anchor}",
        account.name,
        account.provider.as_str(),
        hasher.finish()
    )
}

/// Pure memo driver: answer every account from `memo` where it can, and call
/// `fetch` once with the misses (or with none when `always_fetch`, e.g. live
/// plugin providers that are never memoized). `fetch` returns
/// `(account, result)` rows; rows for memo-miss accounts are stored. Returns
/// rows in account order, then any extra rows `fetch` produced (plugins), or
/// `None` when `fetch` could not run at all (nothing memoized then).
fn fetch_memoized(
    accounts: &[(thegn_core::config::IssueAccount, String)],
    memo: &ListMemo,
    always_fetch: bool,
    fetch: &mut dyn FnMut(
        Vec<thegn_core::config::IssueAccount>,
    ) -> Option<Vec<(String, ProviderListResult)>>,
) -> Option<Vec<(String, ProviderListResult)>> {
    let mut hits: Vec<Option<ProviderListResult>> = Vec::with_capacity(accounts.len());
    let mut misses = Vec::new();
    for (account, key) in accounts {
        let hit = memo.get(key);
        if hit.is_none() {
            misses.push(account.clone());
        }
        hits.push(hit);
    }
    let mut fetched = if misses.is_empty() && !always_fetch {
        Vec::new()
    } else {
        fetch(misses)?
    };
    let mut out = Vec::with_capacity(accounts.len() + fetched.len());
    for ((account, key), hit) in accounts.iter().zip(hits) {
        if let Some(hit) = hit {
            out.push((account.name.clone(), hit));
        } else if let Some(at) = fetched.iter().position(|(name, _)| *name == account.name) {
            let row = fetched.remove(at);
            memo.put(key.clone(), row.1.clone());
            out.push(row);
        }
    }
    out.extend(fetched);
    Some(out)
}

/// Pure: does this pass reach the network? Only a UI pass whose cache the
/// daemon is keeping warm (it holds the tracker lease AND refreshes this very
/// cache key) skips the fetch. The daemon never yields to itself.
pub(crate) fn should_fetch(site: RefreshSite, daemon_covers: bool) -> bool {
    match site {
        RefreshSite::Daemon => true,
        RefreshSite::Ui => !daemon_covers,
    }
}

/// Refresh one worktree's issue cache: fetch every enabled account of the
/// repo's tracker config (`IssuesConfig::active_accounts`), diff and emit per
/// `(cache key, provider, account)`, rewrite the cache, and submit normalized
/// issue events to the automation runtime. Blocking (network + DB); callers
/// are off-loop.
///
/// A `Ui` pass yields while the daemon holds the tracker lease and refreshes
/// this cache key (the repo's main checkout): it fetches nothing, wakes the
/// loop so the hydration pass re-reads the cache (`populate_tracker`), and
/// returns `RefreshSummary::YIELDED`.
#[allow(
    dead_code,
    reason = "the daemon tracker tick drives it once the b161 lane 5 owner arms it"
)]
pub(crate) fn refresh_repo(
    cwd: &std::path::Path,
    app_cfg: &thegn_core::config::Config,
    waker: Option<&TerminalWaker>,
    site: RefreshSite,
) -> RefreshSummary {
    refresh_repo_inner(cwd, app_cfg, waker, site, None, &ListMemo::default(), None)
}

/// `refresh_repo` sharing a caller-owned `ListMemo`: the daemon tick
/// passes one memo for every repo it refreshes, so an account shared by N
/// repos is listed once per tick. The cache diff and emit stay per repo.
pub(crate) fn refresh_repo_memo(
    cwd: &std::path::Path,
    app_cfg: &thegn_core::config::Config,
    site: RefreshSite,
    memo: &ListMemo,
) -> RefreshSummary {
    refresh_repo_inner(cwd, app_cfg, None, site, None, memo, None)
}

fn refresh_repo_inner(
    cwd: &std::path::Path,
    app_cfg: &thegn_core::config::Config,
    waker: Option<&TerminalWaker>,
    site: RefreshSite,
    report: Option<&RefreshReportTarget>,
    memo: &ListMemo,
    resolved_repo_root: Option<&std::path::Path>,
) -> RefreshSummary {
    use thegn_core::issue::IssueFilter;
    use thegn_svc::issue::IssueRouter;

    // Reports and toasts belong to the interactive process only.
    let report = match site {
        RefreshSite::Ui => report,
        RefreshSite::Daemon => None,
    };
    let mut summary = RefreshSummary::default();
    let cwd = cwd.to_path_buf();
    if !cwd.is_dir() {
        record_tracker_failure(&cwd, "worktree unavailable", waker);
        if let Some(report) = report {
            send_tracker_toast(
                &report.tx,
                &report.waker,
                "Issue refresh failed — worktree is unavailable".to_owned(),
                thegn_core::notification::Priority::Alert,
            );
        }
        return summary;
    }
    let repo_root = match resolved_repo_root {
        Some(root) => root.to_path_buf(),
        None => thegn_core::repo::main_worktree(&cwd).unwrap_or_else(|| cwd.clone()),
    };
    let cfg = app_cfg.repo_issues(Some(&repo_root));
    // Only the background producer yields; an explicit refresh (report set) runs as before.
    let yield_to_daemon = site == RefreshSite::Ui
        && report.is_none()
        && crate::producer_yield::daemon_owns(thegn_core::producer_lease::ProducerKind::Tracker);
    let plugin_accounts: std::collections::HashSet<String> =
        crate::plugin_providers::issue_backends_for_scope(&cfg)
            .into_iter()
            .map(|(account, _)| account)
            .collect();
    if site == RefreshSite::Ui {
        // The daemon refreshes each repo's main checkout, so it only keeps
        // THIS cache key warm when the UI is on that checkout; a linked
        // worktree's own key still needs the UI's pass. Plugin issue
        // providers live only in the UI process (the daemon cannot reach
        // them), so a UI with any keeps its own pass too.
        let daemon_covers = yield_to_daemon && repo_root == cwd && plugin_accounts.is_empty();
        if !should_fetch(site, daemon_covers) {
            if let Some(w) = waker {
                let _ = w.wake(); // best-effort: waker pulse: the hydration pass re-reads the daemon-written cache
            }
            return RefreshSummary::YIELDED;
        }
    }
    let accounts = cfg.active_accounts();
    if accounts.is_empty() && plugin_accounts.is_empty() {
        if let Some(report) = report {
            send_tracker_toast(
                &report.tx,
                &report.waker,
                "No issue tracker configured".to_owned(),
                thegn_core::notification::Priority::Info,
            );
        }
        return summary;
    }
    if report.is_none()
        && !accounts.is_empty()
        && plugin_accounts.is_empty()
        && issue_caches_are_fresh(&repo_root, &accounts, cfg.ttl_secs, thegn_core::util::now())
    {
        return summary;
    }
    // Repo scope for GitHub (other providers scope by team/project and
    // ignore `repo`). Mirrors `spawn_my_work_refresh`.
    let loc = thegn_core::remote::GitLoc::for_worktree(&cwd);
    let filter = IssueFilter {
        assignee_me: cfg.filter_assignee_me,
        limit: cfg.max_issues,
        repo: crate::forge_handle::get()
            .for_loc(&loc)
            .repo_ref(&loc)
            .map(|r| r.nwo()),
        ..Default::default()
    };
    // Fetch every configured account; cache and diff each under its own
    // `(repo_root, provider, account)` key so trackers (and multiple
    // accounts of one provider) aggregate without clobbering. Accounts the
    // memo already answered this tick (another repo sharing the account and
    // filter) are not listed again; live plugin providers are never memoized.
    let keyed: Vec<_> = accounts
        .into_iter()
        .map(|account| {
            let key = list_memo_key(&account, &filter, &cwd);
            (account, key)
        })
        .collect();
    // Accounts whose tracker was actually sent a request by this pass.
    let mut dispatched = std::collections::HashSet::new();
    let mut fetch_misses = |misses: Vec<thegn_core::config::IssueAccount>| {
        let mut scoped = cfg.clone();
        scoped.issue_accounts = misses;
        // An empty miss list must mean no accounts, not the legacy synthesis.
        scoped.accounts_restricted = true;
        let mut router = IssueRouter::from_config_at(&scoped, Some(&cwd));
        // Provider-as-plugin: append live plugin issue providers.
        crate::plugin_providers::extend_issue_router(&mut router, &cfg);
        if !router.is_configured() {
            return Some(Vec::new());
        }
        let rows =
            thegn_svc::issue::block_on_tracker(router.list_per_provider_observed(&filter)).ok()?;
        Some(
            rows.into_iter()
                .map(|(account, provider, result, sent)| {
                    if sent {
                        dispatched.insert(account.clone());
                    }
                    (
                        account,
                        ProviderListResult {
                            provider: provider.to_owned(),
                            outcome: ListOutcome::from_result(result),
                        },
                    )
                })
                .collect::<Vec<_>>(),
        )
    };
    let Some(per_provider) =
        fetch_memoized(&keyed, memo, !plugin_accounts.is_empty(), &mut fetch_misses)
    else {
        record_tracker_failure(&cwd, "could not start tracker runtime", waker);
        if let Some(report) = report {
            send_tracker_toast(
                &report.tx,
                &report.waker,
                "Issue refresh failed — could not start the tracker runtime".to_owned(),
                thegn_core::notification::Priority::Alert,
            );
        }
        return summary;
    };
    summary.dispatched = !dispatched.is_empty();
    // Online evidence for the app-wide holder: a tracker that was asked (or a
    // live plugin) answered. Reported before the cache opens, so a cache
    // failure cannot lose it.
    if per_provider.iter().any(|(account, row)| {
        matches!(row.outcome, ListOutcome::Ok(_))
            && (dispatched.contains(account) || plugin_accounts.contains(account))
    }) {
        thegn_core::connectivity::report_success();
    }
    let mut failures = Vec::new();
    let mut any_success = false;
    let Ok(db) = thegn_core::db::Db::open() else {
        record_tracker_failure(&cwd, "could not open issue cache", waker);
        if let Some(report) = report {
            send_refresh_report(report, &[], Some("could not open the issue cache"), false);
        }
        return summary;
    };
    let repo_key = cwd.to_string_lossy();
    let cache_key = repo_root.to_string_lossy();
    let linked: std::collections::HashSet<String> = db
        .linked_issues(&repo_key)
        .unwrap_or_default()
        .into_iter()
        .collect();
    let linked_refs = db.linked_issue_refs(&repo_key).unwrap_or_default();
    let mut changed = false;
    let shared = shared_issue_ids(&per_provider);
    for (account, ProviderListResult { provider, outcome }) in per_provider {
        let provider: &str = &provider;
        // The daemon produces non-plugin accounts while it holds the lease.
        let daemon_produces = yield_to_daemon && !plugin_accounts.contains(&account);
        if daemon_produces && repo_root == cwd {
            continue; // the daemon writes and diffs this cache row
        }
        let issues = match outcome {
            ListOutcome::Ok(issues) => {
                any_success = true;
                summary.accounts_ok += 1;
                issues
            }
            ListOutcome::Partial { issues, reason } => {
                tracing::warn!(account = %account, provider, reason, "tracker issue list was partial");
                summary.accounts_failed += 1;
                failures.push((format!("{provider}/{account}"), reason.to_owned()));
                let last_good = db
                    .get_issue_cache(&cache_key, provider, &account)
                    .ok()
                    .flatten()
                    .and_then(|(json, _)| IssueCacheEntry::parse(&json))
                    .map(|mut entry| {
                        entry.issues.retain(|issue| {
                            thegn_svc::issue::validate_issue_identity(issue).is_ok()
                        });
                        entry
                    });
                let partial_rows = issues
                    .into_iter()
                    .filter(|issue| thegn_svc::issue::validate_issue_identity(issue).is_ok())
                    .collect();
                let entry = partial_cache_entry(
                    last_good,
                    partial_rows,
                    &account,
                    reason,
                    thegn_core::util::now_ms(),
                );
                if let Ok(json) = entry.to_json()
                    && let Err(error) = db.put_issue_cache(&cache_key, provider, &account, &json)
                {
                    tracing::debug!(account = %account, provider, %error, "could not store partial issue cache entry");
                }
                changed = true;
                continue;
            }
            ListOutcome::Failed { message, transient } => {
                // The arm was silent, so a permanently-failing account (bad
                // token, 400) showed as an empty tracker forever with no
                // trace anywhere (THE-72). One warn; the ring picks it up
                // for crash reports/bundles even with no sink installed.
                tracing::warn!(account = %account, provider, error = %message, "tracker refresh failed");
                summary.accounts_failed += 1;
                failures.push((format!("{provider}/{account}"), message));
                // Only a dropped link is offline evidence (not a bad token).
                if transient {
                    thegn_core::connectivity::report_failure();
                }
                continue; // a failing account leaves its prior cache intact
            }
        };
        let Ok(json) = serde_json::to_string(&issues) else {
            continue;
        };
        // Diff old vs new for this account to emit notifications first.
        let cached = db
            .get_issue_cache(&cache_key, provider, &account)
            .ok()
            .flatten();
        let parsed = cached.and_then(|(j, _)| IssueCacheEntry::parse(&j));
        let had_cache = parsed.is_some();
        let old_issues: Vec<thegn_core::issue::Issue> = parsed
            .map(|entry| entry.issues)
            .unwrap_or_default()
            .into_iter()
            .filter(|issue| thegn_svc::issue::validate_issue_identity(issue).is_ok())
            .collect();
        for (kind, source_ref, msg) in tracker_diff_notifications(&old_issues, &issues, &linked) {
            let msg = account_qualified(msg, &source_ref, &shared, &account);
            // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
            if crate::automation_events::emit(&db, kind, &source_ref, &msg, &repo_key).is_ok() {
                summary.events += 1;
            }
        }
        crate::automation_issue::emit_matched(
            &db,
            &crate::automation_issue::IssueRefresh {
                cfg: app_cfg,
                repo_key: &repo_key,
                provider,
                account: &account,
                assignee_me: cfg.filter_assignee_me,
                had_cache,
            },
            &old_issues,
            &issues,
        );
        // Overdue is re-derived (not diffed) each refresh; the store-side
        // emit-once (`put_notification_once`) keeps it to one row per
        // (issue, due date).
        for (source_ref, msg) in overdue_notifications_now(&issues, &linked_refs) {
            let msg = account_qualified(msg, &source_ref, &shared, &account);
            // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
            if matches!(
                crate::automation_events::emit_once(&db, "overdue", &source_ref, &msg, &repo_key),
                Ok(true)
            ) {
                summary.events += 1;
            }
        }
        if let Err(error) = db.put_issue_cache(&cache_key, provider, &account, &json) {
            tracing::debug!(account = %account, provider, %error, "could not update issue cache");
        }
        changed = true;
    }
    let failure_only = !any_success && !failures.is_empty();
    if failure_only {
        if let Some((_, message)) = failures.first() {
            tracker_failures()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    cwd.to_string_lossy().into_owned(),
                    safe_report_text(message),
                );
        }
    } else if any_success {
        tracker_failures()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&cwd.to_string_lossy().into_owned());
    }
    if (changed || failure_only)
        && let Some(w) = waker
    {
        let _ = w.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    }
    if let Some(report) = report {
        send_refresh_report(report, &failures, None, any_success);
    }
    summary
}

/// Whether a daemon pass of `cwd` has a tracker account to list: a present
/// checkout with accounts whose caches are not all fresh.
pub(crate) fn daemon_refresh_due(
    cwd: &std::path::Path,
    app_cfg: &thegn_core::config::Config,
) -> bool {
    if !cwd.is_dir() {
        return false;
    }
    let repo_root = thegn_core::repo::main_worktree(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let cfg = app_cfg.repo_issues(Some(&repo_root));
    let accounts = cfg.active_accounts();
    !accounts.is_empty()
        && !issue_caches_are_fresh(&repo_root, &accounts, cfg.ttl_secs, thegn_core::util::now())
}

fn issue_caches_are_fresh(
    repo_root: &std::path::Path,
    accounts: &[thegn_core::config::IssueAccount],
    ttl_secs: u64,
    now: i64,
) -> bool {
    let Ok(db) = thegn_core::db::Db::open() else {
        return false;
    };
    let repo_key = repo_root.to_string_lossy();
    accounts.iter().all(|account| {
        db.get_issue_cache(&repo_key, account.provider.as_str(), &account.name)
            .ok()
            .flatten()
            .is_some_and(|(_, fetched_at)| {
                now.saturating_sub(fetched_at)
                    < thegn_core::time_policy::saturating_i64(u128::from(ttl_secs))
            })
    })
}

const MAX_REPORT_ENTRIES: usize = 3;
const MAX_REPORT_ENTRY_CHARS: usize = 180;
const MAX_REPORT_MESSAGE_CHARS: usize = MAX_REPORT_ENTRIES * (2 * MAX_REPORT_ENTRY_CHARS + 4) + 64;

fn safe_report_text(value: &str) -> String {
    truncate_report_text(&sanitize_and_redact(value), MAX_REPORT_ENTRY_CHARS)
}

fn sanitize_and_redact(value: &str) -> String {
    let sanitized = thegn_svc::lsp::sanitize_for_terminal(value);
    thegn_core::ci_log::redact(&sanitized)
}

fn truncate_report_text(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let short: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

fn format_refresh_report(
    failures: &[(String, String)],
    db_error: Option<&str>,
    any_success: bool,
) -> Option<(String, thegn_core::notification::Priority)> {
    let mut entries: Vec<String> = failures
        .iter()
        .take(MAX_REPORT_ENTRIES)
        .map(|(account, error)| {
            format!("{}: {}", safe_report_text(account), safe_report_text(error))
        })
        .collect();
    let omitted = failures.len().saturating_sub(MAX_REPORT_ENTRIES);
    if omitted > 0 {
        entries.push(format!("and {omitted} more"));
    }
    if let Some(error) = db_error {
        entries.clear();
        entries.push(format!("issue cache: {}", safe_report_text(error)));
    }
    if !entries.is_empty() {
        Some((
            format!("Issue refresh failed — {}", entries.join("; ")),
            thegn_core::notification::Priority::Alert,
        ))
    } else if any_success {
        Some((
            "Issues refreshed".to_owned(),
            thegn_core::notification::Priority::Info,
        ))
    } else {
        None
    }
}

fn send_refresh_report(
    report: &RefreshReportTarget,
    failures: &[(String, String)],
    db_error: Option<&str>,
    any_success: bool,
) {
    if let Some((message, priority)) = format_refresh_report(failures, db_error, any_success) {
        send_tracker_toast(&report.tx, &report.waker, message, priority);
    }
}

pub(crate) fn send_tracker_toast(
    tx: &tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: &TerminalWaker,
    message: String,
    priority: thegn_core::notification::Priority,
) {
    let message = prepare_tracker_toast_message(&message);
    if let Err(error) = tx.send(crate::hydrate::RefreshKind::Toast { message, priority }) {
        tracing::debug!(%error, "failed to send tracker toast");
    }
    if let Err(error) = waker.wake() {
        tracing::debug!(%error, "failed to wake after tracker toast");
    }
}

pub(crate) fn prepare_tracker_toast_message(message: &str) -> String {
    truncate_report_text(&sanitize_and_redact(message), MAX_REPORT_MESSAGE_CHARS)
}

/// The pure old-vs-new cache diff behind the tracker refresh's notification
/// emits: `(kind, source_ref, message)` rows for
/// - **status_changed** — a LINKED issue's status changed;
/// - **blocker_resolved** — a blocker of a LINKED issue flipped to Done this
///   refresh (the blocker itself need not be linked). Requires the blocker to
///   have been present before at a non-Done status, so a first fetch (empty
///   old cache) can never spray stale "resolved" notifications.
///
/// Pure so the emit-once semantics are unit-testable without a DB or network.
pub(crate) fn tracker_diff_notifications(
    old: &[thegn_core::issue::Issue],
    new: &[thegn_core::issue::Issue],
    linked: &std::collections::HashSet<String>,
) -> Vec<(&'static str, String, String)> {
    use thegn_core::issue::IssueStatus;
    let old_status: std::collections::HashMap<&str, IssueStatus> =
        old.iter().map(|i| (i.id.as_str(), i.status)).collect();
    let new_by_id: std::collections::HashMap<&str, &thegn_core::issue::Issue> =
        new.iter().map(|i| (i.id.as_str(), i)).collect();
    let mut out = Vec::new();
    for issue in new {
        if !linked.contains(&issue.id) {
            continue;
        }
        if let Some(&os) = old_status.get(issue.id.as_str())
            && os != issue.status
        {
            out.push((
                "status_changed",
                issue.id.clone(),
                format!(
                    "{} status changed to {}",
                    issue.number,
                    issue.status.label()
                ),
            ));
        }
        // A blocker done ⇒ this linked issue is unblocked. Attribute the
        // notification to the LINKED issue (that's whose worktree the user
        // cares about), naming the blocker in the message.
        for b_id in &issue.blocked_by {
            let Some(b_new) = new_by_id.get(b_id.as_str()) else {
                continue;
            };
            if b_new.status == IssueStatus::Done
                && old_status
                    .get(b_id.as_str())
                    .is_some_and(|&os| os != IssueStatus::Done)
            {
                out.push((
                    "blocker_resolved",
                    issue.id.clone(),
                    format!(
                        "{} unblocked — blocker {} is done",
                        issue.number, b_new.number
                    ),
                ));
            }
        }
    }
    out
}

/// Pure: `(source_ref, message)` rows for LINKED issues that are past their
/// due date and not Done/Cancelled. The message embeds the due date, so the
/// store's `(kind, ref, message)` emit-once dedupe fires once per (issue,
/// due date) — moving the date re-arms, a rerun with the same date doesn't.
pub(crate) fn overdue_notifications(
    issues: &[thegn_core::issue::Issue],
    linked: &[(String, Option<thegn_core::issue::IssueRef>)],
    now_ms: i64,
) -> Vec<(String, String)> {
    use thegn_core::issue::IssueStatus;
    issues
        .iter()
        .filter(|issue| {
            linked.iter().any(|(id, issue_ref)| {
                id == &issue.id
                    && issue_ref.as_ref().is_none_or(|issue_ref| {
                        issue.account.as_deref() == Some(issue_ref.account.as_str())
                            && issue.provider == issue_ref.provider
                    })
            })
        })
        .filter(|i| !matches!(i.status, IssueStatus::Done | IssueStatus::Cancelled))
        .filter_map(|i| {
            let due = i.due_at_ms?;
            if due >= now_ms {
                return None;
            }
            let date = chrono::DateTime::from_timestamp_millis(due)
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| due.to_string());
            Some((
                i.id.clone(),
                format!("{} overdue (was due {date})", i.number),
            ))
        })
        .collect()
}

/// `overdue_notifications` against the wall clock. `due_at_ms` is epoch
/// milliseconds, so the clock must be too: comparing it against epoch
/// *seconds* made every real due date look a thousand-fold in the future and
/// overdue notices never fired.
fn overdue_notifications_now(
    issues: &[thegn_core::issue::Issue],
    linked: &[(String, Option<thegn_core::issue::IssueRef>)],
) -> Vec<(String, String)> {
    overdue_notifications(issues, linked, thegn_core::util::now_ms())
}

pub(crate) fn shared_issue_ids(
    per_account: &[(String, ProviderListResult)],
) -> std::collections::HashSet<String> {
    let rows = per_account.iter().flat_map(|(_, result)| {
        result
            .outcome
            .issues()
            .iter()
            .map(|issue| (issue.id.as_str(), issue.account.as_deref()))
    });
    thegn_core::issue::ids_shared_across_accounts(rows)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

pub(crate) fn account_qualified(
    message: String,
    source_ref: &str,
    shared: &std::collections::HashSet<String>,
    account: &str,
) -> String {
    if shared.contains(source_ref) {
        format!("{message} ({account})")
    } else {
        message
    }
}

pub(crate) fn move_on_merge_failure_message(id: &str, error: &str) -> String {
    format!(
        "could not move {id} to Done on merge: {}",
        safe_report_text(error)
    )
}

/// Load tracker caches and configuration into the panel model on the hydration
/// thread. Cache rows come from the DB; the repo overlay and live plugin
/// registry determine whether the panel is configured. Loads every cached
/// provider for this repo and concatenates, so multiple trackers (e.g.
/// Linear + Jira) aggregate into one list.
pub(crate) fn populate_tracker(
    db: &thegn_core::db::Db,
    repo_key: &str,
    cwd: &std::path::Path,
    app_cfg: &thegn_core::config::Config,
    panel: &mut crate::panel::PanelData,
) {
    let issues_cfg = app_cfg.repo_issues(Some(std::path::Path::new(repo_key)));
    let allowed_accounts: std::collections::HashSet<String> = issues_cfg
        .active_accounts()
        .into_iter()
        .map(|account| account.name)
        .chain(issues_cfg.account_scope_names.iter().cloned())
        .collect();
    let cached = db.get_all_issue_cache_with_accounts(repo_key);
    // Failures are recorded (and cleared) under the refreshing worktree's own
    // path, not the shared repo cache key, so read them back the same way: a
    // linked worktree's failed refresh must not read as "loading…" forever.
    let load = tracker_load(
        cached.as_ref().map(|rows| rows.len()).map_err(|_| ()),
        tracker_failures()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(cwd.to_string_lossy().as_ref())
            .map(String::as_str),
    );
    panel.tracker_load = load;
    if let Ok(cached) = cached {
        for (provider, cache_account, json) in cached {
            if let Some(mut entry) = IssueCacheEntry::parse(&json) {
                entry
                    .issues
                    .retain(|issue| thegn_svc::issue::validate_issue_identity(issue).is_ok());
                if issues_cfg.accounts_restricted {
                    let provider_names = provider_scope_names(&provider);
                    let fallback_account = entry
                        .partial
                        .as_ref()
                        .map(|partial| partial.account.as_str())
                        .filter(|account| !account.is_empty())
                        .or_else(|| {
                            entry
                                .issues
                                .iter()
                                .find_map(|issue| issue.account.as_deref())
                        })
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            if cache_account.is_empty() {
                                provider_names.first().cloned().unwrap_or_default()
                            } else {
                                cache_account.clone()
                            }
                        });
                    entry.issues.retain(|issue| {
                        let account = issue.account.as_deref().unwrap_or(&fallback_account);
                        allowed_accounts.contains(account)
                            || allowed_accounts.contains(&cache_account)
                            || provider_names
                                .iter()
                                .any(|name| allowed_accounts.contains(name))
                    });
                    if entry.partial.as_ref().is_some_and(|partial| {
                        !allowed_accounts.contains(&partial.account)
                            && !allowed_accounts.contains(&cache_account)
                            && !provider_names
                                .iter()
                                .any(|name| allowed_accounts.contains(name))
                    }) {
                        entry.partial = None;
                    }
                }
                panel.tracker_issues.append(&mut entry.issues);
                if let Some(partial) = entry.partial {
                    panel.tracker_partial.push(partial);
                }
            }
        }
    }
    if let Ok(links) = db.linked_issues(&cwd.to_string_lossy()) {
        panel.tracker_links = links;
    }
    panel.tracker_link_worktree = cwd.to_string_lossy().into_owned();
    if let Ok(links) = db.issue_links_for_repo(repo_key, &cwd.to_string_lossy()) {
        panel.tracker_link_metadata = links;
    }
    // Config check (no secrets or network): honor this repo's overlay, account
    // scope and provider contributions so the panel distinguishes "off" from
    // "clear".
    panel.issues_configured = issues_configured(
        &issues_cfg,
        !crate::plugin_providers::issue_backends_for_scope(&issues_cfg).is_empty(),
    );
}

fn issues_configured(
    issues_cfg: &thegn_core::config::IssuesConfig,
    has_plugin_provider: bool,
) -> bool {
    has_plugin_provider
        || !issues_cfg.active_accounts().is_empty()
        || !issues_cfg.account_scope_names.is_empty()
}

fn provider_scope_names(provider: &str) -> Vec<String> {
    match provider.strip_prefix("plugin:") {
        Some(plugin) => vec![
            provider.to_owned(),
            plugin.to_owned(),
            format!("plugin-{plugin}"),
        ],
        None => vec![provider.to_owned()],
    }
}

#[cfg(test)]
#[path = "hydrate_tracker_tests.rs"]
mod window_tests;

#[cfg(test)]
mod tests {
    use super::{
        BusyRetry, MAX_REPORT_ENTRY_CHARS, RefreshCoalescer, RefreshGuard, RefreshRebind,
        account_qualified, format_refresh_report, issue_refresh_key, move_on_merge_failure_message,
        overdue_notifications, overdue_notifications_now, partial_cache_entry, populate_tracker,
        prepare_tracker_toast_message, record_tracker_failure, resolve_refresh_repo_root,
        safe_report_text, shared_issue_ids, tracker_failures, tracker_load,
    };
    use super::{RefreshSite, RefreshSummary, should_fetch};

    #[test]
    fn repo_overlay_restricting_all_accounts_marks_issues_unconfigured() {
        let _registry_guard = crate::plugin_providers::test_support::lock_registry();
        crate::plugin_providers::test_support::clear_registry();

        let repo = crate::repo_issues::test_support::git_repo();
        std::fs::write(repo.path().join(".thegn.toml"), "[issues]\naccounts = []\n").unwrap();
        let db = thegn_core::db::Db::open_memory().unwrap();
        let mut panel = crate::panel::PanelData::default();
        let repo_key = repo.path().to_string_lossy().into_owned();
        populate_tracker(
            &db,
            &repo_key,
            repo.path(),
            &crate::repo_issues::test_support::two_account_config(),
            &mut panel,
        );
        assert!(!panel.issues_configured);
        crate::plugin_providers::test_support::clear_registry();
    }

    #[test]
    fn plugin_only_issue_provider_marks_issues_configured() {
        let _registry_guard = crate::plugin_providers::test_support::lock_registry();
        crate::plugin_providers::test_support::clear_registry();
        crate::plugin_providers::test_support::register_provider();

        let repo = crate::repo_issues::test_support::git_repo();
        let db = thegn_core::db::Db::open_memory().unwrap();
        let mut panel = crate::panel::PanelData::default();
        let repo_key = repo.path().to_string_lossy().into_owned();
        populate_tracker(
            &db,
            &repo_key,
            repo.path(),
            &thegn_core::config::Config::default(),
            &mut panel,
        );
        assert!(panel.issues_configured);
        crate::plugin_providers::test_support::clear_registry();
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "initialize isolated git worktrees for the cache-scope test"
    )]
    fn issue_refresh_coalesces_worktrees_of_the_same_repo() {
        let repo = tempfile::tempdir().unwrap();
        let mut init = thegn_core::util::git_cmd(repo.path());
        init.args(["init", "-q", "-b", "main"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        assert!(init.status().unwrap().success());
        std::fs::write(repo.path().join("tracked"), "fixture").unwrap();
        let mut commit = thegn_core::util::git_cmd(repo.path());
        commit
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
            ])
            .args(["add", "tracked"]);
        assert!(commit.status().unwrap().success());
        let mut commit = thegn_core::util::git_cmd(repo.path());
        commit
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
            ])
            .args(["commit", "-q", "-m", "fixture"]);
        assert!(commit.status().unwrap().success());

        let worktree_root = tempfile::tempdir().unwrap();
        let worktrees =
            ["worktree-a", "worktree-b", "worktree-c"].map(|name| worktree_root.path().join(name));
        for (index, worktree) in worktrees.iter().enumerate() {
            let branch = format!("fixture-{index}");
            let mut add = thegn_core::util::git_cmd(repo.path());
            add.args(["worktree", "add", "-q"])
                .arg(worktree)
                .args(["-b", &branch]);
            assert!(add.status().unwrap().success());
        }

        let polls = RefreshCoalescer::new();
        let root_key = issue_refresh_key(repo.path());
        assert!(polls.begin(&root_key, worktrees[0].clone()).is_some());
        for worktree in &worktrees[1..] {
            assert!(
                polls
                    .begin(&issue_refresh_key(worktree), worktree.clone())
                    .is_none()
            );
        }
        assert_eq!(polls.next(&root_key), Some(worktrees[2].clone()));
        assert_eq!(issue_refresh_key(&worktrees[0]), root_key);
        assert_eq!(issue_refresh_key(&worktrees[1]), root_key);
        assert_eq!(issue_refresh_key(&worktrees[2]), root_key);
    }

    /// `issue_refresh_key` runs on the event loop for every issue refresh
    /// trigger. A directory with no `.git` (a terminal tab's process-cwd
    /// fallback) cannot be fingerprinted, so `repo::main_worktree` never
    /// memoises it and spawned `git rev-parse` on every call.
    #[test]
    fn issue_refresh_key_never_spawns_git_for_an_unfingerprintable_dir() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("not-a-repo");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(thegn_core::git_memo::fingerprint(&plain).is_none());
        let before = thegn_core::util::core_git_spawn_count();
        for _ in 0..3 {
            assert_eq!(issue_refresh_key(&plain), plain.to_string_lossy());
        }
        assert_eq!(
            thegn_core::util::core_git_spawn_count() - before,
            0,
            "the loop-side refresh key must not spawn git"
        );
    }

    /// A fingerprintable `.git` layout the pure file reader rejects (an empty
    /// `.git` directory, or a `.git` file pointing at a missing git dir) used
    /// to fall through to `repo::main_worktree`'s blocking `git rev-parse`
    /// fallback. The spawn counter is process-global, so this exact delta is
    /// meaningful under per-process nextest execution.
    #[test]
    fn issue_refresh_key_never_spawns_git_for_an_unresolved_fingerprintable_dot_git() {
        let dir = tempfile::tempdir().unwrap();
        let empty_git = dir.path().join("empty-dot-git");
        std::fs::create_dir_all(empty_git.join(".git")).unwrap();
        let dangling = dir.path().join("dangling-worktree");
        std::fs::create_dir_all(&dangling).unwrap();
        std::fs::write(dangling.join(".git"), "gitdir: missing-gitdir\n").unwrap();
        for path in [&empty_git, &dangling] {
            assert!(
                thegn_core::git_memo::fingerprint(path).is_some(),
                "fixture must be fingerprintable so the old guard took the git fallback"
            );
            let before = thegn_core::util::core_git_spawn_count();
            for _ in 0..3 {
                assert_eq!(issue_refresh_key(path), path.to_string_lossy());
            }
            assert_eq!(
                thegn_core::util::core_git_spawn_count() - before,
                0,
                "the loop-side refresh key must not spawn git for an unresolved .git layout"
            );
        }
    }

    /// A repository root and a nested cwd key differently on the loop (no
    /// blocking resolution there), but the worker resolves both to the same
    /// repository root off-loop and coalesces them into one admission slot
    /// before provider fetch/diff/write.
    #[test]
    fn nested_cwd_coalesces_into_its_repository_slot_after_resolution() {
        let repo = crate::repo_issues::test_support::git_repo();
        let nested = repo.path().join("src");
        std::fs::create_dir_all(&nested).unwrap();

        let root_key = issue_refresh_key(repo.path());
        let nested_key = issue_refresh_key(&nested);
        assert_ne!(nested_key, root_key, "the nested cwd resolves off-loop");
        let resolved = resolve_refresh_repo_root(&nested);
        assert_eq!(resolved.to_string_lossy(), root_key);

        let coalescer = RefreshCoalescer::new();
        assert!(coalescer.begin(&root_key, 'R').is_some());
        // The nested request is provisionally admitted under its cwd key, then
        // its worker resolves the repo and merges into the active repo slot.
        assert!(coalescer.begin(&nested_key, 'N').is_some());
        match coalescer.rebind_or_queue(&nested_key, &root_key, 'N', |_, latest| latest) {
            RefreshRebind::Queued => {}
            RefreshRebind::Active { .. } => {
                panic!("nested request must queue behind the active repository pass")
            }
        }
        // A later trigger from the nested cwd aliases into the same repo slot
        // and replaces the queued request instead of taking another slot.
        assert!(coalescer.begin(&nested_key, 'L').is_none());
        assert_eq!(coalescer.next(&root_key), Some('L'));
        assert_eq!(coalescer.next(&root_key), None);
        assert_eq!(coalescer.next(&nested_key), None);
    }

    #[test]
    fn rebind_merge_preserves_pending_user_report_target() {
        let coalescer = RefreshCoalescer::new();
        assert_eq!(
            coalescer.begin("repo", ("active", None)),
            Some(("active", None))
        );
        assert!(
            coalescer
                .begin_with(
                    "repo",
                    ("user", Some("report")),
                    |previous: (&str, Option<&str>), latest: (&str, Option<&str>)| {
                        (latest.0, latest.1.or(previous.1))
                    },
                )
                .is_none()
        );
        assert!(coalescer.begin("repo/src", ("nested", None)).is_some());
        match coalescer.rebind_or_queue(
            "repo/src",
            "repo",
            ("nested", None),
            |previous: (&str, Option<&str>), latest: (&str, Option<&str>)| {
                (latest.0, latest.1.or(previous.1))
            },
        ) {
            RefreshRebind::Queued => {}
            RefreshRebind::Active { .. } => panic!("nested request must queue"),
        }
        assert_eq!(coalescer.next("repo"), Some(("nested", Some("report"))));
        assert_eq!(coalescer.next("repo"), None);
        assert_eq!(coalescer.next("repo/src"), None);
    }

    #[test]
    fn shared_issue_ids_covers_ok_and_partial_accounts() {
        use super::{ListOutcome, ProviderListResult};
        use thegn_core::issue::Issue;

        let row = |account: &str, outcome| {
            (
                account.to_owned(),
                ProviderListResult {
                    provider: "linear".to_owned(),
                    outcome,
                },
            )
        };
        let per_provider = vec![
            row(
                "work",
                ListOutcome::Ok(vec![
                    Issue {
                        id: "linear:ENG-1".into(),
                        account: Some("work".into()),
                        ..Default::default()
                    },
                    Issue {
                        id: "linear:ENG-2".into(),
                        ..Default::default()
                    },
                ]),
            ),
            row(
                "home",
                ListOutcome::Partial {
                    issues: vec![Issue {
                        id: "linear:ENG-1".into(),
                        account: Some("home".into()),
                        ..Default::default()
                    }],
                    reason: "page cap",
                },
            ),
            row(
                "x",
                ListOutcome::Failed {
                    message: "not configured".into(),
                    transient: false,
                },
            ),
        ];

        assert_eq!(
            shared_issue_ids(&per_provider),
            std::collections::HashSet::from(["linear:ENG-1".to_owned()])
        );
    }

    mod list_memo {
        use super::super::{
            ListMemo, ListOutcome, ProviderListResult, fetch_memoized, list_memo_key,
        };
        use std::cell::Cell;
        use std::path::Path;
        use thegn_core::config::{IssueAccount, IssueProviderKind};
        use thegn_core::issue::{Issue, IssueFilter};

        type Rows = Vec<(String, ProviderListResult)>;

        fn account(name: &str, provider: IssueProviderKind) -> IssueAccount {
            IssueAccount {
                name: name.to_owned(),
                provider,
                token: "env:TRACKER_TOKEN".to_owned(),
                ..IssueAccount::default()
            }
        }

        #[test]
        fn repo_scope_only_splits_the_key_for_github() {
            let f = |r: &str| IssueFilter {
                repo: Some(r.into()),
                ..IssueFilter::default()
            };
            let lin = account("lin", IssueProviderKind::Linear);
            assert_eq!(
                list_memo_key(&lin, &f("o/a"), Path::new("/repo/a")),
                list_memo_key(&lin, &f("o/b"), Path::new("/repo/b"))
            );
            let gh = account("gh", IssueProviderKind::Github);
            assert_ne!(
                list_memo_key(&gh, &f("o/a"), Path::new("/repo/a")),
                list_memo_key(&gh, &f("o/b"), Path::new("/repo/b"))
            );
        }

        #[test]
        fn repo_scope_does_not_split_linear_jira_or_kaneo_keys() {
            let f = |r: &str| IssueFilter {
                repo: Some(r.into()),
                ..IssueFilter::default()
            };
            for provider in [
                IssueProviderKind::Linear,
                IssueProviderKind::Jira,
                IssueProviderKind::Kaneo,
            ] {
                let account = account(provider.as_str(), provider);
                assert_eq!(
                    list_memo_key(&account, &f("o/a"), Path::new("/repo/a")),
                    list_memo_key(&account, &f("o/b"), Path::new("/repo/b")),
                    "tracker list results are account scoped, not repo scoped"
                );
            }
        }

        fn keyed(
            accounts: &[IssueAccount],
            filter: &IssueFilter,
            cwd: &str,
        ) -> Vec<(IssueAccount, String)> {
            accounts
                .iter()
                .map(|a| (a.clone(), list_memo_key(a, filter, Path::new(cwd))))
                .collect()
        }

        /// A fake router: counts list calls (one per fetch with misses) and
        /// answers every requested account with `outcome`.
        fn fake(
            calls: &Cell<usize>,
            listed: &Cell<usize>,
            outcome: ListOutcome,
        ) -> impl FnMut(Vec<IssueAccount>) -> Option<Rows> {
            move |misses| {
                calls.set(calls.get() + 1);
                listed.set(listed.get() + misses.len());
                Some(
                    misses
                        .into_iter()
                        .map(|a| {
                            (
                                a.name.clone(),
                                ProviderListResult {
                                    provider: a.provider.as_str().to_owned(),
                                    outcome: outcome.clone(),
                                },
                            )
                        })
                        .collect(),
                )
            }
        }

        fn ok_issue() -> ListOutcome {
            ListOutcome::Ok(vec![Issue {
                id: "linear:ENG-1".into(),
                ..Default::default()
            }])
        }

        #[test]
        fn two_repos_sharing_an_account_make_one_list_call_per_tick() {
            let accounts = [account("work", IssueProviderKind::Linear)];
            let filter = IssueFilter {
                assignee_me: true,
                limit: 100,
                ..IssueFilter::default()
            };
            let memo = ListMemo::default();
            let (calls, listed) = (Cell::new(0), Cell::new(0));
            let mut fetch = fake(&calls, &listed, ok_issue());
            let a = fetch_memoized(
                &keyed(&accounts, &filter, "/repo/a"),
                &memo,
                false,
                &mut fetch,
            )
            .unwrap();
            let b = fetch_memoized(
                &keyed(&accounts, &filter, "/repo/b"),
                &memo,
                false,
                &mut fetch,
            )
            .unwrap();
            assert_eq!(calls.get(), 1, "the second repo reused the tick memo");
            assert_eq!(listed.get(), 1);
            assert_eq!(a.len(), 1);
            assert_eq!(b.len(), 1);
            assert_eq!(b[0].0, "work");
            assert_eq!(b[0].1.provider, "linear");
            assert_eq!(b[0].1.outcome.issues().len(), 1);
        }

        #[test]
        fn different_filters_make_two_list_calls() {
            let accounts = [account("work", IssueProviderKind::Linear)];
            let mine = IssueFilter {
                assignee_me: true,
                ..IssueFilter::default()
            };
            let everyone = IssueFilter {
                assignee_me: false,
                ..IssueFilter::default()
            };
            let memo = ListMemo::default();
            let (calls, listed) = (Cell::new(0), Cell::new(0));
            let mut fetch = fake(&calls, &listed, ok_issue());
            fetch_memoized(
                &keyed(&accounts, &mine, "/repo/a"),
                &memo,
                false,
                &mut fetch,
            )
            .unwrap();
            fetch_memoized(
                &keyed(&accounts, &everyone, "/repo/b"),
                &memo,
                false,
                &mut fetch,
            )
            .unwrap();
            assert_eq!(calls.get(), 2);
        }

        #[test]
        fn a_changed_account_entry_is_not_a_memo_hit() {
            let filter = IssueFilter::default();
            let team_a = IssueAccount {
                team_id: "A".into(),
                ..account("work", IssueProviderKind::Linear)
            };
            let team_b = IssueAccount {
                team_id: "B".into(),
                ..account("work", IssueProviderKind::Linear)
            };
            assert_ne!(
                list_memo_key(&team_a, &filter, Path::new("/repo/a")),
                list_memo_key(&team_b, &filter, Path::new("/repo/a")),
            );
        }

        #[test]
        fn an_unscoped_github_account_is_keyed_per_worktree() {
            let gh = account("gh", IssueProviderKind::Github);
            let unscoped = IssueFilter::default();
            assert_ne!(
                list_memo_key(&gh, &unscoped, Path::new("/repo/a")),
                list_memo_key(&gh, &unscoped, Path::new("/repo/b")),
            );
            let scoped = IssueFilter {
                repo: Some("o/r".into()),
                ..IssueFilter::default()
            };
            assert_eq!(
                list_memo_key(&gh, &scoped, Path::new("/repo/a")),
                list_memo_key(&gh, &scoped, Path::new("/repo/b")),
            );
        }

        #[test]
        fn an_error_is_memoized() {
            let accounts = [account("work", IssueProviderKind::Linear)];
            let filter = IssueFilter::default();
            let memo = ListMemo::default();
            let (calls, listed) = (Cell::new(0), Cell::new(0));
            let failed = ListOutcome::Failed {
                message: "401 bad token".into(),
                transient: false,
            };
            let mut fetch = fake(&calls, &listed, failed);
            for repo in ["/repo/a", "/repo/b", "/repo/c"] {
                let rows =
                    fetch_memoized(&keyed(&accounts, &filter, repo), &memo, false, &mut fetch)
                        .unwrap();
                assert!(matches!(
                    &rows[0].1.outcome,
                    ListOutcome::Failed { message, .. } if message == "401 bad token"
                ));
            }
            assert_eq!(calls.get(), 1, "a failing account is not retried per repo");
        }

        #[test]
        fn a_runtime_failure_memoizes_nothing() {
            let accounts = [account("work", IssueProviderKind::Linear)];
            let filter = IssueFilter::default();
            let memo = ListMemo::default();
            let calls = Cell::new(0);
            let mut down = |_: Vec<IssueAccount>| -> Option<Rows> {
                calls.set(calls.get() + 1);
                None
            };
            let rows = keyed(&accounts, &filter, "/repo/a");
            assert!(fetch_memoized(&rows, &memo, false, &mut down).is_none());
            assert!(fetch_memoized(&rows, &memo, false, &mut down).is_none());
            assert_eq!(calls.get(), 2);
        }

        #[test]
        fn plugin_rows_are_always_fetched_and_never_memoized() {
            let accounts = [account("work", IssueProviderKind::Linear)];
            let filter = IssueFilter::default();
            let memo = ListMemo::default();
            let calls = Cell::new(0);
            let mut fetch = |misses: Vec<IssueAccount>| -> Option<Rows> {
                calls.set(calls.get() + 1);
                let mut rows: Rows = misses
                    .into_iter()
                    .map(|a| {
                        (
                            a.name,
                            ProviderListResult {
                                provider: "linear".into(),
                                outcome: ok_issue(),
                            },
                        )
                    })
                    .collect();
                rows.push((
                    "plug".into(),
                    ProviderListResult {
                        provider: "plugin:demo".into(),
                        outcome: ListOutcome::Ok(Vec::new()),
                    },
                ));
                Some(rows)
            };
            let first =
                fetch_memoized(&keyed(&accounts, &filter, "/a"), &memo, true, &mut fetch).unwrap();
            let second =
                fetch_memoized(&keyed(&accounts, &filter, "/b"), &memo, true, &mut fetch).unwrap();
            assert_eq!(calls.get(), 2);
            let names = |rows: &Rows| rows.iter().map(|r| r.0.clone()).collect::<Vec<_>>();
            assert_eq!(names(&first), ["work", "plug"]);
            // The second pass took `work` from the memo; only the plugin was listed.
            assert_eq!(names(&second), ["work", "plug"]);
            assert_eq!(memo.0.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn account_qualified_tags_only_shared_ids() {
        let shared = std::collections::HashSet::from(["linear:ENG-1".to_owned()]);
        assert_eq!(
            account_qualified(
                "ENG-1 overdue (was due 2026-10-01)".into(),
                "linear:ENG-1",
                &shared,
                "work"
            ),
            "ENG-1 overdue (was due 2026-10-01) (work)"
        );
        assert_eq!(
            account_qualified(
                "ENG-2 overdue (was due 2026-10-01)".into(),
                "linear:ENG-2",
                &shared,
                "work"
            ),
            "ENG-2 overdue (was due 2026-10-01)"
        );
    }

    #[test]
    fn two_accounts_overdue_rows_stay_distinct() {
        use thegn_core::issue::Issue;

        let linked = ["work", "home"]
            .map(|account| {
                (
                    "linear:ENG-1".to_owned(),
                    Some(
                        thegn_core::issue::IssueRef::new("linear", account, "linear:ENG-1")
                            .unwrap(),
                    ),
                )
            })
            .to_vec();
        let shared = std::collections::HashSet::from(["linear:ENG-1".to_owned()]);
        let messages = ["work", "home"].map(|account| {
            let issues = [Issue {
                id: "linear:ENG-1".into(),
                number: "ENG-1".into(),
                provider: "linear".into(),
                account: Some(account.into()),
                due_at_ms: Some(0),
                ..Default::default()
            }];
            let (_, message) = overdue_notifications(&issues, &linked, 1)
                .into_iter()
                .next()
                .unwrap();
            account_qualified(message, "linear:ENG-1", &shared, account)
        });

        assert_ne!(messages[0], messages[1]);
    }

    #[test]
    fn overdue_matches_the_linked_account_and_keeps_legacy_links() {
        use thegn_core::issue::{Issue, IssueRef};

        let linked = vec![(
            "linear:ENG-9".to_owned(),
            Some(IssueRef::new("linear", "work", "linear:ENG-9").unwrap()),
        )];
        let issues = ["work", "home"].map(|account| Issue {
            id: "linear:ENG-9".into(),
            number: "ENG-9".into(),
            provider: "linear".into(),
            account: Some(account.into()),
            due_at_ms: Some(0),
            ..Default::default()
        });

        let overdue = overdue_notifications(&issues, &linked, 1);
        assert_eq!(overdue.len(), 1);
        assert_eq!(overdue[0].0, "linear:ENG-9");

        let legacy = vec![("linear:ENG-9".to_owned(), None)];
        assert_eq!(overdue_notifications(&issues, &legacy, 1).len(), 2);
    }

    #[test]
    fn move_on_merge_failure_message_names_issue_and_redacts() {
        let message = move_on_merge_failure_message("linear:ENG-1", "auth failed\u{1b}evil");

        assert!(message.contains("linear:ENG-1"));
        assert!(message.contains("Done on merge"));
        assert!(!message.contains('\u{1b}'));
    }

    #[test]
    fn partial_refresh_keeps_last_good_rows_and_marks_partial() {
        let last_good = thegn_core::issue::IssueCacheEntry {
            issues: vec![thegn_core::issue::Issue::default(); 2],
            partial: None,
        };
        let entry = partial_cache_entry(
            Some(last_good.clone()),
            vec![thegn_core::issue::Issue::default()],
            "work",
            "page cap",
            7,
        );
        assert_eq!(entry.issues, last_good.issues);
        assert_eq!(
            entry.partial,
            Some(thegn_core::issue::IssueCachePartial {
                account: "work".into(),
                reason: "page cap".into(),
                checked_at_ms: 7,
                showing_last_good: Some(true),
            })
        );
    }

    #[test]
    fn partial_refresh_without_last_good_keeps_partial_rows() {
        let partial_rows = vec![thegn_core::issue::Issue::default()];
        for last_good in [None, Some(thegn_core::issue::IssueCacheEntry::default())] {
            let entry = partial_cache_entry(last_good, partial_rows.clone(), "work", "cap", 9);
            assert_eq!(entry.issues, partial_rows);
            assert!(entry.partial.is_some());
        }
    }

    #[test]
    fn repeated_partial_refresh_keeps_the_first_partial_snapshot() {
        let first_partial = vec![thegn_core::issue::Issue {
            id: "first".into(),
            ..Default::default()
        }];
        let cached = partial_cache_entry(None, first_partial.clone(), "work", "cap", 9);
        let refreshed = partial_cache_entry(
            Some(cached),
            vec![thegn_core::issue::Issue {
                id: "newer".into(),
                ..Default::default()
            }],
            "work",
            "cap",
            10,
        );
        assert_eq!(refreshed.issues, first_partial);
        assert!(
            refreshed
                .partial
                .as_ref()
                .is_some_and(|partial| partial.showing_last_good == Some(false))
        );
    }

    #[test]
    fn partial_cache_populates_panel_partial_state() {
        use std::path::Path;
        use thegn_core::store::CacheStore;

        let db = thegn_core::db::Db::open_memory().unwrap();
        let issue = thegn_core::issue::Issue {
            id: "linear:ABC-1".into(),
            number: "ABC-1".into(),
            provider: "linear".into(),
            url: "https://linear.example/ABC-1".into(),
            ..Default::default()
        };
        let entry = thegn_core::issue::IssueCacheEntry {
            issues: vec![issue.clone()],
            partial: Some(thegn_core::issue::IssueCachePartial {
                account: "work".into(),
                reason: "page cap".into(),
                checked_at_ms: 7,
                showing_last_good: Some(false),
            }),
        };
        db.put_issue_cache("fixture-repo", "linear", "work", &entry.to_json().unwrap())
            .unwrap();
        let mut panel = crate::panel::PanelData::default();
        populate_tracker(
            &db,
            "fixture-repo",
            Path::new("/fixture-worktree"),
            &thegn_core::config::Config::default(),
            &mut panel,
        );
        assert_eq!(panel.tracker_issues, vec![issue]);
        assert_eq!(
            panel.tracker_partial,
            entry.partial.into_iter().collect::<Vec<_>>()
        );
    }

    #[test]
    fn repo_account_scope_filters_preexisting_issue_cache_rows() {
        use thegn_core::store::CacheStore;

        let repo = crate::repo_issues::test_support::git_repo();
        std::fs::write(
            repo.path().join(".thegn.toml"),
            "[issues]\naccounts = [\"plugin-demo\"]\n",
        )
        .unwrap();
        let db = thegn_core::db::Db::open_memory().unwrap();
        let entry = |provider: &str, cache_account: &str, route_account: &str, id: &str| {
            thegn_core::issue::IssueCacheEntry {
                issues: vec![thegn_core::issue::Issue {
                    id: format!("{provider}:{id}"),
                    number: id.into(),
                    provider: provider.into(),
                    url: "https://example.invalid/issue".into(),
                    account: Some(route_account.into()),
                    ..Default::default()
                }],
                partial: Some(thegn_core::issue::IssueCachePartial {
                    account: cache_account.into(),
                    reason: "page cap".into(),
                    checked_at_ms: 7,
                    showing_last_good: Some(false),
                }),
            }
        };
        for (provider, cache_account, route_account, id) in [
            ("plugin:demo", "Demo account", "plugin-demo", "DEMO-1"),
            ("plugin:other", "Other account", "plugin-other", "OTHER-1"),
        ] {
            db.put_issue_cache(
                &repo.path().to_string_lossy(),
                provider,
                cache_account,
                &entry(provider, cache_account, route_account, id)
                    .to_json()
                    .unwrap(),
            )
            .unwrap();
        }

        let app_cfg = thegn_core::config::Config::default();
        let mut panel = crate::panel::PanelData::default();
        populate_tracker(
            &db,
            &repo.path().to_string_lossy(),
            repo.path(),
            &app_cfg,
            &mut panel,
        );
        assert_eq!(panel.tracker_issues.len(), 1);
        assert_eq!(panel.tracker_issues[0].id, "plugin:demo:DEMO-1");
        assert_eq!(panel.tracker_partial.len(), 1);
        assert_eq!(panel.tracker_partial[0].account, "Demo account");

        std::fs::write(repo.path().join(".thegn.toml"), "[issues]\naccounts = []\n").unwrap();
        let mut empty_panel = crate::panel::PanelData::default();
        populate_tracker(
            &db,
            &repo.path().to_string_lossy(),
            repo.path(),
            &app_cfg,
            &mut empty_panel,
        );
        assert!(empty_panel.tracker_issues.is_empty());
        assert!(empty_panel.tracker_partial.is_empty());
    }

    #[test]
    fn shared_issue_cache_populates_every_worktree_in_the_repo() {
        use std::path::Path;
        use thegn_core::store::CacheStore;

        let db = thegn_core::db::Db::open_memory().unwrap();
        let issue = thegn_core::issue::Issue {
            id: "linear:ABC-2".into(),
            number: "ABC-2".into(),
            provider: "linear".into(),
            ..Default::default()
        };
        db.put_issue_cache(
            "/repo/root",
            "linear",
            "work",
            &serde_json::to_string(std::slice::from_ref(&issue)).unwrap(),
        )
        .unwrap();

        for worktree in ["/repo/root", "/repo/worktree-a", "/repo/worktree-b"] {
            let mut panel = crate::panel::PanelData::default();
            populate_tracker(
                &db,
                "/repo/root",
                Path::new(worktree),
                &thegn_core::config::Config::default(),
                &mut panel,
            );
            assert_eq!(panel.tracker_issues, vec![issue.clone()]);
        }
    }

    #[test]
    fn tracker_load_decides_pending_ready_failed() {
        use crate::panel::gitui::DocLoad;

        assert_eq!(tracker_load(Ok(0), None), DocLoad::Pending);
        assert_eq!(
            tracker_load(Ok(0), Some("offline")),
            DocLoad::Failed("offline".into())
        );
        assert_eq!(tracker_load(Ok(1), Some("offline")), DocLoad::Ready);
        assert_eq!(
            tracker_load(Err(()), None),
            DocLoad::Failed("issue cache unreadable".into())
        );
    }

    #[test]
    fn early_tracker_failure_is_visible_to_panel_load_state() {
        use crate::panel::gitui::DocLoad;
        use std::path::Path;

        let cwd = Path::new("/repo/early-tracker-failure-test");
        record_tracker_failure(cwd, "could not open issue cache", None);
        let message = tracker_failures()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&cwd.to_string_lossy().into_owned())
            .unwrap();

        assert_eq!(
            tracker_load(Ok(0), Some(&message)),
            DocLoad::Failed("could not open issue cache".into())
        );
    }

    #[test]
    fn linked_worktree_tracker_failure_reaches_its_panel() {
        use crate::panel::gitui::DocLoad;
        use std::path::Path;

        // The refresh records failures under the worktree it ran in, while
        // the panel reads the repo-wide cache key; a linked worktree's empty
        // cache must still surface the error, not "loading…".
        let db = thegn_core::db::Db::open_memory().unwrap();
        let worktree = Path::new("/repo-linked-failure-test/worktree-a");
        record_tracker_failure(worktree, "tracker token rejected", None);
        let mut panel = crate::panel::PanelData::default();
        populate_tracker(
            &db,
            "/repo-linked-failure-test/root",
            worktree,
            &thegn_core::config::Config::default(),
            &mut panel,
        );
        tracker_failures()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&worktree.to_string_lossy().into_owned());
        assert_eq!(
            panel.tracker_load,
            DocLoad::Failed("tracker token rejected".into())
        );
    }

    #[test]
    fn overdue_check_uses_the_millisecond_clock() {
        use thegn_core::issue::Issue;

        // Due one hour ago, in epoch milliseconds like every provider writes.
        let issues = [Issue {
            id: "linear:ENG-9".into(),
            number: "ENG-9".into(),
            due_at_ms: Some(thegn_core::util::now_ms() - 3_600_000),
            ..Default::default()
        }];
        let linked = [("linear:ENG-9".to_owned(), None)];
        let rows = overdue_notifications_now(&issues, &linked);
        assert_eq!(
            rows.len(),
            1,
            "an issue past due must be reported: {rows:?}"
        );
        assert_eq!(rows[0].0, "linear:ENG-9");
    }

    #[test]
    fn busy_refresh_is_retried_once_after_backoff() {
        use std::path::PathBuf;
        use std::time::{Duration, Instant};

        let retry = BusyRetry::new();
        let now = Instant::now();
        retry.record(PathBuf::from("/repo"), now);
        assert_eq!(retry.take(now + Duration::from_secs(1)), None);
        assert_eq!(
            retry.take(now + Duration::from_secs(2)),
            Some(PathBuf::from("/repo"))
        );
        assert_eq!(retry.take(now + Duration::from_secs(3)), None);
    }

    #[test]
    fn coalesces_to_the_latest_request_and_releases_the_key() {
        let coalescer = RefreshCoalescer::new();
        assert_eq!(coalescer.begin("repo", 'A'), Some('A'));
        assert_eq!(coalescer.begin("repo", 'B'), None);
        assert_eq!(coalescer.begin("repo", 'C'), None);
        assert_eq!(coalescer.next("repo"), Some('C'));
        assert_eq!(coalescer.next("repo"), None);
        assert_eq!(coalescer.begin("repo", 'D'), Some('D'));
    }

    #[test]
    fn coalescer_merge_preserves_user_report_target_across_background_replacement() {
        let coalescer = RefreshCoalescer::new();
        assert_eq!(
            coalescer.begin("repo", ("active", None)),
            Some(("active", None))
        );
        assert_eq!(coalescer.begin("repo", ("user", Some("report"))), None);
        assert_eq!(
            coalescer.begin_with("repo", ("background", None), |previous, latest| {
                (latest.0, latest.1.or(previous.1))
            }),
            None
        );
        assert_eq!(coalescer.next("repo"), Some(("background", Some("report"))));
    }

    #[test]
    fn refresh_report_is_redacted_sanitized_and_bounded() {
        let failures = vec![
            (
                "linear/team".into(),
                "https://user:secret-token@host/path\r\u{1b}]0;evil\u{7} failed".into(),
            ),
            ("github/acct".into(), "failed".into()),
            ("jira/site".into(), "failed".into()),
            ("linear/extra".into(), "failed".into()),
        ];
        let (message, priority) = format_refresh_report(&failures, None, false).unwrap();
        assert_eq!(priority, thegn_core::notification::Priority::Alert);
        assert!(!message.contains("secret-token"));
        assert!(!message.contains('\u{1b}'));
        assert!(!message.contains('\r'));
        assert!(message.contains("and 1 more"));
        assert!(message.contains("linear/team:"));
        assert!(message.contains("github/acct:"));
        assert!(message.contains("jira/site:"));
        assert!(!message.contains("linear/extra:"));

        let (success, priority) = format_refresh_report(&[], None, true).unwrap();
        assert_eq!(success, "Issues refreshed");
        assert_eq!(priority, thegn_core::notification::Priority::Info);
        let (db_failure, priority) =
            format_refresh_report(&[], Some("cache lock held"), false).unwrap();
        assert_eq!(priority, thegn_core::notification::Priority::Alert);
        assert!(db_failure.contains("issue cache:"));
        assert!(
            safe_report_text(&"x".repeat(MAX_REPORT_ENTRY_CHARS + 10))
                .chars()
                .count()
                <= MAX_REPORT_ENTRY_CHARS + 1
        );
    }

    #[test]
    fn sent_toast_preserves_more_suffix_for_long_multi_account_failures() {
        let failures = (0..4)
            .map(|index| (format!("provider/account-{index}"), "x".repeat(180)))
            .collect::<Vec<_>>();
        let (message, _) = format_refresh_report(&failures, None, false).unwrap();

        let prepared = prepare_tracker_toast_message(&message);

        assert!(prepared.contains("and 1 more"));
        assert!(prepared.contains("provider/account-0:"));
        assert!(prepared.contains("provider/account-2:"));
        assert!(!prepared.contains("provider/account-3:"));
    }

    #[test]
    fn distinct_keys_do_not_coalesce() {
        let coalescer = RefreshCoalescer::new();
        assert_eq!(coalescer.begin("repo-a", 1), Some(1));
        assert_eq!(coalescer.begin("repo-b", 2), Some(2));
        assert_eq!(coalescer.next("repo-a"), None);
        assert_eq!(coalescer.next("repo-b"), None);
    }

    #[test]
    fn abandon_frees_the_key() {
        let coalescer = RefreshCoalescer::new();
        assert_eq!(coalescer.begin("repo", 'A'), Some('A'));
        assert_eq!(coalescer.begin("repo", 'B'), None);
        coalescer.abandon("repo");
        assert_eq!(coalescer.begin("repo", 'C'), Some('C'));
    }

    #[test]
    fn unwinding_worker_guard_frees_the_key() {
        let coalescer = RefreshCoalescer::new();
        assert_eq!(coalescer.begin("repo", 'A'), Some('A'));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = RefreshGuard {
                coalescer: &coalescer,
                key: "repo".to_owned(),
            };
            panic!("simulated refresh panic");
        }));
        assert!(result.is_err());
        assert_eq!(coalescer.begin("repo", 'B'), Some('B'));
    }

    #[test]
    fn finished_worker_guard_does_not_remove_a_new_workers_key() {
        let coalescer = RefreshCoalescer::new();
        assert_eq!(coalescer.begin("repo", 'A'), Some('A'));
        let guard = RefreshGuard {
            coalescer: &coalescer,
            key: "repo".to_owned(),
        };

        // The active worker's final next() releases its key before the
        // closure returns and drops its guard.
        assert_eq!(coalescer.next("repo"), None);
        assert_eq!(coalescer.begin("repo", 'B'), Some('B'));
        drop(guard);

        // A normal guard drop must not release worker B's admission slot.
        assert_eq!(coalescer.begin("repo", 'C'), None);
    }

    #[test]
    fn a_yielding_ui_pass_does_not_fetch_and_the_daemon_always_does() {
        assert!(!should_fetch(RefreshSite::Ui, true));
        assert!(should_fetch(RefreshSite::Ui, false));
        assert!(should_fetch(RefreshSite::Daemon, true));
        assert!(should_fetch(RefreshSite::Daemon, false));
        let yielded = RefreshSummary::YIELDED;
        assert!(yielded.yielded);
        assert_eq!(RefreshSummary::YIELDED.accounts_ok, 0);
        assert_eq!(RefreshSummary::YIELDED.events, 0);
    }

    #[test]
    fn the_yield_decision_precedes_every_provider_call() {
        // Source-order guard: in the refresh body the yield return comes
        // before the router is built, the fetch is issued, or the DB opens.
        let src = include_str!("hydrate_tracker.rs");
        let body_start = src.find(concat!("fn refresh_repo_", "inner(")).unwrap();
        let body = &src[body_start..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let yield_at = body.find(concat!("should_", "fetch(site")).unwrap();
        let ret_at = body
            .find(concat!("return RefreshSummary::", "YIELDED"))
            .unwrap();
        for call in [
            concat!("IssueRouter::", "from_config_at("),
            concat!("block_on_", "tracker("),
            concat!("list_per_", "provider_observed("),
            concat!("Db::", "open()"),
            concat!("emit_", "matched("),
        ] {
            let at = body.find(call).unwrap_or_else(|| panic!("{call} missing"));
            assert!(yield_at < at && ret_at < at, "{call} runs before the yield");
        }
        let owns_at = body.find(concat!("daemon_", "owns(")).unwrap();
        let router_at = body
            .find(concat!("IssueRouter::", "from_config_at("))
            .unwrap();
        assert!(
            owns_at < router_at,
            "the lease check runs after the router is built"
        );
    }
}
