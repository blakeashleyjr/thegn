//! Monthly calendar view producer. Provider access and expansion reuse the
//! TUI's existing `hydrate_calendar` path; the body is a read-only projection
//! for thin clients. Reminder delivery stays on the existing host path until
//! the TUI hydration migration can transfer its single owner safely.
//!
//! # What a build may and may not do
//!
//! - **No clock reading in the body.** Zone offsets are computed at build time
//!   from the daemon's clock and shipped as numbers (`utc_offset_minutes`, the next
//!   DST transition), so the body changes only when an offset does and a thin
//!   client with no tz database ticks its own clocks. "Today" is the client's:
//!   its clock plus the home offset.
//! - **Never fires a reminder, never starts a reminder timer.** The only code
//!   that raises one is the host's own reminder lane in `hydrate_calendar`;
//!   this module reaches none of it, and a test pins that. The
//!   body carries reminder *offsets* as data; delivery is exactly-once because it
//!   still has exactly one owner.
//! - **Provider I/O never holds the daemon's database lock and never runs on
//!   the async runtime.** A network fetch inside `with_db` would hold the one
//!   shared connection's mutex for the length of a provider round trip and
//!   stall every other daemon database call (and `wait_for_accounts` can block
//!   on another pass). The pass runs on the blocking pool with its OWN
//!   short-lived connection, under a wall-clock budget; on timeout the build
//!   serves the cache. Only the cache READ takes the shared connection.
//! - **An unparsable month does nothing.** The month is validated before any
//!   read; the topic parser already refuses anything but `YYYY-MM` with a real
//!   month and a year in 1..=9999.
//! - **Bounded per connection** (`MAX_CALENDAR_TOPICS_PER_CONNECTION`, at the
//!   delivery layer) and **user-level**: a remote pairing needs
//!   `--allow-topic calendar:<yyyy-mm>` for each month.

use chrono::Weekday;
use thegn_core::calendar::ClockFormat;
use thegn_core::view::{
    CalendarClockZone, CalendarDayView, CalendarEventWhen, CalendarView, encode_fitting,
};

use super::service::DaemonService;
use super::views::Built;

/// Longest a build waits for the provider pass before serving the cache.
const PROVIDER_PASS_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

/// Refresh the provider cache on the blocking pool with a private connection.
/// Best effort by design: whatever happens, the caller reads the cache next.
async fn refresh_provider_cache(
    svc: &std::sync::Arc<DaemonService>,
    cfg: &thegn_core::config_calendar::CalendarConfig,
) {
    if cfg.active_accounts().is_empty() {
        return;
    }
    let path = match svc.with_db(|db| Ok(db.file_path())).await {
        Ok(Some(path)) => path,
        // An in-memory database has no second connection to open.
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(target: "thegn::views", %error, "calendar provider pass skipped");
            return;
        }
    };
    let cfg = cfg.clone();
    let pass = tokio::task::spawn_blocking(move || match thegn_core::db::Db::open_at(&path) {
        Ok(db) => crate::hydrate_calendar::sync_for_view(&db, &cfg),
        Err(error) => {
            tracing::warn!(target: "thegn::views", %error, "calendar provider pass: database not opened");
        }
    });
    match tokio::time::timeout(PROVIDER_PASS_BUDGET, pass).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(target: "thegn::views", %error, "calendar provider pass failed");
        }
        Err(_) => {
            tracing::warn!(
                target: "thegn::views",
                "calendar provider pass exceeded its budget; serving the cache"
            );
        }
    }
}

