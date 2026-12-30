//! The usage producer: its pure decisions, the history it records, and one
//! real build through the service on an isolated state root.

use std::sync::{Arc, Mutex};

use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::usage::{AccountUsage, UsageWindow};
use thegn_core::view::UsageView;

use super::*;
use crate::daemon::in_process::InProcessSeed;
use crate::daemon::support::IsolatedState;

fn service(state: &IsolatedState, config: Config) -> Arc<DaemonService> {
    DaemonService::new_in_process(InProcessSeed {
        config: Arc::new(config),
        db: Arc::new(Mutex::new(Db::open_memory().expect("in-memory db"))),
        socket: state.root().join("ctl").join("c.sock"),
        profile_root: state.root().join("profile"),
    })
}

fn readable(key: &str) -> AccountUsage {
    let mut account = AccountUsage::ok(
        "claude",
        "work",
        None,
        vec![
            UsageWindow::new("5h", 40.0, Some(1_800_000_000)),
            UsageWindow::new("weekly", 10.0, None),
        ],
    );
    account.key = key.to_owned();
    account
}

fn enabled() -> Config {
    let mut cfg = Config::default();
    cfg.usage.enabled = true;
    cfg.usage.allow_network = false;
    cfg.usage.token_rollups = false;
    cfg
}

#[test]
fn the_refresh_timer_exists_only_while_usage_or_budget_alerts_are_on() {
    let with_usage = |usage: UsageConfig| Config {
        usage,
        ..Config::default()
    };
    let off = with_usage(UsageConfig {
        enabled: false,
        ..UsageConfig::default()
    });
    assert_eq!(next_refresh(&off), None);
    let cfg = with_usage(UsageConfig {
        enabled: true,
        poll_interval_secs: 300,
        ..UsageConfig::default()
    });
    assert_eq!(next_refresh(&cfg), Some(Duration::from_secs(300)));
    // A stray 0 is floored by the config, so the timer cannot spin on the
    // provider's endpoint.
    let spinny = with_usage(UsageConfig {
        enabled: true,
        poll_interval_secs: 0,
        ..UsageConfig::default()
    });
    assert_eq!(next_refresh(&spinny), Some(Duration::from_secs(60)));
    // Proxy budget alerts keep the cadence with account usage off.
    let mut budget = off.clone();
    budget.model_proxy.enabled = true;
    budget.model_proxy.budget.enabled = true;
    assert!(next_refresh(&budget).is_some());
}

