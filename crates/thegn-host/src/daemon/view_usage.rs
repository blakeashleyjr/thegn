//! The `usage` view topic's producer: one gather of every tracked AI account
//! per build, plus the model-proxy spend and the hourly transcript rollup.
//!
//! This is the service half of what used to be `actions::spawn_usage` and the
//! `UsagePoll` ticker slot in the UI process. The decisions are the old ones:
//!
//! 1. **One gather per build, on the blocking pool.** `thegn_svc::usage::gather`
//!    reads each harness's credential home and, when `[usage] allow_network`,
//!    asks the provider; it never errors (an unreadable account is an
//!    `Unavailable` row).
//! 2. **History is recorded here.** Readable accounts' windows are written as
//!    samples and the recent history for each window is read back into the body,
//!    so a client draws sparklines and forecasts without a database of its own.
//!    Unreadable accounts are not observations: recording a zero for an account
//!    that could not be reached would draw a cliff and read as a reset.
//! 3. **Proxy spend and its budget alerts ride the same cadence.** With
//!    `[model_proxy]` enabled the seven-day spend rollup is part of the body;
//!    with `[model_proxy.budget]` enabled each build also projects cap breaches
//!    into the notification inbox (`emit_once` dedupes), exactly as the old
//!    worker did. Inbox rows are the *service's* write; the toast an account
//!    alert raises is the client's (`handlers/usage_alert.rs`, fed from this
//!    topic's data).
//! 4. **The transcript rollup is slow and never in front of the windows.** It
//!    reads thousands of files, so it runs as its own single-flight background
//!    scan at most once an hour ([`scan_due`]); the body carries the last
//!    finished rollup, and the topic is poked when a scan lands.
//!
//! The refresh cadence is the topic's [`next_refresh`]: one armed deadline,
//! living only while the topic has a subscriber. A re-subscribe asks for an
//! earlier build (the `r` key and opening the overlay do), still paced by the
//! registry row.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use thegn_core::config::{BudgetConfig, Config, UsageConfig};
use thegn_core::usage::{AccountUsage, UsageState};
use thegn_core::usage_tokens::TokenRollup;
use thegn_core::usage_wire::{UsageHistory, UsageSnapshot};
use thegn_core::view::{TopicId, UsageView};

use super::service::DaemonService;
use super::views::Built;

/// Minimum gap between transcript scans. Far longer than the gather cadence:
/// the scan reads thousands of files and token totals move slowly enough that
/// an hour-old number is not misleading.
pub(crate) const ROLLUP_INTERVAL: Duration = Duration::from_secs(3600);

/// Keep transcript scans out of the launch window. Far longer than startup
/// needs, and still short enough that an opt-in token overlay gets its first
/// totals promptly after the service has settled.
pub(crate) const ROLLUP_STARTUP_DELAY: Duration = Duration::from_secs(60);

/// One service's transcript-scan bookkeeping.
#[derive(Default)]
struct TokenScan {
    /// The earliest moment a first scan may start (set when the service first
    /// asks, [`ROLLUP_STARTUP_DELAY`] later).
    not_before: Option<Instant>,
    /// When the last scan started (finished or not).
    last_started: Option<Instant>,
    /// When the last scan that returned a rollup finished. The hourly interval
    /// runs from here, so a failed scan is retried on the next build.
    last_ok: Option<Instant>,
    /// A scan is in flight (single flight).
    running: bool,
    /// The last finished rollup and the file count its scan left out.
    rollup: Option<(TokenRollup, usize)>,
}

/// Scan state per service (keyed by daemon id: a test process may host several).
static SCANS: LazyLock<Mutex<HashMap<String, TokenScan>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// How long until the topic should rebuild on its own: the floored poll
/// interval, or `None` when neither account usage nor model-proxy budget alerts
/// are on (no timer at all). Budget alerts keep the cadence with usage off.
pub(crate) fn next_refresh(cfg: &Config) -> Option<Duration> {
    (cfg.usage.enabled || budget_alerts_on(cfg))
        .then(|| Duration::from_secs(cfg.usage.effective_poll_secs()))
}

pub(crate) fn budget_alerts_on(cfg: &Config) -> bool {
    cfg.model_proxy.enabled && cfg.model_proxy.budget.enabled
}

/// Whether a transcript scan should start now. Pure.
fn scan_due(scan: &TokenScan, now: Instant) -> bool {
    !scan.running
        && scan.not_before.is_none_or(|at| now >= at)
        && scan
            .last_ok
            .is_none_or(|at| now.saturating_duration_since(at) >= ROLLUP_INTERVAL)
}

