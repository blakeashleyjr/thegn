# calendar Specification

## Purpose

TBD - created by archiving change add-calendar-and-world-clock. Update Purpose after archive.

## Requirements

### Requirement: The date and clock widgets open a month calendar

Activating either the `date` or the `clock` masthead widget — by click, or by
`↵` with the bar focused — SHALL open a calendar popup anchored beneath it, and
a bindable action SHALL open the same popup from anywhere. The popup MUST show a
month grid, and MUST distinguish today from the selected day by different means
so both remain readable when they fall on the same cell. Days belonging to the
adjacent months MUST be visually subordinate to the focused month's.

The popup SHALL degrade rather than break: below the narrowest grid it MUST fall
back to a plain date/time readout, and it MUST render correctly on an
ASCII-only, non-colour terminal.

#### Scenario: Opening from the masthead

- **WHEN** a user clicks the date or clock widget
- **THEN** the calendar opens beneath that widget, showing the current month
  with today marked

#### Scenario: Opening from a keybinding

- **WHEN** a user presses the calendar chord
- **THEN** the calendar opens; pressing it again closes it

#### Scenario: Today and the selection coincide

- **WHEN** the selected day is today
- **THEN** both the today marking and the selection marking are still
  distinguishable

#### Scenario: A terminal too narrow for a grid

- **WHEN** the popup is opened on a terminal narrower than the tightest grid
- **THEN** a date, time and zone readout is shown instead of a broken grid

### Requirement: Month navigation is immediate and never blocks

The calendar SHALL support moving by day, week, month and year, jumping to
today, and jumping to the first or last day of the month, by keyboard and by
mouse. Because month geometry is computed locally, navigation MUST repaint
immediately for any month, whether or not that month's events are known — a
month with unknown events MUST show its grid at once and fill in event markers
when they arrive.

Paging by month from a day-of-month that the target month is too short to
contain MUST clamp for that month only, and MUST restore the original
day-of-month when paging on to a month long enough for it.

#### Scenario: Paging to a month whose events are not cached

- **WHEN** the user pages to a month with no cached events
- **THEN** the grid for that month renders immediately, and the event markers
  and agenda appear once the fetch completes

#### Scenario: Paging past a short month

- **WHEN** the user pages forward from the 31st into a 28-day month and then
  forward again
- **THEN** the selection is the 28th in the short month and the 31st in the next
  long one

#### Scenario: Mouse navigation

- **WHEN** the user clicks a day cell, a month chevron, or the today chip, or
  scrolls the wheel over the popup
- **THEN** the selection, month, or both change accordingly, and the popup stays
  open

### Requirement: World clocks are configurable and timezone-accurate

thegn SHALL show a configurable list of world clocks, always including the
user's own zone without configuration. Each clock MUST report its local time,
its daylight-aware zone abbreviation, its offset from the user's zone, and
whether it is on a different calendar date.

Offsets MUST be derived from the IANA database at the instant being displayed,
never stored, so that sub-hour offsets and periods when two zones disagree about
daylight saving are correct without special cases. The timezone database MUST be
available without relying on system-provided zone files.

A configured zone name that the database does not know MUST warn and omit that
one clock rather than failing startup, and configuration validation MUST report
it with a suggested correction.

Each clock row MAY override the inherited `[calendar] time_format` with a
minute-safe strftime format. An empty override MUST inherit the resolved global
12-hour or 24-hour setting, including the locale result of `auto`. Formats
that render seconds or fractional seconds MUST be rejected by strict
validation and normalized to inheritance during tolerant loading, because the
world-clock popup refreshes at minute resolution. Formatted output MUST be
bounded and terminal-safe before it becomes a cell.

Each clock reading's `day_delta` MUST be the signed difference in local
calendar dates from home at the displayed instant, in the range `-2..=2`.
When `show_date = true`, a row MUST show its local date as `YYYY-MM-DD` and
MUST omit the redundant day marker. When `show_date = false`, the row MUST
retain the weekday and show `format!("{d:+}d")` for every nonzero `day_delta`.
These rules apply independently to each row, including the synthesized home
row.

#### Scenario: A zone on a sub-hour offset

- **WHEN** a clock is configured for a zone offset by a fraction of an hour
- **THEN** its offset from the user's zone is reported with minute precision

#### Scenario: Two zones mid-transition