pub(crate) async fn build(svc: &std::sync::Arc<DaemonService>, year: i32, month: u32) -> Built {
    let Some((first, last)) = thegn_core::calendar::month_bounds(year, month) else {
        return Built::Gone;
    };
    super::view_config::ensure_watching(svc);
    let config = super::view_config::current(svc);
    let cfg = config.calendar.clone();
    let (grid_start, grid_end) = crate::hydrate_calendar::widen(first, last);
    refresh_provider_cache(svc, &cfg).await;
    let expansion = svc
        .with_db(move |db| {
            Ok(crate::hydrate_calendar::expand_month(
                db,
                grid_start,
                grid_end,
                cfg.effective_home_zone(),
            ))
        })
        .await;
    let expansion = match expansion {
        Ok(view) => view,
        Err(error) => {
            tracing::warn!(target: "thegn::views", %error, "calendar month cache read failed");
            return Built::Failed;
        }
    };
    if expansion.events.is_none() {
        tracing::warn!(
            target: "thegn::views",
            error = ?expansion.error,
            "calendar month expansion unavailable; retaining the last good view"
        );
        return Built::Failed;
    }

    let docs = crate::calendar_docs::CalendarDocs::from_config(
        &config.calendar,
        crate::calendar_docs::CalendarDocs::env_locale().as_deref(),
    );
    let home = docs.home;
    let now = chrono::Utc::now();
    let home_offsets = thegn_core::calendar::zone_math::zone_offsets(home, now);
    let mut days = Vec::new();
    let mut date = grid_start;
    loop {
        let events = expansion
            .events
            .as_ref()
            .and_then(|by_day| by_day.iter().find(|(day, _)| *day == date))
            .map(|(_, events)| {
                events
                    .iter()
                    .map(|event| event_value(event.as_ref(), home))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose();
        let events = match events {
            Ok(Some(events)) => events,
            Ok(None) => Vec::new(),
            Err(error) => {
                tracing::warn!(target: "thegn::views", %error, "calendar event serialization failed");
                return Built::Failed;
            }
        };
        days.push(CalendarDayView {
            date: date.format("%Y-%m-%d").to_string(),
            events,
        });
        if date == grid_end {
            break;
        }
        let Some(next) = date.succ_opt() else {
            return Built::Gone;
        };
        date = next;
    }

    let view = CalendarView {
        year,
        month,
        grid_start: grid_start.format("%Y-%m-%d").to_string(),
        grid_end: grid_end.format("%Y-%m-%d").to_string(),
        week_start: weekday_name(docs.ui.week_start).to_owned(),
        show_week_numbers: docs.ui.show_week_numbers,
        six_weeks: docs.ui.six_weeks,
        show_agenda: docs.ui.show_agenda,
        agenda_rows: docs.ui.agenda_rows,
        show_markers: docs.ui.show_markers,
        has_sources: docs.ui.has_sources,
        home_zone: home.name().to_owned(),
        home_utc_offset_minutes: home_offsets.utc_offset_minutes,
        home_next_transition_at_ms: home_offsets.next_transition_at_ms,
        home_offset_after_minutes: home_offsets.offset_after_minutes,
        reminders_enabled: config.calendar.reminders_enabled,
        default_reminder_minutes: config
            .calendar
            .default_reminders()
            .into_iter()
            .map(|reminder| reminder.minutes_before)
            .collect(),
        clocks: docs
            .clocks
            .into_iter()
            .map(|clock| {
                let offsets = thegn_core::calendar::zone_math::zone_offsets(clock.zone, now);
                CalendarClockZone {
                    label: clock.label,
                    zone: clock.zone.name().to_owned(),
                    format: clock_format(&clock.format),
                    show_date: clock.show_date,
                    is_home: clock.is_home,
                    utc_offset_minutes: offsets.utc_offset_minutes,
                    next_transition_at_ms: offsets.next_transition_at_ms,
                    offset_after_minutes: offsets.offset_after_minutes,
                }
            })
            .collect(),
        days,
        error: expansion.error.map(|error| error.to_string()),
        truncated: false,
    };
    match String::from_utf8(encode_fitting(view)) {
        Ok(body) => Built::Body(body),
        Err(_) => Built::Failed,
    }
}

/// The event's JSON plus its `when` key: UTC instants and the local date +
/// minute-of-day in the display zone (see `CalendarEventWhen`). An event whose
/// start cannot be resolved ships without `when`; the client falls back to the
/// raw `start`/`end`.
fn event_value(
    event: &thegn_core::calendar::CalEvent,
    display: chrono_tz::Tz,
) -> Result<serde_json::Value, serde_json::Error> {
    use thegn_core::calendar::zone_math::display_instant;
    let mut value = serde_json::to_value(event)?;
    let Some(start) = display_instant(&event.start, display) else {
        return Ok(value);
    };
    let end = display_instant(&event.end, display);
    let when = CalendarEventWhen {
        all_day: start.all_day,
        start_utc_ms: start.utc_ms,
        end_utc_ms: end.as_ref().and_then(|end| end.utc_ms),
        end_date: end
            .as_ref()
            .map_or_else(|| start.date.clone(), |e| e.date.clone()),
        end_minute: end
            .as_ref()
            .map_or(start.minute_of_day, |e| e.minute_of_day),
        start_date: start.date,
        start_minute: start.minute_of_day,
    };
    if let serde_json::Value::Object(map) = &mut value {
        map.insert("when".to_owned(), serde_json::to_value(when)?);
    }
    Ok(value)
}

fn weekday_name(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "monday",
        Weekday::Tue => "tuesday",
        Weekday::Wed => "wednesday",
        Weekday::Thu => "thursday",
        Weekday::Fri => "friday",
        Weekday::Sat => "saturday",
        Weekday::Sun => "sunday",
    }
}

fn clock_format(format: &ClockFormat) -> String {
    match format {
        ClockFormat::H12 => "h12".to_owned(),
        ClockFormat::H24 => "h24".to_owned(),
        ClockFormat::Custom(format) => format.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn month_input_is_a_real_calendar_month() {
        assert!(thegn_core::calendar::month_bounds(2026, 2).is_some());
        assert!(thegn_core::calendar::month_bounds(2026, 0).is_none());
        assert!(thegn_core::calendar::month_bounds(2026, 13).is_none());
    }

    #[test]
    fn grid_dates_cover_the_requested_month_with_neighbor_days() {
        let (first, last) = thegn_core::calendar::month_bounds(2026, 2).unwrap();
        let (start, end) = crate::hydrate_calendar::widen(first, last);
        assert!(start < first && end > last);
        assert_eq!(start, chrono::NaiveDate::from_ymd_opt(2026, 1, 25).unwrap());
        assert_eq!(end, chrono::NaiveDate::from_ymd_opt(2026, 3, 7).unwrap());
    }

    #[test]
    fn configured_clock_formats_have_stable_wire_names() {
        assert_eq!(clock_format(&ClockFormat::H12), "h12");
        assert_eq!(clock_format(&ClockFormat::H24), "h24");
        assert_eq!(clock_format(&ClockFormat::Custom("%H:%M".into())), "%H:%M");
    }

    #[test]
    fn the_view_builder_has_no_path_to_a_reminder() {
        let source = include_str!("view_calendar.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        for forbidden in [
            "raise_reminder",
            "spawn_reminder_check",
            "due_reminders",
            "ReminderCursor",
            "tokio::time::interval",
        ] {
            assert!(
                !production.contains(forbidden),
                "the calendar view must not reach {forbidden}: reminders have one owner"
            );
        }
    }

    #[test]
    fn an_unparsable_month_is_not_a_topic_and_no_such_month_has_bounds() {
        use thegn_core::view::TopicId;
        for raw in [
            "calendar:2026-13",
            "calendar:2026-00",
            "calendar:0000-01",
            "calendar:2026-3",
            "calendar:2026-03 ",
            "calendar:+026-03",
            "calendar:2026-03-01",
            "calendar:",
        ] {
            assert!(matches!(TopicId::parse(raw), TopicId::Unknown(_)), "{raw}");
        }
        assert_eq!(
            TopicId::parse("calendar:2026-03"),
            TopicId::Calendar {
                year: 2026,
                month: 3
            }
        );
        assert!(thegn_core::calendar::month_bounds(2026, 13).is_none());
    }

    #[test]
    fn events_ship_zone_math_and_all_day_is_marked_across_a_dst_change() {
        use thegn_core::calendar::{CalEvent, EventTime, TzRef};
        let berlin = chrono_tz::Europe::Berlin;
        let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 29).unwrap();
        let mut timed = base_event();
        timed.start = EventTime::Zoned {
            local: day.and_hms_opt(9, 0, 0).unwrap(),
            zone: TzRef::new("Europe/Berlin"),
        };
        timed.end = EventTime::Zoned {
            local: day.and_hms_opt(10, 30, 0).unwrap(),
            zone: TzRef::new("Europe/Berlin"),
        };
        let v = event_value(&timed, berlin).unwrap();
        let when: CalendarEventWhen = serde_json::from_value(v["when"].clone()).unwrap();
        assert!(!when.all_day);
        // 09:00 on the day DST starts is 07:00 UTC; the minute-of-day is 540.
        assert_eq!(when.start_utc_ms, Some(1_774_767_600_000));
        assert_eq!(
            (when.start_date.as_str(), when.start_minute),
            ("2026-03-29", 540)
        );
        assert_eq!(
            (when.end_date.as_str(), when.end_minute),
            ("2026-03-29", 630)
        );
        // The CalEvent itself is still intact next to `when`.
        assert!(serde_json::from_value::<CalEvent>(v).is_ok());

        let mut all_day = base_event();
        all_day.start = EventTime::Date { date: day };
        all_day.end = EventTime::Date {
            date: day.succ_opt().unwrap(),
        };
        let v = event_value(&all_day, chrono_tz::America::New_York).unwrap();
        let when: CalendarEventWhen = serde_json::from_value(v["when"].clone()).unwrap();
        assert!(when.all_day, "all-day events are marked all_day");
        assert_eq!(
            (when.start_date.as_str(), when.start_minute),
            ("2026-03-29", 0)
        );
        assert_eq!(when.end_date, "2026-03-30", "all-day end_date is exclusive");
    }

    fn base_event() -> thegn_core::calendar::CalEvent {
        serde_json::from_value(serde_json::json!({
            "uid": "u1",
            "title": "t",
            "start": {"kind": "date", "date": "2026-03-29"},
            "end": {"kind": "date", "date": "2026-03-30"}
        }))
        .expect("a minimal CalEvent")
    }
}
