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