#[test]
fn a_transcript_scan_is_single_flight_and_at_most_hourly() {
    let t0 = Instant::now();
    let mut scan = TokenScan::default();
    assert!(scan_due(&scan, t0), "never scanned");
    scan.not_before = Some(t0 + ROLLUP_STARTUP_DELAY);
    assert!(!scan_due(&scan, t0), "inside the launch window");
    assert!(
        scan_due(&scan, t0 + ROLLUP_STARTUP_DELAY),
        "after the launch window"
    );
    scan.not_before = None;
    scan.last_ok = Some(t0);
    assert!(!scan_due(&scan, t0), "just finished");
    assert!(!scan_due(
        &scan,
        t0 + ROLLUP_INTERVAL - Duration::from_secs(1)
    ));
    assert!(scan_due(&scan, t0 + ROLLUP_INTERVAL), "an hour later");
    // A scan that returned nothing records no `last_ok`, so the next build retries.
    let failed = TokenScan {
        last_started: Some(t0),
        ..TokenScan::default()
    };
    assert!(scan_due(&failed, t0 + Duration::from_secs(1)));
    scan.running = true;
    assert!(
        !scan_due(&scan, t0 + ROLLUP_INTERVAL * 3),
        "a scan in flight is never doubled"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readable_accounts_are_recorded_and_unreadable_ones_are_not() {
    let state = IsolatedState::new();
    let svc = service(&state, enabled());
    let cfg = enabled().usage;
    let mut down = AccountUsage::unavailable("codex", "gone", "no session");
    down.key = "down".into();
    let accounts = vec![readable("up"), down];

    let history = record_history(&svc, &cfg, &accounts, 1_000_000);
    assert_eq!(
        history.keys().map(String::as_str).collect::<Vec<_>>(),
        ["up#5h", "up#weekly"],
        "an account that could not be reached draws no cliff"
    );
    assert_eq!(history["up#5h"], [(1_000_000, 40.0)]);

    // A second gather extends the series, oldest first.
    let history = record_history(&svc, &cfg, &accounts, 1_000_300);
    assert_eq!(history["up#5h"], [(1_000_000, 40.0), (1_000_300, 40.0)]);

    // `history_days = 0` records and reads nothing.
    let off = UsageConfig {
        history_days: 0,
        ..cfg
    };
    assert!(record_history(&svc, &off, &accounts, 1_000_600).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_proxy_rows_means_no_spend_block() {
    let state = IsolatedState::new();
    let svc = service(&state, enabled());
    assert!(proxy_spend_rollup(&svc).is_none());
}

fn body(built: Built) -> UsageView {
    match built {
        Built::Body(body) => serde_json::from_str(&body).expect("a usage body"),
        Built::Gone => panic!("the topic ended"),
        Built::Failed => panic!("the build failed"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_off_config_builds_an_empty_body_and_touches_nothing() {
    let state = IsolatedState::new();
    let mut off = Config::default();
    off.usage.enabled = false;
    let svc = service(&state, off);
    let view = body(build(&svc).await);
    assert_eq!(view, UsageView::default());
    assert!(
        SCANS.lock().unwrap().get(&svc.daemon_id).is_none(),
        "no scan bookkeeping, no scan"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_gathers_stamps_the_time_and_scans_once_when_rollups_are_on() {
    let state = IsolatedState::new();
    let mut cfg = enabled();
    cfg.usage.token_rollups = true;
    let svc = service(&state, cfg);
    // Past the launch window, so the first build may scan.
    SCANS.lock().unwrap().insert(
        svc.daemon_id.clone(),
        TokenScan {
            not_before: Some(Instant::now()),
            ..TokenScan::default()
        },
    );

    let first = body(build(&svc).await);
    assert!(first.gathered_at > 0, "the gather is timestamped");
    let started = SCANS
        .lock()
        .unwrap()
        .get(&svc.daemon_id)
        .and_then(|scan| scan.last_started)
        .expect("the first build starts a transcript scan");

    // A second build inside the hour starts no second scan.
    let second = body(build(&svc).await);
    assert!(second.gathered_at >= first.gathered_at);
    let again = SCANS
        .lock()
        .unwrap()
        .get(&svc.daemon_id)
        .and_then(|scan| scan.last_started)
        .expect("still recorded");
    assert_eq!(started, again);
}

// Carried from main's `actions.rs` when the usage worker moved behind the
// `usage` topic: the same history, budget and rollup contracts.

#[test]
fn proxy_budget_breach_is_notified_without_usage_account_gathering() {
    use thegn_core::store::{ModelProxyStore, NotificationStore};

    let temp = tempfile::tempdir().unwrap();
    let db = thegn_core::db::Db::open_at(&temp.path().join("proxy-budget.db")).unwrap();
    let now = thegn_core::util::now_ms();
    db.add_model_proxy_spend("global", 4, 0.0, now, 60_000)
        .unwrap();
    let budget = thegn_core::config::BudgetConfig {
        enabled: true,
        window_secs: 60,
        scopes: std::collections::BTreeMap::from([(
            "global".into(),
            thegn_core::config::BudgetLimit {
                tokens: Some(5),
                cost_usd: None,
            },
        )]),
        ..Default::default()
    };
    // This worker accepts only proxy state and budget config; it has no
    // account config or gatherer to call.
    let notification_count = || {
        db.get_all_notifications(100)
            .unwrap()
            .iter()
            .filter(|notification| {
                notification
                    .source_ref
                    .starts_with("model-proxy-budget:global:")
            })
            .count()
    };

    notify_proxy_budget_breaches_in(&db, &budget);
    assert_eq!(notification_count(), 0, "below-cap poll emits no alert");

    db.add_model_proxy_spend("global", 1, 0.0, now + 1, 60_000)
        .unwrap();
    notify_proxy_budget_breaches_in(&db, &budget);
    assert_eq!(notification_count(), 1, "at-cap poll persists one alert");

    db.add_model_proxy_spend("global", 2, 0.0, now + 2, 60_000)
        .unwrap();
    notify_proxy_budget_breaches_in(&db, &budget);
    assert_eq!(
        notification_count(),
        1,
        "increased spend in the same window does not duplicate the alert"
    );
}

/// THE-3359: an account whose usage has not changed for longer than
/// `history_days` must still have a history point after the poll.
#[test]
fn steady_usage_older_than_history_window_still_has_history_after_poll() {
    use thegn_core::store::{UsageSample, UsageStore};

    let temp = tempfile::tempdir().unwrap();
    let db = thegn_core::db::Db::open_at(&temp.path().join("usage.db")).unwrap();
    let now = 1_800_000_000;
    let resets_at = Some(now + 3600);
    db.put_usage_samples(&[UsageSample {
        account_key: "claude-fixture".into(),
        window: "5h".into(),
        used_percent: 25.0,
        resets_at,
        sampled_at: now - 10 * 86_400,
    }])
    .unwrap();
    let mut account = thegn_core::usage::AccountUsage::ok(
        "claude",
        "Claude fixture",
        None,
        vec![thegn_core::usage::UsageWindow::new("5h", 25.0, resets_at)],
    );
    account.key = "claude-fixture".into();

    let history = record_history_in_store(
        &db,
        &thegn_core::config::UsageConfig {
            history_days: 7,
            ..Default::default()
        },
        &[account],
        now,
    );
    assert_eq!(history["claude-fixture#5h"], vec![(now, 25.0)]);
}

#[test]
fn usage_forecast_uses_retained_plateau_endpoint() {
    use thegn_core::store::{UsageSample, UsageStore};

    let temp = tempfile::tempdir().unwrap();
    let db = thegn_core::db::Db::open_at(&temp.path().join("usage.db")).unwrap();
    let now = 1_800_000_000;
    let reset = now + 3 * 3600;
    db.put_usage_samples(&[
        UsageSample {
            account_key: "claude-fixture".into(),
            window: "5h".into(),
            used_percent: 40.0,
            resets_at: Some(reset),
            sampled_at: now - 11 * 3600,
        },
        UsageSample {
            account_key: "claude-fixture".into(),
            window: "5h".into(),
            used_percent: 40.0,
            resets_at: Some(reset),
            sampled_at: now - 3600,
        },
        UsageSample {
            account_key: "claude-fixture".into(),
            window: "5h".into(),
            used_percent: 60.0,
            resets_at: Some(reset),
            sampled_at: now,
        },
    ])
    .unwrap();

    let stored = db
        .usage_history("claude-fixture", "5h", now - 24 * 3600)
        .unwrap();
    let points: Vec<(i64, f32)> = stored
        .iter()
        .map(|sample| (sample.sampled_at, sample.used_percent))
        .collect();
    assert_eq!(
        thegn_core::usage::forecast_exhaustion(&points, now, Some(reset)),
        Some(now + 2 * 3600)
    );
}

#[test]
fn usage_retention_prunes_before_equal_sample_deduplication() {
    use thegn_core::store::{UsageSample, UsageStore};

    let temp = tempfile::tempdir().unwrap();
    let db = thegn_core::db::Db::open_at(&temp.path().join("usage.db")).unwrap();
    let now = 1_800_000_000;
    let since = now - 7 * 86_400;
    db.put_usage_samples(&[
        UsageSample {
            account_key: "claude-fixture".into(),
            window: "5h".into(),
            used_percent: 25.0,
            resets_at: None,
            sampled_at: since - 1,
        },
        UsageSample {
            account_key: "claude-fixture".into(),
            window: "5h".into(),
            used_percent: 25.0,
            resets_at: None,
            sampled_at: since + 1,
        },
    ])
    .unwrap();
    let mut account = thegn_core::usage::AccountUsage::ok(
        "claude",
        "Claude fixture",
        None,
        vec![thegn_core::usage::UsageWindow::new("5h", 25.0, None)],
    );
    account.key = "claude-fixture".into();

    let history = record_history_in_store(
        &db,
        &thegn_core::config::UsageConfig {
            history_days: 7,
            ..Default::default()
        },
        &[account],
        now,
    );
    assert_eq!(
        history["claude-fixture#5h"],
        vec![(since + 1, 25.0), (now, 25.0)]
    );
}

#[test]
fn undated_codex_keeps_existing_history_without_recording_a_poll_sample() {
    use thegn_core::store::{UsageSample, UsageStore};

    let temp = tempfile::tempdir().unwrap();
    let db = thegn_core::db::Db::open_at(&temp.path().join("usage.db")).unwrap();
    let now = 1_800_000_000;
    db.put_usage_samples(&[UsageSample {
        account_key: "codex-fixture".into(),
        window: "session".into(),
        used_percent: 31.0,
        resets_at: None,
        sampled_at: now - 60,
    }])
    .unwrap();
    let mut codex = thegn_core::usage::AccountUsage::ok(
        "codex",
        "Codex fixture",
        None,
        vec![thegn_core::usage::UsageWindow::new("session", 42.0, None)],
    );
    codex.key = "codex-fixture".into();
    codex.observed_at = None;

    let history = record_history_in_store(
        &db,
        &thegn_core::config::UsageConfig {
            history_days: 7,
            ..Default::default()
        },
        &[codex.clone()],
        now,
    );
    assert_eq!(history["codex-fixture#session"], vec![(now - 60, 31.0)]);
    assert_eq!(
        db.usage_history("codex-fixture", "session", now - 7 * 86_400)
            .unwrap()
            .len(),
        1
    );
    let view = thegn_core::usage_view::build(
        &[codex],
        &history,
        &thegn_core::usage_view::ViewOpts {
            now,
            warn_percent: 70.0,
            crit_percent: 90.0,
            peak_only: false,
        },
    );
    assert_eq!(
        view.accounts[0].rows[0].history_key,
        "codex-fixture#session"
    );
}

#[test]
fn an_unwound_transcript_scan_releases_its_reservation() {
    let id = "unwound-scan-fixture";
    SCANS.lock().unwrap().insert(
        id.to_owned(),
        TokenScan {
            running: true,
            ..TokenScan::default()
        },
    );
    let unwound = std::panic::catch_unwind(|| {
        let _reservation = ScanReservation { daemon_id: id };
        panic!("simulate a token rollup panic");
    });
    assert!(unwound.is_err(), "the simulated rollup panicked");
    let scans = SCANS.lock().unwrap();
    assert!(
        scan_due(&scans[id], Instant::now()),
        "the next build may scan again"
    );
}
