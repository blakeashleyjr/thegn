//! iCalendar (RFC 5545) parsing.
//!
//! Hand-rolled rather than taken from a crate: the content-line grammar is
//! ~200 lines we would need anyway to round-trip provider data faithfully, and
//! living here (rather than in the service layer) keeps it pure and under the
//! core coverage gate — `IcsBackend` is then a thin I/O shell.
//!
//! Deliberately lenient. A calendar feed with one malformed event should show
//! the other ninety-nine, so unparseable properties are skipped rather than
//! failing the whole document.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, NaiveDate};

use super::admission::{
    AdmissionBudget, AdmissionError, AdmissionLimit, AdmissionMeter, ENTRY_OVERHEAD,
    MAX_COMPONENT_DEPTH, MAX_LINE_BYTES,
};
use super::recur::{RRule, Recurrence, parse_ics_datetime};
use super::tz::{VtzRules, resolve_tzid, resolve_zone};
use super::validate::validate_event;
use super::{Busy, CalEvent, EventStatus, EventTime, Reminder, TzRef};

/// One unfolded content line: `NAME;PARAM=v:VALUE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentLine {
    pub name: String,
    pub params: BTreeMap<String, Vec<String>>,
    pub value: String,
}

impl ContentLine {
    /// Return a parameter's value only when it has exactly one member.
    /// Multi-member singleton parameters such as TZID and VALUE are rejected
    /// while parsing, so readers cannot silently lose a time zone or value type.
    pub fn param(&self, key: &str) -> Option<&str> {
        let values = self.param_values(key);
        if values.is_empty() {
            return None;
        }
        (values.len() == 1).then(|| values[0].as_str())
    }

    /// Return every decoded parameter member, or an empty slice when absent.
    pub fn param_values(&self, key: &str) -> &[String] {
        let key = key.to_ascii_uppercase();
        self.params.get(&key).map_or(&[], Vec::as_slice)
    }

    /// Replace a parameter with exactly one value.
    pub fn set_param(&mut self, key: &str, value: String) {
        self.params.insert(key.to_ascii_uppercase(), vec![value]);
    }
}

/// Value-free parser diagnostics. They deliberately contain no feed text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IcsDiagnostic {
    MalformedLine,
    MismatchedEnd,
    UnclosedChild,
    NestedEvent,
    EventWithoutStart,
    InvalidEvent,
    /// An event the shared admission validator refused; value-free: the defect category only.
    /// At the diagnostic cap this is dropped without adding overflow because the paired
    /// `InvalidEvent` is counted and represents the rejected event in the report total.
    RejectedEvent(super::validate::EventDefect),
    DuplicateProperty(&'static str),
    Truncated,
    MissingEnvelope,
    UnknownTimeZone,
    UnmappedTimeZone,
    /// An RDATE/EXDATE member that cannot be represented in the DTSTART frame;
    /// value-free: property, 0-based member index, defect.
    InvalidRecurrenceValue(super::recur::RecurValueError),
}

/// Bounded diagnostics from one iCalendar parse.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IcsReport {
    diagnostics: Vec<IcsDiagnostic>,
    overflow: usize,
    document_failure: bool,
    cancelled: Vec<String>,
    cancellations: Vec<IcsCancellation>,
}

/// An effective cancellation in one iCalendar document. The provider supplies
/// the source and resource identity; this record preserves the document-local
/// series UID, optional detached-instance identity, and revision sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcsCancellation {
    pub uid: String,
    pub recurrence_id: Option<EventTime>,
    /// Missing sequence is distinct from an explicit `SEQUENCE:0`; both sort
    /// as revision zero when resolving precedence within this document.
    pub sequence: Option<u32>,
}

struct ComponentRevision {
    cancellation: IcsCancellation,
    cancelled: bool,
    bodyless_master: bool,
}

/// Conservative bound on the normalized recurrence key stored by scratch
/// indexes for one event.
const RECURRENCE_KEY_BYTES: usize = 32;

/// Conservative retained bytes of one temporary index entry: the key's owned
/// strings plus hash-map/set slot overhead.
const INDEX_ENTRY_BYTES: usize =
    2 * (std::mem::size_of::<String>() + ENTRY_OVERHEAD) + RECURRENCE_KEY_BYTES;

fn index_entry_bytes(uid: &str) -> Result<usize, AdmissionError> {
    uid.len()
        .checked_add(INDEX_ENTRY_BYTES)
        .ok_or(AdmissionError::new(AdmissionLimit::Arithmetic))
}

fn event_time_owned_bytes(time: &EventTime) -> usize {
    match time {
        EventTime::Zoned { zone, .. } => zone.0.len(),
        EventTime::Date { .. } | EventTime::Instant { .. } => 0,
    }
}

pub const MAX_ICS_DIAGNOSTICS: usize = 32;

impl IcsReport {
    /// The recorded diagnostics, up to [`MAX_ICS_DIAGNOSTICS`].
    pub fn diagnostics(&self) -> &[IcsDiagnostic] {
        &self.diagnostics
    }

    /// Number of diagnostics omitted after the cap was reached. Capped `RejectedEvent`
    /// records are excluded because their paired `InvalidEvent` is counted instead.
    pub fn overflow(&self) -> usize {
        self.overflow
    }

    /// Whether component boundaries or document completeness cannot be trusted.
    pub fn is_document_failure(&self) -> bool {
        self.document_failure
    }

    /// Series UIDs removed by effective cancellation-only master components.
    pub fn cancelled_uids(&self) -> &[String] {
        &self.cancelled
    }

    /// Effective cancelled revisions, keyed by UID and optional recurrence ID.
    pub fn cancellations(&self) -> &[IcsCancellation] {
        &self.cancellations
    }

    fn record(&mut self, diagnostic: IcsDiagnostic) {
        if matches!(
            diagnostic,
            IcsDiagnostic::Truncated
                | IcsDiagnostic::MismatchedEnd
                | IcsDiagnostic::NestedEvent
                | IcsDiagnostic::UnclosedChild
        ) {
            self.document_failure = true;
        }
        // Every validator rejection is paired with an InvalidEvent recorded next by the
        // caller, so a RejectedEvent needs two free slots: retaining it in the last slot
        // would push its InvalidEvent to `overflow` and count a rejection with no
        // matching quarantine.
        let rejected = matches!(diagnostic, IcsDiagnostic::RejectedEvent(_));
        let needed = if rejected { 2 } else { 1 };
        if self.diagnostics.len() + needed <= MAX_ICS_DIAGNOSTICS {
            self.diagnostics.push(diagnostic);
        } else if !rejected {
            self.overflow = self.overflow.saturating_add(1);
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ComponentName {
    Calendar,
    Event,
    Alarm,
    Timezone,
    Other(u64, usize),
}

impl ComponentName {
    fn parse(name: &str) -> Self {
        match name.to_ascii_uppercase().as_str() {
            "VCALENDAR" => Self::Calendar,
            "VEVENT" => Self::Event,
            "VALARM" => Self::Alarm,
            "VTIMEZONE" => Self::Timezone,
            _ => {
                // Fixed-size identity keeps arbitrary extension names out of the stack.
                let mut hash = 0xcbf2_9ce4_8422_2325u64;
                for byte in name.bytes().map(|byte| byte.to_ascii_uppercase()) {
                    hash ^= u64::from(byte);
                    hash = hash.wrapping_mul(0x100_0000_01b3);
                }
                Self::Other(hash, name.len())
            }
        }
    }

    fn matches(self, name: &str) -> bool {
        match (self, Self::parse(name)) {
            (Self::Calendar, Self::Calendar)
            | (Self::Event, Self::Event)
            | (Self::Alarm, Self::Alarm) => true,
            (Self::Timezone, Self::Timezone) => true,
            (Self::Other(a, al), Self::Other(b, bl)) => a == b && al == bl,
            _ => false,
        }
    }
}

/// Unfold RFC 5545 line folding: a CRLF followed by a space or tab is a
/// continuation, not a new line.
///
/// Feeds wrap at 75 octets mid-word (and mid-UTF-8-sequence), so unfolding
/// before anything else is what stops long summaries and URLs being mangled.
///
/// Materializes every line; the parser itself uses the bounded, borrowing
/// [`LogicalLines`] instead. Kept for fixtures and tests.
pub fn unfold(input: &str) -> Vec<String> {
    LogicalLines::new(input)
        .map(|l| l.text().into_owned())
        .collect()
}

/// One unfolded content line, still borrowed from the document.
#[derive(Debug, Clone, Copy)]
pub struct RawLine<'a> {
    /// The raw span from the first physical line through its last
    /// continuation, fold markers included.
    span: &'a str,
    /// The first physical line (no terminator).
    first: &'a str,
    /// Unfolded length in bytes, known before anything is allocated.
    len: usize,
    folded: bool,
}

impl<'a> RawLine<'a> {
    /// Unfolded length in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The property name as far as the first physical line shows it,
    /// uppercased — enough to classify an oversized line without unfolding it.
    fn name_hint(&self) -> Option<String> {
        let end = self.first.find([';', ':'])?;
        Some(self.first[..end].trim().to_ascii_uppercase())
    }

    /// The unfolded text. Borrowed unless the line was actually folded; the
    /// owned case allocates exactly [`Self::len`] bytes.
    pub fn text(&self) -> std::borrow::Cow<'a, str> {
        if !self.folded {
            return std::borrow::Cow::Borrowed(self.first);
        }
        let mut out = String::with_capacity(self.len);
        for (i, raw) in self.span.split('\n').enumerate() {
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            if i == 0 {
                out.push_str(line);
            } else {
                // Continuations start with exactly one space or tab.
                out.push_str(&line[1..]);
            }
        }
        std::borrow::Cow::Owned(out)
    }
}

/// Incremental unfolding: yields one logical line at a time without copying
/// the document, so the parser can size a line before it allocates it.
#[derive(Debug, Clone)]
pub struct LogicalLines<'a> {
    rest: Option<&'a str>,
}

