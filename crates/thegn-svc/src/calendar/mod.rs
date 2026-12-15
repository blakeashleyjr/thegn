//! Calendar event sources.
//!
//! Follows the house pattern (`control::ControlApi`): a dyn-compatible trait
//! whose async methods return [`BoxFuture`]s (not native `async fn`), whose
//! optional operations default to `Unsupported`, and a router built from
//! config that holds `Box<dyn CalendarBackend>` per account and returns
//! **per-account** results so one failing source can never clobber another's
//! cache.
//!
//! Built-in providers are currently read-only. The write methods exist so the
//! shape is fixed before anything depends on it — `EditScope` in particular
//! cannot be retrofitted later without breaking the plugin wire format — and
//! account policy is enforced before an adapter is allowed to handle them.

pub mod caldav;
pub mod command;
pub mod ics;
pub mod ics_url;

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use chrono::NaiveDate;
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use thegn_core::calendar::ics::{IcsDiagnostic, IcsReport};
use thegn_core::calendar::validate::EventDefect;
use thegn_core::calendar::{
    AdmissionBudget, AdmissionError, AdmissionLease, AdmissionMeter, AdmissionPool, CalEvent,
    CalendarWindow,
};
use thegn_core::config_calendar::{CalendarAccount, CalendarConfig, CalendarProviderKind};

/// Why a fetch failed.
#[derive(Debug, Clone)]
pub enum CalendarError {
    NotConfigured,
    Network(String),
    Auth(String),
    Api(String),
    Subprocess(String),
    Parse(String),
    Policy(&'static str),
    BodyLimit(&'static str),
    Timeout(&'static str),
    Unsupported(&'static str),
    /// The account policy refused a mutation before the provider was called.
    ReadOnly(CalendarMutation),
    Io(String),
    /// The source exceeded its admission budget. Nothing from it is published:
    /// the account keeps its previous cache and cursor.
    Admission(AdmissionError),
}

impl From<AdmissionError> for CalendarError {
    fn from(e: AdmissionError) -> Self {
        CalendarError::Admission(e)
    }
}

impl std::fmt::Display for CalendarError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CalendarError::NotConfigured => write!(f, "not configured"),
            CalendarError::Network(e) => write!(f, "network error: {e}"),
            CalendarError::Auth(e) => write!(f, "authentication failed: {e}"),
            CalendarError::Api(e) => write!(f, "provider error: {e}"),
            CalendarError::Subprocess(e) => write!(f, "{e}"),
            CalendarError::Parse(e) => write!(f, "could not parse calendar: {e}"),
            CalendarError::Policy(e) => write!(f, "calendar transport policy: {e}"),
            CalendarError::BodyLimit(e) => write!(f, "calendar body limit: {e}"),
            CalendarError::Timeout(e) => write!(f, "calendar timeout: {e}"),
            CalendarError::Unsupported(op) => write!(f, "{op} is not supported by this provider"),
            CalendarError::ReadOnly(op) => {
                write!(f, "calendar account is read-only; {op} is not permitted")
            }
            CalendarError::Io(e) => write!(f, "{e}"),
            CalendarError::Admission(e) => write!(f, "{e}"),
        }
    }
}

/// The upstream mutation guarded by an account's `read_only` policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalendarMutation {
    Create,
    Update,
    Delete,
}

impl CalendarMutation {
    fn as_str(self) -> &'static str {
        match self {
            CalendarMutation::Create => "create",
            CalendarMutation::Update => "update",
            CalendarMutation::Delete => "delete",
        }
    }
}

impl std::fmt::Display for CalendarMutation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl CalendarError {
    /// Whether retrying later might work.
    ///
    /// Retryable failures preserve the cache and may work on a later attempt.
    /// Connectivity evidence is classified separately by the transport that
    /// produced the result; a local command timeout is retryable too.
    pub fn is_transient(&self) -> bool {
        matches!(self, CalendarError::Network(_) | CalendarError::Timeout(_))
    }
}

/// What a backend can do beyond listing.
///
/// Only the mutation bits exist: they are masked by account `read_only` policy
/// and published through `CalendarRouter::caps`. `server_expand` and
/// `incremental` were removed because nothing consulted them (THE-466) — add a
/// field back only together with the production code that branches on it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CalendarCaps {
    pub create: bool,
    pub update: bool,
    pub delete: bool,
}

/// Which instances of a recurring event an edit applies to.
///
/// Present from day one even though nothing writes yet: adding it later would
/// be a breaking change to the plugin wire format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditScope {
    ThisInstance,
    ThisAndFuture,
    AllInstances,
}

/// The immutable per-account context every backend is built from: the
/// admission budget and shared pool one account's fetches are metered against,
/// and the resolved home zone floating date-times are anchored to (THE-464).
/// Required by every backend constructor, so a production path cannot forget
/// the zone the way an optional builder setter could be forgotten.
#[derive(Debug, Clone)]
pub struct AccountAdmission {
    budget: AdmissionBudget,
    pool: Arc<AdmissionPool>,
    zone: thegn_core::calendar::Tz,
}

impl AccountAdmission {
    pub fn new(
        budget: AdmissionBudget,
        pool: Arc<AdmissionPool>,
        zone: thegn_core::calendar::Tz,
    ) -> Self {
        AccountAdmission { budget, pool, zone }
    }

    /// `budget` against the process-wide pool every router shares.
    pub fn global(budget: AdmissionBudget, zone: thegn_core::calendar::Tz) -> Self {
        Self::new(budget, AdmissionPool::global(), zone)
    }

    /// `budget` against a private pool at the global ceilings — for tests and
    /// callers that must not contend with live syncs.
    pub fn isolated(budget: AdmissionBudget, zone: thegn_core::calendar::Tz) -> Self {
        Self::new(
            budget,
            AdmissionPool::new(
                thegn_core::calendar::admission::GLOBAL_MAX_RECORDS,
                thegn_core::calendar::admission::GLOBAL_MAX_BYTES,
            ),
            zone,
        )
    }

