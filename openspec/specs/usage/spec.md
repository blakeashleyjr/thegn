# AI Account Usage Specification

## Purpose

Defines the usage gauge and its credential and network boundaries.

## Requirements

### Requirement: Statusbar usage selects the configured window and account

The statusbar gauge SHALL default to a general window from the Claude account
associated with the running profile. For a configured usage account, the
association SHALL use its stable `name` and credential home, independent of the
provider-derived display label and identity key. If no configured home matches,
the gauge SHALL fall back to a Claude row whose label or key matches the profile
name, then the first visible Claude account. Model-scoped windows SHALL remain
available in the overlay but SHALL not drive the default gauge.
`[usage] statusbar_account`, when set, SHALL resolve a configured account's
stable `name` to its admitted credential home and SHALL also accept a display
label or key alias. Duplicate display-label matches SHALL resolve by stable key,
then credential home. `[usage] statusbar_window = "worst"` SHALL select
the most-used window across visible accounts, except that when
`statusbar_account` is set it SHALL select the most-used window only from the
pinned account. Any other `statusbar_window` value SHALL select an exact window
label from the selected account.

#### Scenario: General window wins over an unlabeled model-scoped window

- **GIVEN** a Claude account with a general `weekly_all` window at 40% and a
  `weekly_scoped` window at 100% whose model has no display name
- **WHEN** the provider snapshot is passed through the usage wire and the
  default statusbar gauge is rendered
- **THEN** it shows the general window at 40%
- **AND** the Usage overlay still lists both windows

#### Scenario: Worst mode retains all-window selection

- **GIVEN** a Claude account with a general window at 40% and `weekly Fable` at
  100%
- **WHEN** `[usage] statusbar_window = "worst"` and no account is pinned
- **THEN** the statusbar gauge shows `weekly Fable` at 100%

#### Scenario: Account pin takes precedence over cross-account worst mode

- **GIVEN** a pinned Claude account with a general window at 40% and a scoped
  window at 100%, and another visible account with a window at 95%
- **WHEN** `[usage] statusbar_account` names the pinned account and
  `[usage] statusbar_window = "worst"`
- **THEN** the gauge shows the pinned account's 100% window

### Requirement: Usage tracking is enabled by default

`[usage] enabled` SHALL default to `true`, including in the stable channel.
With live fetch disabled by default, fresh configurations SHALL gather only
local usage data. When `[usage] enabled = false`, usage gathering and token
rollups SHALL return without scanning credential homes, reading credential
files, making provider requests, or scanning transcripts.
When `[usage] allow_network = false`, the Usage overlay SHALL show one inline
hint naming the `n` shortcut and `[usage] allow_network`, independently of
whether visible live-provider account rows are available. Hidden accounts SHALL
not affect whether the hint is shown, and the hint SHALL NOT repeat as a toast.

#### Scenario: Fresh stable configuration gathers local usage

- **WHEN** a fresh configuration runs in the stable channel
- **THEN** the usage gauge and overlay are available with local-only data

#### Scenario: Live fetch hint is independent of available account rows

- **WHEN** live consent is off and the Usage overlay is visible
- **THEN** one inline hint names `n` and `[usage] allow_network`
- **AND** the hint does not repeat as a toast

#### Scenario: Explicit opt-out leaves usage idle

- **WHEN** `[usage] enabled = false`
- **THEN** usage gathering makes no provider request, credential-file read, or
  transcript scan

### Requirement: Provider sources use documented local interfaces

Claude usage SHALL read the documented Claude Code status-line JSON snapshot
and map its optional `rate_limits.five_hour` and `rate_limits.seven_day` windows.
Absent, unsupported, malformed, and expired windows SHALL be unknown. When no
usable window exists, the saved OAuth token SHALL only be read and sent to the
undocumented legacy endpoint after the user explicitly accepts the overlay
warning and enables `[usage] allow_network`. The warning SHALL identify the
destination, polling cadence, and Anthropic's native-app restriction.

