//! Which reminders have come due — pure, so the check costs nothing and can
//! ride the ticker instead of needing a timer thread of its own.
//!
//! A dedicated "sleep until the next reminder" thread would be more precise,
//! but it is a second always-on thread and one refactor away from a spin. The
//! ticker already wakes; worst-case lateness of one coarse slot is irrelevant
//! for a "10 minutes before" reminder.

use chrono::{DateTime, Utc};
use std::collections::BTreeSet;
use std::sync::Arc;

use super::{CalEvent, GapPolicy, event_status_policy};

/// The longest reminder lead that can fire: 28 days, in minutes.
///
/// A bounded horizon keeps the periodic check bounded — the host only widens
/// its candidate scan as far as the leads actually in play, and never past this.
/// Configured and imported leads beyond it are refused (`validate_calendar`) or
/// ignored by [`due`], never silently half-honoured.
pub const MAX_LEAD_MINS: u32 = 28 * 24 * 60;

/// The longest supported lead any of `events` (or, for an event with none of its
/// own, `default_reminders`) asks for, in minutes. Leads over [`MAX_LEAD_MINS`]
/// are excluded because [`due`] ignores them: the scan only has to reach as far
/// as a reminder that can actually fire.
pub fn max_lead_mins(events: &[CalEvent], default_reminders: &[super::Reminder]) -> u32 {
    let longest = |rs: &[super::Reminder]| {
        rs.iter()
            .map(|r| r.minutes_before)
            .filter(|m| *m <= MAX_LEAD_MINS)
            .max()
            .unwrap_or(0)
    };
    let defaults = longest(default_reminders);
    events
        .iter()
        .map(|e| {
            if e.reminders.is_empty() {
                defaults
            } else {
                longest(&e.reminders)
            }
        })
        .max()
        .unwrap_or(defaults)
}

/// A reminder that should fire now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueReminder {
    /// `"<source>/<uid>"`.
    pub event_id: String,
    pub title: String,
    pub location: String,
    pub url: String,
    /// When the occurrence starts, unix ms.
    pub occurrence_start_ms: i64,
    /// The reminder's configured lead time.
    pub trigger_mins: u32,
    /// Whole minutes until the occurrence starts; negative if it has begun.
    pub starts_in_mins: i64,
}

impl DueReminder {
    /// A restart-durable identity for this exact reminder firing, stored in
    /// `calendar_reminder_claims` independently of dismissible inbox rows. All
    /// three parts matter: the same event can have several lead times, and a
    /// recurring event fires once per occurrence.
    pub fn source_ref(&self) -> String {
        format!(
            "cal:{}@{}+{}",
            self.event_id, self.occurrence_start_ms, self.trigger_mins
        )
    }
}

/// Reminders whose trigger moment falls in `(last_checked_ms, now_ms]`.
///
/// The half-open window is what makes this idempotent across ticks: a reminder
/// fires on the one tick that straddles its trigger, not on every tick from
/// then until the event starts.
///
/// `default_reminders` applies to events whose source supplied none of their
/// own; an event with explicit reminders uses only those.
pub fn due(
    events: &[CalEvent],
    home: chrono_tz::Tz,
    default_reminders: &[super::Reminder],
    last_checked_ms: i64,
    now_ms: i64,
) -> Vec<DueReminder> {
    due_refs(
        events.iter(),
        home,
        default_reminders,
        last_checked_ms,
        now_ms,
    )
}

/// Evaluate the unique occurrence list from [`super::ExpandedCalendar`]. The
/// month buckets intentionally are not accepted here: a multi-day event has
/// one reminder identity, not one identity per occupied day.
pub fn due_shared(
    events: &[Arc<CalEvent>],
    home: chrono_tz::Tz,
    default_reminders: &[super::Reminder],
    last_checked_ms: i64,
    now_ms: i64,
) -> Vec<DueReminder> {
    due_refs(
        events.iter().map(|event| event.as_ref()),
        home,
        default_reminders,
        last_checked_ms,
        now_ms,
    )
}

fn due_refs<'a, I>(
    events: I,
    home: chrono_tz::Tz,
    default_reminders: &[super::Reminder],
    last_checked_ms: i64,
    now_ms: i64,
) -> Vec<DueReminder>
where
    I: IntoIterator<Item = &'a CalEvent>,
{
    // A backwards or absurd window (a suspend/resume, a wall-clock jump) would
    // otherwise replay hours of reminders at once. Clamp to one hour of
    // catch-up: anything older has stopped being worth raising.
    let since = last_checked_ms.clamp(now_ms.saturating_sub(3_600_000), now_ms);
    let mut out = Vec::new();
    for e in events {
        // A cancelled meeting should not nag.
        if !event_status_policy(e.status).reminders_and_next_event {
            continue;
        }
        let Some(start) = e.start.instant_in(home, GapPolicy::ShiftForward) else {
            continue;
        };
        let start_ms = start.timestamp_millis();
        let reminders = if e.reminders.is_empty() {
            default_reminders
        } else {
            &e.reminders[..]
        };
        // A feed may repeat the same VALARM lead thousands of times within the
        // event budget. Collapse identical leads before cloning the payload.
        let mut seen_leads = BTreeSet::new();
        for r in reminders {
            // Beyond the supported horizon the host never even loads the
            // occurrence, so honouring it only when it happens to be cached
            // would make it fire intermittently.
            if r.minutes_before > MAX_LEAD_MINS {
                continue;
            }
            if !seen_leads.insert(r.minutes_before) {
                continue;
            }
            let trigger = start_ms.saturating_sub(i64::from(r.minutes_before) * 60_000);
            if trigger > since && trigger <= now_ms {
                out.push(DueReminder {
                    event_id: e.id().0,
                    title: e.title.clone(),
                    location: e.location.clone(),
                    url: e.url.clone(),
                    occurrence_start_ms: start_ms,
                    trigger_mins: r.minutes_before,
                    starts_in_mins: starts_in_mins(start_ms, now_ms),
                });
            }
        }
    }
    out.sort_by_key(|d| (d.occurrence_start_ms, d.trigger_mins));
    out
}

/// Whole minutes from `now_ms` to `start_ms`: rounded up while the occurrence
/// is pending (a tick always lands a little after the trigger, so truncating
/// would read a 10-minute reminder as "in 9m"), and rounded down once it has
/// begun so any elapsed time is negative.
fn starts_in_mins(start_ms: i64, now_ms: i64) -> i64 {
    let delta = start_ms.saturating_sub(now_ms);
    if delta > 0 {
        delta / 60_000 + i64::from(delta % 60_000 != 0)
    } else {
        delta.div_euclid(60_000)
    }
}

/// The soonest upcoming occurrence, for a "next event" readout.
pub fn next_event(
    events: &[CalEvent],
    home: chrono_tz::Tz,
    now: DateTime<Utc>,
) -> Option<&CalEvent> {
    events
        .iter()
        .filter(|e| event_status_policy(e.status).reminders_and_next_event)
        .filter_map(|e| {
            e.start
                .instant_in(home, GapPolicy::ShiftForward)
                .filter(|s| *s >= now)
                .map(|s| (s, e))
        })
        .min_by_key(|(s, _)| *s)
        .map(|(_, e)| e)
}

#[cfg(test)]
#[path = "reminders_tests.rs"]
mod tests;