    /// The home zone floating date-times are anchored to.
    pub fn zone(&self) -> thegn_core::calendar::Tz {
        self.zone
    }

    pub fn budget(&self) -> AdmissionBudget {
        self.budget
    }

    pub fn pool(&self) -> &Arc<AdmissionPool> {
        &self.pool
    }

    /// A fresh meter for one fetch.
    pub fn meter(&self) -> AdmissionMeter {
        AdmissionMeter::new(self.budget, self.pool.clone())
    }
}

/// What the fetch that produced an [`EventPage`] actually completed, and so how
/// the cache may apply it. This is the *only* thing the host branches on: the
/// returned cursor says where to resume, never what the page means (THE-452).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PageMode {
    /// An authoritative, complete picture of the window: anything cached for
    /// the account and absent from the page is gone. It may still return a
    /// next cursor (a full CalDAV `calendar-query` does).
    #[default]
    Snapshot,
    /// Only what changed since the request cursor: upserts plus tombstones,
    /// merged into the cache. Never destructive, whatever cursor comes back.
    Delta,
    /// Nothing changed since the request cursor; the cache is left alone.
    Unchanged,
    /// The provider asked for the account's cache to be discarded and replaced
    /// by this page, even when the page is empty (a snapshot that is believed
    /// unconditionally). Built-in backends also produce Reset for a complete
    /// document whose only content is effective series cancellations (see
    /// `ics::snapshot_mode`).
    Reset,
}

impl PageMode {
    /// Parse the plugin wire spelling.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "snapshot" => Some(PageMode::Snapshot),
            "delta" => Some(PageMode::Delta),
            "unchanged" => Some(PageMode::Unchanged),
            "reset" => Some(PageMode::Reset),
            _ => None,
        }
    }

    /// Whether the page replaces the account's cached events wholesale.
    pub fn replaces_cache(self) -> bool {
        matches!(self, PageMode::Snapshot | PageMode::Reset)
    }
}

/// One fetch's worth of events — always complete.
///
/// A page is only ever built from a fetch that stayed within its admission
/// budget; an overflow is [`CalendarError::Admission`], never a truncated page.
/// There is deliberately no "partial" [`PageMode`]: a truncated page cannot be
/// represented, so it can never be mistaken for an authoritative replacement.
/// A cursor is only ever advanced past data that was fully admitted.
///
/// The page owns the [`AdmissionLease`] for what it holds: the global
/// reservation is released when the page is dropped, not when the fetch
/// returns. Fields are private and the page is not `Clone` so the data cannot
/// outlive or escape its accounting.
#[derive(Debug, Default)]
pub struct EventPage {
    mode: PageMode,
    events: Vec<CalEvent>,
    /// Ids removed since the request cursor — only ever non-empty for a
    /// [`PageMode::Delta`].
    deleted: Vec<String>,
    /// UIDs cancelled by iCalendar components, separate from DAV resource deletions.
    cancelled: Vec<String>,
    /// Opaque resource hrefs parallel to events when supplied by the provider.
    event_hrefs: Vec<String>,
    /// Resource hrefs parallel to legacy UID tombstones.
    deleted_hrefs: Vec<String>,
    /// Provider ETag per event, parallel to `events` when supplied (CalDAV); empty otherwise.
    event_etags: Vec<Option<String>>,
    /// Opaque provider cursor to resume from next time (an ETag, a CalDAV
    /// sync-token). Empty means "no cursor": the next fetch is a full one.
    /// Independent of `mode`.
    sync_token: String,
    diagnostics: PageDiagnostics,
    lease: AdmissionLease,
}

/// Value-free counts of parser diagnostics accumulated while building a page.
/// Counts are diagnostic records, not events: one event may contribute more
/// than one count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageDiagnostics {
    /// Invalid or incomplete events that the parser quarantined.
    pub quarantined_events: usize,
    /// Time-zone references the parser could not resolve or map.
    pub unresolved_zones: usize,
    /// Other malformed lines, values, or document structure.
    pub other: usize,
    /// Diagnostics beyond the parser's bounded report capacity, counted but not retained.
    pub overflow: usize,
    /// Diagnostic records dropped because the fetch-wide [`DiagnosticsBudget`] was spent;
    /// counted but not retained in the other fields.
    pub truncated: usize,
    /// Breakdown of validator rejections by defect; each such event is ALSO counted in
    /// `quarantined_events`, so this is not added to `total()`.
    pub rejected: RejectedEvents,
}

/// Default cap on retained diagnostic records across ALL pages/files/resources of one fetch.
pub const DEFAULT_DIAGNOSTICS_BUDGET: usize = 64;

/// A fetch-wide allowance of retained diagnostic records, shared by every page, file or
/// resource of one fetch so a later one does not get a fresh allowance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiagnosticsBudget {
    remaining: usize,
}

impl Default for DiagnosticsBudget {
    fn default() -> Self {
        Self::new(DEFAULT_DIAGNOSTICS_BUDGET)
    }
}

impl DiagnosticsBudget {
    pub fn new(cap: usize) -> Self {
        Self { remaining: cap }
    }

    pub fn remaining(&self) -> usize {
        self.remaining
    }

    fn take(&mut self, wanted: usize) -> usize {
        let granted = wanted.min(self.remaining);
        self.remaining -= granted;
        granted
    }
}

/// Counts of validator-rejected events by value-free defect category.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RejectedEvents {
    pub empty_uid: usize,
    pub mixed_shape: usize,
    pub reversed: usize,
    pub recurrence_shape: usize,
    pub unknown_zone: usize,
}

impl RejectedEvents {
    pub fn bump(&mut self, defect: EventDefect) {
        let count = match defect {
            EventDefect::EmptyUid => &mut self.empty_uid,
            EventDefect::MixedShape => &mut self.mixed_shape,
            EventDefect::Reversed => &mut self.reversed,
            EventDefect::RecurrenceShape => &mut self.recurrence_shape,
            EventDefect::UnknownZone => &mut self.unknown_zone,
        };
        *count = count.saturating_add(1);
    }