impl<'a> LogicalLines<'a> {
    pub fn new(input: &'a str) -> Self {
        LogicalLines { rest: Some(input) }
    }
}

/// Split off one physical line: `(line without terminator, remainder)`.
fn physical(s: &str) -> (&str, Option<&str>) {
    match s.find('\n') {
        Some(i) => {
            let line = &s[..i];
            (line.strip_suffix('\r').unwrap_or(line), Some(&s[i + 1..]))
        }
        None => (s.strip_suffix('\r').unwrap_or(s), None),
    }
}

impl<'a> Iterator for LogicalLines<'a> {
    type Item = RawLine<'a>;

    fn next(&mut self) -> Option<RawLine<'a>> {
        let start = self.rest?;
        let (first, mut after) = physical(start);
        let mut len = first.len();
        let mut folded = false;
        // Byte offset in `start` just past the last line of this logical line
        // (before its terminator).
        let mut end = first.len();
        while let Some(r) = after
            && r.starts_with([' ', '\t'])
        {
            let (cont, next) = physical(r);
            let offset = start.len() - r.len();
            end = offset + cont.len();
            // Every byte of a continuation but its leading fold marker.
            len = len.saturating_add(cont.len() - 1);
            folded = true;
            after = next;
        }
        self.rest = after;
        Some(RawLine {
            span: &start[..end],
            first,
            len,
            folded,
        })
    }
}

/// Split a content line into name, parameters, and value.
pub fn parse_line(line: &str) -> Option<ContentLine> {
    // The value starts at the first colon that is not inside a quoted param.
    let mut in_quotes = false;
    let mut colon = None;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            ':' if !in_quotes => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let (head, value) = line.split_at(colon);
    let value = &value[1..];

    let mut parts = split_outside_quotes(head, ';')?.into_iter();
    let name = parts.next()?.trim().to_ascii_uppercase();
    if name.is_empty() {
        return None;
    }
    let mut params: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for p in parts {
        let (k, v) = p.split_once('=')?;
        let key = k.trim().to_ascii_uppercase();
        if key.is_empty() || key.contains([';', ':', '"', ',']) {
            return None;
        }
        // PARAM-VALUE allows a comma-separated list. Only commas outside
        // quoted-string values separate members; decode RFC 6868 per member.
        let values = split_outside_quotes(v.trim(), ',')?;
        let decoded = values
            .iter()
            .map(|value| decode_param_value(value.trim()))
            .collect::<Option<Vec<_>>>()?;
        if matches!(key.as_str(), "TZID" | "VALUE" | "RELATED") && decoded.len() != 1 {
            return None;
        }
        if let Some(previous) = params.get_mut(&key) {
            if param_is_list(&key) {
                previous.extend(decoded);
            } else if previous != &decoded {
                return None;
            }
        } else {
            params.insert(key, decoded);
        }
    }
    let value = if is_text_property(&name) {
        unescape(value)
    } else {
        value.to_string()
    };
    Some(ContentLine {
        name,
        params,
        value,
    })
}

/// RFC list parameters (plus unknown extensions) may carry repeated members.
fn param_is_list(key: &str) -> bool {
    !matches!(
        key,
        "ALTREP"
            | "CN"
            | "CUTYPE"
            | "DIR"
            | "ENCODING"
            | "FMTTYPE"
            | "FBTYPE"
            | "LANGUAGE"
            | "PARTSTAT"
            | "RANGE"
            | "RELATED"
            | "RELTYPE"
            | "ROLE"
            | "RSVP"
            | "SENT-BY"
            | "TZID"
            | "VALUE"
            | "EMAIL"
            | "LABEL"
    )
}

/// Split on a delimiter outside quoted-string values. An open quote makes the
/// content line malformed. RFC 5545 quoted-string does not use backslash
/// escaping; RFC 6868 caret encoding represents quote characters instead.
fn split_outside_quotes(input: &str, delimiter: char) -> Option<Vec<&str>> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    for (i, c) in input.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            c if c == delimiter && !in_quotes => {
                pieces.push(&input[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    if in_quotes {
        return None;
    }
    pieces.push(&input[start..]);
    Some(pieces)
}

/// Parse one RFC 5545 paramtext or quoted-string and decode RFC 6868 escapes.
fn decode_param_value(value: &str) -> Option<String> {
    let value = if let Some(inner) = value.strip_prefix('"') {
        inner.strip_suffix('"')?
    } else {
        if value.contains('"') {
            return None;
        }
        value
    };
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '^' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some('\'') => out.push('"'),
            Some('^') => out.push('^'),
            Some(other) => {
                out.push('^');
                out.push(other);
            }
            None => out.push('^'),
        }
    }
    Some(out)
}

/// Known RFC 5545 TEXT properties, plus the common calendar name/description
/// extensions, whose values receive TEXT unescaping. URI, CAL-ADDRESS,
/// date/time, recurrence, status, and other extension values are retained
/// byte-for-byte.
fn is_text_property(name: &str) -> bool {
    matches!(
        name,
        "UID"
            | "SUMMARY"
            | "DESCRIPTION"
            | "LOCATION"
            | "CATEGORIES"
            | "COMMENT"
            | "CONTACT"
            | "RESOURCES"
            | "TZNAME"
            | "X-WR-CALNAME"
            | "X-WR-CALDESC"
    )
}

/// Undo RFC 5545 TEXT escaping (`\n`, `\,`, `\;`, `\\`).
pub fn unescape(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// Apply RFC 5545 TEXT escaping.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out
}

/// Turn a DTSTART/DTEND-style line into an [`EventTime`].
///
/// `VALUE=DATE` and a bare `YYYYMMDD` are floating dates; a trailing `Z` is
/// UTC; a `TZID=` parameter names the zone; anything else is floating local
/// time, which we anchor to the caller's `default_zone`.
pub fn parse_time(line: &ContentLine, default_zone: &str) -> Option<EventTime> {
    let v = line.value.trim();
    let is_date = line.param("VALUE") == Some("DATE") || !v.contains('T');
    if is_date {
        return NaiveDate::parse_from_str(v, "%Y%m%d")
            .ok()
            .map(|date| EventTime::Date { date });
    }
    let local = parse_ics_datetime(v)?;
    if v.ends_with('Z') {
        return Some(EventTime::Instant {
            at: chrono::DateTime::from_naive_utc_and_offset(local, chrono::Utc),
        });
    }
    let zone = line.param("TZID").unwrap_or(default_zone);
    Some(EventTime::Zoned {
        local,
        zone: TzRef::new(zone),
    })
}