- **WHEN** one zone has entered daylight saving and another has not
- **THEN** the reported difference between them reflects both zones' offsets at
  that moment

#### Scenario: An unknown zone name

- **WHEN** a clock names a zone the database does not contain
- **THEN** thegn warns, omits that clock, and continues; and configuration
  validation reports the name with a suggested correction

#### Scenario: Mixed row presentation policies

- **WHEN** one row inherits a 12-hour setting, another uses a 24-hour strftime
  override, and a third sets `show_date = true`
- **THEN** each row uses its own resolved policy; the date row shows
  `YYYY-MM-DD` without a relative marker, while rows with `show_date = false`
  retain the weekday and signed day marker when their dates differ

#### Scenario: A seconds-bearing row format

- **WHEN** a row format contains `%S`, `%T`, `%r`, `%X`, `%s`, or fractional
  seconds
- **THEN** strict validation reports the unsupported minute cadence, and a
  tolerant runtime load falls back to the inherited calendar time format

### Requirement: Events are read from configurable sources

thegn SHALL read calendar events from any number of configured accounts, each
naming a provider. It MUST support a local iCalendar file, a directory of them,
a subscribed iCalendar URL, a CalDAV collection, and an external program.

Sources are read-only: thegn MUST NOT modify a provider's data.

For iCalendar events, `updated_at_ms` MUST use a successfully parsed
`LAST-MODIFIED` value, including the Unix epoch value of zero, and MUST fall
back to a successfully parsed `DTSTAMP` only when `LAST-MODIFIED` is absent or
invalid. If neither timestamp parses, it MUST be zero.

Each account MUST be independent — one account failing MUST NOT discard,
overwrite, or delay another account's events — and every event MUST carry the
identity of the account it came from, so events with the same provider-side
identifier from different accounts do not collide.

A refresh interval MUST be floored at a minimum regardless of configuration, so
a misconfigured value cannot poll a provider in a tight loop.

#### Scenario: A directory of iCalendar files

- **WHEN** an account points at a directory containing `.ics` files
- **THEN** every file in it is read as one calendar, and files that are not
  `.ics` are ignored

#### Scenario: One account is broken

- **WHEN** one configured account fails to fetch and another succeeds
- **THEN** the working account's events are stored and shown, and the failing
  account keeps its previously cached events

#### Scenario: A command account has no program name

- **WHEN** a command account has a missing, empty, or whitespace-only first
  `command` entry
- **THEN** configuration validation reports the account's `command` field as
  required for provider `command`

#### Scenario: A refresh interval of zero

- **WHEN** an account configures a refresh interval below the minimum
- **THEN** the minimum is used

#### Scenario: A configured credential cannot be resolved

- **WHEN** an account configures a `token` reference that does not resolve
  (unset environment variable, missing or unreadable file, unavailable keyring)
- **THEN** that account fails with a redacted account error before any network
  request, other accounts are unaffected, and an account with no `token` at all
  still fetches without an `Authorization` header

### Requirement: Source admission is a bounded, all-or-nothing budget

Every calendar backend SHALL be constructed with a typed, nonzero per-account
admission budget derived from `[calendar] max_events`. Configuration MUST
reject `max_events` below 1 or above 10000, and zero MUST NOT mean unlimited.
The budget MUST be enforced while a source is parsed or decoded — before the
next event is built — and it MUST cover events, deletions, and retained bytes.
The byte budget MUST scale with `max_events`. For whole-document sources
(local and subscribed iCalendar), only events that can occur within the sync
horizon MUST count toward the budget; events outside it are neither admitted
nor cached, so a month outside `horizon_past_days`/`horizon_future_days` shows
no events for those accounts, as it already does for server-windowed sources.
It MUST also enforce per-event size and child-count ceilings, a
content-line ceiling, and a source-document ceiling. A process-wide budget
MUST bound admitted records and reserved bytes across every concurrent fetch.
Reservations MUST be non-blocking, and each MUST be released when the data it
accounts for is dropped.

A source that exceeds any budget MUST fail with a typed admission error. A
truncated result MUST NOT be published. The account MUST keep its previous
cached events and sync cursor, record the failure as its sync error, and show
the user which account and limit refused it. It MUST NOT show the same
condition again on every retry. An incremental fetch refused for the account's
own volume MUST be retried once as a full fetch, so a large delta cannot wedge
the account.

#### Scenario: A source over max_events