    fn absorb(&mut self, other: RejectedEvents) {
        self.empty_uid = self.empty_uid.saturating_add(other.empty_uid);
        self.mixed_shape = self.mixed_shape.saturating_add(other.mixed_shape);
        self.reversed = self.reversed.saturating_add(other.reversed);
        self.recurrence_shape = self.recurrence_shape.saturating_add(other.recurrence_shape);
        self.unknown_zone = self.unknown_zone.saturating_add(other.unknown_zone);
    }

    pub fn counts(&self) -> [(EventDefect, usize); 5] {
        [
            (EventDefect::EmptyUid, self.empty_uid),
            (EventDefect::MixedShape, self.mixed_shape),
            (EventDefect::Reversed, self.reversed),
            (EventDefect::RecurrenceShape, self.recurrence_shape),
            (EventDefect::UnknownZone, self.unknown_zone),
        ]
    }
}

impl PageDiagnostics {
    pub fn from_report(report: &IcsReport) -> Self {
        let mut diagnostics = Self {
            overflow: report.overflow(),
            ..Default::default()
        };
        for diagnostic in report.diagnostics() {
            match diagnostic {
                IcsDiagnostic::InvalidEvent
                | IcsDiagnostic::EventWithoutStart
                | IcsDiagnostic::DuplicateProperty(_) => {
                    diagnostics.quarantined_events =
                        diagnostics.quarantined_events.saturating_add(1);
                }
                IcsDiagnostic::RejectedEvent(defect) => diagnostics.rejected.bump(*defect),
                IcsDiagnostic::UnknownTimeZone | IcsDiagnostic::UnmappedTimeZone => {
                    diagnostics.unresolved_zones = diagnostics.unresolved_zones.saturating_add(1);
                }
                IcsDiagnostic::MalformedLine
                | IcsDiagnostic::MissingEnvelope
                | IcsDiagnostic::InvalidRecurrenceValue(_)
                | IcsDiagnostic::Truncated
                | IcsDiagnostic::MismatchedEnd
                | IcsDiagnostic::NestedEvent
                | IcsDiagnostic::UnclosedChild => {
                    diagnostics.other = diagnostics.other.saturating_add(1);
                }
            }
        }
        diagnostics
    }

    pub fn absorb(&mut self, other: PageDiagnostics) {
        self.quarantined_events = self
            .quarantined_events
            .saturating_add(other.quarantined_events);
        self.unresolved_zones = self.unresolved_zones.saturating_add(other.unresolved_zones);
        self.other = self.other.saturating_add(other.other);
        self.overflow = self.overflow.saturating_add(other.overflow);
        self.truncated = self.truncated.saturating_add(other.truncated);
        self.rejected.absorb(other.rejected);
    }

    /// Like [`absorb`](Self::absorb), but retains at most the budget's remaining records;
    /// what does not fit is added to `truncated`. `overflow` is already a count of
    /// unretained records and passes through unclamped.
    pub fn absorb_within(&mut self, other: PageDiagnostics, budget: &mut DiagnosticsBudget) {
        let quarantined = budget.take(other.quarantined_events);
        let zones = budget.take(other.unresolved_zones);
        let misc = budget.take(other.other);
        let dropped = (other.quarantined_events - quarantined)
            .saturating_add(other.unresolved_zones - zones)
            .saturating_add(other.other - misc);
        // `rejected` is a breakdown of `quarantined_events`: keep no more of it than was kept.
        let mut rejected = RejectedEvents::default();
        let mut room = quarantined;
        for (defect, count) in other.rejected.counts() {
            for _ in 0..count.min(room) {
                rejected.bump(defect);
            }
            room -= count.min(room);
        }
        self.absorb(PageDiagnostics {
            quarantined_events: quarantined,
            unresolved_zones: zones,
            other: misc,
            overflow: other.overflow,
            truncated: other.truncated.saturating_add(dropped),
            rejected,
        });
    }

    pub fn total(&self) -> usize {
        self.quarantined_events
            .saturating_add(self.unresolved_zones)
            .saturating_add(self.other)
            .saturating_add(self.overflow)
            .saturating_add(self.truncated)
    }

    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

impl EventPage {
    pub fn diagnostics(&self) -> PageDiagnostics {
        self.diagnostics
    }

    pub(crate) fn with_diagnostics(mut self, diagnostics: PageDiagnostics) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    pub(crate) fn with_event_etags(
        mut self,
        etags: Vec<Option<String>>,
    ) -> Result<Self, CalendarError> {
        if !etags.is_empty() && etags.len() != self.events.len() {
            return Err(CalendarError::Parse(
                "resource etags do not match page rows".into(),
            ));
        }
        self.event_etags = etags;
        Ok(self)
    }

    /// Nothing changed since `sync_token`: keep the cache, keep the cursor.
    pub fn unchanged(sync_token: impl Into<String>) -> Self {
        EventPage {
            mode: PageMode::Unchanged,
            sync_token: sync_token.into(),
            ..Default::default()
        }
    }

    /// Seal a fetch whose events and deletions were admitted through `meter`
    /// while they were parsed. Charges the cursor, then hands the meter's
    /// retained reservation to the page.
    ///
    /// `mode` is what the fetch completed. Contradictions fail closed: an
    /// unchanged page carries no data (use [`Self::unchanged`]), and only a
    /// delta can carry tombstones.
    pub fn from_meter(
        meter: AdmissionMeter,
        mode: PageMode,
        events: Vec<CalEvent>,
        deleted: Vec<String>,
        sync_token: String,
    ) -> Result<Self, CalendarError> {
        Self::from_meter_with_cancellations(meter, mode, events, deleted, Vec::new(), sync_token)
    }