/// Parse a whole `.ics` document into events.
///
/// `default_zone` anchors floating times that name no `TZID`. Components other
/// than `VEVENT` (todos, journals, timezone definitions) are skipped.
///
/// A convenience for fixtures and tests: it meters against a private pool at
/// the default budget and returns nothing on overflow. Every production source
/// parses through [`parse_ics_admitted`] with its account's meter instead.
pub fn parse_ics(input: &str, default_zone: &str) -> Vec<CalEvent> {
    let mut meter = AdmissionMeter::isolated(AdmissionBudget::default());
    let mut out = Vec::new();
    match parse_ics_admitted(input, default_zone, &mut meter, &mut out) {
        Ok(()) => out,
        Err(_) => Vec::new(),
    }
}

/// Retained VEVENT properties. Anything else is dropped by [`Builder::property`],
/// so an oversized line naming it can be skipped without being unfolded.
fn is_retained_property(name: &str) -> bool {
    matches!(
        name,
        "UID"
            | "SUMMARY"
            | "DESCRIPTION"
            | "LOCATION"
            | "URL"
            | "CATEGORIES"
            | "ORGANIZER"
            | "STATUS"
            | "TRANSP"
            | "DTSTART"
            | "RECURRENCE-ID"
            | "DTEND"
            | "DURATION"
            | "RRULE"
            | "RDATE"
            | "EXDATE"
            | "LAST-MODIFIED"
            | "DTSTAMP"
            | "SEQUENCE"
    ) || name.starts_with("X-")
}

/// Parse `input` into `out`, charging `meter` for everything retained.
///
/// Admission happens *during* parsing: each logical line is sized before it is
/// unfolded, each retained value is charged before it is stored, and each event
/// is admitted as a record before its [`CalEvent`] is built. Overflow returns
/// the typed error at that point — `out` then holds a prefix the caller must
/// discard, never publish.
pub fn parse_ics_admitted(
    input: &str,
    default_zone: &str,
    meter: &mut AdmissionMeter,
    out: &mut Vec<CalEvent>,
) -> Result<(), AdmissionError> {
    parse_ics_window(input, default_zone, None, meter, out)
}

/// [`parse_ics_admitted`], admitting only events that can occur within
/// `window` (inclusive dates, with two days of slack each side for zones).
///
/// A whole-document feed (a subscribed or local `.ics`) routinely carries
/// years of history. Counting all of it against `max_events` would refuse
/// calendars whose relevant part is small, so events that provably cannot
/// touch the window — a one-off that ends before it or starts after it, a
/// series whose `UNTIL` (plus the event's own length) ends before it — are
/// parsed, released, and not admitted. Anything that might reach the window
/// (a `COUNT` or open-ended rule, an RDATE inside it) is admitted.
///
/// A detached recurrence override is also admitted when its original
/// occurrence (its `RECURRENCE-ID`, extended by the series' length) could
/// intersect the window, even if the override itself moves outside it: it is
/// the only record that suppresses the original occurrence. Such an override
/// counts against the admission budget like any other event and is still
/// returned when its destination window is requested.
pub fn parse_ics_window(
    input: &str,
    default_zone: &str,
    window: Option<(NaiveDate, NaiveDate)>,
    meter: &mut AdmissionMeter,
    out: &mut Vec<CalEvent>,
) -> Result<(), AdmissionError> {
    parse_ics_window_checked(input, default_zone, window, meter, out, || Ok(()))
}

/// The windowed parser with a cooperative check between logical content
/// lines. Blocking sources use this to enforce their total deadline even for
/// one large document; ordinary callers use [`parse_ics_window`].
pub fn parse_ics_window_checked(
    input: &str,
    default_zone: &str,
    window: Option<(NaiveDate, NaiveDate)>,
    meter: &mut AdmissionMeter,
    out: &mut Vec<CalEvent>,
    check: impl FnMut() -> Result<(), AdmissionError>,
) -> Result<(), AdmissionError> {
    parse_ics_window_reported(
        input,
        default_zone,
        window,
        meter,
        out,
        check,
        &mut IcsReport::default(),
    )
}

