---
id: calendar
title: Calendar & clocks
parent: bars
order: 8
actions: [open-calendar]
---

# Calendar & world clocks

`Alt-d` opens the calendar, and so does clicking the date, the clock or the
weather in the top-right corner. It drops down under whichever you clicked.

Three blocks, stacked — four with `[weather]` on: a month grid, the selected
day's agenda, the current weather, and your world clocks. The grid and the
clocks need no configuration beyond a zone name; the agenda depends on having
an event source, and the weather block appears only once you turn `[weather]`
on.

```
╭─ Calendar ───────────────────────────────────────────── esc ─╮
│ ⟨h⟩ August 2026 ⟨l⟩                       today · Fri 21 Aug │
│      Mo   Tu   We   Th   Fr   Sa   Su                        │
│ w31  28   29   30   31    1    2    3                        │
│ w32   4    5    6    7    8    9   10                        │
│ w33  11   12   13●  14   15   16   17                        │
│ w34  18   19   20  [21]  22●  23   24                        │
│ w35  25   26●  27   28   29   30   31                        │
│ w36   1    2    3    4    5    6    7                        │
│                                                              │
│ AGENDA · Fri 21 Aug                                 3 events │
│  09:30-10:00  standup                                   work │
│  all day      ooo: jo                               personal │
│                                                              │
│ WEATHER · Berlin                                             │
│  ☀ Sunny         24°C  feels 25°C  H 26°C L 14°C  41%  8 km/h│
│  Sat             ☀     25°C / 15°C                           │
│  Sun             ☁     19°C / 13°C                           │
│                                                              │
│ WORLD CLOCKS                                                 │
│  local    Fri  21:04  CEST                                   │
│  tokyo    Sat  04:04  JST    +7h  +1d                        │
╰──────────────────────────────────────────────────────────────╯
```

Today is accented and underlined; the selected day wears a highlight. The two
are drawn differently on purpose, so you can still see which day is today after
moving the cursor off it. Days borrowed from the neighbouring months are dimmed,
and a dot marks a day with events.

## Moving around

| Keys                           | Effect                                             |
| ------------------------------ | -------------------------------------------------- |
| `h` `l` or `←` `→`             | previous / next day                                |
| `j` `k` or `↓` `↑`             | next / previous week                               |
| `[` `]` or `PageUp` `PageDown` | previous / next month                              |
| `{` `}` or `Shift-PageUp/Down` | previous / next year                               |
| `g` `G`                        | first / last day of the month                      |
| `t`                            | jump back to today                                 |
| `Tab`                          | move between the grid and the agenda               |
| `Enter`                        | focus the day's events; on an event, open its link |
| `r`                            | re-fetch the visible month                         |
| `Esc` `q`                      | close                                              |

With the agenda focused, `j` `k` walk the day's events instead. Moving to a day
with no events hands focus back to the grid, so `j` `k` move by week again.

Month arithmetic is instant — the grid never waits on anything, so you can page
through a year as fast as you can hold a key. If you land on a month whose
events aren't cached yet, the grid appears immediately and the dots and agenda
fill in a moment later.

A long day's agenda is windowed: it scrolls to keep the selected event visible,
and the header says which rows are shown (for example `12 events · 3-9 shown`).
Moving down past the last visible row brings the next event into view, and
`Enter` opens the link of the event you can see. The selection follows the event
itself, so a refresh that reorders or adds events does not move it to a
different one.

The mouse works too: click a day to select it, click `⟨h⟩` / `⟨l⟩` to page, click
`today` to jump back, and scroll anywhere in the popup to change month.

Paging months from the 31st does what you'd expect rather than what's easy: Jan
31 → Feb 28 → Mar **31**. The clamp to a short month is remembered as temporary.

## World clocks

Add a `[[calendar.clocks]]` entry per zone. Your own zone is always shown first
and doesn't need configuring.

```toml
[[calendar.clocks]]
zone = "Asia/Tokyo"
label = "tokyo"        # optional; defaults to the city from the zone

[[calendar.clocks]]
zone = "America/New_York"
```