    pub(crate) fn from_meter_with_cancellations(
        meter: AdmissionMeter,
        mode: PageMode,
        events: Vec<CalEvent>,
        deleted: Vec<String>,
        cancelled: Vec<String>,
        sync_token: String,
    ) -> Result<Self, CalendarError> {
        Self::from_meter_with_hrefs(
            meter,
            mode,
            events,
            deleted,
            cancelled,
            Vec::new(),
            Vec::new(),
            sync_token,
        )
    }

    /// Constructor retaining DAV resource keys and UID-scoped iCalendar cancellations.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_meter_with_hrefs(
        meter: AdmissionMeter,
        mode: PageMode,
        events: Vec<CalEvent>,
        deleted: Vec<String>,
        cancelled: Vec<String>,
        event_hrefs: Vec<String>,
        deleted_hrefs: Vec<String>,
        sync_token: String,
    ) -> Result<Self, CalendarError> {
        Self::build_with_hrefs(
            meter,
            mode,
            events,
            deleted,
            cancelled,
            event_hrefs,
            deleted_hrefs,
            sync_token,
            false,
        )
    }

    /// Build a CalDAV page after the parser reserved retained href copies
    /// before allocating them.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_meter_with_precharged_hrefs(
        meter: AdmissionMeter,
        mode: PageMode,
        events: Vec<CalEvent>,
        deleted: Vec<String>,
        cancelled: Vec<String>,
        event_hrefs: Vec<String>,
        deleted_hrefs: Vec<String>,
        sync_token: String,
    ) -> Result<Self, CalendarError> {
        Self::build_with_hrefs(
            meter,
            mode,
            events,
            deleted,
            cancelled,
            event_hrefs,
            deleted_hrefs,
            sync_token,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_with_hrefs(
        mut meter: AdmissionMeter,
        mode: PageMode,
        events: Vec<CalEvent>,
        deleted: Vec<String>,
        cancelled: Vec<String>,
        event_hrefs: Vec<String>,
        deleted_hrefs: Vec<String>,
        sync_token: String,
        hrefs_precharged: bool,
    ) -> Result<Self, CalendarError> {
        // Every event and deletion handed over must have been admitted through
        // this meter; a page is only as accounted as its lease.
        debug_assert!(
            meter.records() >= events.len() + deleted.len() + cancelled.len(),
            "EventPage::from_meter given unadmitted data"
        );
        if mode == PageMode::Unchanged {
            return Err(CalendarError::Parse(
                "an unchanged page cannot carry data".into(),
            ));
        }
        if mode != PageMode::Delta && !deleted.is_empty() {
            return Err(CalendarError::Parse(
                "only a delta page can carry deletions".into(),
            ));
        }
        if (!event_hrefs.is_empty() && event_hrefs.len() != events.len())
            || (!deleted_hrefs.is_empty() && deleted_hrefs.len() != deleted.len())
        {
            return Err(CalendarError::Parse(
                "resource hrefs do not match page rows".into(),
            ));
        }
        if !hrefs_precharged {
            for href in event_hrefs.iter().chain(&deleted_hrefs) {
                meter.charge_retained(href.len())?;
            }
        }
        for uid in &cancelled {
            meter.charge_retained(uid.len())?;
        }
        meter.charge_retained(sync_token.len())?;
        Ok(EventPage {
            mode,
            events,
            deleted,
            cancelled,
            event_hrefs,
            deleted_hrefs,
            event_etags: Vec::new(),
            sync_token,
            diagnostics: PageDiagnostics::default(),
            lease: meter.into_lease(),
        })
    }

    /// Admit already-materialized values (tests, in-memory sources). Refused
    /// whole when they exceed the budget.
    pub fn try_new(
        mode: PageMode,
        events: Vec<CalEvent>,
        deleted: Vec<String>,
        sync_token: impl Into<String>,
        admission: &AccountAdmission,
    ) -> Result<Self, CalendarError> {
        let mut meter = admission.meter();
        for e in &events {
            meter.admit_materialized(e)?;
        }
        for d in &deleted {
            meter.admit_deletion(d.len())?;
        }
        Self::from_meter(meter, mode, events, deleted, sync_token.into())
    }

    /// Admit an in-memory page while retaining provider resource identities.
    pub fn try_new_with_hrefs(
        mode: PageMode,
        events: Vec<CalEvent>,
        deleted: Vec<String>,
        event_hrefs: Vec<String>,
        deleted_hrefs: Vec<String>,
        sync_token: impl Into<String>,
        admission: &AccountAdmission,
    ) -> Result<Self, CalendarError> {
        Self::try_new_with_hrefs_and_cancellations(
            mode,
            events,
            deleted,
            Vec::new(),
            event_hrefs,
            deleted_hrefs,
            sync_token,
            admission,
        )
    }

    /// Admit an in-memory page with both UID cancellations and provider resource removals.
    #[allow(clippy::too_many_arguments)]
    pub fn try_new_with_hrefs_and_cancellations(
        mode: PageMode,
        events: Vec<CalEvent>,
        deleted: Vec<String>,
        cancelled: Vec<String>,
        event_hrefs: Vec<String>,
        deleted_hrefs: Vec<String>,
        sync_token: impl Into<String>,
        admission: &AccountAdmission,
    ) -> Result<Self, CalendarError> {
        let mut meter = admission.meter();
        for event in &events {
            meter.admit_materialized(event)?;
        }
        for deleted_id in &deleted {
            meter.admit_deletion(deleted_id.len())?;
        }
        for uid in &cancelled {
            meter.admit_deletion(uid.len())?;
        }
        Self::from_meter_with_hrefs(
            meter,
            mode,
            events,
            deleted,
            cancelled,
            event_hrefs,
            deleted_hrefs,
            sync_token.into(),
        )
    }

    pub fn events(&self) -> &[CalEvent] {
        &self.events
    }

    pub fn deleted(&self) -> &[String] {
        &self.deleted
    }

    pub fn cancelled(&self) -> &[String] {
        &self.cancelled
    }

    pub fn event_hrefs(&self) -> &[String] {
        &self.event_hrefs
    }

    pub fn event_etags(&self) -> &[Option<String>] {
        &self.event_etags
    }

    pub fn deleted_hrefs(&self) -> &[String] {
        &self.deleted_hrefs
    }

    pub fn sync_token(&self) -> &str {
        &self.sync_token
    }

    /// What the producing fetch completed — see [`PageMode`].
    pub fn mode(&self) -> PageMode {
        self.mode
    }

    pub fn is_unchanged(&self) -> bool {
        self.mode == PageMode::Unchanged
    }

    /// `(records, bytes)` this page holds reserved in its pool.
    pub fn reserved(&self) -> (usize, usize) {
        (self.lease.records(), self.lease.bytes())
    }

    /// Extend this page's reservation to cover `bytes` of data derived from it
    /// while it is alive (the host's cache rows). Released with the page.
    pub fn reserve_derived(&mut self, bytes: usize) -> Result<(), CalendarError> {
        self.lease.reserve(0, bytes)?;
        Ok(())
    }

    /// Stamp the account identity onto every event, charging the copies first.
    fn stamp(
        &mut self,
        source: &thegn_core::calendar::SourceId,
        hue: Option<thegn_core::theme::Hue>,
    ) -> Result<(), CalendarError> {
        let bytes =
            source
                .as_str()
                .len()
                .checked_mul(self.events.len())
                .ok_or(AdmissionError::new(
                    thegn_core::calendar::AdmissionLimit::Arithmetic,
                ))?;
        self.lease.reserve(0, bytes)?;
        for e in &mut self.events {
            e.source = source.clone();
            if e.color.is_none() {
                e.color = hue;
            }
        }
        Ok(())
    }
}

/// A source of calendar events.
///
/// Methods return [`BoxFuture`]s (not native `async fn`) so the trait stays
/// dyn-compatible — the router holds a `Box<dyn CalendarBackend>` per account.
pub trait CalendarBackend: Send + Sync {
    fn provider_id(&self) -> &'static str;
    fn caps(&self) -> CalendarCaps;

    /// Events selected by the provider's date-oriented adapter. The router
    /// passes the canonical resolved range through `list_events_window`.
    ///
    /// A provider that cannot expand recurrence returns the masters with their
    /// `recurrence` intact and the host expands.
    fn list_events<'a>(
        &'a self,
        from: NaiveDate,
        to: NaiveDate,
        sync_token: &'a str,
    ) -> BoxFuture<'a, Result<EventPage, CalendarError>>;

    /// Window-aware listing. Date-oriented providers inherit this adapter;
    /// providers that query instants (CalDAV) consume the canonical bounds.
    fn list_events_window<'a>(
        &'a self,
        window: &'a CalendarWindow,
        sync_token: &'a str,
    ) -> BoxFuture<'a, Result<EventPage, CalendarError>> {
        self.list_events(window.from, window.to, sync_token)
    }

    fn create_event<'a>(
        &'a self,
        _e: &'a CalEvent,
    ) -> BoxFuture<'a, Result<CalEvent, CalendarError>> {
        Box::pin(async { Err(CalendarError::Unsupported("creating events")) })
    }
    fn update_event<'a>(
        &'a self,
        _id: &'a str,
        _e: &'a CalEvent,
        _scope: EditScope,
    ) -> BoxFuture<'a, Result<CalEvent, CalendarError>> {
        Box::pin(async { Err(CalendarError::Unsupported("editing events")) })
    }
    fn delete_event<'a>(
        &'a self,
        _id: &'a str,
        _scope: EditScope,
    ) -> BoxFuture<'a, Result<(), CalendarError>> {
        Box::pin(async { Err(CalendarError::Unsupported("deleting events")) })
    }
}