Codex quota MAY come from the latest local `token_count` event in an admitted
Codex home's `sessions/rollout-*.jsonl` file. The parser SHALL accept only
windows with an explicit `used_percent`; absent or partial percentages SHALL
remain unknown, never zero. Local rollout parsing SHALL work with
`[usage] allow_network = false`, SHALL expose only quota windows and cumulative
token counters, and SHALL NOT expose session prompts, responses, or other
rollout contents. When local rollout data has no usable window, the documented
`account/rateLimits/read` RPC of the user's local `codex app-server` MAY be used
only when `[usage] allow_network = true`, selected through that account's
`CODEX_HOME`. Gathering SHALL NOT read Codex credential files or contact
OpenAI directly.
The app-server authentication path SHALL be limited to local use and SHALL NOT
be used for commercial or hosted services. Missing, signed-out, unsupported, or
unavailable sources SHALL report unknown headroom. A local Codex row SHALL be
marked stale only when its latest rollout observation is older than two
effective poll intervals, where the effective interval is floored at 60
seconds.

Antigravity credential files SHALL be read only when
`[usage] allow_network = true`. With consent disabled, no provider credential SHALL be read for a
network request. Credential values SHALL NOT be written to logs or included in
debug bundles.

Usage history SHALL retain the first and latest observations of a steady run
and prune expired samples before inserting a poll. Exhaustion forecasts SHALL
estimate burn rate from the latest prior observation and the latest observation
in the current run, so a preceding plateau does not dilute the climb.

The Usage overlay SHALL keep ready-account reset countdowns readable at compact
terminal widths, including when unavailable accounts have long notes. Compact
account rows SHALL share their column sizing across ready and unavailable
accounts. A refresh SHALL clamp the viewport only as far as the refreshed
content requires.

#### Scenario: A compact overlay mixes ready and unavailable accounts

- **WHEN** Usage is shown at 40×8 with a ready account and an unavailable
  account whose note is longer than the viewport
- **THEN** the ready account's reset countdown remains visible

#### Scenario: Retention preserves a fresh equal poll

- **WHEN** equal usage samples straddle the history cutoff and a poll records
  the same value
- **THEN** the in-window sample remains and the poll adds a fresh history point

#### Scenario: Plateau time does not dilute an exhaustion forecast

- **WHEN** stored history has `(0h, 40%)`, `(10h, 40%)`, and `(11h, 60%)`
- **AND** the reset deadline is later than the projected exhaustion
- **THEN** the forecast uses the 10h plateau endpoint and projects exhaustion
  two hours after the latest sample

### Requirement: Transcript token rollups tolerate damaged and duplicate records

When a transcript contains an undecodable line, the rollup SHALL skip that line
and continue processing valid lines before and after it. A zero-count placeholder
SHALL NOT claim a response identity, so a later nonzero record with the same
identity SHALL contribute exactly once. Token sums SHALL saturate at `u64::MAX`
rather than overflow or wrap. These host-wide totals SHALL be consistent across
the rollup's total and its day, model, and project buckets, including CLI JSON.

#### Scenario: Invalid UTF-8 is between valid records

- **WHEN** a transcript has a valid record, an invalid UTF-8 line, and another
  valid record
- **THEN** both valid records contribute to the rollup

#### Scenario: A zero-count placeholder precedes its response

- **WHEN** a zero-count record and a nonzero record have the same response
  identity
- **THEN** the nonzero record is counted once

#### Scenario: Transcript counters exceed the representable sum

- **WHEN** valid transcript counters sum beyond `u64::MAX`
- **THEN** the corresponding total saturates at `u64::MAX`

Configured Antigravity homes SHALL provide their own OAuth token and remain
distinct usage rows, including when quota fetching fails. Configured Antigravity
account labels SHALL be sanitized like other providers' labels before display,
falling back to the generic `Antigravity` label when nothing remains. The
default `~/.gemini/antigravity-cli` home SHALL be used only when no enabled
configured home is provided.

The host-wide token rollup SHALL bound transcript line buffering. When a
transcript cannot be opened after discovery or encounters an I/O read error, or
a line exceeds the cap or contains invalid UTF-8, valid neighboring records and
records already folded before the failure SHALL still be counted, and the
affected transcript SHALL be reported as incomplete so displayed totals are
identified as a floor.

#### Scenario: A discovered transcript cannot be opened

- **WHEN** a transcript found during discovery cannot be opened
- **THEN** it is counted as incomplete
- **AND** readable neighboring transcripts still contribute to the rollup
- **AND** the displayed totals are identified as a floor

#### Scenario: A transcript read fails partway through

- **WHEN** an I/O error interrupts reading a transcript after valid records were
  folded
- **THEN** those preceding valid records remain in the rollup
- **AND** the transcript is counted as incomplete so the displayed totals are
  identified as a floor

