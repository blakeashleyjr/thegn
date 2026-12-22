//! The compositor's calendar snapshot: resolved display settings, world clocks,
//! and whatever events have been fetched so far.
//!
//! Lives on [`crate::panel::docs::PanelDocs`] and is handed to the popup through
//! `StatusCtx`. The popup copies what it needs at open time and holds no borrow
//! across frames, per `detail.rs`'s founding invariant.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{NaiveDate, Weekday};
use chrono_tz::Tz;
use thegn_core::calendar::{CalEvent, ClockFormat, ExpansionError, ResolvedClock};
use thegn_core::config_calendar::CalendarConfig;

/// Value-free counts explaining which cached calendar rows were omitted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheSkips {
    pub undecodable: usize,
    pub rejected: thegn_svc::calendar::RejectedEvents,
    pub expansion: usize,
}

impl CacheSkips {
    pub fn total(&self) -> usize {
        self.rejected.counts().into_iter().fold(
            self.undecodable.saturating_add(self.expansion),
            |total, (_, count)| total.saturating_add(count),
        )
    }
}

/// Display settings the popup reads, already resolved out of `auto`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalUiCfg {
    pub week_start: Weekday,
    pub twelve_hour: bool,
    pub show_week_numbers: bool,
    pub six_weeks: bool,
    pub show_agenda: bool,
    pub agenda_rows: usize,
    pub show_markers: bool,
    /// Whether any event source is configured at all. With none, the agenda
    /// block is suppressed entirely rather than showing a permanent "no events".
    pub has_sources: bool,
}

/// Why a calendar month (or reminder pass) is unavailable or incomplete —
/// the VIEW's health, distinct from `thegn_svc::calendar::CalendarError`,
/// which is a provider/transport failure. Fixed labels only, never provider
/// content, so it is safe to show and log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalendarViewError {
    /// The cache could not be opened or queried.
    CacheUnavailable,
    /// The requested local-date range cannot be represented in the home zone.
    InvalidWindow,
    /// Some cached rows could not be decoded, admitted, or expanded; the rest are shown.
    MalformedCache(CacheSkips),
    /// Expansion refused (budget, invalid span/window, arithmetic).
    Expansion(ExpansionError),
}

impl CalendarViewError {
    /// Whether the view still carries the readable data (incomplete) rather
    /// than having none at all (unavailable).
    pub fn is_partial(&self) -> bool {
        matches!(self, Self::MalformedCache(_))
    }
}

impl std::fmt::Display for CalendarViewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CacheUnavailable => f.write_str("calendar cache unavailable"),
            Self::InvalidWindow => f.write_str("invalid calendar window"),
            Self::MalformedCache(skips) => {
                f.write_str("calendar cache contains unreadable rows")?;
                let mut parts = Vec::new();
                if skips.undecodable > 0 {
                    parts.push(format!("{} undecodable", skips.undecodable));
                }
                let rejected = skips
                    .rejected
                    .counts()
                    .into_iter()
                    .filter(|(_, count)| *count > 0)
                    .map(|(defect, count)| format!("{defect} ({count})"))
                    .collect::<Vec<_>>();
                if !rejected.is_empty() {
                    parts.push(format!("rejected: {}", rejected.join(", ")));
                }
                if skips.expansion > 0 {
                    parts.push(format!("{} not expandable", skips.expansion));
                }
                if !parts.is_empty() {
                    write!(f, " ({})", parts.join("; "))?;
                }
                Ok(())
            }
            Self::Expansion(error) => error.fmt(f),
        }
    }
}

/// Drop only the buckets inside `covered`, leaving previously visited months
/// outside it untouched. The snapshot keeps every visited month, so a whole-map
/// `retain` would rescan them all on each authoritative delivery.
fn clear_covered_dates(
    events: &mut BTreeMap<NaiveDate, Vec<Arc<CalEvent>>>,
    covered: (NaiveDate, NaiveDate),
) {
    let (start, end) = covered;
    if start > end {
        return;
    }
    let stale: Vec<NaiveDate> = events
        .range(start..=end)
        .map(|(date, _)| {
            #[cfg(test)]
            scan_probe::record_scan();
            *date
        })
        .collect();
    for date in stale {
        events.remove(&date);
    }
}

#[cfg(test)]
mod scan_probe {
    use std::cell::Cell;