Each row shows the weekday, the time, the DST-aware abbreviation (`EST` vs
`EDT`), how far ahead or behind your zone it is, and a signed day marker such
as `+2d` or `-1d` when its local date differs from yours. Set `format` on a
row for a minute-safe strftime override; an empty value inherits
`[calendar] time_format` (including its locale-driven `auto` choice, based on
the territory tables from CLDR 48 / ICU 78.3). Set `show_date = true` to
replace that row's weekday and relative marker with its local date as
`YYYY-MM-DD`.

Formats are validated before drawing and pass through the bounded calendar
display projection, so control-producing output such as `%n` or `%t` is safe
and clipped. Formats that render seconds (`%S`, `%T`, `%r`, `%X`, `%s`, or
fractional seconds) are rejected by `thegn config validate` and normalized to
inherited `time_format` during a normal load; world-clock rows keep the
existing minute-resolution refresh cadence.

Offsets are computed fresh every time, never stored, so half-hour zones
(`Asia/Kolkata`, `Asia/Kathmandu`), Lord Howe's 30-minute DST, and the weeks
when two zones disagree about whether summer time has started are all simply
correct. Zone data is compiled into the binary, so this works with no system
`tzdata` — in a container, or on Windows.

A zone name that doesn't exist warns and drops that one clock rather than
failing startup. `thegn config validate` reports it properly, with a suggestion:

```
calendar.clocks[0].zone: unknown IANA time zone "America/New_Yrok",
  did you mean "America/New_York"?
```

## Weather

Off by default. Turn it on and the popup grows a `WEATHER · <place>` block
above the world clocks — condition, temperature, what it feels like, the day's
high and low, humidity, wind, and a short forecast strip:

```toml
[weather]
enabled = true              # the consent step: nothing is fetched until this
location = "Berlin"         # or "" to let the provider infer a city from your IP
units = "auto"              # "auto" follows your locale; or "metric" / "imperial"
show_forecast = true        # the day strip
forecast_days = 3
```

Enabling it is the moment thegn first contacts a weather provider; with
`enabled = false` no thread runs and no request is ever made. The only thing
sent is `location`, and thegn never reads an OS location service.

The block is never a placeholder. Past `stale_after_secs` the heading gains an
age note (`3h ago`) so you know what you're looking at, and past
`hard_expiry_secs` the block — and the `weather` bar widget with it —
disappears rather than show a stale sky. Readings are cached, so the popup has
one the moment it opens after a restart, and both it and the
[[bars|weather widget]] always show the same reading.

## Events

Configure one or more `[[calendar.accounts]]`. Sources are read-only — thegn
displays your calendar, it never writes back to it.

```toml
[[calendar.accounts]]
name = "work"                  # also the cache key: unique, and stable
provider = "ics_url"
url = "https://calendar.google.com/calendar/ical/…/basic.ics"
color = "teal"
```

| Provider  | Use it for                                                                                                       |
| --------- | ---------------------------------------------------------------------------------------------------------------- |
| `ics`     | a local `.ics` file, or a **directory** of them — which is the vdir layout `vdirsyncer` and `khal` already write |
| `ics_url` | a subscribed `.ics` / `webcal://` link                                                                           |
| `caldav`  | a CalDAV collection — the only provider with real deltas, so deletions sync too                                  |
| `command` | any program that prints events as JSON — see below                                                               |

Remote calendar HTTP is deliberately restrictive: `ics_url` accepts HTTPS,
HTTP, and `webcal://` (normalized to HTTPS); CalDAV accepts HTTPS or HTTP.
Userinfo, redirects, automatic decompression, and ambient proxy settings are
refused. Destinations must resolve to public unicast addresses by default. A
trusted LAN calendar may set `allow_private_network = true`; that permission
still rejects unspecified, multicast, and broadcast addresses. Query strings
are retained for signed subscriptions but are never included in errors or
diagnostics. Responses are streamed with a 32 MiB hard cap, and compressed
responses are rejected rather than decompressed. Error bodies are discarded under a separate
8 KiB cap, including a declared-length check before reading. HTML, text, or JSON
errors from authentication gateways are accepted only for discard; their contents
are never parsed or shown. Successful bodies must use a supported ICS or DAV
media type.

