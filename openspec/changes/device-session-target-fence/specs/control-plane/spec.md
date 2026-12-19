## ADDED Requirements

### Requirement: Device session-targeted verbs are fenced to allowed worktrees

Device callers SHALL resolve session facts before `sessions.snapshot`,
`sessions.wait` or `sessions.input` performs its operation. The target SHALL
have a worktree permitted by the device policy. A missing worktree or a
worktree outside the allowlist SHALL be refused with HTTP 403 and a
`device-policy:` error. A lookup failure for an unknown session SHALL return
the same response body as a session outside the allowlist. Each target refusal
SHALL be audited with outcome `device_policy` and the requested session id as
the resource. Non-device callers SHALL retain the existing path without a
session-facts lookup.

Input SHALL be allowed only for agent panes in an allowed worktree, regardless
of the stored policy's agent-only input setting. Snapshot and wait SHALL remain
allowed for non-agent panes in an allowed worktree. A device wait SHALL provide
`timeout_ms` in the range 0 to 30000 milliseconds; negative values SHALL be
clamped to 0. A device wait using `output_matches` SHALL be refused.

#### Scenario: Snapshot of an allowed worktree is permitted

- **WHEN** a device requests a snapshot for a session in one of its allowed worktrees
- **THEN** the session facts are checked and the snapshot operation succeeds

#### Scenario: A session outside the allowlist is refused and audited

- **WHEN** a device requests snapshot, wait or input for a session in a worktree outside its allowlist
- **THEN** the request returns 403 without performing the operation and records `device_policy` against that session id

#### Scenario: Unknown and forbidden sessions are indistinguishable

- **WHEN** a device targets an unknown session and a session outside its allowlist
- **THEN** both requests return the same 403 response body

#### Scenario: Input is limited to agent panes

- **WHEN** a device sends input to a non-agent pane in an allowed worktree
- **THEN** input returns 403 without writing, while snapshot and wait for that pane remain allowed

#### Scenario: Device wait requires a timeout

- **WHEN** a device sends a wait request without `timeout_ms`
- **THEN** it returns 403 without starting the wait

#### Scenario: Device wait timeout is capped

- **WHEN** a device sends a wait timeout greater than 30000 milliseconds
- **THEN** the wait uses 30000 milliseconds

#### Scenario: Regex waits are refused

- **WHEN** a device sends an `output_matches` wait condition
- **THEN** the request returns 403 without starting the wait

#### Scenario: Non-device callers do not resolve session facts

- **WHEN** an ordinary token requests a snapshot or a wait without a timeout
- **THEN** the request follows the existing path without a session-facts lookup
