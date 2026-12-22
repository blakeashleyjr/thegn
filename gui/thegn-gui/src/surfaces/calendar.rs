//! The calendar overlay's decisions: navigation, the month grid, the agenda,
//! and the clocks.
//!
//! The client has no time-zone database and needs none. The daemon's body
//! (`CalendarView`) carries, for the display ("home") zone and for each world
//! clock, the zone's offset in minutes east of UTC **and the next change of
//! that offset** (a DST transition) with the offset after it; and for every
//! event the start and end already resolved to a date and a minute of day in
//! the display zone. So this module only adds and subtracts: a clock is
//! `utc_now + offset`, switching offsets when `utc_now` crosses the stated
//! transition, and "today" is the date of `utc_now + home offset`. Nothing in
//! the body is a reading of the daemon's clock.

use serde_json::Value;
use thegn_proto::view::{CalendarClockZone, CalendarEventWhen, CalendarView};

/// Columns of the month grid.
pub const COLUMNS: f32 = 7.0;
/// An event marker's size, as a share of the status dot.
pub const MARK: f32 = 0.6;
/// A line of the agenda or the clocks, in body lines.
pub const ROW: f32 = 1.2;
/// The gap between the grid, the agenda and the clocks, in body lines.
pub const GAP: f32 = 0.3;
/// The agenda's time column, logical px.
pub const TIME_W: f32 = 96.0;
/// The most of the width the time column may take.
pub const TIME_FRAC: f32 = 0.4;

/// Where an event marker (a dot of diameter `d`) goes in a day cell `w` x `h`
/// whose number is `number_w` wide, `pad` in from the left: just after the
/// number, vertically centred; when the number leaves no room, bottom-right.
/// Always inside the cell.
pub fn marker_center(w: f32, h: f32, pad: f32, number_w: f32, d: f32) -> (f32, f32) {
    let after = pad + number_w + pad + d / 2.0;
    let x = if after + d / 2.0 <= w {
        after
    } else {
        w - d / 2.0
    };
    let y = if after + d / 2.0 <= w {
        h / 2.0
    } else {
        h - d / 2.0
    };
    (
        x.clamp(d / 2.0, (w - d / 2.0).max(d / 2.0)),
        y.clamp(d / 2.0, (h - d / 2.0).max(d / 2.0)),
    )
}

/// What is open: the month shown and the day under the cursor.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CalendarState {
    pub year: i32,
    pub month: u32,
    pub selected_day: u32,
    /// The day the cursor returns to when a shorter month clamps it.
    pub preferred_day: u32,
    pub available: bool,
    pub refusal: Option<String>,
    /// The user moved (or jumped to today) since the overlay opened. Until
    /// they do, the first body to arrive re-seats the cursor on today in the
    /// display zone, which the client could not know when it opened.
    pub navigated: bool,
}

impl CalendarState {
    /// Open on the date of `now_ms` in a zone `home_offset_min` east of UTC.
    pub fn open(now_ms: u64, home_offset_min: i32, available: bool) -> Self {
        let (year, month, day) = civil_from_local_ms(local_ms(now_ms as i64, home_offset_min));
        Self {
            year,
            month,
            selected_day: day,
            preferred_day: day,
            available,
            refusal: None,
            navigated: false,
        }
    }

    pub fn topic(&self) -> (i32, u32) {
        (self.year, self.month)
    }

    pub fn page_month(&mut self, delta: i32) {
        self.navigated = true;
        let absolute = self.year.saturating_mul(12) + self.month as i32 - 1 + delta;
        self.year = absolute.div_euclid(12);
        self.month = absolute.rem_euclid(12) as u32 + 1;
        self.selected_day = self.preferred_day.min(days_in_month(self.year, self.month));
    }

    pub fn move_day(&mut self, delta: i32) {
        self.navigated = true;
        let absolute = days_from_civil(self.year, self.month, self.selected_day) + i64::from(delta);
        let (year, month, day) = civil_from_days(absolute);
        self.year = year;
        self.month = month;
        self.selected_day = day;
        self.preferred_day = day;
    }

    /// Put the cursor on the date `(year, month, day)`.
    pub fn select_date(&mut self, (year, month, day): (i32, u32, u32)) {
        self.navigated = true;
        self.year = year;
        self.month = month;
        self.selected_day = day;
        self.preferred_day = day;
    }

    /// Jump to `today`.
    pub fn jump_today(&mut self, today: (i32, u32, u32)) {
        self.select_date(today);
    }

    /// The selected date as the body's `YYYY-MM-DD` key.
    pub fn selected_date(&self) -> String {
        date_key((self.year, self.month, self.selected_day))
    }
}

// ---- civil dates ---------------------------------------------------------------------

/// `YYYY-MM-DD`.
pub fn date_key((year, month, day): (i32, u32, u32)) -> String {
    format!("{year:04}-{month:02}-{day:02}")
}

/// The UTC date of `now_ms`.
pub fn date_from_unix_ms(now_ms: u64) -> (i32, u32, u32) {
    civil_from_local_ms(now_ms as i64)
}

/// The civil date of a zone-local millisecond count (UTC ms plus the zone's
/// offset, so the count is "local wall-clock ms since 1970-01-01T00:00").
pub fn civil_from_local_ms(local_ms: i64) -> (i32, u32, u32) {
    civil_from_days(local_ms.div_euclid(86_400_000))
}