There's deliberately no Google or Outlook integration: both need an OAuth client
registration and a consent flow, and both hand out a secret `.ics` URL that
`ics_url` already reads. Fastmail, Nextcloud and Proton do too.

An account `token` is resolved as a secret reference before its request.
`env:`, `file:` and `keyring:` references are supported; a bare value is used
literally. An unresolved reference fails that account's sync with an
authentication error and sends no request. With no token, the request is
unauthenticated.

Subscribed URLs are re-fetched conditionally, so an unchanged calendar costs one
`304` and no parsing. CalDAV goes further and asks only for what changed since
last time, which is how a deletion on the server becomes a deletion here rather
than an event that lingers until the next full refetch. Automatic syncs are
floored at one minute apart no matter what `refresh_interval_secs` says. Press
`r` in the calendar popup to bypass cache freshness and refetch accounts within
the configured sync horizon.

CalDAV replies are read strictly. A malformed, truncated or unauthorised reply
fails the sync and keeps the cache instead of appearing as an empty calendar.
Only a response-level 404 removes an event; a failed property does not. A
CalDAV changes-only reply without a sync token is not applied; that sync falls
back to one full fetch, as it does when the server rejects the token.

One damaged CalDAV resource fails the whole sync, not just itself: if any resource
in a reply is truncated or has mismatched BEGIN/END lines, thegn applies none of
that reply, keeps the events and sync position it already has, and tries again
next time. Only a single bad event inside an otherwise sound resource (for
example one with no start time) is set aside, counted in the diagnostics and left
out while its neighbours are kept.

Each background sync also refreshes the month on screen as well as the current
month. If you page through months quickly, only the last month you land on is
fetched and drawn.

Events are cached, so they are there the moment the popup opens and survive a
restart. A sync that fails leaves the cache alone — you get yesterday's calendar
rather than an empty one — and a provider that returns an empty calendar when
thegn has events cached is treated as suspect rather than believed. A calendar
whose only remaining entries are cancellations is believed, so the cancelled
events disappear instead of being kept as a suspect empty response.

An event thegn cannot read (for example, one with a missing start, an invalid or
duplicated field, or an unknown time zone) is left out rather than guessed. For
local calendars, subscribed calendar URLs, and CalDAV, thegn tells you once per
calendar how many problems it found; the notice returns only when the count changes.
Refused events are also counted by reason, without event details, such as
`rejected: end precedes start (2)`. Reasons include empty UID, mixed all-day
and timed endpoints, end before start, incompatible recurrence values and an
unknown time zone. Diagnostic detail is bounded; when the limit is reached, an
event's quarantine count is kept even if its optional rejection reason cannot be
retained. The last applied page's problem counts for each configured
account are kept and listed by `thegn doctor` under `Calendar diagnostics`;
`--json` includes them in `calendar_diagnostics`. Doctor only reads the state
database and does not create it.

Accounts sync independently: up to four network accounts (subscribed links and
CalDAV) are fetched at once, while command plugins run one at a time. Each
account's events appear as soon as it finishes, so one slow or unreachable
server does not hold up the others.

A whole sync pass is also bounded: if accounts are still fetching after a fixed
limit, currently ten minutes, thegn stops waiting for them, reports each as
timed out and keeps the events it already has for them. Accounts that had not
started yet wait for the next sync.

For a recurring event, an override with its `RECURRENCE-ID` replaces the
generated occurrence, even if it moves to another day; a cancelled override
hides that occurrence. Events at the same time are listed in a stable order.
A cancellation-only update with no new start time is applied too: with a
`RECURRENCE-ID` it hides that occurrence, and without one it removes the series.
When a calendar carries two versions of the same event, the higher `SEQUENCE`
wins, so an older cancellation cannot remove a newer confirmed event.

Event status is applied consistently across calendar views. Confirmed and
tentative events count toward month dots, reminders, next-event, and busy time;
tentative agenda rows are dimmed and labeled `tentative`. A full event marked
cancelled remains visible in the agenda, dimmed and labeled `cancelled`, but
does not count toward month dots, reminders, next-event, or busy time. A
cancellation-only update is a tombstone: it removes the matching occurrence or
series from the cache.