/// The built-in backend for one configured account, or `None` for a
/// deactivated (`provider = "none"`) account.
fn raw_backend_from_account(
    a: &CalendarAccount,
    admission: AccountAdmission,
) -> Option<Box<dyn CalendarBackend>> {
    match a.provider {
        CalendarProviderKind::Ics => Some(Box::new(ics::IcsBackend::new(a, admission))),
        CalendarProviderKind::IcsUrl => Some(Box::new(ics_url::IcsUrlBackend::new(a, admission))),
        CalendarProviderKind::CalDav => Some(Box::new(caldav::CalDavBackend::new(a, admission))),
        CalendarProviderKind::Command => Some(Box::new(command::CommandBackend::new(a, admission))),
        CalendarProviderKind::None => None,
    }
}

/// Build the account-bound backend for one configured account.
///
/// The concrete constructors are deliberately crate-private. Callers that
/// have an account must come through this factory so the account policy wraps
/// every provider, including command/plugin adapters, before any mutation can
/// reach it.
pub fn backend_from_account(
    a: &CalendarAccount,
    admission: AccountAdmission,
) -> Option<Box<dyn CalendarBackend>> {
    raw_backend_from_account(a, admission)
        .map(|inner| Box::new(AccountPolicyBackend::new(a, inner)) as Box<dyn CalendarBackend>)
}

/// The single account-policy boundary for provider operations.
struct AccountPolicyBackend {
    account: String,
    read_only: bool,
    inner: Box<dyn CalendarBackend>,
}

impl AccountPolicyBackend {
    fn new(account: &CalendarAccount, inner: Box<dyn CalendarBackend>) -> Self {
        AccountPolicyBackend {
            account: account.name.clone(),
            read_only: account.read_only,
            inner,
        }
    }

    fn denied(&self, mutation: CalendarMutation) -> CalendarError {
        tracing::warn!(
            target: "thegn::calendar",
            account = %self.account,
            provider = self.inner.provider_id(),
            operation = mutation.as_str(),
            "calendar mutation refused by account read-only policy"
        );
        CalendarError::ReadOnly(mutation)
    }