/// Minutes since local midnight of a zone-local millisecond count.
pub fn minute_of_day(local_ms: i64) -> u32 {
    (local_ms.rem_euclid(86_400_000) / 60_000) as u32
}

/// Zone-local milliseconds: `utc_ms` plus `offset_min` minutes.
pub fn local_ms(utc_ms: i64, offset_min: i32) -> i64 {
    utc_ms.saturating_add(i64::from(offset_min) * 60_000)
}

pub fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        2 if leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Monday is 0.
pub fn weekday_monday0(year: i32, month: u32, day: u32) -> u32 {
    (days_from_civil(year, month, day) + 3).rem_euclid(7) as u32
}

fn leap(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// Days since 1970-01-01 of a civil date.
pub fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = month as i32 + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day as i32 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146_097 + doe - 719_468) as i64
}

/// The civil date of a day count since 1970-01-01.
pub fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as i32;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era as i32 * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += if month <= 2 { 1 } else { 0 };
    (year, month as u32, day as u32)
}

pub fn month_name(month: u32) -> &'static str {
    [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ]
    .get(month.saturating_sub(1) as usize)
    .copied()
    .unwrap_or("?")
}

const MONTHS_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const WEEKDAYS_SHORT: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

/// `Fri 20 Nov`.
pub fn short_date((year, month, day): (i32, u32, u32)) -> String {
    format!(
        "{} {} {}",
        WEEKDAYS_SHORT[weekday_monday0(year, month, day) as usize],
        day,
        MONTHS_SHORT[(month.clamp(1, 12) - 1) as usize]
    )
}

/// Parse a body's `YYYY-MM-DD` key.
pub fn parse_date_key(key: &str) -> Option<(i32, u32, u32)> {
    let mut parts = key.split('-');
    let year = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    ((1..=12).contains(&month) && (1..=31).contains(&day) && parts.next().is_none())
        .then_some((year, month, day))
}

// ---- zones ---------------------------------------------------------------------------

/// One zone's offset from UTC, now and at its next change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Zone {
    /// Minutes east of UTC when the body was built.
    pub offset_min: i32,
    /// UTC epoch ms of the next offset change, inside the body's 35-day window.
    pub next_at_ms: Option<i64>,
    /// The offset from `next_at_ms` on.
    pub after_min: Option<i32>,
}

impl Zone {
    /// The offset in force at `utc_ms`: the stated one, or the one after the
    /// transition once `utc_ms` has reached it.
    pub fn offset_at(self, utc_ms: i64) -> i32 {
        match (self.next_at_ms, self.after_min) {
            (Some(at), Some(after)) if utc_ms >= at => after,
            _ => self.offset_min,
        }
    }

    /// The zone-local millisecond count at `utc_ms`.
    pub fn local_ms(self, utc_ms: i64) -> i64 {
        local_ms(utc_ms, self.offset_at(utc_ms))
    }

    /// The zone's civil date at `utc_ms`.
    pub fn date_at(self, utc_ms: i64) -> (i32, u32, u32) {
        civil_from_local_ms(self.local_ms(utc_ms))
    }
}

/// The display zone of a body.
pub fn home_zone(view: &CalendarView) -> Zone {
    Zone {
        offset_min: view.home_utc_offset_minutes,
        next_at_ms: view.home_next_transition_at_ms,
        after_min: view.home_offset_after_minutes,
    }
}

/// One world clock's zone.
pub fn clock_zone(clock: &CalendarClockZone) -> Zone {
    Zone {
        offset_min: clock.utc_offset_minutes,
        next_at_ms: clock.next_transition_at_ms,
        after_min: clock.offset_after_minutes,
    }
}

/// The display zone's date now: from the client clock and the body's offset.
/// With no body yet there is no offset to use, and UTC stands in.
pub fn today(view: Option<&CalendarView>, now_ms: u64) -> (i32, u32, u32) {
    view.map_or(Zone::default(), home_zone)
        .date_at(now_ms as i64)
}

/// `UTC+5:30`, `UTC-4`, `UTC`.
pub fn offset_label(offset_min: i32) -> String {
    if offset_min == 0 {
        return "UTC".into();
    }
    let sign = if offset_min < 0 { '-' } else { '+' };
    let abs = offset_min.unsigned_abs();
    match abs % 60 {
        0 => format!("UTC{sign}{}", abs / 60),
        minutes => format!("UTC{sign}{}:{minutes:02}", abs / 60),
    }
}

/// A clock's time at `utc_ms` in the clock's own format: `h24`, `h12`, or a
/// strftime-style string (`%H %M %S %I %p %a %b %d %e %m %Y %y %%`; an unknown
/// directive is kept as written).
pub fn format_clock(clock: &CalendarClockZone, utc_ms: i64) -> String {
    format_clock_as(&clock.format, clock, utc_ms)
}

/// The one format the clocks block uses for every clock: the home clock's (the
/// user's own preference), else the first clock's, else 24-hour. Clocks that
/// each carry their own would print `04:00 AM` beside `13:00`.
pub fn clocks_format(view: &CalendarView) -> String {
    view.clocks
        .iter()
        .find(|c| c.is_home && !c.format.is_empty())
        .or_else(|| view.clocks.iter().find(|c| !c.format.is_empty()))
        .map_or_else(|| "h24".to_string(), |c| c.format.clone())
}