/// The rollup the body carries, starting a scan first when one is due. `None`
/// while `[usage] token_rollups` is off.
fn tokens_for(svc: &Arc<DaemonService>, cfg: &UsageConfig) -> Option<(TokenRollup, usize)> {
    if !cfg.token_rollups {
        return None;
    }
    let mut scans = SCANS.lock().unwrap_or_else(|p| p.into_inner());
    let scan = scans.entry(svc.daemon_id.clone()).or_default();
    scan.not_before
        .get_or_insert_with(|| Instant::now() + ROLLUP_STARTUP_DELAY);
    if scan_due(scan, Instant::now()) {
        scan.running = true;
        scan.last_started = Some(Instant::now());
        let svc = svc.clone();
        let cfg = cfg.clone();
        tokio::task::spawn_blocking(move || run_scan(&svc, &cfg));
    }
    scan.rollup.clone()
}

/// Clears a scan's in-flight mark however the scan ends, a panic included, so
/// an unwound scan never blocks every later one.
struct ScanReservation<'a> {
    daemon_id: &'a str,
}

impl Drop for ScanReservation<'_> {
    fn drop(&mut self) {
        let mut scans = SCANS.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(scan) = scans.get_mut(self.daemon_id) {
            scan.running = false;
        }
    }
}

/// One transcript scan; stores the result and pokes the topic.
fn run_scan(svc: &Arc<DaemonService>, cfg: &UsageConfig) {
    let reservation = ScanReservation {
        daemon_id: &svc.daemon_id,
    };
    let started = Instant::now();
    let result = thegn_svc::usage::token_rollup(cfg);
    {
        let mut scans = SCANS.lock().unwrap_or_else(|p| p.into_inner());
        let scan = scans.entry(svc.daemon_id.clone()).or_default();
        if let Some(found) = &result {
            tracing::debug!(
                target: "thegn::usage",
                records = found.rollup.records,
                skipped = found.skipped,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "usage token rollup"
            );
        }
        if let Some(found) = result {
            scan.rollup = Some((found.rollup, found.skipped));
            scan.last_ok = Some(Instant::now());
        }
    }
    drop(reservation);
    svc.views.poke(&TopicId::Usage);
}

/// Persist this gather's windows and read back the recent history for each.
///
/// Best-effort throughout: the DB is a cache here (the provider is the source
/// of truth), so a failed write costs a sparkline, never the gather.
fn record_history(
    svc: &DaemonService,
    cfg: &UsageConfig,
    accounts: &[AccountUsage],
    now: i64,
) -> UsageHistory {
    if cfg.history_days == 0 {
        return UsageHistory::new();
    }
    let db = svc.db.lock().unwrap_or_else(|p| p.into_inner());
    record_history_in_store(&*db, cfg, accounts, now)
}

/// [`record_history`] against any usage store.
fn record_history_in_store(
    db: &dyn thegn_core::store::UsageStore,
    cfg: &UsageConfig,
    accounts: &[AccountUsage],
    now: i64,
) -> UsageHistory {
    use thegn_core::store::UsageSample;
    let mut out = UsageHistory::new();
    if cfg.history_days == 0 {
        return out;
    }
    let windows = history_windows(accounts);
    let samples: Vec<UsageSample> = accounts
        .iter()
        .filter(|a| account_can_record(a))
        .flat_map(|a| {
            a.windows.iter().map(move |w| UsageSample {
                account_key: a.key.clone(),
                window: w.label.clone(),
                used_percent: w.used_percent,
                resets_at: w.resets_at,
                sampled_at: now,
            })
        })
        .collect();
    let since = now.saturating_sub(i64::from(cfg.history_days) * 86_400);
    // Prune BEFORE inserting so the put's dedupe compares against the retained
    // window: an unchanged account whose only row has aged out must get a fresh
    // row this poll, not have the put skip it and the prune then delete it.
    if let Err(error) = db.prune_usage_samples(since) {
        tracing::debug!(target: "thegn::usage", %error, "usage history prune failed");
    }
    if let Err(error) = db.put_usage_samples(&samples) {
        tracing::debug!(target: "thegn::usage", %error, "usage history write failed");
    }
    for (account_key, window) in windows {
        let history = db
            .usage_history(&account_key, &window, since)
            .unwrap_or_default();
        out.insert(
            crate::detail::history_key(&account_key, &window),
            history
                .into_iter()
                .map(|h| (h.sampled_at, h.used_percent))
                .collect(),
        );
    }
    out
}

/// Every readable account's windows: the history read back covers these even
/// when this gather recorded no new sample for one.
fn history_windows(accounts: &[AccountUsage]) -> Vec<(String, String)> {
    accounts
        .iter()
        .filter(|account| account.state == UsageState::Ok)
        .flat_map(|account| {
            account
                .windows
                .iter()
                .map(move |window| (account.key.clone(), window.label.clone()))
        })
        .collect()
}

/// Whether a readable account's windows are a fresh observation. A Codex
/// account with no observation time is a cached rollup, not a reading.
fn account_can_record(account: &AccountUsage) -> bool {
    account.state == UsageState::Ok
        && !(account.provider == "codex" && account.observed_at.is_none())
}