    fn caps_for_policy(&self) -> CalendarCaps {
        let mut caps = self.inner.caps();
        if self.read_only {
            caps.create = false;
            caps.update = false;
            caps.delete = false;
        }
        caps
    }
}

impl CalendarBackend for AccountPolicyBackend {
    fn provider_id(&self) -> &'static str {
        self.inner.provider_id()
    }

    fn caps(&self) -> CalendarCaps {
        self.caps_for_policy()
    }

    fn list_events<'a>(
        &'a self,
        from: NaiveDate,
        to: NaiveDate,
        sync_token: &'a str,
    ) -> BoxFuture<'a, Result<EventPage, CalendarError>> {
        self.inner.list_events(from, to, sync_token)
    }

    fn list_events_window<'a>(
        &'a self,
        window: &'a CalendarWindow,
        sync_token: &'a str,
    ) -> BoxFuture<'a, Result<EventPage, CalendarError>> {
        self.inner.list_events_window(window, sync_token)
    }

    fn create_event<'a>(
        &'a self,
        event: &'a CalEvent,
    ) -> BoxFuture<'a, Result<CalEvent, CalendarError>> {
        if self.read_only {
            return Box::pin(std::future::ready(Err(
                self.denied(CalendarMutation::Create)
            )));
        }
        self.inner.create_event(event)
    }

    fn update_event<'a>(
        &'a self,
        id: &'a str,
        event: &'a CalEvent,
        scope: EditScope,
    ) -> BoxFuture<'a, Result<CalEvent, CalendarError>> {
        if self.read_only {
            return Box::pin(std::future::ready(Err(
                self.denied(CalendarMutation::Update)
            )));
        }
        self.inner.update_event(id, event, scope)
    }

    fn delete_event<'a>(
        &'a self,
        id: &'a str,
        scope: EditScope,
    ) -> BoxFuture<'a, Result<(), CalendarError>> {
        if self.read_only {
            return Box::pin(std::future::ready(Err(
                self.denied(CalendarMutation::Delete)
            )));
        }
        self.inner.delete_event(id, scope)
    }
}

/// Workload class used to bound concurrent calendar fetches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchClass {
    Network,
    Command,
    Local,
}

// Network providers hold sockets and response bodies while fetching. Four
// allows useful overlap without multiplying the process-wide admission cap.
const NETWORK_FETCH_CONCURRENCY: usize = 4;
// A command provider owns a subprocess; serialize these to bound child count.
const COMMAND_FETCH_CONCURRENCY: usize = 1;
// Local ICS reads and parsing can hold file handles and page memory; serialize.
const LOCAL_FETCH_CONCURRENCY: usize = 1;

/// Longest one scheduler pass may run before it abandons what is still in flight.
/// PROVISIONAL: 600 s is above every single account's own clamp (network 120 s, command 300 s) and
/// above the usual serialized-command chain, so an ordinary pass never reaches it. It exists so a
/// chain of hung accounts cannot hold the pass (and its background permit) for the sum of their
/// timeouts.
// TODO(pin): primary sets this from a measurement (typical and worst pass durations)
const CALENDAR_PASS_DEADLINE: std::time::Duration = std::time::Duration::from_secs(600);

impl FetchClass {
    fn of(kind: CalendarProviderKind) -> Self {
        match kind {
            CalendarProviderKind::IcsUrl | CalendarProviderKind::CalDav => Self::Network,
            CalendarProviderKind::Command => Self::Command,
            CalendarProviderKind::Ics | CalendarProviderKind::None => Self::Local,
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Network => 0,
            Self::Command => 1,
            Self::Local => 2,
        }
    }

    fn limit(self) -> usize {
        match self {
            Self::Network => NETWORK_FETCH_CONCURRENCY,
            Self::Command => COMMAND_FETCH_CONCURRENCY,
            Self::Local => LOCAL_FETCH_CONCURRENCY,
        }
    }
}

/// One configured account plus its backend.
struct AccountBackend {
    name: String,
    hue: Option<thegn_core::theme::Hue>,
    class: FetchClass,
    inner: Box<dyn CalendarBackend>,
}

/// Every configured account, fetched together.
pub struct CalendarRouter {
    accounts: Vec<AccountBackend>,
}

/// One account's result, kept separate so a failure is scoped to its own cache.
pub struct AccountResult {
    pub account: String,
    pub provider: &'static str,
    pub result: Result<EventPage, CalendarError>,
}

/// Value-free counts for one scheduler pass: no account names, URLs or error text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PassStats {
    /// Configured accounts in the router.
    pub accounts: usize,
    /// Fetches launched.
    pub started: usize,
    /// Results delivered with `Ok`.
    pub completed: usize,
    /// Results delivered with `Err` from the fetch itself.
    pub failed: usize,
    /// In flight at the pass deadline, reported as `Timeout`.
    pub abandoned: usize,
    /// Never started (superseded or deadline).
    pub skipped: usize,
    /// Most fetches in flight at once.
    pub peak_active: usize,
}

impl CalendarRouter {
    /// Every active account, metered against the process-wide pool.
    pub fn from_config(cfg: &CalendarConfig) -> Self {
        Self::from_config_with_zone(cfg, cfg.effective_home_zone())
    }

    /// Every active account using the already-resolved home zone for this sync.
    pub fn from_config_with_zone(cfg: &CalendarConfig, zone: thegn_core::calendar::Tz) -> Self {
        Self::from_config_with_pool_and_zone(cfg, AdmissionPool::global(), zone)
    }

    /// Every active account, metered against `pool`.
    pub fn from_config_with_pool(cfg: &CalendarConfig, pool: Arc<AdmissionPool>) -> Self {
        Self::from_config_with_pool_and_zone(cfg, pool, cfg.effective_home_zone())
    }

