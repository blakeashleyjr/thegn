# AI Account Usage Specification

## Purpose

Defines the opt-in usage gauge and its credential and network boundaries.

## Requirements

### Requirement: Usage tracking is opt-in

`[usage] enabled` SHALL default to `false`, including in the stable channel.
When disabled, usage gathering and token rollups SHALL return without scanning
credential homes, reading credential files, making provider requests, or
scanning transcripts. An explicit `[usage] enabled = true` opts into local
usage gathering.

#### Scenario: Fresh stable configuration leaves usage idle

- **WHEN** a fresh configuration runs in the stable channel
- **THEN** usage gathering is disabled and makes no provider request or
  credential-file read

### Requirement: Provider sources use documented local interfaces

Claude usage SHALL read the documented Claude Code status-line JSON snapshot
and map its optional `rate_limits.five_hour` and `rate_limits.seven_day` windows.
Absent, unsupported, malformed, and expired windows SHALL be unknown. When no
usable window exists, the saved OAuth token SHALL only be read and sent to the
undocumented legacy endpoint after the user explicitly accepts the overlay
warning and enables `[usage] allow_network`. The warning SHALL identify the
destination, polling cadence, and Anthropic's native-app restriction.

Codex quota SHALL come from the documented `account/rateLimits/read` RPC of the
user's local `codex app-server`, selected through that account's `CODEX_HOME`,
and SHALL require `[usage] allow_network = true`. Gathering SHALL NOT read Codex
credential files or contact OpenAI directly.
The app-server authentication path SHALL be limited to local use and SHALL NOT
be used for commercial or hosted services. Missing, signed-out, unsupported, or
unavailable sources SHALL report unknown headroom.

Antigravity credential files SHALL be read only when
`[usage] allow_network = true`. With consent disabled, no provider credential SHALL be read for a
network request. Credential values SHALL NOT be written to logs or included in
debug bundles.

Usage history SHALL retain the first and latest observations of a steady run
and prune expired samples before inserting a poll. Exhaustion forecasts SHALL
estimate burn rate from the latest prior observation and the latest observation
in the current run, so a preceding plateau does not dilute the climb.

#### Scenario: Retention preserves a fresh equal poll

- **WHEN** equal usage samples straddle the history cutoff and a poll records
  the same value
- **THEN** the in-window sample remains and the poll adds a fresh history point

#### Scenario: Plateau time does not dilute an exhaustion forecast

- **WHEN** stored history has `(0h, 40%)`, `(10h, 40%)`, and `(11h, 60%)`
- **AND** the reset deadline is later than the projected exhaustion
- **THEN** the forecast uses the 10h plateau endpoint and projects exhaustion
  two hours after the latest sample

#### Scenario: Claude status-line data is absent or expired

- **WHEN** the documented Claude snapshot has no usable rate-limit window
- **AND** live consent is off
- **THEN** Claude reports unknown without reading its credential file

#### Scenario: Codex local app-server is signed out or unavailable

- **WHEN** the Codex app-server cannot return a usable rate-limit snapshot
- **THEN** Codex reports unknown without reading credentials or contacting
  OpenAI directly

#### Scenario: A debug bundle is created

- **WHEN** a usage credential file contains a sentinel token
- **THEN** the sentinel does not appear in logs or the debug bundle

#### Scenario: Claude OAuth fallback is explicitly accepted

- **WHEN** a user accepts the overlay warning for the unsupported Claude path
- **THEN** the confirmation explains the endpoint, polling cadence, and token use
- **AND** the token is read and sent only after explicit confirmation
