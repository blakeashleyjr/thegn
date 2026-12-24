//! The serve daemon's calendar reminder check.
//!
//! A UI raises reminders from its own ticker. `thegn serve` has no UI, so it
//! owns one once-a-minute task, and only while there is something to check:
//! with reminders off or no active account there is no task and no timer.
//! [`install`] arms it at startup and [`rearm`] starts or stops it when a config
//! reload changes `[calendar]`. Each pass reads the live configuration.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::service::DaemonService;
use super::view_config;
use crate::hydrate_calendar::{ReminderWindow, due_reminders, reminders_configured};

const CHECK_EVERY: Duration = Duration::from_secs(60);

/// One service's reminder task. Empty until [`install`], which only a serve
/// daemon calls.
#[derive(Default)]
pub(crate) struct ReminderSchedule(Mutex<Option<Installed>>);

struct Installed {
    /// Reloads arrive on a plain thread, which has no current runtime.
    handle: Handle,
    svc: Weak<DaemonService>,
    task: Option<Armed>,
}

struct Armed {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

/// Let `svc` run the reminder check, and start it if the configuration needs
/// it. Call from within the daemon's runtime.
pub(crate) fn install(svc: &Arc<DaemonService>) {
    *lock(svc) = Some(Installed {
        handle: Handle::current(),
        svc: Arc::downgrade(svc),
        task: None,
    });
    rearm(svc);
}

/// Start or stop the check to match the live configuration. A no-op unless
/// [`install`] ran for `svc`.
pub(crate) fn rearm(svc: &DaemonService) {
    let mut slot = lock(svc);
    let Some(installed) = slot.as_mut() else {
        return;
    };
    // Read under the lock, so the last of two racing rearms sees the newest.
    let wanted = reminders_configured(&view_config::current(svc).calendar);
    if !wanted {
        if let Some(armed) = installed.task.take() {
            armed.stop.cancel();
            drop(armed.task);
            tracing::debug!(target: "thegn::calendar", "headless reminder check stopped");
        }
    } else if installed.task.as_ref().is_none_or(|a| a.task.is_finished())
        && let Some(svc) = installed.svc.upgrade()
    {
        let stop = svc.shutdown.child_token();
        let task = installed.handle.spawn(run(svc, stop.clone()));
        installed.task = Some(Armed { stop, task });
        tracing::debug!(target: "thegn::calendar", "headless reminder check started");
    }
}

fn lock(svc: &DaemonService) -> std::sync::MutexGuard<'_, Option<Installed>> {
    svc.calendar_reminders
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn run(svc: Arc<DaemonService>, stop: CancellationToken) {
    let mut tick = tokio::time::interval(CHECK_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_checked_ms = chrono::Utc::now().timestamp_millis();
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            _ = tick.tick() => {
                let to_ms = chrono::Utc::now().timestamp_millis();
                if check(&svc, last_checked_ms, to_ms, &stop).await {
                    last_checked_ms = to_ms;
                }
            }
        }
    }
}

/// Raise every reminder due in `(from_ms, to_ms]`. `false` when the window was
/// not fully handled and must be checked again.
async fn check(
    svc: &Arc<DaemonService>,
    from_ms: i64,
    to_ms: i64,
    stop: &CancellationToken,
) -> bool {
    let cfg = view_config::current(svc);
    let stop = stop.clone();
    tokio::task::spawn_blocking(move || {
        if stop.is_cancelled() {
            return false;
        }
        let db = match thegn_core::db::Db::open() {
            Ok(db) => db,
            Err(error) => {
                tracing::warn!(target: "thegn::calendar", %error, "headless reminder database open failed");
                return false;
            }
        };
        let window = ReminderWindow {
            generation: 0,
            from_ms,
            to_ms,
        };
        let due = match due_reminders(&db, &cfg.calendar, window) {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(target: "thegn::calendar", %error, "headless reminder evaluation failed");
                return false;
            }
        };
        for reminder in &due.reminders {
            if stop.is_cancelled() {
                return false;
            }
            crate::handlers::calendar::raise_reminder_headless_on(&db, reminder, to_ms);
        }
        true
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(target: "thegn::calendar", %error, "headless reminder worker failed");
        false
    })
}

#[cfg(test)]
#[path = "calendar_reminders_tests.rs"]
mod tests;
