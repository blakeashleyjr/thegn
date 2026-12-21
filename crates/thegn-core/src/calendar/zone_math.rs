//! Zone arithmetic the service does so that thin clients need no tz database.
//!
//! A web or GPU client cannot carry the IANA database, so anything that needs
//! it is computed here, once, and shipped as plain numbers:
//!
//! - [`zone_offsets`]: a zone's UTC offset at a given instant, plus the next
//!   DST transition inside [`TRANSITION_HORIZON_DAYS`] (when it happens and the
//!   offset after it). A client ticks a clock from its own UTC clock plus that
//!   offset, switches to `offset_after` at `next_transition_at_ms`, and asks for
//!   a refresh when the horizon runs out.
//! - [`display_instant`]: an event boundary as a UTC instant and as the local
//!   date + minute-of-day in the display zone, so day bucketing and agenda
//!   times are right across DST.
//!
//! Pure functions of their arguments (no clock is read): the caller passes the
//! instant, which keeps them testable and the daemon's body a function of its
//! inputs.

use chrono::{DateTime, Offset, TimeZone, Timelike, Utc};
use chrono_tz::Tz;

use super::{EventTime, GapPolicy};

/// How far ahead a transition is looked for.
pub const TRANSITION_HORIZON_DAYS: i64 = 35;

const DAY_SECS: i64 = 86_400;

/// A zone's offset now and its next change inside the horizon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoneOffsets {
    /// Minutes east of UTC at the queried instant.
    pub utc_offset_minutes: i32,
    /// UTC epoch ms of the next offset change within the horizon.
    pub next_transition_at_ms: Option<i64>,
    /// The offset (minutes east of UTC) from that instant on.
    pub offset_after_minutes: Option<i32>,
}

fn offset_secs(zone: Tz, at_secs: i64) -> Option<i32> {
    let at = DateTime::from_timestamp(at_secs, 0)?;
    Some(
        zone.offset_from_utc_datetime(&at.naive_utc())
            .fix()
            .local_minus_utc(),
    )
}

/// `zone`'s offset at `at` and its next change within
/// [`TRANSITION_HORIZON_DAYS`]. The search samples once a day and bisects the
/// day that changed to the second, so it finds any real transition (they are
/// whole seconds) without assuming whole-hour offsets; two changes inside one
/// day that cancel out are not reported (no zone does this today).
pub fn zone_offsets(zone: Tz, at: DateTime<Utc>) -> ZoneOffsets {
    let start = at.timestamp();
    let here = offset_secs(zone, start).unwrap_or(0);
    let mut out = ZoneOffsets {
        utc_offset_minutes: here / 60,
        next_transition_at_ms: None,
        offset_after_minutes: None,
    };
    let mut lo = start;
    for _ in 0..TRANSITION_HORIZON_DAYS {
        let hi = lo + DAY_SECS;
        let Some(hi_off) = offset_secs(zone, hi) else {
            break;
        };
        if hi_off != here {
            // The offset changed inside (lo, hi]: find the first second at the
            // new offset.
            let (mut below, mut above) = (lo, hi);
            while above - below > 1 {
                let mid = below + (above - below) / 2;
                if offset_secs(zone, mid) == Some(here) {
                    below = mid;
                } else {
                    above = mid;
                }
            }
            out.next_transition_at_ms = Some(above * 1000);
            out.offset_after_minutes = Some(hi_off / 60);
            return out;
        }
        lo = hi;
    }
    out
}

/// One event boundary seen from the display zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInstant {
    /// UTC epoch ms; `None` when the boundary cannot be resolved (an event in
    /// a zone this build does not know).
    pub utc_ms: Option<i64>,
    /// `YYYY-MM-DD` in the display zone. For an all-day boundary this is the
    /// floating date itself: it is never shifted by any zone.
    pub date: String,
    /// Minutes since local midnight in the display zone; `0` for all-day.
    pub minute_of_day: u32,
    /// Whether this is a floating all-day date (`EventTime::Date`).
    pub all_day: bool,
}