/// [`format_clock`] with `format` in place of the clock's own.
pub fn format_clock_as(format: &str, clock: &CalendarClockZone, utc_ms: i64) -> String {
    let zone = clock_zone(clock);
    let local = zone.local_ms(utc_ms);
    let (year, month, day) = civil_from_local_ms(local);
    let minute = minute_of_day(local);
    let (h, m) = (minute / 60, minute % 60);
    let second = (local.rem_euclid(86_400_000) / 1000 % 60) as u32;
    let pattern = match format {
        "h12" => "%I:%M %p",
        "h24" | "" => "%H:%M",
        custom => custom,
    };
    let mut out = String::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('H') => out.push_str(&format!("{h:02}")),
            Some('M') => out.push_str(&format!("{m:02}")),
            Some('S') => out.push_str(&format!("{second:02}")),
            Some('I') => out.push_str(&format!("{:02}", if h % 12 == 0 { 12 } else { h % 12 })),
            Some('p') => out.push_str(if h < 12 { "AM" } else { "PM" }),
            Some('a') => out.push_str(WEEKDAYS_SHORT[weekday_monday0(year, month, day) as usize]),
            Some('b') => out.push_str(MONTHS_SHORT[(month.clamp(1, 12) - 1) as usize]),
            Some('d') => out.push_str(&format!("{day:02}")),
            Some('e') => out.push_str(&format!("{day:2}")),
            Some('m') => out.push_str(&format!("{month:02}")),
            Some('Y') => out.push_str(&format!("{year:04}")),
            Some('y') => out.push_str(&format!("{:02}", year.rem_euclid(100))),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

/// One line of the clocks block: label, time, the date when asked for or when
/// it differs from the display zone's, and the offset.
pub fn clock_line(view: &CalendarView, clock: &CalendarClockZone, utc_ms: i64) -> String {
    let zone = clock_zone(clock);
    let date = zone.date_at(utc_ms);
    let shown_date = clock.show_date || date != home_zone(view).date_at(utc_ms);
    let mut line = format!(
        "{}  {}",
        clock.label,
        format_clock_as(&clocks_format(view), clock, utc_ms)
    );
    if shown_date {
        line.push_str(&format!("  {}", short_date(date)));
    }
    line.push_str(&format!("  {}", offset_label(zone.offset_at(utc_ms))));
    line
}

/// Milliseconds until the calendar next needs drawing: the next minute change
/// of any clock, or sooner the instant a zone's offset changes. Never zero, so
/// a deadline built from it always moves forward.
pub fn wait_ms(view: Option<&CalendarView>, now_ms: u64) -> u64 {
    let minute = 60_000 - now_ms % 60_000;
    let now = now_ms as i64;
    let transitions = view.into_iter().flat_map(|view| {
        std::iter::once(view.home_next_transition_at_ms)
            .chain(view.clocks.iter().map(|c| c.next_transition_at_ms))
    });
    transitions
        .flatten()
        .filter(|at| *at > now)
        .map(|at| (at - now) as u64)
        .fold(minute, u64::min)
        .max(1)
}

// ---- the month grid ------------------------------------------------------------------

/// Whether the body's weeks start on Sunday.
pub fn sunday_first(view: Option<&CalendarView>) -> bool {
    view.is_some_and(|v| v.week_start.eq_ignore_ascii_case("sunday"))
}

/// The day number (since 1970) of the grid's first cell for a month.
pub fn grid_start(year: i32, month: u32, sunday_first: bool) -> i64 {
    let weekday = weekday_monday0(year, month, 1);
    let lead = if sunday_first {
        (weekday + 1) % 7
    } else {
        weekday
    };
    days_from_civil(year, month, 1) - i64::from(lead)
}

/// How many week rows the month needs.
pub fn grid_rows(year: i32, month: u32, sunday_first: bool, six_weeks: bool) -> usize {
    if six_weeks {
        return 6;
    }
    let lead = (days_from_civil(year, month, 1) - grid_start(year, month, sunday_first)) as u32;
    if lead + days_in_month(year, month) > 35 {
        6
    } else {
        5
    }
}

/// The date in grid cell `slot` (row * 7 + column).
pub fn slot_date(year: i32, month: u32, sunday_first: bool, slot: usize) -> (i32, u32, u32) {
    civil_from_days(grid_start(year, month, sunday_first) + slot as i64)
}

/// The grid cell the selected date is in.
pub fn selected_slot(state: &CalendarState, sunday_first: bool) -> usize {
    let start = grid_start(state.year, state.month, sunday_first);
    (days_from_civil(state.year, state.month, state.selected_day) - start).max(0) as usize
}

/// How a month grid, an agenda and the clocks share a body of a given height
/// (all lengths in the caller's unit; `line` is one line of body text).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plan {
    /// First week row shown.
    pub first_row: usize,
    /// Week rows shown (the whole month when there is room, else one week).
    pub rows: usize,
    /// Height of one week row.
    pub cell_h: f32,
    /// Agenda lines that fit under its heading (0: no agenda section).
    pub agenda_rows: usize,
    /// Clock lines that fit under their heading (0: no clocks section).
    pub clock_rows: usize,
}

