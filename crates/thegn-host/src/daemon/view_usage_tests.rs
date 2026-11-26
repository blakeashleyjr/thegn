//! The usage producer: its pure decisions, the history it records, and one
//! real build through the service on an isolated state root.

use std::sync::{Arc, Mutex};

use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::usage::{AccountUsage, UsageWindow};
use thegn_core::view::UsageView;

use super::*;
use crate::daemon::in_process::InProcessSeed;
use crate::testenv::IsolatedState;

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
fn the_refresh_timer_exists_only_while_usage_is_on() {
    let off = UsageConfig {
        enabled: false,
        ..UsageConfig::default()
    };
    assert_eq!(next_refresh(&off), None);
    let cfg = UsageConfig {
        enabled: true,
        poll_interval_secs: 300,
        ..UsageConfig::default()
    };
    assert_eq!(next_refresh(&cfg), Some(Duration::from_secs(300)));
    // A stray 0 is floored by the config, so the timer cannot spin on the
    // provider's endpoint.
    let spinny = UsageConfig {
        enabled: true,
        poll_interval_secs: 0,
        ..UsageConfig::default()
    };
    assert_eq!(next_refresh(&spinny), Some(Duration::from_secs(60)));
}

#[test]
fn a_transcript_scan_is_single_flight_and_at_most_hourly() {
    let t0 = Instant::now();
    let mut scan = TokenScan::default();
    assert!(scan_due(&scan, t0), "never scanned");
    scan.last_started = Some(t0);
    assert!(!scan_due(&scan, t0), "just started");
    assert!(!scan_due(
        &scan,
        t0 + ROLLUP_INTERVAL - Duration::from_secs(1)
    ));
    assert!(scan_due(&scan, t0 + ROLLUP_INTERVAL), "an hour later");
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