When an upgrade changes how cached events are keyed, cached events stay visible
and every calendar account downloads a full snapshot once.

An event marked free (`TRANSP:TRANSPARENT` in iCalendar, `"busy": "free"` from
a command plugin) is shown dimmed in the agenda. It is still listed and its
reminders still fire; only its busy status differs. Tentative status also
counts as busy unless the event is independently marked free.

Across local calendar files, subscribed links, and CalDAV, `TRANSPARENT` means
free, while `OPAQUE` or an absent `TRANSP` means busy; an unrecognised value is
reported as an event problem and stays busy, and a command plugin's `busy` value
is used exactly as sent.

Each reminder firing is claimed in the state database before delivery, so it
fires at most once, even with several thegn instances on one state directory,
and does not fire again after its inbox entry is dismissed. Claims last 30
days. The claim identity uses the calendar source, series and recurrence
instance, occurrence start, and lead time, not event text or the inbox row. A
crash after claiming can drop a reminder; a crash while desktop, toast, sound,
or push delivery is in progress can leave only some channels notified. Claims
are not retried, and a claim error means nothing is delivered. Inbox recording,
automation submission, and transient channel delivery do not yet share a
recoverable transaction.

`max_events` (default 2000, allowed 1–10000) is an admission budget per
account, not a display limit. It counts the events plus deletions that fall in
the sync horizon (`horizon_past_days` to `horizon_future_days`). For `.ics`
files and subscribed links, which often carry years of history, events that
cannot occur in the horizon are skipped: they are neither counted nor cached.
One exception is a recurrence override whose original occurrence is in or near
the horizon: it is kept, and counted, even if it moves outside the horizon,
because it is what suppresses the original slot; if you page to its destination
date it is shown there. Apart from that exception, paging the popup to a month
outside the horizon shows nothing for those accounts — the same as for CalDAV,
which asks its server for the horizon only. Widen `horizon_past_days` /
`horizon_future_days` to see further back or ahead. Recurring series that can
still reach the horizon are kept in full,
and a series that repeats by `COUNT` rather than `UNTIL` cannot be ruled out
without expanding it, so such a feed still counts every one of them. The
account's byte budget grows with `max_events` (above about 4000, where it
leaves its floor), so raising it is the fix for either kind of overflow.

The budget is enforced while a source is being parsed. A source that goes over
is refused as a whole. It is never truncated, because a truncated full fetch
would replace the cache with a prefix and move the sync cursor past the events
that were cut. The account keeps its previous events and cursor, and a toast
names the account and the limit (once, not on every retry). A CalDAV or plugin
delta that is over the budget is retried once as a full fetch. Single oversized
events, very long content lines, and oversized local files are refused the
same way. All accounts share one process-wide budget. When other syncs are
holding it, a sync is refused immediately and tried again on the next sync
instead of waiting. `0` is rejected by `thegn config validate` and runs as the
default; it does not mean unlimited.

Recurring events are expanded from their `RRULE` in the event's own timezone,
which is what keeps a weekly 09:00 meeting at 09:00 across a daylight-saving
change instead of drifting an hour twice a year.

An event's start remains an occurrence when it has no `RRULE`; `RDATE` adds
dates and `EXDATE` removes matching occurrences. YEARLY rules support year-wide
`BYDAY`, month-wide `BYMONTHDAY`, and `BYYEARDAY`/`BYWEEKNO` selectors combined
with month and day limits. HOURLY and MINUTELY rules expand each interval by
`BYMINUTE` and `BYSECOND` as RFC 5545 describes, so `FREQ=HOURLY;BYMINUTE=0,30`
repeats every half hour. A leap second (`BYSECOND=60`) cannot be represented in a
sub-daily rule and is refused rather than silently dropped.

## Writing a plugin

A `command` account runs any program and reads newline-delimited JSON from its
stdout. The query arrives in the environment, so a plugin only has to _print_
JSON — never parse it.