/// Share `avail` between the grid, the agenda and the clocks. The whole month
/// at its natural row height when everything fits; the month with tighter rows
/// when that makes everything fit; otherwise only the selected week, so the
/// agenda and the clocks are never the first thing a small window loses.
pub fn plan(
    avail: f32,
    line: f32,
    total_rows: usize,
    selected_row: usize,
    want_agenda: usize,
    want_clocks: usize,
) -> Plan {
    let head = line;
    let section = line;
    let row = line * ROW;
    let gap = line * GAP;
    let roomy = line * 2.0;
    let natural = line * 1.5;
    let tight = line * 1.15;
    // What the two sections take for `a` agenda lines and `c` clock lines.
    let sections = |a: usize, c: usize| -> f32 {
        let part = |n: usize| {
            if n == 0 {
                0.0
            } else {
                gap + section + n as f32 * row
            }
        };
        part(a) + part(c)
    };
    // The most the two sections can be given out of `room`, favouring a
    // two-line agenda and a one-line clocks block over more of either.
    let fit = |room: f32, a_want: usize, c_want: usize| -> (usize, usize) {
        let (mut a, mut c) = (a_want.min(6), c_want.min(4));
        while sections(a, c) > room {
            if c > 1 {
                c -= 1;
            } else if a > 2 {
                a -= 1;
            } else if c > 0 {
                c = 0;
            } else if a > 0 {
                a -= 1;
            } else {
                break;
            }
        }
        (a, c)
    };
    let rows_total = total_rows.max(1);
    let viable = |a: usize, c: usize| a >= 2.min(want_agenda) && c >= 1.min(want_clocks);
    for cell in [roomy, natural, tight] {
        let grid = head + rows_total as f32 * cell;
        let (a, c) = fit(avail - grid, want_agenda, want_clocks);
        if viable(a, c) {
            return Plan {
                first_row: 0,
                rows: rows_total,
                cell_h: cell,
                agenda_rows: a,
                clock_rows: c,
            };
        }
    }
    let grid = head + natural;
    let (a, c) = fit(avail - grid, want_agenda, want_clocks);
    Plan {
        first_row: selected_row.min(rows_total - 1),
        rows: 1,
        cell_h: natural,
        agenda_rows: a,
        clock_rows: c,
    }
}

// ---- events --------------------------------------------------------------------------

/// The title of an event body.
pub fn event_title(event: &Value) -> &str {
    event
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Untitled event")
}

/// The service's zone math for an event (its `when` key), when it has any.
pub fn when_of(event: &Value) -> Option<CalendarEventWhen> {
    serde_json::from_value(event.get("when")?.clone()).ok()
}

/// The events the body lists under `date` (a `YYYY-MM-DD` key).
pub fn day_events<'a>(
    view: &'a CalendarView,
    date: &'a str,
) -> impl Iterator<Item = &'a Value> + 'a {
    view.days
        .iter()
        .filter(move |d| d.date == date)
        .flat_map(|d| d.events.iter())
}

/// Whether `date` has any event.
pub fn has_events(view: &CalendarView, date: &str) -> bool {
    day_events(view, date).next().is_some()
}

/// `09:30` from a minute of the day.
pub fn hhmm(minute: u32) -> String {
    format!("{:02}:{:02}", (minute / 60) % 24, minute % 60)
}

/// One line of the agenda.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgendaRow {
    /// The time column: `09:30–10:00`, `all day`, `until 15:00`.
    pub time: String,
    pub title: String,
    pub all_day: bool,
    /// Sort key: all-day first, then by start minute.
    key: (u8, u32),
}

/// The time column for an event on `date` (a `YYYY-MM-DD` key) from the
/// service's zone math.
fn time_label(when: &CalendarEventWhen, date: &str) -> ((u8, u32), String) {
    if when.all_day {
        return ((0, 0), "all day".into());
    }
    let starts_today = when.start_date == date;
    let ends_today = when.end_date == date;
    match (starts_today, ends_today) {
        (true, true) => (
            (1, when.start_minute),
            format!("{}–{}", hhmm(when.start_minute), hhmm(when.end_minute)),
        ),
        (true, false) => (
            (1, when.start_minute),
            format!("{} →", hhmm(when.start_minute)),
        ),
        (false, true) => ((0, 1), format!("until {}", hhmm(when.end_minute))),
        // Began on an earlier date and ends on a later one: it fills the day.
        (false, false) => ((0, 0), "all day".into()),
    }
}

/// The agenda of `date`, all-day events first. An event with no `when` (its
/// zone could not be resolved) falls back to the raw start text.
pub fn agenda(view: &CalendarView, date: &str) -> Vec<AgendaRow> {
    let mut rows: Vec<AgendaRow> = day_events(view, date)
        .map(|event| {
            let (key, time) = match when_of(event) {
                Some(when) => time_label(&when, date),
                None => {
                    let raw = event
                        .pointer("/start/local")
                        .or_else(|| event.pointer("/start/at"))
                        .and_then(Value::as_str)
                        .and_then(|s| s.get(11..16))
                        .map(str::to_string);
                    match raw {
                        Some(time) => ((1, 0), time),
                        None => ((0, 0), "all day".into()),
                    }
                }
            };
            AgendaRow {
                time,
                title: event_title(event).to_string(),
                all_day: key == (0, 0),
                key,
            }
        })
        .collect();
    rows.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| a.title.cmp(&b.title)));
    rows
}