    thread_local! {
        static SCANNED: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn reset_scan() {
        SCANNED.with(|count| count.set(0));
    }

    pub(super) fn record_scan() {
        SCANNED.with(|count| count.set(count.get() + 1));
    }

    pub(super) fn scans() -> usize {
        SCANNED.with(|count| count.get())
    }
}

/// Fold one delivered month into a snapshot (the docs cache or an open popup).
///
/// Events land only when the month was actually produced, and only then is
/// it marked loaded — so a failed FIRST load stays "unavailable" instead of
/// reading as a successful empty month, and a failed REFRESH keeps the last
/// valid snapshot. The error is recorded alongside and cleared by the next
/// complete delivery.
pub(crate) fn fold_month(
    events: &mut BTreeMap<NaiveDate, Vec<Arc<CalEvent>>>,
    loaded: &mut BTreeSet<(i32, u32)>,
    errors: &mut BTreeMap<(i32, u32), CalendarViewError>,
    payload: &crate::detail::CalendarPayload,
) {
    if !crate::hydrate_calendar::calendar_payload_is_current(payload) {
        return;
    }
    if let Some(month) = &payload.events {
        if payload.error.is_none() {
            clear_covered_dates(events, payload.covered);
        }
        for (date, evs) in month {
            events.insert(*date, evs.clone());
        }
        loaded.insert(payload.month);
    }
    match payload.error {
        Some(error) => {
            errors.insert(payload.month, error);
        }
        None => {
            errors.remove(&payload.month);
        }
    }
}

/// The `[weather]` knobs the popup's WEATHER block needs: the two staleness
/// thresholds, whether to draw the day strip, and how many days of it.
///
/// A copy rather than a `WeatherConfig` handle, for the same reason `CalUiCfg`
/// is: the popup snapshots at open time and holds no borrow across frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WxUiCfg {
    pub stale_after_secs: u64,
    pub hard_expiry_secs: u64,
    pub show_forecast: bool,
    pub forecast_days: usize,
}

impl WxUiCfg {
    /// The four fields the block reads, out of the live `[weather]` config.
    pub fn from_config(cfg: &thegn_core::config_weather::WeatherConfig) -> Self {
        WxUiCfg {
            stale_after_secs: cfg.stale_after_secs,
            hard_expiry_secs: cfg.hard_expiry_secs,
            show_forecast: cfg.show_forecast,
            forecast_days: cfg.forecast_days,
        }
    }
}

impl Default for CalUiCfg {
    fn default() -> Self {
        CalUiCfg {
            week_start: Weekday::Mon,
            twelve_hour: false,
            show_week_numbers: false,
            six_weeks: true,
            show_agenda: true,
            agenda_rows: 6,
            show_markers: true,
            has_sources: false,
        }
    }
}

/// Everything the calendar popup draws from.
#[derive(Debug, Clone)]
pub struct CalendarDocs {
    pub ui: CalUiCfg,
    /// The world-clock rows, home first.
    pub clocks: Vec<ResolvedClock>,
    /// The zone day boundaries and clock deltas are measured against.
    pub home: Tz,
    /// Cached events bucketed by the date they occupy, in `home`.
    pub events: BTreeMap<NaiveDate, Vec<Arc<CalEvent>>>,
    /// Months whose events are known. A month outside this set still paints its
    /// grid instantly — with blank markers and a "loading" agenda.
    pub loaded: BTreeSet<(i32, u32)>,
    /// Expansion failures are kept separately from loaded data so a failed
    /// refresh cannot turn a first load into a successful empty calendar or
    /// erase the last valid snapshot.
    pub errors: BTreeMap<(i32, u32), CalendarViewError>,
}

impl Default for CalendarDocs {
    fn default() -> Self {
        CalendarDocs {
            ui: CalUiCfg::default(),
            clocks: Vec::new(),
            home: Tz::UTC,
            events: BTreeMap::new(),
            loaded: BTreeSet::new(),
            errors: BTreeMap::new(),
        }
    }
}

impl CalendarDocs {
    /// Resolve `[calendar]` into what the popup needs.
    ///
    /// `locale` is the environment's `LC_TIME`/`LANG`, passed in so the
    /// resolution itself stays a pure core function.
    pub fn from_config(cfg: &CalendarConfig, locale: Option<&str>) -> Self {
        let home = cfg.effective_home_zone();
        let twelve_hour = thegn_core::calendar::resolve_time_format(cfg.twelve_hour_pref(), locale);
        // The home row is synthesized rather than configured, so the block is
        // never empty even with no `[[calendar.clocks]]` at all.
        let mut clocks = vec![ResolvedClock {
            label: "local".into(),
            zone: home,
            format: ClockFormat::inherited(twelve_hour),
            show_date: false,
            is_home: true,
        }];
        clocks.extend(cfg.active_clocks(twelve_hour));
        CalendarDocs {
            ui: CalUiCfg {
                week_start: thegn_core::calendar::resolve_week_start(cfg.week_start_pref(), locale),
                twelve_hour,
                show_week_numbers: cfg.show_week_numbers,
                six_weeks: cfg.show_six_weeks,
                show_agenda: cfg.show_agenda,
                agenda_rows: cfg.agenda_rows.max(1),
                show_markers: cfg.show_event_markers,
                has_sources: !cfg.active_accounts().is_empty(),
            },
            clocks,
            home,
            events: BTreeMap::new(),
            loaded: BTreeSet::new(),
            errors: BTreeMap::new(),
        }
    }