- **WHEN** a source returns more events plus deletions than `max_events`
- **THEN** the fetch fails with an admission error, the account's cached
  events and sync cursor are unchanged, and the error is recorded

#### Scenario: max_events set to zero

- **WHEN** `max_events = 0` is configured
- **THEN** config validation reports it as an error and the runtime uses the
  default budget, never an unlimited one

#### Scenario: The shared budget is in use

- **WHEN** concurrent fetches hold the process-wide budget
- **THEN** a further fetch is refused immediately with a typed error, and
  nothing is recorded that would delay its next attempt

#### Scenario: A long-history subscribed feed

- **WHEN** a subscribed iCalendar feed holds more past events than
  `max_events`, but few of them fall within the sync horizon
- **THEN** only the events that can occur in the horizon are counted and
  cached, and the feed is admitted

#### Scenario: An incremental delta over the budget

- **WHEN** a CalDAV or plugin delta holds more changes than `max_events`
- **THEN** the fetch is retried once as a full fetch, and the account is
  refused only if that also exceeds the budget

### Requirement: Recurring events are expanded correctly across daylight saving

thegn SHALL expand recurring events from their recurrence rule, including
excluded and additional dates. Expansion MUST be performed in the event's own
timezone using wall-clock arithmetic, so a repeating event keeps its local time
across a daylight-saving transition rather than shifting.

A recurrence that names a day a given month does not contain MUST skip that
month rather than moving the occurrence to a nearby day. An occurrence landing
in a nonexistent local time MUST be shifted by the transition's width, keeping
distinct occurrences distinct; one landing in a repeated local time MUST resolve
to the earlier instant. An excluded occurrence MUST still count against a rule's
occurrence limit.

Week numbers MUST count weeks starting on the rule's week start, with week 1
being the first week that has at least four days in the year. A set-position
selection MUST apply to each interval of the rule's frequency. When BYSETPOS is
present on a secondly, minutely or hourly rule that uses BYMINUTE/BYSECOND
expansion, the expander MUST return a typed refusal until it can select from
the resulting candidate set.

Expansion MUST be bounded by the requested window, so a rule with no end costs
no more than one with an end.

#### Scenario: A weekly meeting across a transition

- **WHEN** a weekly event in a zone that observes daylight saving is expanded
  across the transition
- **THEN** every occurrence keeps the same local time, and their absolute
  instants differ by the transition

#### Scenario: A monthly rule on a day some months lack

- **WHEN** a monthly recurrence falls on a day-of-month that a given month does
  not have
- **THEN** no occurrence is produced for that month

#### Scenario: A week-number rule with a Sunday week start

- **WHEN** a yearly rule selects week 1 with weeks starting on Sunday
- **THEN** week 1 is the Sunday-start week containing January 4th, not the
  ISO week 1

#### Scenario: A set position on an hourly rule

- **WHEN** an hourly rule limited to some hours selects set position 2
- **THEN** no occurrence is produced, because each hour holds one candidate

#### Scenario: A rule with no end date

- **WHEN** an unbounded recurrence is expanded over a one-month window
- **THEN** only that month's occurrences are produced and expansion terminates

### Requirement: Calendar expansion is window-intersected and budgeted

Calendar expansion SHALL resolve an event's span and intersect it with the
requested date window before enumerating occupied dates. A span wholly outside
the window MUST require no lifetime-sized date walk, and overlap MUST be decided
from the span's boundaries, never by materializing its dates. All-day DTEND and
a timed end at exactly local midnight (sub-seconds included) remain exclusive,
zero-duration events remain point events, and inverted or unrepresentable spans
MUST produce a typed error — including a same-day inversion — rather than a
fabricated one-day event. Date arithmetic at the representable extremes SHALL be
checked.