    fn from_config_with_pool_and_zone(
        cfg: &CalendarConfig,
        pool: Arc<AdmissionPool>,
        zone: thegn_core::calendar::Tz,
    ) -> Self {
        let admission = AccountAdmission::new(cfg.admission_budget(), pool, zone);
        let accounts = cfg
            .active_accounts()
            .into_iter()
            .filter_map(|a| {
                backend_from_account(&a, admission.clone()).map(|inner| AccountBackend {
                    hue: a.hue(),
                    name: a.name.clone(),
                    class: FetchClass::of(a.provider),
                    inner,
                })
            })
            .collect();
        CalendarRouter { accounts }
    }

    #[cfg(test)]
    fn from_test_backends(accounts: Vec<(String, FetchClass, Box<dyn CalendarBackend>)>) -> Self {
        CalendarRouter {
            accounts: accounts
                .into_iter()
                .map(|(name, class, inner)| AccountBackend {
                    name,
                    hue: None,
                    class,
                    inner,
                })
                .collect(),
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.accounts.is_empty()
    }

    // The account-scoped mutation dispatch below. Nothing in production calls
    // these yet — no built-in backend can write, which is exactly the situation
    // THE-463 is about — so they are dead outside the policy tests that prove
    // the boundary denies correctly.
    //
    // They are deliberately NOT `pub`: exporting a calendar mutation API that
    // can only ever deny would recreate the untruthful-surface defect this
    // change removes. They are equally deliberately not deleted — the boundary
    // has to exist before a writable backend arrives, or that backend lands
    // with no single place to enforce account policy, and `EditScope` cannot be
    // retrofitted later without breaking the plugin wire format.
    //
    // Drop this allow when the first real mutation route calls through here.
    #[allow(dead_code)]
    /// Capabilities advertised by one account-bound provider.
    pub(crate) fn caps(&self, account: &str) -> Result<CalendarCaps, CalendarError> {
        self.account(account).map(|backend| backend.inner.caps())
    }

    /// Create an event through the account-bound policy boundary.
    // See the dead-code note on `caps` above.
    #[allow(dead_code)]
    pub(crate) async fn create_event(
        &self,
        account: &str,
        event: &CalEvent,
    ) -> Result<CalEvent, CalendarError> {
        self.account(account)?.inner.create_event(event).await
    }

    /// Update an event through the account-bound policy boundary.
    // See the dead-code note on `caps` above.
    #[allow(dead_code)]
    pub(crate) async fn update_event(
        &self,
        account: &str,
        id: &str,
        event: &CalEvent,
        scope: EditScope,
    ) -> Result<CalEvent, CalendarError> {
        self.account(account)?
            .inner
            .update_event(id, event, scope)
            .await
    }

    /// Delete an event through the account-bound policy boundary.
    // See the dead-code note on `caps` above.
    #[allow(dead_code)]
    pub(crate) async fn delete_event(
        &self,
        account: &str,
        id: &str,
        scope: EditScope,
    ) -> Result<(), CalendarError> {
        self.account(account)?.inner.delete_event(id, scope).await
    }

    fn account(&self, name: &str) -> Result<&AccountBackend, CalendarError> {
        let mut matches = self.accounts.iter().filter(|account| account.name == name);
        let account = matches.next().ok_or(CalendarError::NotConfigured)?;
        if matches.next().is_some() {
            // Never guess when malformed configuration names two providers
            // alike; a mutation must not fall through to the wrong account.
            return Err(CalendarError::NotConfigured);
        }
        Ok(account)
    }

    /// Fetch every account, handing each result to `sink` as soon as it is
    /// ready.
    ///
    /// Accounts run concurrently under per-class caps, so several pages can be
    /// alive at once (at most the sum of those caps). The shared admission pool
    /// still bounds their total. Concurrent network fetches can contend for
    /// that pool and receive an immediate typed refusal even when a serial
    /// fetch could have succeeded after its predecessor's page was applied;
    /// the next pass retries refused work. Results reach the sink in completion
    /// order. The no-starvation guarantee holds within each class, not across a
    /// class's concurrent fetches.
    pub async fn list_events_each(
        &self,
        window: CalendarWindow,
        tokens: &BTreeMap<String, String>,
        sink: impl FnMut(AccountResult),
    ) {
        self.list_events_each_while(window, tokens, || true, sink)
            .await;
    }

    /// Like [`Self::list_events_each`], but stops starting queued accounts once
    /// `keep_starting` returns false (a superseded pass). Fetches already in
    /// flight still finish and reach `sink`; skipped accounts are simply not
    /// fetched this pass. A pass also ends at `CALENDAR_PASS_DEADLINE`: see
    /// `Self::list_events_each_while_bounded`.
    pub async fn list_events_each_while(
        &self,
        window: CalendarWindow,
        tokens: &BTreeMap<String, String>,
        keep_starting: impl Fn() -> bool,
        sink: impl FnMut(AccountResult),
    ) -> usize {
        self.list_events_each_while_bounded(
            window,
            tokens,
            keep_starting,
            CALENDAR_PASS_DEADLINE,
            sink,
        )
        .await
    }

    /// Like [`Self::list_events_each_while`], with a caller-supplied deadline
    /// measured from the start of the pass.
    ///
    /// Once the deadline elapses, in-flight futures are dropped and each
    /// account is reported as timed out. Accounts still queued are left for a
    /// later pass and included in the returned skipped count.
    pub(crate) async fn list_events_each_while_bounded(
        &self,
        window: CalendarWindow,
        tokens: &BTreeMap<String, String>,
        keep_starting: impl Fn() -> bool,
        pass_deadline: std::time::Duration,
        sink: impl FnMut(AccountResult),
    ) -> usize {
        self.list_events_pass_bounded(window, tokens, keep_starting, pass_deadline, sink)
            .await
            .skipped
    }

    /// Like [`Self::list_events_each_while`], but reports value-free
    /// [`PassStats`] for the pass instead of only the skipped count.
    pub async fn list_events_pass(
        &self,
        window: CalendarWindow,
        tokens: &BTreeMap<String, String>,
        keep_starting: impl Fn() -> bool,
        sink: impl FnMut(AccountResult),
    ) -> PassStats {
        self.list_events_pass_bounded(window, tokens, keep_starting, CALENDAR_PASS_DEADLINE, sink)
            .await
    }

    /// The scheduler loop behind every pass entry point.
    pub(crate) async fn list_events_pass_bounded(
        &self,
        window: CalendarWindow,
        tokens: &BTreeMap<String, String>,
        keep_starting: impl Fn() -> bool,
        pass_deadline: std::time::Duration,
        mut sink: impl FnMut(AccountResult),
    ) -> PassStats {
        let mut stats = PassStats {
            accounts: self.accounts.len(),
            ..PassStats::default()
        };
        let mut queues: [VecDeque<&AccountBackend>; 3] = std::array::from_fn(|_| VecDeque::new());
        for account in &self.accounts {
            queues[account.class.index()].push_back(account);
        }
        let deadline = tokio::time::Instant::now() + pass_deadline;
        let mut running = [0_usize; 3];
        let mut in_flight = FuturesUnordered::new();
        let mut pending: Vec<&AccountBackend> = Vec::new();
        let mut stopped_starting = false;
        loop {
            if tokio::time::Instant::now() >= deadline
                && (!pending.is_empty() || queues.iter().any(|queue| !queue.is_empty()))
            {
                let skipped = queues.iter().map(VecDeque::len).sum::<usize>();
                drop(in_flight);
                stats.abandoned = pending.len();
                report_pass_deadline(&mut pending, skipped, &mut sink);
                break;
            }
            if !stopped_starting {
                'launch: for class in [FetchClass::Network, FetchClass::Command, FetchClass::Local]
                {
                    let class_index = class.index();
                    while running[class_index] < class.limit() && !queues[class_index].is_empty() {
                        if tokio::time::Instant::now() >= deadline {
                            break 'launch;
                        }
                        if !keep_starting() {
                            stopped_starting = true;
                            break 'launch;
                        }
                        let Some(account) = queues[class_index].pop_front() else {
                            break 'launch;
                        };
                        running[class_index] += 1;
                        let token = tokens.get(&account.name).map(String::as_str).unwrap_or("");
                        in_flight.push(fetch_account(account, &window, token));
                        pending.push(account);
                        stats.started += 1;
                        stats.peak_active = stats.peak_active.max(pending.len());
                    }
                }
            }
            let next = match tokio::time::timeout_at(deadline, in_flight.next()).await {
                Ok(next) => next,
                Err(_elapsed) => {
                    let skipped = queues.iter().map(VecDeque::len).sum::<usize>();
                    // Dropping the stream cancels every fetch future still in flight.
                    drop(in_flight);
                    stats.abandoned = pending.len();
                    report_pass_deadline(&mut pending, skipped, &mut sink);
                    break;
                }
            };
            let Some((finished, result)) = next else {
                break;
            };
            running[finished.class.index()] -= 1;
            // Match by identity: names are only validated unique by `config validate`,
            // and the runtime still builds every enabled account.
            if let Some(index) = pending
                .iter()
                .position(|account| std::ptr::eq(*account, finished))
            {
                pending.remove(index);
            }
            if result.result.is_ok() {
                stats.completed += 1;
            } else {
                stats.failed += 1;
            }
            sink(result);
        }
        stats.skipped = queues.iter().map(VecDeque::len).sum();
        tracing::debug!(
            target: "thegn::calendar",
            accounts = stats.accounts,
            started = stats.started,
            completed = stats.completed,
            failed = stats.failed,
            abandoned = stats.abandoned,
            skipped = stats.skipped,
            peak_active = stats.peak_active,
            "calendar pass finished"
        );
        stats
    }

    /// Fetch every account, returning results **per account**.
    ///
    /// Test-only: every page's lease is held until the returned vector is
    /// dropped, so production uses [`Self::list_events_each`], which lets each
    /// result be applied and released before the next account is fetched.
    #[cfg(test)]
    pub(crate) async fn list_events(
        &self,
        from: NaiveDate,
        to: NaiveDate,
        tokens: &BTreeMap<String, String>,
    ) -> Vec<AccountResult> {
        let mut out = Vec::with_capacity(self.accounts.len());
        let Some(window) = CalendarWindow::new(from, to, thegn_core::calendar::Tz::UTC) else {
            return out;
        };
        self.list_events_each(window, tokens, |r| out.push(r)).await;
        out
    }
}

fn report_pass_deadline(
    pending: &mut Vec<&AccountBackend>,
    skipped: usize,
    sink: &mut impl FnMut(AccountResult),
) {
    let abandoned = pending.len();
    tracing::warn!(
        target: "thegn::calendar",
        abandoned,
        skipped,
        "calendar pass deadline reached"
    );
    for account in pending.drain(..) {
        sink(AccountResult {
            account: account.name.clone(),
            provider: account.inner.provider_id(),
            result: Err(CalendarError::Timeout("calendar pass deadline")),
        });
    }
}

async fn fetch_account<'a>(
    account: &'a AccountBackend,
    window: &CalendarWindow,
    token: &str,
) -> (&'a AccountBackend, AccountResult) {
    let mut result = account.inner.list_events_window(window, token).await;
    // Stamp identity onto every event so ids are globally unique and the UI
    // can color by source.
    if let Ok(page) = result.as_mut() {
        let source = thegn_core::calendar::SourceId(format!(
            "{}:{}",
            account.inner.provider_id(),
            account.name
        ));
        if let Err(error) = page.stamp(&source, account.hue) {
            result = Err(error);
        }
    }
    (
        account,
        AccountResult {
            account: account.name.clone(),
            provider: account.inner.provider_id(),
            result,
        },
    )
}

#[cfg(test)]
#[path = "conformance_tests.rs"]
mod conformance_tests;

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
#[path = "secret_sentinel_tests.rs"]
mod secret_sentinel_tests;
