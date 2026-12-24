//! The reminder task exists only while reminders are on and an account is
//! active, follows a reload, and each pass reads the reloaded configuration.

use std::sync::{Arc, Mutex};

use thegn_core::calendar::{CalEvent, EventTime};
use thegn_core::config::Config;
use thegn_core::config_calendar::{CalendarAccount, CalendarProviderKind};
use thegn_core::db::Db;
use thegn_core::store::{CalendarRow, CalendarStore as _};

use super::*;
use crate::daemon::in_process::InProcessSeed;
use crate::testenv::IsolatedState;

fn config(reminders_enabled: bool, accounts: usize, lead_mins: u32) -> Config {
    let mut cfg = Config::default();
    cfg.calendar.reminders_enabled = reminders_enabled;
    cfg.calendar.reminder_default_mins = vec![lead_mins];
    cfg.calendar.home_zone = "UTC".into();
    cfg.calendar.accounts = (0..accounts)
        .map(|i| CalendarAccount {
            name: format!("work{i}"),
            provider: CalendarProviderKind::Ics,
            path: "/nonexistent/work.ics".into(),
            ..Default::default()
        })
        .collect();
    cfg
}

fn service(state: &IsolatedState, config: Config) -> Arc<DaemonService> {
    DaemonService::new_in_process(InProcessSeed {
        config: Arc::new(config),
        db: Arc::new(Mutex::new(Db::open_memory().expect("in-memory db"))),
        socket: state.root().join("ctl").join("c.sock"),
        profile_root: state.root().join("profile"),
    })
}

/// Whether a reminder task was spawned and is still armed.
fn armed(svc: &DaemonService) -> bool {
    lock(svc).as_ref().is_some_and(|i| i.task.is_some())
}

#[tokio::test]
async fn no_task_is_spawned_with_reminders_off_or_no_account() {
    let state = IsolatedState::new();
    for cfg in [config(false, 1, 10), config(true, 0, 10)] {
        let svc = service(&state, cfg);
        let before = Handle::current().metrics().num_alive_tasks();
        install(&svc);
        assert!(!armed(&svc));
        assert_eq!(Handle::current().metrics().num_alive_tasks(), before);
    }
}

#[tokio::test]
async fn a_reload_starts_and_stops_the_task() {
    let state = IsolatedState::new();
    let svc = service(&state, config(false, 1, 10));
    install(&svc);
    assert!(!armed(&svc));

    // The watcher applies a reload from a plain thread with no runtime.
    let reload = |cfg: Config| {
        let svc = Arc::clone(&svc);
        std::thread::spawn(move || drop(view_config::apply(&svc, Arc::new(cfg))))
            .join()
            .expect("reload thread");
    };
    reload(config(true, 1, 10));
    assert!(armed(&svc), "enabling reminders starts the check");

    let stop = lock(&svc)
        .as_ref()
        .and_then(|i| i.task.as_ref())
        .map(|a| a.stop.clone())
        .expect("armed task");
    reload(config(true, 1, 20));
    assert!(armed(&svc) && !stop.is_cancelled(), "one task is kept");

    reload(config(false, 1, 10));
    assert!(!armed(&svc) && stop.is_cancelled());
}

#[tokio::test]
async fn a_service_that_is_not_serving_never_arms() {
    let state = IsolatedState::new();
    let svc = service(&state, config(false, 1, 10));
    view_config::apply(&svc, Arc::new(config(true, 1, 10)));
    assert!(!armed(&svc));
}

#[tokio::test]
async fn a_pass_reads_the_reloaded_configuration() {
    let state = IsolatedState::new();
    let svc = service(&state, config(true, 1, 10));

    // An event that starts 30 minutes after the pass: due with a 30-minute
    // lead, not with the 10-minute lead the service started with.
    let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("valid instant");
    let start = now + chrono::TimeDelta::minutes(30);
    let end = start + chrono::TimeDelta::minutes(30);
    let event = CalEvent::new(
        "standup",
        "Standup",
        EventTime::Instant { at: start },
        EventTime::Instant { at: end },
    );
    let row = CalendarRow {
        uid: event.uid.clone(),
        start_ms: start.timestamp_millis(),
        end_ms: end.timestamp_millis(),
        json: serde_json::to_string(&event).expect("event json"),
        ..Default::default()
    };
    let db = Db::open().expect("isolated db");
    db.put_calendar_events("work0", &[row]).expect("seed event");

    let to_ms = now.timestamp_millis();
    let from_ms = to_ms - 60_000;
    let reloaded = config(true, 1, 30);
    let window = ReminderWindow {
        generation: 0,
        from_ms,
        to_ms,
    };
    let due = due_reminders(&db, &reloaded.calendar, window).expect("evaluate");
    let source_ref = due
        .reminders
        .first()
        .expect("one due reminder")
        .source_ref();

    view_config::apply(&svc, Arc::new(reloaded));
    assert!(check(&svc, from_ms, to_ms, &CancellationToken::new()).await);
    assert!(
        !db.claim_calendar_reminder(&source_ref, to_ms)
            .expect("claim"),
        "the pass already claimed the reminder due under the reloaded lead"
    );
}