A recurring event SHALL include every instance whose span overlaps the window,
including an instance that starts before the window (the expansion looks back by
the event's own duration). A rule without COUNT MAY be fast-forwarded to the
window; a COUNT rule is walked from DTSTART under the shared work budget.

A defect in ONE source row — a malformed span, or a payload/child-entry
ceiling only that row exceeds — SHALL cost that row alone: it is skipped and
counted, the rest of the expansion stands, and the view reports itself
incomplete. Only the shared budget dimensions, an invalid window, or an
arithmetic failure MAY fail the whole call. (A bad row stays in the cache, so
escalating it would blank the month and silence reminders permanently.)

One expansion budget SHALL cover the whole call — source visits, recurrence
work (every period, candidate, BY-part cross product, RDATE and EXDATE
visited), materialized occurrences, occupied-date bucket entries, and retained
bytes — across all source rows, together with a per-row payload and
child-entry ceiling applied to every row. Retained bytes MUST be reserved
before a payload is cloned. Exhaustion MUST return a typed error rather than a
plausible partial calendar. Date buckets SHALL share each materialized
occurrence's payload, and reminder evaluation SHALL consume the unique
occurrence list so a multi-day event cannot duplicate notifications.

#### Scenario: A century-scale event is queried for one day

- **WHEN** an event spans centuries and the requested window contains one day
- **THEN** expansion performs work proportional to that window and returns one
  shared occurrence handle for the matching day

#### Scenario: A long instance began before the window

- **WHEN** a COUNT=1 or RDATE instance started twenty years ago and ends tomorrow
- **THEN** today's one-day query includes it without walking the twenty years

#### Scenario: Expansion exceeds its shared budget

- **WHEN** source rows or recurrence candidates exhaust any expansion budget
- **THEN** the month keeps its last valid snapshot marked stale, or shows
  "unavailable" on first load (never "no events"), and reminders raise nothing
  and keep their evaluation cursor for retry

#### Scenario: A reminder evaluation is acknowledged

- **WHEN** the off-loop reminder check finishes the window it was handed
- **THEN** the reminder cursor advances to exactly that window's end, only on
  success, and an acknowledgment for a window no longer in flight is ignored

#### Scenario: A cached row cannot be decoded or is malformed

- **WHEN** a cached calendar row fails to deserialize, or its span is malformed
- **THEN** the readable events still show, their reminders still fire, the
  month is marked incomplete, and a cache query failure is reported as
  unavailable rather than an empty month

#### Scenario: The agenda is hidden

- **WHEN** `show_agenda` is off and a month is unavailable, stale or incomplete
- **THEN** the month grid's own header reports that state

### Requirement: Event status is consistent across calendar views

The calendar SHALL use one status policy for markers, agenda rows, reminders,
next-event selection, and busy-time views. Confirmed and tentative events SHALL
count toward markers, reminders, next-event, and busy time. Tentative agenda
rows MUST be visibly distinct using a terminal-safe label or dim treatment.
Cancelled events SHALL remain visible in the agenda with a terminal-safe
cancelled label or strike-through, but MUST NOT count toward markers, reminders,
next-event, or busy time. A cancellation-only iCalendar component without
`DTSTART` SHALL remove its matching occurrence or series, subject to `SEQUENCE`
ordering.
UID-scoped iCalendar cancellations in an incremental CalDAV page SHALL remain
separate from explicit DAV resource deletions. A cancellation in a resource
that also contains another event MUST NOT delete that unrelated event.

The iCalendar parser SHALL retain each event's optional `SEQUENCE` and report
effective cancellation records with the component UID, optional
`RECURRENCE-ID`, and optional `SEQUENCE`; providers add source and resource
identity. Missing `SEQUENCE` sorts as revision zero, while the retained
metadata remains absent. For event components with the same UID and recurrence
identity, lower revisions are discarded and all tied highest revisions remain
in document order. A bodyless master cancellation at a revision equal to the
newest event revision cancels the series; a lower revision is ignored. A full
cancelled master retains the existing event precedence and does not trigger
series-wide removal. Cancellation components need no `DTSTART` or `DTEND`.

#### Scenario: A bodyless cancellation preserves its target and revision

- **WHEN** a cancellation component contains a UID, optional `RECURRENCE-ID`,
  and optional `SEQUENCE` without event times
- **THEN** the parser reports the exact series or instance identity and the
  supplied revision without requiring `DTSTART` or `DTEND`

#### Scenario: Revisions tie within one document

- **WHEN** event components share a UID and recurrence identity with equal
  highest sequence values
- **THEN** all tied components remain in document order, and cancellation
  records identify cancelled tied revisions

#### Scenario: Bodyless master cancellations tie

- **WHEN** bodyless master cancellations share a UID and the highest revision,
  including a missing sequence tied with explicit `SEQUENCE:0`
- **THEN** each cancellation record remains in document order, and the series
  is removed once

The cache SHALL retain provider revisions for event rows and cancellation
fences, scoped by source/account, provider resource, UID and optional
recurrence ID. A cancellation older than its cached row SHALL leave that row
unchanged. A cancellation fence SHALL prevent replay of an older event from
restoring the cancelled identity. Legacy cached rows without revisions SHALL
remain readable with an explicit unknown revision. Missing provider sequence
SHALL remain NULL in stored rows and fences while ordering like sequence zero;
explicit zero ties with missing sequence, and any positive known sequence sorts
newer. Full replacements SHALL compare matching identities against cached
revisions before replacing them. A master cancellation applies to all cached
recurrence components in its resource and UID scope, and its fence SHALL block
older detached-instance replays. A store page SHALL be able to carry resource
tombstones and revisioned cancellations together, and replacement snapshots
MAY carry cancellations as well.

#### Scenario: A tentative event is displayed

- **WHEN** a tentative event appears in the selected day
- **THEN** it counts toward the month's event marker and is labeled or dimmed
  in the agenda, while reminders and next-event still include it

#### Scenario: A cancelled event is displayed

- **WHEN** a full cancelled event appears in the selected day
- **THEN** it remains labeled or struck through in the agenda, but is excluded
  from the marker, reminders, next-event, and busy-time views

### Requirement: Series and recurrence instances have distinct event identities

An iCalendar component's UID SHALL identify its logical series, and its
optional `RECURRENCE-ID` SHALL identify the occurrence it overrides. The
plugin event model SHALL accept and serialize `recurrence_id` as an optional
field, with older events that omit it retaining their existing meaning.
Host event IDs SHALL include the calendar source/account and the normalized
provider resource when present and the normalized recurrence instance when
present, so masters, their overrides, same-UID resources, and matching UIDs
from separate accounts cannot collide. Identity fields SHALL be encoded
unambiguously, and timed recurrence IDs SHALL retain accepted subsecond
precision.

During expansion, a detached override SHALL replace only the generated
occurrence with the same normalized recurrence ID, including when its new
start moves to another date. A cancelled detached override SHALL suppress
only that generated occurrence. Windowed cache reads and ICS admission SHALL
retain detached components when either the replacement span or original slot
is relevant. Components with equal sequence and identity SHALL be ordered
deterministically so snapshots and deltas select the same value. Component
order SHALL NOT change parsed components or expanded calendar ordering.

#### Scenario: An override moves across a query boundary

- **WHEN** an occurrence in August moves to September
- **THEN** an August query retains the override to suppress the original slot,
  and a September query returns the moved occurrence

#### Scenario: Same series UID exists in two CalDAV resources

- **WHEN** two opaque resource hrefs in one account contain the same UID and
  recurrence key
- **THEN** updating or deleting one resource leaves the other resource's
  cached component available

#### Scenario: A recurring series has multiple detached components

- **WHEN** one iCalendar resource contains a master and multiple components
  with the same UID and distinct `RECURRENCE-ID` values
- **THEN** each component remains independently addressable through parsing,
  cache reload, query, and rendering

#### Scenario: A plugin omits recurrence identity

- **WHEN** an older plugin sends an event without `recurrence_id`
- **THEN** the event deserializes as a series or one-off with its prior ID

#### Scenario: A cancelled detached occurrence

- **WHEN** a cancelled detached component has the same UID and recurrence ID
  as one generated occurrence
- **THEN** only that generated occurrence is omitted

#### Scenario: An older cancellation arrives after a newer event

- **WHEN** the cache has a newer revision for the same source, resource, UID
  and recurrence ID
- **THEN** the older cancellation leaves that event and unrelated cache rows
  intact

#### Scenario: An older event is replayed after cancellation

- **WHEN** an older event revision arrives after its cancellation fence
- **THEN** the event remains absent, while a newer revision may restore it

#### Scenario: A cancellation shares a CalDAV resource with another event

- **WHEN** a delta resource contains a cancellation-only component and an
  unrelated live event
- **THEN** the cancelled UID is removed while the live event remains cached

### Requirement: Reminders are raised through the notification system

When reminders are enabled, thegn SHALL raise a notification ahead of an event
that carries a reminder, using a configurable default lead time for events whose
source supplies none. Reminders MUST be delivered as ordinary notifications, so
existing notification routing, priority, quiet-hours and desktop settings apply
without calendar-specific configuration.

A reminder MUST be raised once and not repeat, including across a restart. A
cancelled event MUST NOT raise one. A large jump in the system clock MUST NOT
cause a backlog of reminders to be raised at once.

The firing identity MUST include the calendar source/account, series and
recurrence instance, occurrence start, and trigger lead, independent of event
text and inbox rows. The claim, any routed inbox row, and a durable delivery
record MUST commit together or be represented by a recoverable outbox. Failed
database operations MUST leave the firing retryable. Pending and completed
claims MUST be retained for at least 30 days, longer than the maximum supported
lead and catch-up window; pruning or dismissing inbox rows MUST NOT remove a
claim. The outbox MUST persist a normalized automation event keyed by the
canonical firing identity, including routes that suppress inbox recording.

Each channel handoff MUST record progress for the exact claim generation.
Before a handoff, a crash leaves that channel pending for recovery. After a
handoff, recovery MUST NOT repeat an at-most-once channel; channels whose
provider supports idempotency MAY retry at-least-once using the firing identity.
The implementation MUST document which guarantee applies to desktop, sound,
in-app toast, push, and automation delivery. A superseded schedule generation
MUST NOT claim or publish a reminder.

The due check MUST NOT require its own timer and MUST NOT run at all when no
account is configured or reminders are disabled.

#### Scenario: A reminder fires once

- **WHEN** an event's reminder lead time is reached
- **THEN** exactly one notification is raised, and subsequent checks before the
  event starts raise no further ones

#### Scenario: Restarting after a reminder fired

- **WHEN** thegn is restarted and the due check runs again for the same
  occurrence
- **THEN** no duplicate notification is raised

#### Scenario: Recovering a committed reminder after restart

- **WHEN** the process stops after committing the firing and its pending outbox
  state but before a channel handoff
- **THEN** startup recovery resumes the pending handoff without creating a
  second firing or automation event

#### Scenario: Crash around a channel handoff

- **WHEN** the process stops immediately before or after an enabled channel
  handoff
- **THEN** recovery follows that channel's documented at-most-once or
  idempotent at-least-once guarantee and records progress against the winning
  claim generation

#### Scenario: Inbox lifecycle does not clear reminder history

- **WHEN** a reminder inbox row is dismissed or pruned
- **THEN** its pending or completed firing claim remains available for recovery
  or duplicate suppression

#### Scenario: A crash before the durable firing commit

- **WHEN** the process stops before the claim, inbox row, and pending delivery
  state commit
- **THEN** no completed claim blocks the firing, and a later check can retry it

#### Scenario: Reminders are disabled

- **WHEN** reminders are turned off, or no account is configured
- **THEN** no due check is scheduled and no idle wake is incurred for it

### Requirement: The clock is accurate to its displayed resolution

The masthead clock SHALL update when the displayed text would change — on the
minute boundary for a minute-resolution format, and each second only when the
configured format renders seconds. Updating MUST repaint only the bars, never
the full chrome, and MUST NOT introduce a polling timeout on the idle path.

Both bar format strings MUST be validated when configuration loads. An invalid
format MUST warn and fall back to the default for that field, because the
formatting failure would otherwise surface as a crash during rendering.

#### Scenario: Crossing a minute boundary

- **WHEN** the wall clock crosses a minute
- **THEN** the clock repaints, and only the bar regions are recomposed

#### Scenario: An invalid format string

- **WHEN** a bar format string contains an invalid specifier
- **THEN** loading warns and uses the default for that field, and rendering
  proceeds normally

#### Scenario: The popup is open across midnight

- **WHEN** the calendar is left open past midnight
- **THEN** the highlighted day advances to the new date

### Requirement: Bounded terminal-safe calendar display text

Calendar-derived strings SHALL be projected through one terminal-safe scalar/cell-bounded display policy before rendering or reminder publication, without changing raw provider values.

#### Scenario: Hostile provider title

- **WHEN** an event title or calendar name contains cursor controls or excess text
- **THEN** agenda cells SHALL emit a bounded single-row projection and SHALL NOT paint outside the popup rectangle

#### Scenario: Configured clock labels

- **WHEN** a legacy world-clock label requires sanitation
- **THEN** validation SHALL issue an advisory warning and width calculation and drawing SHALL use the same sanitized value

#### Scenario: Reminder composition

- **WHEN** a reminder uses an untrusted title, URL or location
- **THEN** each field and the final message SHALL remain bounded and single-row

#### Scenario: Semantic round-trip

- **WHEN** an event is displayed
- **THEN** original provider values SHALL remain available unchanged for semantic operations