#### Scenario: Claude status-line data is absent or expired

- **WHEN** the documented Claude snapshot has no usable rate-limit window
- **AND** live consent is off
- **THEN** Claude reports unknown without reading its credential file

#### Scenario: Codex local app-server is signed out or unavailable

- **WHEN** the Codex app-server cannot return a usable rate-limit snapshot
- **THEN** Codex reports unknown without reading credentials or contacting
  OpenAI directly

#### Scenario: Codex rollout has partial rate-limit data

- **WHEN** a local rollout window omits `used_percent`
- **THEN** that window is unknown and is not shown as zero usage

#### Scenario: Codex rollout contains session content

- **WHEN** local quota data is gathered from a rollout
- **THEN** only quota windows and cumulative token counters enter the usage
  model; prompts and responses are excluded

#### Scenario: A debug bundle is created

- **WHEN** a usage credential file contains a sentinel token
- **THEN** the sentinel does not appear in logs or the debug bundle

#### Scenario: Claude OAuth fallback is explicitly accepted

- **WHEN** a user accepts the overlay warning for the unsupported Claude path
- **THEN** the confirmation explains the endpoint, polling cadence, and token use
- **AND** the token is read and sent only after explicit confirmation

### Requirement: Profile discovery stays within admitted roots

The ambient credential home SHALL remain a candidate for usage gathering when
its provider is enabled and no configured home replaces it. Its presence SHALL
NOT implicitly authorize scanning sibling home directories. Profile discovery
SHALL scan explicitly configured `[usage] profile_roots` and profile roots
derived from active credential homes shaped like
`<root>/<profile>/<provider-default-dir>`. An active credential home whose
profile directory has the same filesystem identity as `HOME` SHALL NOT derive
a profile root. Both ambient Codex homes, `$CODEX_HOME` and `~/.codex`, SHALL
each be a candidate when they exist, independently of one another, unless an
enabled `[[usage.accounts]]` entry names a Codex `dir`. Each directory in
`[usage] codex_homes` SHALL also be a Codex candidate home. A Codex home with
no login (no `auth.json`, a null account, or an authentication-required reply
to the account or rate-limit read) and no usable local rollout SHALL be
reported as signed out, naming its `CODEX_HOME`, regardless of the
`allow_network` setting, and SHALL NOT be reported as unavailable. Unavailable
is reserved for failures to start or complete the app-server handshake; a
signed-in account that is not a ChatGPT sign-in, or a non-authentication
failure after the handshake, SHALL be reported with its own reason.

#### Scenario: The ambient credential home is enabled

- **WHEN** the provider's ambient credential home is active and
  `[usage] profile_roots` is empty
- **THEN** the ambient credential home remains a usage candidate
- **AND** sibling home directories are not scanned for credentials

#### Scenario: A profile home is active

- **WHEN** an active credential home is under a profile root as
  `<root>/<profile>/<provider-default-dir>`
- **THEN** `<root>` is admitted for profile discovery
- **AND** each explicitly configured profile root is also admitted

### Requirement: Usage alert recovery follows reset evidence and preserves newer claims

Usage alert latches SHALL retain their fired level when reset metadata first
appears or changes without evidence that the prior reset deadline has elapsed.
Recovery SHALL use the configured clear margin and sustain period in those
cases. A reset rollover is authoritative only when both reset periods are
known, the rounded period advances, and the prior reset deadline has elapsed.
When an alert had fired and the new period is below every enabled threshold,
the evaluator SHALL emit a clear immediately. The clear SHALL carry the ended
period, and persistence SHALL retire claims and mark their inbox rows read only
for that ended period, preserving claims already recorded for a later period.

#### Scenario: Reset metadata appears without an elapsed prior deadline

- **WHEN** an alert is active and reset metadata first appears or changes to a
  later rounded period before the previously known reset deadline
- **THEN** the alert remains latched and recovery follows its configured clear
  margin and sustain period

#### Scenario: A reset deadline has elapsed and usage is below threshold

- **WHEN** an active alert observes a later rounded reset period after the
  previous reset deadline has elapsed
- **AND** usage is below every enabled alert threshold
- **THEN** a clear is emitted without the ordinary sustain delay
- **AND** only inbox claims for the ended period are retired
- **AND** later-period inbox claims remain unread and deduplicated