/// Windowed parser that reports bounded structural and per-event diagnostics.
/// Existing lenient entry points retain their historical output behavior.
pub fn parse_ics_window_reported(
    input: &str,
    default_zone: &str,
    window: Option<(NaiveDate, NaiveDate)>,
    meter: &mut AdmissionMeter,
    out: &mut Vec<CalEvent>,
    mut check: impl FnMut() -> Result<(), AdmissionError>,
    report: &mut IcsReport,
) -> Result<(), AdmissionError> {
    report.diagnostics.clear();
    report.overflow = 0;
    report.document_failure = false;
    report.cancelled.clear();
    report.cancellations.clear();
    let first = out.len();
    let mut revisions: Vec<ComponentRevision> = Vec::new();
    let mut scratch = meter.scratch_lease();
    let (timezone_bindings, master_spans) =
        prescan_timezones(input, &mut check, report, window.is_some())?;
    let mut timezone_matches = BTreeMap::new();
    let mut cur: Option<Builder> = None;
    let mut components: Vec<ComponentName> = Vec::new();
    let mut event_depth: Option<usize> = None;
    let mut cal_name = String::new();
    let mut saw_calendar = false;
    let mut closed_calendar = false;

    for raw in LogicalLines::new(input) {
        check()?;
        if raw.len() > MAX_LINE_BYTES {
            // Classify from the first physical line without unfolding.
            let hint = raw.name_hint();
            let in_event = cur.is_some();
            let in_alarm = event_depth.is_some_and(|depth| {
                components.len() > depth
                    && components
                        .last()
                        .is_some_and(|part| matches!(part, ComponentName::Alarm))
            });
            let retained = match hint.as_deref() {
                _ if !in_event => hint.as_deref() == Some("X-WR-CALNAME"),
                // Inside an event, a line whose name is itself folded can't be
                // classified, and an oversized BEGIN/END would desynchronize
                // the component stack if skipped — refuse rather than guess.
                None | Some("BEGIN") | Some("END") => true,
                Some(n) if event_depth.is_none_or(|depth| components.len() <= depth) => {
                    is_retained_property(n)
                }
                Some(n) => in_alarm && n == "TRIGGER",
            };
            if retained {
                return Err(AdmissionError::new(if in_event {
                    AdmissionLimit::EventBytes
                } else {
                    AdmissionLimit::LineBytes
                }));
            }
            // Not a value we keep: skip it without allocating.
            continue;
        }
        let text = raw.text();
        if text.trim().is_empty() {
            continue;
        }
        let Some(line) = parse_line(&text) else {
            if !components.is_empty() {
                report.record(IcsDiagnostic::MalformedLine);
                if let Some(builder) = cur.as_mut()
                    && event_depth.is_some_and(|depth| components.len() == depth)
                    && raw.name_hint().as_deref().is_some_and(is_shape_property)
                {
                    builder.quarantined = true;
                }
            }
            continue;
        };
        match line.name.as_str() {
            "BEGIN" => {
                let component = ComponentName::parse(&line.value);
                let depth_exceeded = if cur.is_some() && !matches!(component, ComponentName::Event)
                {
                    event_depth.is_some_and(|depth| {
                        components.len().saturating_sub(depth) >= MAX_COMPONENT_DEPTH
                    })
                } else {
                    components.len() >= MAX_COMPONENT_DEPTH
                };
                if depth_exceeded {
                    report.record(IcsDiagnostic::Truncated);
                    return Err(AdmissionError::new(AdmissionLimit::Nesting));
                }
                if matches!(component, ComponentName::Calendar) {
                    saw_calendar = true;
                }
                if matches!(component, ComponentName::Event) {
                    if cur.is_some() {
                        report.record(IcsDiagnostic::NestedEvent);
                    }
                    meter.begin_event();
                    meter.charge_event(2 * std::mem::size_of::<CalEvent>(), 0)?;
                    cur = Some(Builder::default());
                    event_depth = Some(components.len() + 1);
                }
                components.push(component);
                if matches!(component, ComponentName::Event) {
                    continue;
                }
                if cur.is_some() {
                    continue;
                }
            }
            "END" => {
                let matching_depth = components
                    .iter()
                    .rposition(|component| component.matches(&line.value));
                let matched = matching_depth.is_some();
                if !matched {
                    report.record(IcsDiagnostic::MismatchedEnd);
                }
                let ending_event = line.value.eq_ignore_ascii_case("VEVENT");
                if ending_event && event_depth.is_some_and(|depth| components.len() > depth) {
                    report.record(IcsDiagnostic::UnclosedChild);
                }
                if ending_event {
                    if let Some(depth) = event_depth {
                        components.truncate(depth.saturating_sub(1));
                    } else if let Some(depth) = matching_depth {
                        components.truncate(depth);
                    }
                    event_depth = None;
                    let ended = cur.take().map(|mut builder| {
                        builder.adopt_cancelled_override();
                        builder
                    });
                    if let Some(builder) = ended.as_ref()
                        && !builder.quarantined
                        && !builder.uid.trim().is_empty()
                        && (builder.start.is_some() || builder.is_series_tombstone())
                    {
                        let revision_bytes = std::mem::size_of::<ComponentRevision>()
                            + builder.uid.len()
                            + builder
                                .recurrence_id
                                .as_ref()
                                .map(event_time_owned_bytes)
                                .unwrap_or(0);
                        let revision_bytes = revision_bytes
                            .checked_mul(2)
                            .ok_or(AdmissionError::new(AdmissionLimit::Arithmetic))?;
                        if let Err(error) = scratch.reserve(0, revision_bytes) {
                            // The ended event will not be retained either.
                            meter.abandon_event();
                            return Err(error);
                        }
                        revisions.push(ComponentRevision {
                            cancellation: IcsCancellation {
                                uid: builder.uid.clone(),
                                recurrence_id: builder.recurrence_id.clone(),
                                sequence: builder.sequence,
                            },
                            cancelled: builder.status == Some(EventStatus::Cancelled),
                            bodyless_master: builder.is_series_tombstone(),
                        });
                    }
                    match ended {
                        Some(b) if b.quarantined => {
                            report.record(IcsDiagnostic::InvalidEvent);
                            meter.abandon_event();
                        }
                        Some(b) if b.is_series_tombstone() => {
                            meter.charge_event(b.uid.len(), 0)?;
                            meter.admit_event()?;
                        }
                        Some(b) if b.start.is_none() => {
                            report.record(IcsDiagnostic::EventWithoutStart);
                            meter.abandon_event();
                        }
                        Some(b)
                            if window.is_some_and(|w| {
                                !b.may_occur_in(w, default_zone, &master_spans)
                            }) =>
                        {
                            meter.abandon_event();
                        }
                        Some(b) if b.start.is_some() => {
                            let extra =
                                cal_name.len() + if b.uid.is_empty() { ENTRY_OVERHEAD } else { 0 };
                            meter.charge_event(extra, 0)?;
                            meter.admit_event()?;
                            match b.finish(default_zone, report) {
                                Ok(Some(mut e)) => {
                                    e.calendar = cal_name.clone();
                                    out.push(e);
                                }
                                Ok(None) => report.record(IcsDiagnostic::InvalidEvent),
                                Err(defect) => {
                                    // Keep the quarantine count when only one slot remains;
                                    // the more specific rejection reason is optional.
                                    report.record(IcsDiagnostic::InvalidEvent);
                                    report.record(IcsDiagnostic::RejectedEvent(defect));
                                }
                            }
                        }
                        Some(_) => {
                            report.record(IcsDiagnostic::EventWithoutStart);
                            meter.abandon_event();
                        }
                        None => meter.abandon_event(),
                    }
                    continue;
                }
                if let Some(depth) = matching_depth {
                    if matches!(components[depth], ComponentName::Calendar)
                        && line.value.eq_ignore_ascii_case("VCALENDAR")
                    {
                        closed_calendar = true;
                    }
                    components.truncate(depth);
                }
                continue;
            }
            _ => {}
        }
        if line.name == "X-WR-CALNAME" && cur.is_none() {
            cal_name = line.value;
            continue;
        }
        let Some(b) = cur.as_mut() else { continue };
        let child_components = event_depth.is_some_and(|depth| components.len() > depth);
        if child_components {
            let in_alarm = event_depth.is_some_and(|depth| {
                components.len() > depth
                    && components
                        .last()
                        .is_some_and(|part| matches!(part, ComponentName::Alarm))
            });
            if in_alarm && line.name == "TRIGGER" {
                let related = line.param("RELATED").map(str::to_ascii_uppercase);
                match related.as_deref() {
                    None | Some("START") => {
                        b.reminder_supplied = true;
                        if let Some(mins) = parse_trigger_minutes(&line.value) {
                            meter.charge_event(ENTRY_OVERHEAD, 1)?;
                            b.reminders.push(Reminder {
                                minutes_before: mins,
                            });
                        } else {
                            meter.charge_event(ENTRY_OVERHEAD, 1)?;
                        }
                    }
                    Some("END") => {
                        b.reminder_supplied = true;
                        if let Some(mins) = parse_trigger_minutes(&line.value) {
                            meter.charge_event(ENTRY_OVERHEAD, 1)?;
                            b.end_reminders.push(mins);
                        } else {
                            meter.charge_event(ENTRY_OVERHEAD, 1)?;
                        }
                    }
                    Some(_) => {}
                }
            }
            continue;
        }
        b.property(
            &line,
            meter,
            report,
            &timezone_bindings,
            &mut timezone_matches,
            default_zone,
        )?;
    }
    if cur.is_some() || !components.is_empty() {
        report.record(IcsDiagnostic::Truncated);
        if components
            .iter()
            .any(|part| !matches!(part, ComponentName::Calendar | ComponentName::Event))
        {
            report.record(IcsDiagnostic::UnclosedChild);
        }
    }
    // Report absent envelopes, and calendars that began but never closed.
    if !saw_calendar || !closed_calendar {
        report.record(IcsDiagnostic::MissingEnvelope);
    }
    let mut newest = BTreeMap::new();
    for event in &out[first..] {
        scratch.reserve(0, index_entry_bytes(&event.uid)?)?;
        let sequence = event.sequence.unwrap_or(0);
        let key = (event.uid.clone(), event.recurrence_key());
        newest
            .entry(key)
            .and_modify(|current: &mut u32| *current = (*current).max(sequence))
            .or_insert(sequence);
    }
    let mut retained = out.split_off(first);
    for event in &retained {
        scratch.reserve(0, index_entry_bytes(&event.uid)?)?;
    }
    retained.retain(|event| {
        let sequence = event.sequence.unwrap_or(0);
        newest
            .get(&(event.uid.clone(), event.recurrence_key()))
            .is_some_and(|maximum| sequence >= *maximum)
    });
    let mut newest_revision_by_key = BTreeMap::new();
    let mut newest_event_by_uid = BTreeMap::new();
    let mut newest_bodyless_master_by_uid = BTreeMap::new();
    for revision in &revisions {
        // The revision key/uid maps below, the bodyless-cancellation set, and
        // the cancellation-report lookup each clone this revision's identity.
        let index_bytes = index_entry_bytes(&revision.cancellation.uid)?
            .checked_mul(4)
            .ok_or(AdmissionError::new(AdmissionLimit::Arithmetic))?;
        scratch.reserve(0, index_bytes)?;
        let sequence = revision.cancellation.sequence.unwrap_or(0);
        let key = (
            revision.cancellation.uid.clone(),
            revision
                .cancellation
                .recurrence_id
                .as_ref()
                .map(ics_key)
                .unwrap_or_default(),
        );
        newest_revision_by_key
            .entry(key)
            .and_modify(|current: &mut u32| *current = (*current).max(sequence))
            .or_insert(sequence);
        if !revision.bodyless_master {
            newest_event_by_uid
                .entry(revision.cancellation.uid.clone())
                .and_modify(|current: &mut u32| *current = (*current).max(sequence))
                .or_insert(sequence);
        } else {
            newest_bodyless_master_by_uid
                .entry(revision.cancellation.uid.clone())
                .and_modify(|current: &mut u32| *current = (*current).max(sequence))
                .or_insert(sequence);
        }
    }
    let cancelled: BTreeSet<_> = newest_bodyless_master_by_uid
        .iter()
        .filter_map(|(uid, sequence)| {
            newest_event_by_uid
                .get(uid)
                .is_none_or(|newest| *newest <= *sequence)
                .then_some(uid.clone())
        })
        .collect();
    report.cancelled.extend(cancelled.iter().cloned());
    retained.retain(|event| !cancelled.contains(&event.uid));
    let report_cancellations: Vec<&IcsCancellation> = revisions
        .iter()
        .filter(|revision| {
            revision.cancelled
                && (!revision.bodyless_master || cancelled.contains(&revision.cancellation.uid))
                && newest_revision_by_key
                    .get(&(
                        revision.cancellation.uid.clone(),
                        revision
                            .cancellation
                            .recurrence_id
                            .as_ref()
                            .map(ics_key)
                            .unwrap_or_default(),
                    ))
                    .is_some_and(|newest| *newest == revision.cancellation.sequence.unwrap_or(0))
        })
        .map(|revision| &revision.cancellation)
        .collect();
    for cancellation in report_cancellations {
        let owned_bytes = std::mem::size_of::<IcsCancellation>()
            + cancellation.uid.len()
            + cancellation
                .recurrence_id
                .as_ref()
                .map(event_time_owned_bytes)
                .unwrap_or(0);
        meter.charge_retained(owned_bytes)?;
        report.cancellations.push(IcsCancellation {
            uid: cancellation.uid.clone(),
            recurrence_id: cancellation.recurrence_id.clone(),
            sequence: cancellation.sequence,
        });
    }
    out.extend(retained);
    // A document that ends mid-event keeps nothing of it, as before.
    meter.abandon_event();
    Ok(())
}