/// `t` as seen from `display`. `None` only when a timed boundary cannot be
/// resolved to an instant.
pub fn display_instant(t: &EventTime, display: Tz) -> Option<DisplayInstant> {
    if let EventTime::Date { date } = t {
        return Some(DisplayInstant {
            // Midnight of that date in the display zone: the instant the day
            // starts for a viewer there.
            utc_ms: t
                .instant_in(display, GapPolicy::ShiftForward)
                .map(|at| at.timestamp_millis()),
            date: date.format("%Y-%m-%d").to_string(),
            minute_of_day: 0,
            all_day: true,
        });
    }
    let at = t.instant_in(display, GapPolicy::ShiftForward)?;
    let local = display.from_utc_datetime(&at.naive_utc());
    Some(DisplayInstant {
        utc_ms: Some(at.timestamp_millis()),
        date: local.format("%Y-%m-%d").to_string(),
        minute_of_day: local.hour() * 60 + local.minute(),
        all_day: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn utc(y: i32, m: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, mi, 0).unwrap()
    }

    #[test]
    fn a_dst_change_inside_the_horizon_is_found_to_the_second() {
        // Berlin springs forward at 01:00 UTC on 2026-03-29.
        let o = zone_offsets(chrono_tz::Europe::Berlin, utc(2026, 3, 10, 12, 0));
        assert_eq!(o.utc_offset_minutes, 60);
        assert_eq!(
            o.next_transition_at_ms,
            Some(utc(2026, 3, 29, 1, 0).timestamp_millis())
        );
        assert_eq!(o.offset_after_minutes, Some(120));
        // New York: 02:00 EST = 07:00 UTC on 2026-03-08.
        let ny = zone_offsets(chrono_tz::America::New_York, utc(2026, 3, 1, 0, 0));
        assert_eq!(ny.utc_offset_minutes, -300);
        assert_eq!(
            ny.next_transition_at_ms,
            Some(utc(2026, 3, 8, 7, 0).timestamp_millis())
        );
        assert_eq!(ny.offset_after_minutes, Some(-240));
    }

    #[test]
    fn fall_back_reports_the_smaller_offset_after() {
        let o = zone_offsets(chrono_tz::Europe::Berlin, utc(2026, 10, 1, 0, 0));
        assert_eq!(o.utc_offset_minutes, 120);
        assert_eq!(
            o.next_transition_at_ms,
            Some(utc(2026, 10, 25, 1, 0).timestamp_millis())
        );
        assert_eq!(o.offset_after_minutes, Some(60));
    }

    #[test]
    fn no_transition_in_the_horizon_or_in_a_fixed_zone_is_none() {
        // 56 days before Berlin's change.
        let far = zone_offsets(chrono_tz::Europe::Berlin, utc(2026, 2, 1, 0, 0));
        assert_eq!(far.utc_offset_minutes, 60);
        assert_eq!(far.next_transition_at_ms, None);
        assert_eq!(far.offset_after_minutes, None);
        let tokyo = zone_offsets(chrono_tz::Asia::Tokyo, utc(2026, 3, 10, 0, 0));
        assert_eq!(tokyo.utc_offset_minutes, 540);
        assert_eq!(tokyo.next_transition_at_ms, None);
        let india = zone_offsets(chrono_tz::Asia::Kolkata, utc(2026, 3, 10, 0, 0));
        assert_eq!(india.utc_offset_minutes, 330, "half-hour zones are exact");
        assert_eq!(
            zone_offsets(Tz::UTC, utc(2026, 3, 10, 0, 0)).utc_offset_minutes,
            0
        );
    }

    #[test]
    fn a_timed_event_is_bucketed_and_clocked_in_the_display_zone_across_dst() {
        // 09:00 Berlin wall time on the day DST starts is 07:00 UTC.
        let t = EventTime::Zoned {
            local: NaiveDate::from_ymd_opt(2026, 3, 29)
                .unwrap()
                .and_hms_opt(9, 0, 0)
                .unwrap(),
            zone: crate::calendar::TzRef::new("Europe/Berlin"),
        };
        let berlin = display_instant(&t, chrono_tz::Europe::Berlin).unwrap();
        assert_eq!(
            berlin.utc_ms,
            Some(utc(2026, 3, 29, 7, 0).timestamp_millis())
        );
        assert_eq!(
            (berlin.date.as_str(), berlin.minute_of_day),
            ("2026-03-29", 540)
        );
        assert!(!berlin.all_day);
        // The same instant from New York (already on EDT, -4): 03:00.
        let ny = display_instant(&t, chrono_tz::America::New_York).unwrap();
        assert_eq!(ny.utc_ms, berlin.utc_ms);
        assert_eq!((ny.date.as_str(), ny.minute_of_day), ("2026-03-29", 180));
        // An instant event crossing midnight in the display zone changes date.
        let i = EventTime::Instant {
            at: utc(2026, 3, 28, 23, 30),
        };
        let tokyo = display_instant(&i, chrono_tz::Asia::Tokyo).unwrap();
        assert_eq!(
            (tokyo.date.as_str(), tokyo.minute_of_day),
            ("2026-03-29", 510)
        );
    }

    #[test]
    fn an_all_day_event_keeps_its_floating_date_in_every_zone() {
        let d = EventTime::Date {
            date: NaiveDate::from_ymd_opt(2026, 3, 29).unwrap(),
        };
        for zone in [
            chrono_tz::Europe::Berlin,
            chrono_tz::America::New_York,
            chrono_tz::Pacific::Kiritimati,
        ] {
            let at = display_instant(&d, zone).unwrap();
            assert!(at.all_day);
            assert_eq!((at.date.as_str(), at.minute_of_day), ("2026-03-29", 0));
        }
        // Its UTC anchor is the display zone's local midnight (Berlin: 23:00Z the day before).
        let berlin = display_instant(&d, chrono_tz::Europe::Berlin).unwrap();
        assert_eq!(
            berlin.utc_ms,
            Some(utc(2026, 3, 28, 23, 0).timestamp_millis())
        );
    }
}