**Trust.** Configure only a program you trust: a `command` account runs it as
you, with your filesystem, network, and executable authority; thegn does not
sandbox it. Its environment is limited to a fixed plugin allowlist (PATH, HOME,
user and locale variables, TZ, TERM, TMPDIR), the account's `env` table, and the
`THEGN_CAL_*` query variables; host tokens and agent sockets are not passed
unless you put them in `env`. Git repository variables are removed, and the
child's process group is killed if it exceeds `timeout_secs`.

```sh
#!/bin/sh
khal list --json "$THEGN_CAL_FROM" "$THEGN_CAL_TO" \
  | jq -c '{method:"events", params:{events:.}}'
```

```toml
[[calendar.accounts]]
name = "khal"
provider = "command"
command = ["thegn-cal-khal"]
capabilities = ["run:khal"]
timeout_secs = 20
```

thegn sets `THEGN_CAL_FROM` and `THEGN_CAL_TO` (as `YYYY-MM-DD`),
`THEGN_CAL_SYNC_TOKEN`, `THEGN_CAL_HOME_ZONE`, `THEGN_CAL_MAX_EVENTS`, and
`THEGN_PLUGIN_API`. A plugin that emits more events plus deletions than
`THEGN_CAL_MAX_EVENTS`, a malformed `events` message, or more than 20000
lines fails the whole run.

Each output line is `{"method": "...", "params": {...}}`:

- **`events`** — `{events: [...], deleted: [...], sync_token: "..."}`. Send it as
  many times as you like; the pages accumulate. Return the same `sync_token`
  next time to do an incremental fetch. Add `mode` to say what the run
  produced: `snapshot` (the whole window; a `sync_token` may still come back),
  `delta` (changes since the token you were sent), `unchanged`, or `reset`
  (replace the cache even if empty). Omit it and thegn infers the old way.
- **`manifest`** — declare an id, the API version you speak, and capabilities
  checked against the account's `capabilities` list; a mismatch fails the run.
  Optional, at most once, and before any `events`.
- **`log`** — `{level, message}`, routed to thegn's log. Diagnostics go here or
  on stderr; a stray `echo` on stdout is reported as junk rather than silently
  swallowed.

Any other method fails the run.

An event needs only four fields:

```json
{
  "uid": "1",
  "title": "Standup",
  "start": {
    "kind": "zoned",
    "local": "2026-08-21T09:30:00",
    "zone": "Europe/Berlin"
  },
  "end": {
    "kind": "zoned",
    "local": "2026-08-21T10:00:00",
    "zone": "Europe/Berlin"
  }
}
```

`start` and `end` come in three shapes, and the difference matters:

- `{"kind": "date", "date": "2026-12-25"}` — an all-day event. No time, no zone;
  Christmas is Dec 25 wherever you are.
- `{"kind": "zoned", "local": "...", "zone": "..."}` — a wall-clock time. Use
  this for anything recurring, so it holds its local time across DST.
- `{"kind": "instant", "at": "2026-08-21T09:30:00Z"}` — a fixed moment.

Everything else is optional: `description`, `location`, `url`, `calendar`,
`color` (a theme hue name like `"teal"`, never an RGB value), `status`,
`busy` (`"busy"` or `"free"`, default `"busy"`), `organizer`, `reminders`,
`recurrence` (whose `rules` are plain `RRULE` strings), and `recurrence_id`
(the `RECURRENCE-ID` time this component overrides, in the same shape as
`start`). Unknown fields are ignored, so a plugin written against a newer thegn
still works against an older one.

Capabilities are declared metadata as `"kind:target"` strings — `"run:khal"`,
`"network:example.com"` — compared with the account's list when a manifest
arrives. They describe intent and do not limit what the process can do. A plugin
that runs past `timeout_secs` has its whole process group killed, and its stderr
is kept and surfaced. Kept stderr, junk lines and `log` messages have every
account `env` value and every command argument after the program replaced by
`<redacted>`.

If thegn stops waiting for a command-plugin fetch before it finishes,
including when the pass deadline expires or a reload or shutdown abandons it,
the plugin process group is killed too.

## Related

- [[bars|Masthead & status bar]] — the `date`, `clock` and `weather` widgets
  themselves, and their format strings.
- [[configuration|Configuration]] — the full `[calendar]` and `[weather]`
  reference.
