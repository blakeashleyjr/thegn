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

/// One service's transcript-scan bookkeeping.
#[derive(Default)]
struct TokenScan {
    /// When the last scan started (finished or not).
    last_started: Option<Instant>,
    /// A scan is in flight (single flight).
    running: bool,
    /// The last finished rollup and the file count its scan left out.
    rollup: Option<(TokenRollup, usize)>,
}

/// Scan state per service (keyed by daemon id: a test process may host several).
static SCANS: LazyLock<Mutex<HashMap<String, TokenScan>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// How long until the topic should rebuild on its own: the floored poll
/// interval, or `None` while usage is off (no timer at all).
pub(crate) fn next_refresh(cfg: &UsageConfig) -> Option<Duration> {
    cfg.enabled
        .then(|| Duration::from_secs(cfg.effective_poll_secs()))
}

/// Whether a transcript scan should start now. Pure.
fn scan_due(scan: &TokenScan, now: Instant) -> bool {
    !scan.running
        && scan
            .last_started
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
    if scan_due(scan, Instant::now()) {
        scan.running = true;
        scan.last_started = Some(Instant::now());
        let svc = svc.clone();
        let cfg = cfg.clone();
        tokio::task::spawn_blocking(move || run_scan(&svc, &cfg));
    }
    scan.rollup.clone()
}

/// One transcript scan; stores the result and pokes the topic.
fn run_scan(svc: &Arc<DaemonService>, cfg: &UsageConfig) {
    let started = Instant::now();
    let result = thegn_svc::usage::token_rollup(cfg);
    {
        let mut scans = SCANS.lock().unwrap_or_else(|p| p.into_inner());
        let scan = scans.entry(svc.daemon_id.clone()).or_default();
        scan.running = false;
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
        }
    }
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
    use thegn_core::store::{UsageSample, UsageStore};
    let mut out = UsageHistory::new();
    if cfg.history_days == 0 {
        return out;
    }
    let samples: Vec<UsageSample> = accounts
        .iter()
        .filter(|a| a.state == UsageState::Ok)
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
    let db = svc.db.lock().unwrap_or_else(|p| p.into_inner());
    if let Err(error) = db.put_usage_samples(&samples) {
        tracing::debug!(target: "thegn::usage", %error, "usage history write failed");
    }
    let since = now.saturating_sub(i64::from(cfg.history_days) * 86_400);
    if let Err(error) = db.prune_usage_samples(since) {
        tracing::debug!(target: "thegn::usage", %error, "usage history prune failed");
    }
    for sample in &samples {
        let history = db
            .usage_history(&sample.account_key, &sample.window, since)
            .unwrap_or_default();
        out.insert(
            crate::detail::history_key(&sample.account_key, &sample.window),
            history
                .into_iter()
                .map(|h| (h.sampled_at, h.used_percent))
                .collect(),
        );
    }
    out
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
    use thegn_core::store::ModelProxyStore;
    let db = svc.db.lock().unwrap_or_else(|p| p.into_inner());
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
            &db,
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
    if cfg.model_proxy.enabled && cfg.model_proxy.budget.enabled {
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
