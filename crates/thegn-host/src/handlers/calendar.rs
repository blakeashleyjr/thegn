//! Raising calendar reminders as ordinary notifications.
//!
//! Deliberately thin: by going through the normal notification path,
//! reminders inherit the whole `[[notifications.rules]]` engine — routing,
//! `min_priority`, DND quiet hours, sounds, desktop toasts — with zero new
//! config keys. That reuse is why there is no bespoke reminder delivery here.

use termwiz::terminal::TerminalWaker;
use thegn_core::calendar::DueReminder;
use thegn_core::calendar::display::{DisplayText, Field};
use thegn_core::db::Db;
use thegn_core::notification::NotificationKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReminderClaim {
    Won,
    AlreadyClaimed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReminderDelivery {
    /// The reminder was recorded as inbox row `row`.
    Recorded { row: i64 },
    /// The route sent the reminder to a transient channel without an inbox row.
    RoutedWithoutInbox,
    /// A notification rule dropped the reminder without delivery.
    Dropped,
    /// The reminder could not be recorded.
    NotRecorded,
}

fn claim_reminder(db: &Db, source_ref: &str, now_ms: i64) -> ReminderClaim {
    match db.claim_calendar_reminder(source_ref, now_ms) {
        Ok(true) => ReminderClaim::Won,
        Ok(false) => ReminderClaim::AlreadyClaimed,
        Err(error) => {
            tracing::warn!(target: "thegn::calendar", %error, "calendar reminder claim failed; not delivering");
            ReminderClaim::Failed
        }
    }
}

/// Raise one due reminder on the caller's open connection.
///
/// Idempotence comes from the durable claim ledger, independent of inbox
/// lifecycle. Delivery is at-most-once: a crash after claiming but before
/// delivery drops that one reminder rather than risking a duplicate alert.
///
/// Takes the connection the reminder check already holds (see
/// `hydrate_calendar::spawn_reminder_check`) rather than opening one per
/// reminder: each `Db::open` is a fresh SQLite connection through the
/// process-wide four-slot connection gate, and the caller's own connection
/// already holds one slot, so a burst of due reminders would wait on the gate
/// (up to its bounded timeout each) and park file descriptors for nothing.
pub(crate) fn raise_reminder(db: &Db, r: &DueReminder, waker: &TerminalWaker) {
    // Already on the background lane, so this runs inline — nesting another
    // `spawn_bg` would take a second permit from the eight-permit lane for no
    // gain.
    let now_ms = chrono::Utc::now().timestamp_millis();
    raise_reminder_on(db, r, now_ms, |db, source_ref, message| {
        deliver_reminder(
            db,
            crate::notify::global().as_deref(),
            waker,
            source_ref,
            message,
        );
    });
}

/// Route and record a claimed reminder.
///
/// Transient channels fire according to the routing decision. The automation
/// event identity is the inbox row (`notification:{row}`), so a recorded
/// reminder submits exactly one normalized event and routing it out of the
/// inbox submits none.
pub(crate) fn deliver_reminder(
    db: &Db,
    state: Option<&crate::notify::NotifyState>,
    waker: &TerminalWaker,
    source_ref: &str,
    message: &str,
) -> ReminderDelivery {
    let kind = NotificationKind::CalendarReminder.as_str();
    if let Some(state) = state {
        let (decision, row) = crate::notify::record(db, state, kind, source_ref, message, "");
        let _ = waker.wake(); // best-effort: waker pulse: a routed reminder must repaint the inbox
        let delivery = match row {
            Some(row) => ReminderDelivery::Recorded { row },
            None if decision.record => ReminderDelivery::NotRecorded,
            None if decision.desktop
                || decision.toast
                || decision.sound.is_some()
                || !decision.push_sinks.is_empty() =>
            {
                ReminderDelivery::RoutedWithoutInbox
            }
            None => ReminderDelivery::Dropped,
        };
        if !matches!(delivery, ReminderDelivery::Recorded { .. }) {
            tracing::debug!(
                target: "thegn::calendar",
                outcome = ?delivery,
                "calendar reminder delivered without an inbox row"
            );
        }
        delivery
    } else {
        match crate::automation_events::emit(db, kind, source_ref, message, "") {
            Ok(row) => {
                let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
                ReminderDelivery::Recorded { row }
            }
            Err(error) => {
                tracing::debug!(target: "thegn::calendar", %error, "calendar reminder not recorded");
                ReminderDelivery::NotRecorded
            }
        }
    }
}

pub(crate) fn raise_reminder_on(
    db: &Db,
    r: &DueReminder,
    now_ms: i64,
    deliver: impl FnOnce(&Db, &str, &str),
) -> ReminderClaim {
    let source_ref = r.source_ref();
    let message = message_for(r);
    let claim = claim_reminder(db, &source_ref, now_ms);
    if claim == ReminderClaim::Won {
        deliver(db, &source_ref, &message);
    }
    claim
}

/// Claim and route a reminder from a daemon service with no terminal loop.
/// The claim ledger remains the shared at-most-once boundary across clients.
pub(crate) fn raise_reminder_headless_on(db: &Db, r: &DueReminder, now_ms: i64) {
    raise_reminder_on(db, r, now_ms, |db, source_ref, message| {
        if let Some(state) = crate::notify::global() {
            crate::notify::record_headless(
                db,
                &state,
                NotificationKind::CalendarReminder.as_str(),
                source_ref,
                message,
                "",
            );
        } else if let Err(error) = crate::automation_events::emit(
            db,
            NotificationKind::CalendarReminder.as_str(),
            source_ref,
            message,
            "",
        ) {
            tracing::debug!(target: "thegn::calendar", %error, "headless calendar reminder not recorded");
        }
    });
}

/// `standup in 10m — Room 3`
fn message_for(r: &DueReminder) -> String {
    let when = match r.starts_in_mins {
        m if m <= 0 => "now".to_string(),
        1 => "in 1m".to_string(),
        m if m < 60 => format!("in {m}m"),
        m if m % 60 == 0 => format!("in {}h", m / 60),
        m => format!("in {}h{:02}", m / 60, m % 60),
    };
    let mut msg = format!(
        "{} {when}",
        DisplayText::new(&r.title, Field::Title).as_str()
    );
    // The most actionable detail available — a meeting URL beats a room name.
    let detail = if !r.url.trim().is_empty() {
        DisplayText::new(&r.url, Field::Url).into_string()
    } else {
        DisplayText::new(&r.location, Field::Location).into_string()
    };
    if !detail.is_empty() {
        msg.push(' ');
        msg.push_str(crate::caps::active_glyphs().emdash);
        msg.push(' ');
        msg.push_str(&detail);
    }
    DisplayText::new(&msg, Field::Reminder).into_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use thegn_core::store::NotificationStore;

    fn rem(title: &str, starts_in: i64, location: &str, url: &str) -> DueReminder {
        DueReminder {
            event_id: "ics:work/e1".into(),
            title: title.into(),
            location: location.into(),
            url: url.into(),
            occurrence_start_ms: 1_800_000_000_000,
            trigger_mins: 10,
            starts_in_mins: starts_in,
        }
    }

    #[test]
    fn hostile_reminders_are_bounded_single_row_and_keep_semantic_values() {
        let raw = format!("\r\nATTACK\x1b\x07\t{}", "界\u{301}".repeat(4096));
        let reminder = rem(&raw, 10, &raw, &raw);
        let message = message_for(&reminder);
        assert!(!message.chars().any(char::is_control));
        assert!(crate::seg::cells(&message) <= 512);
        assert!(message.chars().count() <= 512);
        assert_eq!(reminder.title, raw);
        assert_eq!(reminder.url, raw);
        assert_eq!(message, message.trim());
    }

    #[test]
    fn the_message_reads_naturally_at_every_lead_time() {
        assert_eq!(message_for(&rem("standup", 10, "", "")), "standup in 10m");
        assert_eq!(message_for(&rem("standup", 1, "", "")), "standup in 1m");
        assert_eq!(message_for(&rem("standup", 60, "", "")), "standup in 1h");
        assert_eq!(message_for(&rem("standup", 90, "", "")), "standup in 1h30");
        // Already started, or the check ran a moment late.
        assert_eq!(message_for(&rem("standup", 0, "", "")), "standup now");
        assert_eq!(message_for(&rem("standup", -2, "", "")), "standup now");
    }

    #[test]
    fn a_join_link_wins_over_a_room_name() {
        // The point of the toast is to be actionable.
        assert_eq!(
            message_for(&rem("1:1", 5, "Room 3", "https://meet.example/x")),
            format!(
                "1:1 in 5m {} https://meet.example/x",
                crate::caps::active_glyphs().emdash
            )
        );
        assert_eq!(
            message_for(&rem("1:1", 5, "Room 3", "")),
            format!("1:1 in 5m {} Room 3", crate::caps::active_glyphs().emdash)
        );
        // Whitespace-only fields are not a detail.
        assert_eq!(message_for(&rem("1:1", 5, "  ", " ")), "1:1 in 5m");
    }

    #[test]
    fn the_message_is_ascii_on_an_ascii_terminal() {
        // It lands in the inbox and the desktop toast, both of which render
        // through the same caps path — a hard-coded em dash would be mojibake.
        let msg = crate::caps::test_override::with_unicode(
            thegn_core::termcaps::UnicodeLevel::Ascii,
            || message_for(&rem("1:1", 5, "Room 3", "")),
        );
        assert!(msg.is_ascii(), "{msg:?}");
        assert!(msg.contains("Room 3"));
    }

    #[test]
    fn a_reminder_is_claimed_once_and_a_dismissed_row_never_refires() {
        let db = Db::open_memory().unwrap();
        assert_eq!(claim_reminder(&db, "", 4_999), ReminderClaim::Failed);
        let reminder = rem("standup", 10, "", "");
        let source_ref = reminder.source_ref();
        assert_eq!(claim_reminder(&db, &source_ref, 5_000), ReminderClaim::Won);
        assert_eq!(
            claim_reminder(&db, &source_ref, 5_001),
            ReminderClaim::AlreadyClaimed
        );
        let id = db
            .put_notification("calendar_reminder", &source_ref, "standup in 10m", "")
            .unwrap();
        db.delete_notification(id).unwrap();
        assert_eq!(
            claim_reminder(&db, &source_ref, 5_002),
            ReminderClaim::AlreadyClaimed
        );
    }

    /// Regression: `raise_reminder` opened a fresh `Db::open` connection per
    /// due reminder while the reminder check already held one, so a burst of
    /// reminders contended on the four-slot connection gate. It now claims on
    /// the connection it is handed.
    #[test]
    fn raise_reminder_claims_on_the_callers_connection() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let db = Db::open_memory().unwrap();
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let reminder = rem("handed-connection", 10, "", "");
        raise_reminder(&db, &reminder, &waker);
        assert_eq!(
            claim_reminder(&db, &reminder.source_ref(), 5_001),
            ReminderClaim::AlreadyClaimed,
            "the claim must land in the connection the caller handed in"
        );
    }

    #[test]
    fn headless_delivery_keeps_the_durable_at_most_once_claim() {
        let db = Db::open_memory().unwrap();
        let reminder = rem("headless-event", 10, "Room 3", "");
        let source_ref = reminder.source_ref();
        raise_reminder_headless_on(&db, &reminder, 5_000);
        assert_eq!(
            claim_reminder(&db, &source_ref, 5_001),
            ReminderClaim::AlreadyClaimed
        );
    }

    #[test]
    fn raise_reminder_on_delivers_once_across_threads_and_connections() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("reminders.sqlite");
        drop(Db::open_at(&path).unwrap());
        let barrier = Arc::new(Barrier::new(4));
        let deliveries = Arc::new(AtomicUsize::new(0));
        let mut workers = Vec::new();
        for _ in 0..4 {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            let deliveries = Arc::clone(&deliveries);
            workers.push(
                // A short-lived unnamed test thread (the qos ratchet flags any `thread::Builder`).
                std::thread::spawn(move || {
                    let db = Db::open_at(&path).unwrap();
                    barrier.wait();
                    raise_reminder_on(&db, &rem("standup", 10, "", ""), 5_000, |_, _, _| {
                        deliveries.fetch_add(1, Ordering::SeqCst);
                    })
                }),
            );
        }
        let claims: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert_eq!(deliveries.load(Ordering::SeqCst), 1, "claims: {claims:?}");
        assert_eq!(
            claims
                .iter()
                .filter(|claim| **claim == ReminderClaim::Won)
                .count(),
            1,
            "claims: {claims:?}"
        );
        assert_eq!(
            claims
                .iter()
                .filter(|claim| **claim == ReminderClaim::AlreadyClaimed)
                .count(),
            3,
            "claims: {claims:?}"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test: waits on its own child test processes"
    )]
    fn raise_reminder_on_delivers_once_across_processes() {
        if let (Some(db_path), Some(out_path)) = (
            std::env::var_os("TG_REMINDER_RACE_CHILD_DB"),
            std::env::var_os("TG_REMINDER_RACE_CHILD_OUT"),
        ) {
            let db_path = std::path::PathBuf::from(db_path);
            let db = Db::open_at(&db_path).unwrap();
            let claim = raise_reminder_on(&db, &rem("standup", 10, "", ""), 5_000, |_, _, _| {});
            let outcome = match claim {
                ReminderClaim::Won => "won",
                ReminderClaim::AlreadyClaimed => "already",
                ReminderClaim::Failed => "failed",
            };
            fs::write(out_path, outcome).unwrap();
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("reminders.sqlite");
        drop(Db::open_at(&db_path).unwrap());
        let exe = std::env::current_exe().unwrap();
        let out_a = temp.path().join("child-a.out");
        let out_b = temp.path().join("child-b.out");
        let child_a = Command::new(&exe)
            .args([
                "--exact",
                "handlers::calendar::tests::raise_reminder_on_delivers_once_across_processes",
                "--nocapture",
            ])
            .env("TG_REMINDER_RACE_CHILD_DB", &db_path)
            .env("TG_REMINDER_RACE_CHILD_OUT", &out_a)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let child_b = match Command::new(exe)
            .args([
                "--exact",
                "handlers::calendar::tests::raise_reminder_on_delivers_once_across_processes",
                "--nocapture",
            ])
            .env("TG_REMINDER_RACE_CHILD_DB", &db_path)
            .env("TG_REMINDER_RACE_CHILD_OUT", &out_b)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                let _output_a = child_a.wait_with_output().unwrap();
                panic!("spawning child B failed: {error}");
            }
        };
        let output_a = child_a.wait_with_output().unwrap();
        let output_b = child_b.wait_with_output().unwrap();
        assert!(
            output_a.status.success(),
            "child A stdout: {}\nchild A stderr: {}",
            String::from_utf8_lossy(&output_a.stdout),
            String::from_utf8_lossy(&output_a.stderr)
        );
        assert!(
            output_b.status.success(),
            "child B stdout: {}\nchild B stderr: {}",
            String::from_utf8_lossy(&output_b.stdout),
            String::from_utf8_lossy(&output_b.stderr)
        );
        let mut outcomes = [
            fs::read_to_string(out_a).unwrap(),
            fs::read_to_string(out_b).unwrap(),
        ];
        outcomes.sort();
        assert_eq!(outcomes, [String::from("already"), String::from("won")]);
    }

    #[test]
    fn raise_reminder_on_survives_a_restart() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("reminders.sqlite");
        let deliveries = std::cell::Cell::new(0);
        {
            let db = Db::open_at(&path).unwrap();
            assert_eq!(
                raise_reminder_on(&db, &rem("standup", 10, "", ""), 5_000, |_, _, _| {
                    deliveries.set(deliveries.get() + 1);
                }),
                ReminderClaim::Won
            );
        }
        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            raise_reminder_on(&db, &rem("standup", 10, "", ""), 5_001, |_, _, _| {
                deliveries.set(deliveries.get() + 1);
            }),
            ReminderClaim::AlreadyClaimed
        );
        assert_eq!(deliveries.get(), 1);
    }

    #[test]
    fn crash_after_claim_commit_drops_the_reminder_without_retry() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("reminders.sqlite");
        let reminder = rem("standup", 10, "", "");

        // Model a process exit after the durable claim commits but before its
        // delivery callback starts.
        {
            let db = Db::open_at(&path).unwrap();
            assert_eq!(
                claim_reminder(&db, &reminder.source_ref(), 5_000),
                ReminderClaim::Won
            );
        }

        let db = Db::open_at(&path).unwrap();
        let deliveries = std::cell::Cell::new(0);
        assert_eq!(
            raise_reminder_on(&db, &reminder, 5_001, |_, _, _| {
                deliveries.set(deliveries.get() + 1);
            }),
            ReminderClaim::AlreadyClaimed
        );
        assert_eq!(deliveries.get(), 0);
    }

    #[test]
    fn raise_reminder_on_ignores_changed_event_text() {
        let db = Db::open_memory().unwrap();
        let deliveries = std::cell::Cell::new(0);
        assert_eq!(
            raise_reminder_on(&db, &rem("standup", 10, "Room 3", ""), 5_000, |_, _, _| {
                deliveries.set(deliveries.get() + 1);
            }),
            ReminderClaim::Won
        );
        assert_eq!(
            raise_reminder_on(
                &db,
                &rem("standup moved", 5, "Room 9", "https://x.test/j"),
                5_001,
                |_, _, _| deliveries.set(deliveries.get() + 1),
            ),
            ReminderClaim::AlreadyClaimed
        );
        assert_eq!(deliveries.get(), 1);
    }

    #[test]
    fn raise_reminder_on_fires_each_occurrence_and_each_lead() {
        let db = Db::open_memory().unwrap();
        let deliveries = std::cell::Cell::new(0);
        let base = rem("standup", 10, "", "");
        let mut next_occurrence = rem("standup", 10, "", "");
        next_occurrence.occurrence_start_ms += 86_400_000;
        let mut other_lead = rem("standup", 5, "", "");
        other_lead.trigger_mins = 5;

        for reminder in [&base, &next_occurrence, &other_lead] {
            assert_eq!(
                raise_reminder_on(&db, reminder, 5_000, |_, _, _| {
                    deliveries.set(deliveries.get() + 1);
                }),
                ReminderClaim::Won
            );
            assert_eq!(
                raise_reminder_on(&db, reminder, 5_001, |_, _, _| {
                    deliveries.set(deliveries.get() + 1);
                }),
                ReminderClaim::AlreadyClaimed
            );
        }
        assert_eq!(deliveries.get(), 3);
    }

    #[test]
    fn raise_reminder_on_claim_failure_delivers_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("reminders.sqlite");
        drop(Db::open_at(&path).unwrap());
        let db = Db::open_read_only_at(&path).unwrap().unwrap();
        let deliveries = std::cell::Cell::new(0);
        assert_eq!(
            raise_reminder_on(&db, &rem("standup", 10, "", ""), 5_000, |_, _, _| {
                deliveries.set(deliveries.get() + 1);
            }),
            ReminderClaim::Failed
        );
        assert_eq!(deliveries.get(), 0);
    }
}