pub fn refusal(year: i32, month: u32, notice: Option<&str>) -> Option<String> {
    let topic = format!("calendar:{year:04}-{month:02}");
    notice?
        .contains(&format!("forbidden_topic:{topic}"))
        .then(|| format!("The daemon refused {topic}; pair with --allow-topic {topic}."))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;
    /// 2026-03-29T01:00:00Z: the instant Berlin springs forward (+60 to +120).
    const BERLIN_SPRING: i64 = 1_774_746_000_000;

    fn berlin() -> Zone {
        Zone {
            offset_min: 60,
            next_at_ms: Some(BERLIN_SPRING),
            after_min: Some(120),
        }
    }

    fn clock(label: &str, zone: Zone, format: &str) -> CalendarClockZone {
        CalendarClockZone {
            label: label.into(),
            zone: label.into(),
            format: format.into(),
            utc_offset_minutes: zone.offset_min,
            next_transition_at_ms: zone.next_at_ms,
            offset_after_minutes: zone.after_min,
            ..Default::default()
        }
    }

    #[test]
    fn an_event_marker_is_inside_its_day_cell_at_every_scale_and_window() {
        for scale in [1.0f32, 1.25, 1.5, 2.0, 2.65] {
            for window_w in [360.0f32, 480.0, 640.0, 955.0, 1273.0, 1280.0, 1600.0] {
                // The box is the window less margins, capped at 920 logical; the grid is seven cells wide.
                let body_w =
                    (window_w - 2.0 * 16.0 * scale).min(920.0 * scale) - 2.0 * 16.0 * scale;
                let cell_w = body_w / COLUMNS;
                let cell_h = 18.0 * scale * 1.15;
                for number_w in [8.0f32, 16.0, 24.0] {
                    let (pad, d) = (8.0 * scale, 8.0 * scale * MARK);
                    let (x, y) = marker_center(cell_w, cell_h, pad, number_w * scale, d);
                    assert!(
                        x - d / 2.0 >= -0.01 && x + d / 2.0 <= cell_w + 0.01,
                        "x {x} d {d} in {cell_w} @{scale} {window_w}"
                    );
                    assert!(
                        y - d / 2.0 >= -0.01 && y + d / 2.0 <= cell_h + 0.01,
                        "y {y} in {cell_h} @{scale}"
                    );
                }
            }
        }
        // With room it sits just after the number; without, in the corner.
        let (x, y) = marker_center(100.0, 30.0, 8.0, 12.0, 4.0);
        assert_eq!((x, y), (30.0, 15.0));
        let (x, y) = marker_center(20.0, 30.0, 8.0, 12.0, 4.0);
        assert_eq!((x, y), (18.0, 28.0));
    }

    #[test]
    fn month_navigation_clamps_and_day_navigation_crosses_months() {
        let mut s = CalendarState {
            year: 2024,
            month: 1,
            selected_day: 31,
            preferred_day: 31,
            available: true,
            ..Default::default()
        };
        s.page_month(1);
        assert_eq!(s.topic(), (2024, 2));
        assert_eq!(s.selected_day, 29);
        s.page_month(1);
        assert_eq!((s.month, s.selected_day), (3, 31));
        s.page_month(-1);
        assert_eq!((s.month, s.selected_day), (2, 29));
        s.move_day(1);
        assert_eq!((s.year, s.month, s.selected_day), (2024, 3, 1));
        assert!(s.navigated);
    }

    #[test]
    fn civil_dates_round_trip_across_eras_and_negative_times() {
        assert_eq!(date_from_unix_ms(1_772_323_200_000), (2026, 3, 1));
        assert_eq!(days_in_month(2000, 2), 29);
        assert_eq!(days_in_month(1900, 2), 28);
        for days in [-800_000i64, -1, 0, 1, 19_000, 2_000_000] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days, "{y}-{m}-{d}");
        }
        // One millisecond before 1970 is still 1969-12-31, minute 1439.
        assert_eq!(civil_from_local_ms(-1), (1969, 12, 31));
        assert_eq!(minute_of_day(-1), 1439);
        assert_eq!(weekday_monday0(2026, 11, 20), 4, "a Friday");
        assert_eq!(short_date((2026, 11, 20)), "Fri 20 Nov");
        assert_eq!(parse_date_key("2026-03-29"), Some((2026, 3, 29)));
        assert_eq!(parse_date_key("2026-13-01"), None);
    }

    #[test]
    fn a_clock_switches_offset_at_the_transition_instant_not_before() {
        let z = berlin();
        assert_eq!(z.offset_at(BERLIN_SPRING - 1), 60);
        assert_eq!(z.offset_at(BERLIN_SPRING), 120);
        assert_eq!(z.offset_at(BERLIN_SPRING + 90 * MIN), 120);
        let c = clock("berlin", z, "h24");
        // 00:59:59.999Z is 01:59 in Berlin; one ms later it is 03:00.
        assert_eq!(format_clock(&c, BERLIN_SPRING - 1), "01:59");
        assert_eq!(format_clock(&c, BERLIN_SPRING), "03:00");
        assert_eq!(offset_label(z.offset_at(BERLIN_SPRING - 1)), "UTC+1");
        assert_eq!(offset_label(z.offset_at(BERLIN_SPRING)), "UTC+2");
    }

    #[test]
    fn a_zone_with_no_transition_never_switches() {
        let kolkata = Zone {
            offset_min: 330,
            next_at_ms: None,
            after_min: None,
        };
        assert_eq!(kolkata.offset_at(i64::MAX / 2), 330);
        assert_eq!(offset_label(330), "UTC+5:30");
        assert_eq!(offset_label(-240), "UTC-4");
        assert_eq!(offset_label(0), "UTC");
        // A transition without an "after" offset (a malformed body) is ignored.
        let broken = Zone {
            offset_min: 60,
            next_at_ms: Some(5),
            after_min: None,
        };
        assert_eq!(broken.offset_at(10), 60);
    }

    #[test]
    fn today_is_the_display_zone_date_of_the_client_clock() {
        // 22:30 UTC on 2026-11-19: already the 20th in Tokyo, still the 19th in LA.
        let utc = 1_795_127_400_000u64; // 2026-11-19T22:30:00Z
        assert_eq!(date_from_unix_ms(utc), (2026, 11, 19));
        let tokyo = CalendarView {
            home_utc_offset_minutes: 540,
            ..Default::default()
        };
        let la = CalendarView {
            home_utc_offset_minutes: -480,
            ..Default::default()
        };
        assert_eq!(today(Some(&tokyo), utc), (2026, 11, 20));
        assert_eq!(today(Some(&la), utc), (2026, 11, 19));
        assert_eq!(today(None, utc), (2026, 11, 19), "no body yet: UTC");
    }

    #[test]
    fn today_rolls_over_at_local_midnight_across_a_dst_change() {
        let view = CalendarView {
            home_utc_offset_minutes: 60,
            home_next_transition_at_ms: Some(BERLIN_SPRING),
            home_offset_after_minutes: Some(120),
            ..Default::default()
        };
        // Berlin midnight into the 30th is 22:00Z on the 29th (+120 by then).
        let into_30th: i64 = 1_774_821_600_000;
        assert_eq!(today(Some(&view), (into_30th - MIN) as u64), (2026, 3, 29));
        assert_eq!(today(Some(&view), (into_30th + MIN) as u64), (2026, 3, 30));
        // Before the change midnight into the 29th is an hour later on the UTC
        // clock than it would be after it: 23:00Z on the 28th (+60).
        let into_29th: i64 = 1_774_738_800_000;
        assert_eq!(today(Some(&view), (into_29th - MIN) as u64), (2026, 3, 28));
        assert_eq!(today(Some(&view), (into_29th + MIN) as u64), (2026, 3, 29));
    }

    #[test]
    fn the_redraw_deadline_is_the_next_minute_or_the_next_transition() {
        assert_eq!(wait_ms(None, 90_000), 30_000);
        assert_eq!(
            wait_ms(None, 120_000),
            60_000,
            "on the boundary: a whole minute, never zero"
        );
        let view = CalendarView {
            home_utc_offset_minutes: 60,
            home_next_transition_at_ms: Some(BERLIN_SPRING),
            home_offset_after_minutes: Some(120),
            clocks: vec![clock(
                "ny",
                Zone {
                    offset_min: -300,
                    next_at_ms: Some(BERLIN_SPRING + 5_000),
                    after_min: Some(-240),
                },
                "h24",
            )],
            ..Default::default()
        };
        let now = (BERLIN_SPRING - 10_000) as u64;
        // The minute boundary is 60 s - (now % 60 s) away; the transition 10 s.
        assert_eq!(wait_ms(Some(&view), now), 10_000);
        // After the home transition the NY one is the nearer constraint.
        assert_eq!(wait_ms(Some(&view), BERLIN_SPRING as u64 + 1_000), 4_000);
        // Past every transition only the minute remains.
        assert_eq!(
            wait_ms(Some(&view), BERLIN_SPRING as u64 + 6_000),
            60_000 - (BERLIN_SPRING as u64 + 6_000) % 60_000
        );
    }

    #[test]
    fn clocks_format_in_h12_h24_and_custom_patterns() {
        let z = Zone {
            offset_min: 330,
            next_at_ms: None,
            after_min: None,
        };
        let utc = 1_795_127_400_000; // 22:30Z -> 04:00 next day in Kolkata
        assert_eq!(format_clock(&clock("blr", z, "h24"), utc), "04:00");
        assert_eq!(format_clock(&clock("blr", z, "h12"), utc), "04:00 AM");
        assert_eq!(
            format_clock(&clock("blr", z, "%a %d %b %H:%M"), utc),
            "Fri 20 Nov 04:00"
        );
        let noon = 1_795_089_600_000i64; // 12:00Z, +0 -> 12 PM
        assert_eq!(
            format_clock(&clock("utc", Zone::default(), "h12"), noon),
            "12:00 PM"
        );
        assert_eq!(
            format_clock(&clock("utc", Zone::default(), "%q%%"), noon),
            "%q%"
        );
    }

    #[test]
    fn every_clock_prints_in_the_home_clocks_format() {
        let utc = 1_795_127_400_000; // 22:30Z
        let view = CalendarView {
            home_utc_offset_minutes: -480,
            clocks: vec![
                clock(
                    "tokyo",
                    Zone {
                        offset_min: 540,
                        ..Default::default()
                    },
                    "h24",
                ),
                CalendarClockZone {
                    is_home: true,
                    ..clock(
                        "home",
                        Zone {
                            offset_min: -480,
                            ..Default::default()
                        },
                        "h12",
                    )
                },
            ],
            ..Default::default()
        };
        assert_eq!(clocks_format(&view), "h12");
        assert_eq!(
            clock_line(&view, &view.clocks[0], utc),
            "tokyo  07:30 AM  Fri 20 Nov  UTC+9",
            "the other clocks follow the home one"
        );
        assert_eq!(
            clock_line(&view, &view.clocks[1], utc),
            "home  02:30 PM  UTC-8"
        );
        let none = CalendarView {
            clocks: vec![clock("x", Zone::default(), "")],
            ..Default::default()
        };
        assert_eq!(clocks_format(&none), "h24", "nothing said: 24-hour");
        assert_eq!(clocks_format(&CalendarView::default()), "h24");
    }

    #[test]
    fn the_clock_line_shows_the_date_only_when_it_differs_or_is_asked_for() {
        let view = CalendarView {
            home_utc_offset_minutes: -480,
            ..Default::default()
        };
        let utc = 1_795_127_400_000; // 2026-11-19 22:30Z = 14:30 on the 19th at home
        let home = clock(
            "home",
            Zone {
                offset_min: -480,
                ..Default::default()
            },
            "h24",
        );
        let tokyo = clock(
            "tokyo",
            Zone {
                offset_min: 540,
                ..Default::default()
            },
            "h24",
        );
        assert_eq!(clock_line(&view, &home, utc), "home  14:30  UTC-8");
        assert_eq!(
            clock_line(&view, &tokyo, utc),
            "tokyo  07:30  Fri 20 Nov  UTC+9"
        );
        let asked = CalendarClockZone {
            show_date: true,
            ..home
        };
        assert!(clock_line(&view, &asked, utc).contains("Thu 19 Nov"));
    }

    #[test]
    fn the_grid_starts_on_the_week_start_and_covers_the_month() {
        // November 2026 starts on a Sunday.
        assert_eq!(
            slot_date(2026, 11, false, 0),
            (2026, 10, 26),
            "Monday weeks begin the 26th of October"
        );
        assert_eq!(
            slot_date(2026, 11, true, 0),
            (2026, 11, 1),
            "Sunday weeks begin on the 1st"
        );
        assert_eq!(grid_rows(2026, 11, true, false), 5);
        assert_eq!(
            grid_rows(2026, 11, false, false),
            6,
            "a Sunday the 1st with Monday weeks needs six rows"
        );
        // March 2026 starts on a Sunday and has 31 days: a Sunday-first grid
        // needs five rows, a Monday-first one six.
        assert_eq!(grid_rows(2026, 3, true, false), 5);
        assert_eq!(grid_rows(2026, 3, false, false), 6);
        assert_eq!(grid_rows(2026, 2, false, true), 6);
        let s = CalendarState {
            year: 2026,
            month: 11,
            selected_day: 20,
            preferred_day: 20,
            available: true,
            ..Default::default()
        };
        assert_eq!(selected_slot(&s, false), 25);
        assert_eq!(slot_date(2026, 11, false, 25), (2026, 11, 20));
        assert!(!sunday_first(None));
        assert!(sunday_first(Some(&CalendarView {
            week_start: "Sunday".into(),
            ..Default::default()
        })));
    }

    fn event(title: &str, when: serde_json::Value) -> Value {
        serde_json::json!({ "title": title, "when": when })
    }

    fn timed(start_date: &str, start: u32, end_date: &str, end: u32) -> serde_json::Value {
        serde_json::json!({ "all_day": false, "start_date": start_date, "start_minute": start, "end_date": end_date, "end_minute": end })
    }

    #[test]
    fn the_agenda_prints_display_zone_times_from_the_service_not_the_raw_text() {
        // The raw start says 09:30 in the event's own zone; the display zone
        // (where the user is) sees it at 06:30. Only `when` is believed.
        let mut ev = event(
            "Planning",
            timed("2026-11-20", 6 * 60 + 30, "2026-11-20", 7 * 60),
        );
        ev["start"] = serde_json::json!({"kind":"zoned","local":"2026-11-20T09:30:00","zone":"America/New_York"});
        let view = CalendarView {
            days: vec![thegn_proto::view::CalendarDayView {
                date: "2026-11-20".into(),
                events: vec![ev],
            }],
            ..Default::default()
        };
        let rows = agenda(&view, "2026-11-20");
        assert_eq!(rows[0].time, "06:30–07:00");
        assert!(!rows[0].all_day);
    }

    #[test]
    fn a_nine_oclock_event_stays_at_nine_on_both_sides_of_a_dst_change() {
        // The service resolves each day's minute in the display zone: 09:00
        // Berlin is minute 540 on the 28th (+60) and on the 30th (+120).
        let view = CalendarView {
            days: vec![
                thegn_proto::view::CalendarDayView {
                    date: "2026-03-28".into(),
                    events: vec![event(
                        "Standup",
                        timed("2026-03-28", 540, "2026-03-28", 555),
                    )],
                },
                thegn_proto::view::CalendarDayView {
                    date: "2026-03-30".into(),
                    events: vec![event(
                        "Standup",
                        timed("2026-03-30", 540, "2026-03-30", 555),
                    )],
                },
            ],
            ..Default::default()
        };
        assert_eq!(agenda(&view, "2026-03-28")[0].time, "09:00–09:15");
        assert_eq!(agenda(&view, "2026-03-30")[0].time, "09:00–09:15");
        // The same event seen from a zone 5 h behind: the service's minute is
        // what is printed, even though it is 04:00 there.
        let behind = CalendarView {
            days: vec![thegn_proto::view::CalendarDayView {
                date: "2026-03-30".into(),
                events: vec![event(
                    "Standup",
                    timed("2026-03-30", 240, "2026-03-30", 255),
                )],
            }],
            ..Default::default()
        };
        assert_eq!(agenda(&behind, "2026-03-30")[0].time, "04:00–04:15");
    }

    #[test]
    fn events_that_cross_midnight_in_the_display_zone_are_bucketed_by_both_days() {
        let overnight = event("Deploy", timed("2026-03-28", 23 * 60, "2026-03-29", 90));
        let view = CalendarView {
            days: vec![
                thegn_proto::view::CalendarDayView {
                    date: "2026-03-28".into(),
                    events: vec![overnight.clone()],
                },
                thegn_proto::view::CalendarDayView {
                    date: "2026-03-29".into(),
                    events: vec![overnight],
                },
            ],
            ..Default::default()
        };
        assert_eq!(agenda(&view, "2026-03-28")[0].time, "23:00 →");
        assert_eq!(agenda(&view, "2026-03-29")[0].time, "until 01:30");
        assert!(has_events(&view, "2026-03-29"));
        assert!(!has_events(&view, "2026-03-30"));
    }

    #[test]
    fn all_day_events_are_marked_first_and_a_span_fills_its_middle_days() {
        let all_day = event(
            "Holiday",
            serde_json::json!({"all_day": true, "start_date": "2026-03-28", "end_date": "2026-03-31"}),
        );
        let view = CalendarView {
            days: vec![thegn_proto::view::CalendarDayView {
                date: "2026-03-29".into(),
                events: vec![
                    event("Late", timed("2026-03-29", 20 * 60, "2026-03-29", 21 * 60)),
                    all_day,
                    event("Early", timed("2026-03-29", 8 * 60, "2026-03-29", 9 * 60)),
                ],
            }],
            ..Default::default()
        };
        let rows = agenda(&view, "2026-03-29");
        assert_eq!(
            rows.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(),
            ["Holiday", "Early", "Late"]
        );
        assert!(rows[0].all_day && rows[0].time == "all day");
        // A timed event that began earlier and ends later fills the day too.
        let span = event("Offsite", timed("2026-03-28", 600, "2026-03-30", 600));
        let view = CalendarView {
            days: vec![thegn_proto::view::CalendarDayView {
                date: "2026-03-29".into(),
                events: vec![span],
            }],
            ..Default::default()
        };
        assert_eq!(agenda(&view, "2026-03-29")[0].time, "all day");
    }

    #[test]
    fn an_event_without_zone_math_falls_back_to_its_raw_start() {
        let raw = serde_json::json!({"title":"Old","start":{"kind":"zoned","local":"2026-03-29T14:45:00","zone":"UTC"}});
        let bare = serde_json::json!({"title":"Undated"});
        let view = CalendarView {
            days: vec![thegn_proto::view::CalendarDayView {
                date: "2026-03-29".into(),
                events: vec![raw, bare],
            }],
            ..Default::default()
        };
        let rows = agenda(&view, "2026-03-29");
        assert_eq!(
            rows.iter()
                .map(|r| (r.title.as_str(), r.time.as_str()))
                .collect::<Vec<_>>(),
            [("Undated", "all day"), ("Old", "14:45")]
        );
    }

    #[test]
    fn the_plan_gives_a_big_window_everything_and_a_small_one_a_single_week() {
        let line = 20.0;
        let big = plan(700.0, line, 6, 3, 4, 3);
        assert_eq!(
            (big.first_row, big.rows, big.cell_h),
            (0, 6, 40.0),
            "a roomy box spreads the month out"
        );
        assert!(big.agenda_rows >= 2 && big.clock_rows >= 1, "{big:?}");
        // Tighter rows are preferred to losing the sections.
        let medium = plan(300.0, line, 6, 3, 4, 3);
        assert_eq!(medium.rows, 6, "{medium:?}");
        assert!(
            medium.cell_h < 30.0 && medium.agenda_rows >= 2 && medium.clock_rows >= 1,
            "{medium:?}"
        );
        // The smallest browser window: one week, with the agenda still there.
        let small = plan(139.0, line, 5, 3, 4, 3);
        assert_eq!((small.rows, small.first_row), (1, 3), "{small:?}");
        assert!(small.agenda_rows >= 1, "{small:?}");
        // Nothing fits at all: the week row alone, no sections, no panic.
        let none = plan(40.0, line, 5, 9, 4, 3);
        assert_eq!((none.rows, none.agenda_rows, none.clock_rows), (1, 0, 0));
        assert_eq!(none.first_row, 4, "clamped to the last row");
        // With nothing to list there is nothing to reserve room for.
        let empty = plan(200.0, line, 5, 0, 0, 0);
        assert_eq!((empty.rows, empty.agenda_rows, empty.clock_rows), (5, 0, 0));
    }
}