const MAX_TIMEZONE_BINDINGS: usize = 64;
const MAX_TZID_BYTES: usize = 128;
const MAX_TIMEZONE_MATCHES: usize = 128;

#[derive(Debug, Clone)]
enum TimezoneBinding {
    Iana(String),
    Rules(VtzRules),
    Unmapped,
}

#[derive(Default)]
struct RawObservance {
    dtstart: Option<String>,
    offset_from: Option<String>,
    offset_to: Option<String>,
    rrule: Option<String>,
    has_rdate: bool,
    duplicate: bool,
}

const MAX_MASTER_SPANS: usize = 1024;
const MAX_MASTER_SPAN_UID_BYTES: usize = 256;
const MAX_MASTER_SPAN_BYTES: usize = 128 * 1024;

#[derive(Default)]
struct RawEventSpan {
    uid: Option<String>,
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
    duration_days: Option<i64>,
    has_recurrence_id: bool,
    has_recurrence: bool,
}

/// Bind at most 64 VTIMEZONE definitions. Definitions beyond the cap, names
/// over 128 bytes, and oversized lines inside a definition are skipped and
/// reported as unmapped timezone metadata without failing the document.
///
/// When `collect_master_spans` is set, also remember each recurring master's
/// occurrence length by UID (bounded) so window admission can recognise a
/// detached override whose original occurrence reaches into the window.
#[allow(clippy::type_complexity)]
fn prescan_timezones(
    input: &str,
    check: &mut impl FnMut() -> Result<(), AdmissionError>,
    report: &mut IcsReport,
    collect_master_spans: bool,
) -> Result<(BTreeMap<String, TimezoneBinding>, BTreeMap<String, i64>), AdmissionError> {
    let mut bindings = BTreeMap::new();
    let mut master_spans: BTreeMap<String, i64> = BTreeMap::new();
    let mut master_span_bytes = 0usize;
    let mut event_span: Option<RawEventSpan> = None;
    let mut event_span_depth = None;
    let mut stack = Vec::new();
    let mut timezone_depth = None;
    let mut definition: Option<(String, Option<String>, Vec<super::tz::VtzObservance>, bool)> =
        None;
    let mut observance_depth = None;
    let mut observance: Option<RawObservance> = None;
    for raw in LogicalLines::new(input) {
        check()?;
        if raw.len() > MAX_LINE_BYTES {
            if timezone_depth.is_some() {
                report.record(IcsDiagnostic::UnmappedTimeZone);
                if let Some((_, _, _, invalid)) = definition.as_mut() {
                    *invalid = true;
                }
            }
            continue;
        }
        let text = raw.text();
        let Some(line) = parse_line(&text) else {
            continue;
        };
        if let Some(span) = event_span.as_mut()
            && event_span_depth == Some(stack.len())
        {
            match line.name.as_str() {
                "UID" if span.uid.is_none() && line.value.len() <= MAX_MASTER_SPAN_UID_BYTES => {
                    span.uid = Some(line.value.clone());
                }
                "DTSTART" if span.start.is_none() => {
                    span.start = parse_time(&line, "").as_ref().map(day_of);
                }
                "DTEND" if span.end.is_none() => {
                    span.end = parse_time(&line, "").as_ref().map(day_of);
                }
                "DURATION" if span.duration_days.is_none() => {
                    span.duration_days = parse_duration(&line.value).map(|d| d.num_days().max(0));
                }
                "RECURRENCE-ID" => span.has_recurrence_id = true,
                "RRULE" | "RDATE" => span.has_recurrence = true,
                _ => {}
            }
        }
        match line.name.as_str() {
            "BEGIN" => {
                let component = ComponentName::parse(&line.value);
                let pushed = stack.len() < MAX_COMPONENT_DEPTH;
                if pushed {
                    stack.push(component);
                }
                if pushed
                    && collect_master_spans
                    && matches!(component, ComponentName::Event)
                    && event_span_depth.is_none()
                    && timezone_depth.is_none()
                {
                    event_span_depth = Some(stack.len());
                    event_span = Some(RawEventSpan::default());
                }
                if pushed && matches!(component, ComponentName::Timezone) {
                    timezone_depth = Some(stack.len());
                    definition = Some((String::new(), None, Vec::new(), false));
                } else if timezone_depth.is_some()
                    && pushed
                    && stack.len() == timezone_depth.unwrap_or_default() + 1
                    && matches!(
                        line.value.to_ascii_uppercase().as_str(),
                        "STANDARD" | "DAYLIGHT"
                    )
                {
                    observance_depth = Some(stack.len());
                    observance = Some(RawObservance::default());
                }
            }
            "END" => {
                if event_span_depth == Some(stack.len())
                    && line.value.eq_ignore_ascii_case("VEVENT")
                {
                    event_span_depth = None;
                    if let Some(raw) = event_span.take()
                        && collect_master_spans
                        && raw.has_recurrence
                        && !raw.has_recurrence_id
                        && let Some(start) = raw.start
                    {
                        let span = raw.end.map_or_else(
                            || raw.duration_days.unwrap_or(0).max(0) + 1,
                            |end| (end - start).num_days().max(0),
                        );
                        if let Some(uid) = raw.uid {
                            if let Some(current) = master_spans.get_mut(&uid) {
                                if span > *current {
                                    *current = span;
                                }
                            } else if master_spans.len() < MAX_MASTER_SPANS
                                && master_span_bytes.saturating_add(uid.len())
                                    <= MAX_MASTER_SPAN_BYTES
                            {
                                master_span_bytes += uid.len();
                                master_spans.insert(uid, span);
                            }
                        }
                    }
                }
                let ending_timezone = line.value.eq_ignore_ascii_case("VTIMEZONE");
                if ending_timezone {
                    if observance.take().is_some()
                        && let Some((_, _, _, invalid)) = definition.as_mut()
                    {
                        *invalid = true;
                    }
                    observance_depth = None;
                    if let (Some((tzid, location, rules, invalid)), Some(_)) =
                        (definition.take(), timezone_depth)
                    {
                        if !tzid.is_empty() && tzid.len() <= MAX_TZID_BYTES {
                            if bindings.len() < MAX_TIMEZONE_BINDINGS {
                                let canonical = resolve_tzid(&tzid)
                                    .or_else(|| location.as_deref().and_then(resolve_tzid))
                                    .map(|zone| zone.name().to_string());
                                let binding = if let Some(name) = canonical {
                                    TimezoneBinding::Iana(name)
                                } else if !invalid && let Some(rules) = VtzRules::new(rules) {
                                    TimezoneBinding::Rules(rules)
                                } else {
                                    report.record(IcsDiagnostic::UnmappedTimeZone);
                                    TimezoneBinding::Unmapped
                                };
                                bindings.entry(tzid).or_insert(binding);
                            } else {
                                report.record(IcsDiagnostic::UnmappedTimeZone);
                            }
                        } else {
                            report.record(IcsDiagnostic::UnmappedTimeZone);
                        }
                    }
                    timezone_depth = None;
                } else if observance_depth == Some(stack.len()) {
                    if let (Some(raw), Some((_, _, rules, invalid))) =
                        (observance.take(), definition.as_mut())
                    {
                        match (raw.dtstart, raw.offset_from, raw.offset_to) {
                            (Some(start), Some(from), Some(to)) => {
                                if !raw.duplicate
                                    && let Some(rule) = VtzRules::observance(
                                        &start,
                                        &from,
                                        &to,
                                        raw.rrule.as_deref(),
                                        raw.has_rdate,
                                    )
                                {
                                    if rules.len() < 8 {
                                        rules.push(rule);
                                    } else {
                                        *invalid = true;
                                    }
                                } else {
                                    *invalid = true;
                                }
                            }
                            _ => *invalid = true,
                        }
                    }
                    observance_depth = None;
                }
                if let Some(depth) = stack.iter().rposition(|part| part.matches(&line.value)) {
                    stack.truncate(depth);
                }
            }
            "TZID" | "X-LIC-LOCATION" => {
                if timezone_depth == Some(stack.len())
                    && let Some((tzid, location, _, _)) = &mut definition
                {
                    if line.value.len() > MAX_TZID_BYTES {
                        report.record(IcsDiagnostic::UnmappedTimeZone);
                    } else if line.name == "TZID" {
                        if tzid.is_empty() {
                            *tzid = line.value;
                        }
                    } else if location.is_none() {
                        *location = Some(line.value);
                    }
                }
            }
            "DTSTART" | "TZOFFSETFROM" | "TZOFFSETTO" | "RRULE" | "RDATE" => {
                if observance_depth == Some(stack.len())
                    && let Some(raw) = observance.as_mut()
                {
                    match line.name.as_str() {
                        "DTSTART" if raw.dtstart.is_none() => raw.dtstart = Some(line.value),
                        "DTSTART" => raw.duplicate = true,
                        "TZOFFSETFROM" if raw.offset_from.is_none() => {
                            raw.offset_from = Some(line.value)
                        }
                        "TZOFFSETFROM" => raw.duplicate = true,
                        "TZOFFSETTO" if raw.offset_to.is_none() => raw.offset_to = Some(line.value),
                        "TZOFFSETTO" => raw.duplicate = true,
                        "RRULE" if raw.rrule.is_none() => raw.rrule = Some(line.value),
                        "RRULE" => raw.duplicate = true,
                        "RDATE" => raw.has_rdate = true,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Ok((bindings, master_spans))
}

/// `-PT15M` / `-PT1H` / `-P1D` → minutes before. A positive (after-start)
/// trigger has no meaning for a reminder here and is dropped.
pub fn parse_trigger_minutes(v: &str) -> Option<u32> {
    let duration = parse_duration(v)?;
    let seconds = duration.num_seconds();
    if seconds >= 0 {
        return None;
    }
    // Sub-minute reminder lead times round down to "now". The checked shared
    // duration parser rejects malformed forms such as `-P` and preserves `S`.
    u32::try_from(seconds.checked_neg()? / 60).ok()
}

/// Accumulates one VEVENT's properties.
#[derive(Default)]
struct Builder {
    uid: String,
    summary: String,
    description: String,
    location: String,
    url: String,
    status: Option<EventStatus>,
    transp: Option<Busy>,
    start: Option<EventTime>,
    recurrence_id: Option<EventTime>,
    end: Option<EventTime>,
    duration: Option<chrono::Duration>,
    duration_seen: bool,
    rrules: Vec<RRule>,
    rdates: Vec<EventTime>,
    exdates: Vec<EventTime>,
    reminders: Vec<Reminder>,
    reminder_supplied: bool,
    end_reminders: Vec<u32>,
    organizer: String,
    categories: String,
    /// `LAST-MODIFIED`, the event's own modification time; preferred.
    last_modified: Option<i64>,
    /// `DTSTAMP`, the export time; only a fallback when `LAST-MODIFIED` is
    /// absent, since feeds such as Google Calendar refresh it on every fetch.
    dtstamp: Option<i64>,
    sequence: Option<u32>,
    extra: BTreeMap<String, String>,
    seen_singletons: BTreeSet<&'static str>,
    quarantined: bool,
}

fn is_shape_property(name: &str) -> bool {
    matches!(
        name,
        "DTSTART" | "RECURRENCE-ID" | "DTEND" | "DURATION" | "RRULE" | "RDATE" | "EXDATE" | "UID"
    )
}

fn singleton_property(name: &str) -> Option<&'static str> {
    match name {
        "UID" => Some("UID"),
        "SUMMARY" => Some("SUMMARY"),
        "DESCRIPTION" => Some("DESCRIPTION"),
        "LOCATION" => Some("LOCATION"),
        "URL" => Some("URL"),
        "STATUS" => Some("STATUS"),
        "TRANSP" => Some("TRANSP"),
        "DTSTART" => Some("DTSTART"),
        "RECURRENCE-ID" => Some("RECURRENCE-ID"),
        "DTEND" => Some("DTEND"),
        "DURATION" => Some("DURATION"),
        "ORGANIZER" => Some("ORGANIZER"),
        "LAST-MODIFIED" => Some("LAST-MODIFIED"),
        "DTSTAMP" => Some("DTSTAMP"),
        "SEQUENCE" => Some("SEQUENCE"),
        _ => None,
    }
}

/// The calendar date a time falls on (its local date; UTC for an instant).
fn day_of(t: &EventTime) -> NaiveDate {
    match t {
        EventTime::Date { date } => *date,
        EventTime::Zoned { local, .. } => local.date(),
        EventTime::Instant { at } => at.date_naive(),
    }
}

impl Builder {
    fn adopt_cancelled_override(&mut self) {
        if !self.quarantined
            && self.start.is_none()
            && self.end.is_none()
            && !self.duration_seen
            && self.status == Some(EventStatus::Cancelled)
            && !self.uid.is_empty()
            && let Some(recurrence_id) = self.recurrence_id.clone()
        {
            self.start = Some(recurrence_id);
        }
    }

    fn is_series_tombstone(&self) -> bool {
        !self.quarantined
            && self.start.is_none()
            && self.end.is_none()
            && !self.duration_seen
            && self.status == Some(EventStatus::Cancelled)
            && !self.uid.is_empty()
            && self.recurrence_id.is_none()
    }

    /// Whether any occurrence of this event can touch `[from, to]`. Errs on
    /// the side of "yes": only provably-outside events are excluded.
    fn may_occur_in(
        &self,
        (from, to): (NaiveDate, NaiveDate),
        default_zone: &str,
        master_spans: &BTreeMap<String, i64>,
    ) -> bool {
        let Some(start) = self.start.as_ref().map(day_of) else {
            return false;
        };
        // Two days of slack each side: the same instant can land two calendar
        // days apart between the extreme zones (UTC+14 vs UTC-12), so a
        // narrower margin could exclude an event the expansion would place
        // inside the window.
        let slack = chrono::Duration::days(2);
        let lo = from.checked_sub_signed(slack).unwrap_or(NaiveDate::MIN);
        let hi = to.checked_add_signed(slack).unwrap_or(NaiveDate::MAX);
        // The event's own length in days, so a long occurrence that starts
        // before the window but ends inside it still counts.
        let end = self.end.as_ref().map(day_of).unwrap_or_else(|| {
            let extra = self.duration.map_or(0, |d| d.num_days()).max(0) + 1;
            start
                .checked_add_signed(
                    chrono::Duration::try_days(extra).unwrap_or(chrono::Duration::MAX),
                )
                .unwrap_or(NaiveDate::MAX)
        });
        let span = chrono::Duration::try_days((end - start).num_days().max(0))
            .unwrap_or(chrono::Duration::MAX);
        let reaches =
            |d: NaiveDate| d <= hi && d.checked_add_signed(span).unwrap_or(NaiveDate::MAX) >= lo;
        if self.rdates.iter().any(|t| reaches(day_of(t))) || reaches(start) {
            return true;
        }
        // An override is also the only record that its ORIGINAL slot no longer
        // holds the master's occurrence. Dropping one that was rescheduled out
        // of the window would let the expansion put the moved (or cancelled)
        // instance back at the time named by its RECURRENCE-ID. The original
        // instance can be as long as its master, not just the moved override.
        let master_days = master_spans.get(&self.uid).copied().unwrap_or(0);
        let master_span = chrono::Duration::try_days(master_days).unwrap_or(chrono::Duration::MAX);
        let suppression_span = if master_span > span {
            master_span
        } else {
            span
        };
        if self.recurrence_id.as_ref().map(day_of).is_some_and(|slot| {
            slot <= hi
                && slot
                    .checked_add_signed(suppression_span)
                    .unwrap_or(NaiveDate::MAX)
                    >= lo
        }) {
            return true;
        }
        if self.rrules.is_empty() || start > hi {
            return false;
        }
        // A rule only ends provably before the window through UNTIL.
        let home = default_zone
            .parse::<chrono_tz::Tz>()
            .unwrap_or(chrono_tz::UTC);
        // ICS admission quarantines unknown TZIDs before this window heuristic runs.
        let zone = self
            .start
            .as_ref()
            .and_then(|start| super::recur::series_zone(start, home));
        self.rrules.iter().any(|r| {
            super::recur::until_bound(r, zone)
                .is_none_or(|u| u.date().checked_add_signed(span).unwrap_or(NaiveDate::MAX) >= lo)
        })
    }

    /// Record one property, charging `meter` for what it retains first.
    fn property(
        &mut self,
        line: &ContentLine,
        meter: &mut AdmissionMeter,
        report: &mut IcsReport,
        timezone_bindings: &BTreeMap<String, TimezoneBinding>,
        timezone_matches: &mut BTreeMap<(String, i32), Option<chrono_tz::Tz>>,
        default_zone: &str,
    ) -> Result<(), AdmissionError> {
        let mut normalized;
        let line = if matches!(
            line.name.as_str(),
            "DTSTART" | "DTEND" | "RECURRENCE-ID" | "RDATE" | "EXDATE"
        ) && let Some(tzid) = line.param("TZID").map(str::to_string)
            && !tzid.is_empty()
        {
            match timezone_bindings.get(&tzid) {
                Some(TimezoneBinding::Iana(name)) => {
                    normalized = line.clone();
                    normalized.set_param("TZID", name.clone());
                    &normalized
                }
                Some(TimezoneBinding::Rules(rules)) => {
                    let year = line
                        .value
                        .split(',')
                        .next()
                        .and_then(parse_ics_datetime)
                        .map(|d| d.year());
                    let matched = year.and_then(|year| {
                        let key = (tzid.clone(), year);
                        if let Some(zone) = timezone_matches.get(&key) {
                            return *zone;
                        }
                        if timezone_matches.len() >= MAX_TIMEZONE_MATCHES {
                            return None;
                        }
                        let zone = rules.match_zone(year, resolve_zone(default_zone));
                        timezone_matches.insert(key, zone);
                        zone
                    });
                    if let Some(zone) = matched {
                        normalized = line.clone();
                        normalized.set_param("TZID", zone.name().to_string());
                        &normalized
                    } else {
                        self.quarantined = true;
                        report.record(IcsDiagnostic::UnknownTimeZone);
                        line
                    }
                }
                Some(TimezoneBinding::Unmapped) => {
                    self.quarantined = true;
                    report.record(IcsDiagnostic::UnknownTimeZone);
                    line
                }
                None => match resolve_tzid(&tzid) {
                    Some(zone) => {
                        normalized = line.clone();
                        normalized.set_param("TZID", zone.name().to_string());
                        &normalized
                    }
                    None => {
                        self.quarantined = true;
                        report.record(IcsDiagnostic::UnknownTimeZone);
                        line
                    }
                },
            }
        } else {
            line
        };
        let text = line.value.len() + ENTRY_OVERHEAD;
        let tz = line.param("TZID").map_or(0, str::len);
        if let Some(name) = singleton_property(&line.name)
            && !self.seen_singletons.insert(name)
        {
            report.record(IcsDiagnostic::DuplicateProperty(name));
            if matches!(
                name,
                "UID" | "DTSTART" | "RECURRENCE-ID" | "DTEND" | "DURATION"
            ) {
                self.quarantined = true;
            }
        }
        match line.name.as_str() {
            "UID" => {
                meter.charge_event(text, 0)?;
                self.uid = line.value.clone();
            }
            "SUMMARY" => {
                meter.charge_event(text, 0)?;
                self.summary = line.value.clone();
            }
            "DESCRIPTION" => {
                meter.charge_event(text, 0)?;
                self.description = line.value.clone();
            }
            "LOCATION" => {
                meter.charge_event(text, 0)?;
                self.location = line.value.clone();
            }
            "URL" => {
                meter.charge_event(text, 0)?;
                self.url = line.value.clone();
            }
            "CATEGORIES" => {
                meter.charge_event(text, 0)?;
                self.categories = line.value.clone();
            }
            "ORGANIZER" => {
                meter.charge_event(text, 0)?;
                // URI schemes are case-insensitive: Exchange emits `MAILTO:`.
                let value = line.value.trim();
                self.organizer = match value.get(..7) {
                    Some(scheme) if scheme.eq_ignore_ascii_case("mailto:") => {
                        value[7..].to_string()
                    }
                    _ => line.value.clone(),
                }
            }
            "STATUS" => {
                self.status = match line.value.trim().to_ascii_uppercase().as_str() {
                    "TENTATIVE" => Some(EventStatus::Tentative),
                    "CANCELLED" => Some(EventStatus::Cancelled),
                    "CONFIRMED" => Some(EventStatus::Confirmed),
                    _ => {
                        report.record(IcsDiagnostic::InvalidEvent);
                        Some(EventStatus::Confirmed)
                    }
                }
            }
            "SEQUENCE" => match line.value.trim().parse::<u32>() {
                Ok(sequence) => self.sequence = Some(sequence),
                Err(_) => {
                    self.sequence = None;
                    report.record(IcsDiagnostic::InvalidEvent);
                }
            },
            "TRANSP" => {
                self.transp = match line.value.trim().to_ascii_uppercase().as_str() {
                    "TRANSPARENT" => Some(Busy::Free),
                    "OPAQUE" => Some(Busy::Busy),
                    _ => {
                        report.record(IcsDiagnostic::InvalidEvent);
                        None
                    }
                }
            }
            "DTSTART" => {
                meter.charge_event(tz + ENTRY_OVERHEAD, 0)?;
                self.start = parse_time(line, "");
                if self.start.is_none() {
                    report.record(IcsDiagnostic::InvalidEvent);
                }
            }
            "RECURRENCE-ID" => {
                meter.charge_event(tz + ENTRY_OVERHEAD, 0)?;
                self.recurrence_id = parse_time(line, "");
                if self.recurrence_id.is_none() {
                    self.quarantined = true;
                }
            }
            "DTEND" => {
                meter.charge_event(tz + ENTRY_OVERHEAD, 0)?;
                self.end = parse_time(line, "");
                if self.end.is_none() {
                    self.quarantined = true;
                }
            }
            "DURATION" => {
                self.duration_seen = true;
                self.duration = parse_duration(&line.value);
                if self.duration.is_none() {
                    self.quarantined = true;
                }
            }
            "RRULE" => {
                // A rule's BY* lists are at most one entry per comma, each at
                // most 8 bytes — charged before the rule is parsed.
                let parts = line.value.matches(',').count() + 1;
                meter.charge_event(
                    std::mem::size_of::<RRule>()
                        .saturating_add(parts.saturating_mul(8))
                        .saturating_add(ENTRY_OVERHEAD),
                    parts.saturating_add(1),
                )?;
                match RRule::parse(&line.value) {
                    Ok(r) => self.rrules.push(r),
                    Err(_) => self.quarantined = true,
                }
            }
            "RDATE" | "EXDATE" => {
                let n = line
                    .value
                    .split(',')
                    .filter(|v| !v.trim().is_empty())
                    .count();
                meter.charge_event(
                    n.saturating_mul(std::mem::size_of::<EventTime>() + tz + ENTRY_OVERHEAD),
                    n,
                )?;
                match multi_time(line) {
                    Some(times) if line.name == "RDATE" => self.rdates.extend(times),
                    Some(times) => self.exdates.extend(times),
                    None => self.quarantined = true,
                }
            }
            "LAST-MODIFIED" | "DTSTAMP" => {
                let slot = if line.name == "LAST-MODIFIED" {
                    &mut self.last_modified
                } else {
                    &mut self.dtstamp
                };
                if slot.is_none()
                    && let Some(d) = parse_ics_datetime(&line.value)
                {
                    *slot = Some(d.and_utc().timestamp_millis());
                }
            }
            // Anything else worth keeping for a round trip, but only the
            // X- extensions — copying every standard property would bloat every
            // cached row for no gain.
            n if n.starts_with("X-") => {
                meter.charge_event(n.len() + text, 1)?;
                self.extra.insert(n.to_string(), line.value.clone());
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(
        mut self,
        default_zone: &str,
        report: &mut IcsReport,
    ) -> Result<Option<CalEvent>, super::validate::EventDefect> {
        if self.quarantined {
            return Ok(None);
        }
        let Some(start) = self.start else {
            return Ok(None);
        };
        if self.end.is_some() && self.duration_seen {
            return Ok(None);
        }
        // RFC 5545: DTEND is optional. With a DURATION, add it; with neither, a
        // dated event lasts one day and a timed event is a point in time.
        let end = if let Some(end) = self.end.clone() {
            end
        } else {
            match &start {
                EventTime::Date { date } => {
                    let Some(default_end) = date.succ_opt() else {
                        return Ok(None);
                    };
                    match self.duration {
                        None => EventTime::Date { date: default_end },
                        Some(duration) => {
                            let seconds = duration.num_seconds();
                            if seconds > 0 && seconds % 86_400 == 0 {
                                match date.checked_add_signed(duration) {
                                    Some(date) => EventTime::Date { date },
                                    None => {
                                        report.record(IcsDiagnostic::InvalidEvent);
                                        EventTime::Date { date: default_end }
                                    }
                                }
                            } else {
                                report.record(IcsDiagnostic::InvalidEvent);
                                EventTime::Date { date: default_end }
                            }
                        }
                    }
                }
                EventTime::Zoned { local, zone } => {
                    let Some(local) = local.checked_add_signed(self.duration.unwrap_or_default())
                    else {
                        return Ok(None);
                    };
                    EventTime::Zoned {
                        local,
                        zone: zone.clone(),
                    }
                }
                EventTime::Instant { at } => {
                    let Some(at) = at.checked_add_signed(self.duration.unwrap_or_default()) else {
                        return Ok(None);
                    };
                    EventTime::Instant { at }
                }
            }
        };
        // Re-anchor floating times that named no TZID onto the account's zone.
        let start = anchor(start, default_zone);
        let end = anchor(end, default_zone);

        let mut e = CalEvent::new(
            if self.uid.is_empty() {
                // A feed without UIDs still needs stable identity, or every
                // sync would look like a full replacement.
                format!("{}@{}", stable_hash(&self.summary), ics_key(&start))
            } else {
                self.uid.clone()
            },
            self.summary.clone(),
            start,
            end,
        );
        e.recurrence_id = self.recurrence_id.map(|t| anchor(t, default_zone));
        e.description = self.description;
        e.location = self.location;
        e.url = self.url;
        e.organizer = self.organizer;
        e.category = self.categories;
        e.status = self.status.unwrap_or_default();
        e.sequence = self.sequence;
        e.busy = self.transp.unwrap_or_default();
        if let Some(span) = super::nominal_span(&e) {
            let span_minutes = span.num_minutes();
            for before_end in self.end_reminders {
                if let Some(minutes_before) = i64::from(before_end)
                    .checked_sub(span_minutes)
                    .filter(|minutes| *minutes >= 0)
                    .and_then(|minutes| u32::try_from(minutes).ok())
                {
                    self.reminders.push(Reminder { minutes_before });
                }
            }
        }
        if self.reminder_supplied && self.reminders.is_empty() {
            // Keep an explicit but unsupported source alarm distinct from no
            // alarm, so configured defaults cannot replace it. The scheduler
            // ignores leads beyond its supported horizon.
            self.reminders.push(Reminder {
                minutes_before: super::reminders::MAX_LEAD_MINS + 1,
            });
        }
        e.reminders = self.reminders;
        e.updated_at_ms = self.last_modified.or(self.dtstamp).unwrap_or(0);
        e.extra = self.extra;
        if !self.rrules.is_empty() || !self.rdates.is_empty() || !self.exdates.is_empty() {
            e.recurrence = Some(Recurrence {
                rules: self.rrules,
                rdates: self.rdates,
                exdates: self.exdates,
            });
        }
        if let Some(rec) = e.recurrence.as_ref()
            && let Err(error) = super::recur::diagnose_values(rec, &e.start)
        {
            report.record(IcsDiagnostic::InvalidRecurrenceValue(error));
            return Ok(None);
        }
        validate_event(&e).map(|()| Some(e))
    }
}

/// Give a zone to a time that parsed as floating-with-no-TZID.
fn anchor(t: EventTime, zone: &str) -> EventTime {
    match t {
        EventTime::Zoned { local, zone: z } if z.as_str().is_empty() => EventTime::Zoned {
            local,
            zone: TzRef::new(zone),
        },
        other => other,
    }
}

fn ics_key(t: &EventTime) -> String {
    match t {
        EventTime::Date { date } => date.to_string(),
        EventTime::Zoned { local, .. } => local.to_string(),
        EventTime::Instant { at } => at.to_rfc3339(),
    }
}

/// A small stable hash for synthesising a UID. Not cryptographic — it only has
/// to be deterministic across syncs.
fn stable_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// RDATE/EXDATE may carry a comma-separated list.
fn multi_time(line: &ContentLine) -> Option<Vec<EventTime>> {
    let mut one = ContentLine {
        name: line.name.clone(),
        params: line.params.clone(),
        value: String::new(),
    };
    let mut out = Vec::new();
    for v in line.value.split(',') {
        if v.trim().is_empty() {
            continue;
        }
        one.value.clear();
        one.value.push_str(v.trim());
        out.push(parse_time(&one, "")?);
    }
    Some(out)
}

/// Parse an RFC 5545 DURATION (`PT1H30M`, `P1D`).
pub fn parse_duration(v: &str) -> Option<chrono::Duration> {
    let normalized = v.trim().to_ascii_uppercase();
    let mut chars = normalized.chars().peekable();
    let negative = match chars.peek() {
        Some('-') => {
            chars.next()?;
            true
        }
        Some('+') => {
            chars.next()?;
            false
        }
        _ => false,
    };
    if chars.next()? != 'P' {
        return None;
    }

    let mut in_time = false;
    let mut saw_component = false;
    let mut saw_time_component = false;
    let mut week_component = false;
    let mut last_rank = None;
    let mut total_seconds = 0i64;
    let mut number = 0i64;
    let mut has_number = false;

    for c in chars {
        if c.is_ascii_digit() {
            number = number
                .checked_mul(10)?
                .checked_add(i64::from(c as u8 - b'0'))?;
            has_number = true;
            continue;
        }
        if c == 'T' {
            if in_time || week_component || has_number {
                return None;
            }
            in_time = true;
            continue;
        }
        if !has_number {
            return None;
        }
        let (rank, scale) = match (in_time, c) {
            (false, 'W') if !saw_component && last_rank.is_none() => {
                week_component = true;
                (0, 604_800)
            }
            (false, 'D') if !week_component => (1, 86_400),
            (true, 'H') if !week_component => (2, 3_600),
            (true, 'M') if !week_component => (3, 60),
            (true, 'S') if !week_component => (4, 1),
            _ => return None,
        };
        if last_rank.is_some_and(|previous| rank <= previous) {
            return None;
        }
        total_seconds = total_seconds.checked_add(number.checked_mul(scale)?)?;
        last_rank = Some(rank);
        saw_component = true;
        saw_time_component |= in_time;
        number = 0;
        has_number = false;
    }
    if has_number || !saw_component || (in_time && !saw_time_component) {
        return None;
    }
    if negative {
        total_seconds = total_seconds.checked_neg()?;
    }
    chrono::Duration::try_seconds(total_seconds)
}

#[cfg(test)]
#[path = "ics_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "ics_structure_tests.rs"]
mod structure_tests;

#[cfg(test)]
#[path = "ics_tz_tests.rs"]
mod tz_tests;