    /// The locale string to resolve `auto` settings against.
    pub fn env_locale() -> Option<String> {
        for var in ["LC_ALL", "LC_TIME", "LANG"] {
            if let Ok(v) = std::env::var(var)
                && !v.trim().is_empty()
            {
                return Some(v);
            }
        }
        None
    }

    /// Fold a fetched month into the cache (see [`fold_month`]).
    pub fn merge(&mut self, payload: &crate::detail::CalendarPayload) {
        fold_month(
            &mut self.events,
            &mut self.loaded,
            &mut self.errors,
            payload,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detail::CalendarPayload;
    use chrono::NaiveDate;
    use thegn_core::calendar::{EventTime, ExpansionLimit};

    #[test]
    fn cache_skip_text_names_each_value_free_category() {
        let skips = CacheSkips {
            undecodable: 2,
            rejected: thegn_svc::calendar::RejectedEvents {
                reversed: 1,
                unknown_zone: 1,
                ..Default::default()
            },
            expansion: 1,
        };
        let error = CalendarViewError::MalformedCache(skips);
        assert_eq!(
            error.to_string(),
            "calendar cache contains unreadable rows (2 undecodable; rejected: end precedes start (1), unknown time zone (1); 1 not expandable)"
        );
        assert!(error.is_partial());

        let empty = CalendarViewError::MalformedCache(CacheSkips::default());
        assert_eq!(empty.to_string(), "calendar cache contains unreadable rows");
        assert!(empty.is_partial());
    }

    fn event() -> Arc<CalEvent> {
        Arc::new(CalEvent::new(
            "one",
            "One",
            EventTime::Date {
                date: NaiveDate::from_ymd_opt(2026, 8, 21).unwrap(),
            },
            EventTime::Date {
                date: NaiveDate::from_ymd_opt(2026, 8, 22).unwrap(),
            },
        ))
    }

    fn payload(
        events: Option<Vec<(NaiveDate, Vec<Arc<CalEvent>>)>>,
        error: Option<CalendarViewError>,
    ) -> CalendarPayload {
        CalendarPayload {
            month: (2026, 8),
            covered: (
                NaiveDate::from_ymd_opt(2026, 8, 1).unwrap(),
                NaiveDate::from_ymd_opt(2026, 8, 31).unwrap(),
            ),
            request: None,
            events,
            error,
        }
    }

    #[test]
    fn first_load_error_is_not_a_successful_empty_month() {
        let month = (2026, 8);
        let mut docs = CalendarDocs::default();
        let error =
            CalendarViewError::Expansion(ExpansionError::Budget(ExpansionLimit::BucketEntries));
        docs.merge(&payload(None, Some(error)));
        assert!(!docs.loaded.contains(&month));
        assert_eq!(docs.errors.get(&month), Some(&error));
        assert!(docs.events.is_empty());
    }

    #[test]
    fn failed_refresh_keeps_last_good_snapshot_and_success_clears_status() {
        let month = (2026, 8);
        let date = NaiveDate::from_ymd_opt(2026, 8, 21).unwrap();
        let mut docs = CalendarDocs::default();
        docs.merge(&payload(Some(vec![(date, vec![event()])]), None));
        let prior = Arc::clone(&docs.events[&date][0]);

        let failed = CalendarViewError::Expansion(ExpansionError::InvalidSpan);
        docs.merge(&payload(None, Some(failed)));
        assert!(docs.loaded.contains(&month));
        assert!(
            Arc::ptr_eq(&docs.events[&date][0], &prior),
            "last good kept"
        );
        assert_eq!(docs.errors.get(&month), Some(&failed));

        docs.merge(&payload(Some(Vec::new()), None));
        assert!(docs.loaded.contains(&month));
        assert!(!docs.errors.contains_key(&month));
    }

    #[test]
    fn authoritative_delivery_replaces_covered_dates_including_grid_slack() {
        let mut docs = CalendarDocs::default();
        let stale_in_month = NaiveDate::from_ymd_opt(2026, 8, 21).unwrap();
        let stale_in_slack = NaiveDate::from_ymd_opt(2026, 7, 31).unwrap();
        let outside_coverage = NaiveDate::from_ymd_opt(2026, 7, 20).unwrap();
        docs.events.insert(stale_in_month, vec![event()]);
        docs.events.insert(stale_in_slack, vec![event()]);
        docs.events.insert(outside_coverage, vec![event()]);

        let mut replacement = payload(Some(Vec::new()), None);
        replacement.covered = (
            NaiveDate::from_ymd_opt(2026, 7, 25).unwrap(),
            NaiveDate::from_ymd_opt(2026, 9, 7).unwrap(),
        );
        docs.merge(&replacement);

        assert!(!docs.events.contains_key(&stale_in_month));
        assert!(!docs.events.contains_key(&stale_in_slack));
        assert!(docs.events.contains_key(&outside_coverage));
        assert!(docs.loaded.contains(&(2026, 8)));
    }

    #[test]
    fn authoritative_delivery_scans_only_covered_buckets() {
        let mut docs = CalendarDocs::default();
        let mut day = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap();
        for _ in 0..400 {
            docs.events.insert(day, vec![event()]);
            day = day.succ_opt().unwrap();
        }
        let stale = NaiveDate::from_ymd_opt(2026, 8, 15).unwrap();
        let outside = NaiveDate::from_ymd_opt(2026, 7, 20).unwrap();
        docs.events.insert(stale, vec![event()]);
        docs.events.insert(outside, vec![event()]);

        scan_probe::reset_scan();
        docs.merge(&payload(Some(Vec::new()), None));

        assert_eq!(
            scan_probe::scans(),
            1,
            "only the stale bucket inside the covered range may be scanned"
        );
        assert!(!docs.events.contains_key(&stale));
        assert!(docs.events.contains_key(&outside));
        assert!(
            docs.events
                .contains_key(&NaiveDate::from_ymd_opt(2020, 1, 1).unwrap())
        );
    }

    #[test]
    fn failed_refresh_keeps_data_inside_covered_range() {
        let date = NaiveDate::from_ymd_opt(2026, 8, 21).unwrap();
        let mut docs = CalendarDocs::default();
        docs.events.insert(date, vec![event()]);
        let failed = CalendarViewError::CacheUnavailable;
        docs.merge(&payload(None, Some(failed)));
        assert_eq!(docs.events[&date].len(), 1);
        assert_eq!(docs.errors.get(&(2026, 8)), Some(&failed));
    }

    #[test]
    fn incomplete_refresh_keeps_existing_dates_it_did_not_reach() {
        let retained = NaiveDate::from_ymd_opt(2026, 8, 21).unwrap();
        let mut docs = CalendarDocs::default();
        docs.events.insert(retained, vec![event()]);

        let incomplete = CalendarViewError::MalformedCache(CacheSkips::default());
        docs.merge(&payload(Some(Vec::new()), Some(incomplete)));

        assert!(docs.events.contains_key(&retained));
        assert_eq!(docs.errors.get(&(2026, 8)), Some(&incomplete));
    }

    #[test]
    fn an_incomplete_month_is_loaded_and_flagged() {
        let month = (2026, 8);
        let date = NaiveDate::from_ymd_opt(2026, 8, 21).unwrap();
        let mut docs = CalendarDocs::default();
        docs.merge(&payload(
            Some(vec![(date, vec![event()])]),
            Some(CalendarViewError::MalformedCache(CacheSkips::default())),
        ));
        assert!(docs.loaded.contains(&month));
        assert_eq!(docs.events[&date].len(), 1);
        assert!(docs.errors[&month].is_partial());
        assert!(!CalendarViewError::CacheUnavailable.is_partial());
        assert_eq!(
            CalendarViewError::MalformedCache(CacheSkips::default()).to_string(),
            "calendar cache contains unreadable rows"
        );
    }

    #[test]
    fn from_config_resolves_home_and_mixed_clock_formats() {
        let cfg = CalendarConfig {
            time_format: thegn_core::config_calendar::TimeFormat::H12,
            home_zone: "UTC".into(),
            clocks: vec![thegn_core::config_calendar::WorldClock {
                zone: "Asia/Tokyo".into(),
                format: "%H:%M".into(),
                show_date: true,
                ..Default::default()
            }],
            ..CalendarConfig::default()
        };
        let docs = CalendarDocs::from_config(&cfg, Some("de_DE.UTF-8"));
        assert!(docs.ui.twelve_hour);
        assert_eq!(docs.clocks[0].format, ClockFormat::H12);
        assert_eq!(docs.clocks[1].format, ClockFormat::Custom("%H:%M".into()));
        assert!(docs.clocks[1].show_date);
    }
}