/// Seven days of model-proxy audit rows rolled up for the spend block. `None`
/// when there are no rows or the database cannot be read.
fn proxy_spend_rollup(svc: &DaemonService) -> Option<thegn_core::proxy::stats::Rollup> {
    use thegn_core::store::ModelProxyStore;
    let since_ms = chrono::Utc::now().timestamp_millis() - 7 * 86_400_000;
    let rows = {
        let db = svc.db.lock().unwrap_or_else(|p| p.into_inner());
        db.model_proxy_requests_since(since_ms, 50_000).ok()?
    };
    if rows.is_empty() {
        return None;
    }
    Some(thegn_core::proxy::stats::rollup(&rows))
}

/// Project configured model-proxy cap breaches into the common notification
/// route. Runs on the blocking pool, never on a client's loop.
fn notify_proxy_budget_breaches(svc: &DaemonService, budget: &BudgetConfig) {
    let db = svc.db.lock().unwrap_or_else(|p| p.into_inner());
    notify_proxy_budget_breaches_in(&db, budget);
}

/// [`notify_proxy_budget_breaches`] against an open database.
fn notify_proxy_budget_breaches_in(db: &thegn_core::db::Db, budget: &BudgetConfig) {
    use thegn_core::store::ModelProxyStore;
    let rows = match db.model_proxy_budget_states() {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(
                target: "thegn::usage",
                %error,
                "model-proxy budget alerts unavailable: state read failed"
            );
            return;
        }
    };
    let facts =
        thegn_core::budget_alert::classify_breaches(budget, &rows, thegn_core::util::now_ms());
    for fact in &facts {
        let alert = crate::usage_budget::notification(fact);
        if let Err(error) = crate::automation_events::emit_once(
            db,
            alert.kind,
            &alert.source_ref,
            &alert.message,
            &alert.worktree,
        ) {
            tracing::debug!(
                target: "thegn::usage",
                %error,
                scope = %fact.scope,
                dimension = fact.dimension.as_str(),
                "model-proxy budget notification cache write failed"
            );
        }
    }
}

/// One blocking gather: accounts, their history, proxy spend and budget alerts.
fn gather(svc: &DaemonService, cfg: &Config) -> UsageSnapshot {
    let started = Instant::now();
    let accounts = thegn_svc::usage::gather(&cfg.usage);
    // Errors surface, never swallow: `gather` degrades every failure to an
    // `Unavailable` row by contract, so without this a missing badge is a
    // mystery. `THEGN_LOG=thegn::usage=debug` explains it.
    if tracing::enabled!(target: "thegn::usage", tracing::Level::DEBUG) {
        for a in &accounts {
            tracing::debug!(
                target: "thegn::usage",
                provider = %a.provider,
                account = %a.account_label,
                state = ?a.state,
                windows = a.windows.len(),
                note = a.note.as_deref().unwrap_or(""),
                home = ?a.home,
                "usage account"
            );
        }
    }
    tracing::debug!(
        target: "thegn::usage",
        accounts = accounts.len(),
        readable = accounts.iter().filter(|a| a.state == UsageState::Ok).count(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "usage gather"
    );
    let now = thegn_core::util::now();
    let history = record_history(svc, &cfg.usage, &accounts, now);
    if budget_alerts_on(cfg) {
        notify_proxy_budget_breaches(svc, &cfg.model_proxy.budget);
    }
    let proxy_spend = cfg
        .model_proxy
        .enabled
        .then(|| proxy_spend_rollup(svc))
        .flatten();
    UsageSnapshot {
        accounts,
        history,
        tokens: None,
        proxy_spend,
        gathered_at: now,
    }
}

/// Build the `usage` topic.
pub(crate) async fn build(svc: &Arc<DaemonService>) -> Built {
    let cfg = super::view_config::current(svc);
    if !cfg.usage.enabled {
        // Budget alerts still run on the topic's cadence; the account gatherer
        // deliberately does not.
        if budget_alerts_on(&cfg) {
            let work_svc = svc.clone();
            let budget = cfg.model_proxy.budget.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                notify_proxy_budget_breaches(&work_svc, &budget);
            })
            .await
            {
                tracing::warn!(target: "thegn::usage", %error, "model-proxy budget check failed");
            }
        }
        return super::views::fitted(UsageView::default());
    }
    let work_svc = svc.clone();
    let work_cfg = cfg.clone();
    match tokio::task::spawn_blocking(move || gather(&work_svc, &work_cfg)).await {
        Ok(mut snapshot) => {
            snapshot.tokens = tokens_for(svc, &cfg.usage);
            super::views::fitted(thegn_core::usage_wire::to_view(&snapshot))
        }
        Err(error) => {
            tracing::warn!(target: "thegn::usage", %error, "usage gather failed");
            Built::Failed
        }
    }
}

#[cfg(test)]
#[path = "view_usage_tests.rs"]
mod tests;
