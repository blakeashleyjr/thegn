# diagnostics Specification

## Purpose

Governs how thegn renders its own diagnostics (log files and CLI stderr events).
Currently this covers the field formatter's color policy: plain output carries no
formatter-generated ANSI styling, while explicit terminal color and JSON output
keep their existing behavior.

## Requirements

### Requirement: Known CLI refusals remain actionable without exposing internals

When a command error identifies a recognized refusal with a stable recovery
step, CLI stderr SHALL preserve that refusal in fixed, path-free text. It SHALL
not expose arbitrary error chains, local paths, or daemon scope identifiers.
Unknown errors SHALL retain the generic command failure message.

#### Scenario: A foreign daemon is found

- **WHEN** a session command reaches a daemon from another state directory
- **THEN** stderr SHALL say the daemon belongs to a different state directory
  and omit the socket path and reported scope identifier

#### Scenario: A merge row is still being drained

- **WHEN** a merge operation is refused because its row is claimed or folding
- **THEN** stderr SHALL identify that state and the safe next step without the
  worktree path

#### Scenario: An invalid browser bundle prevents serve startup

- **WHEN** the configured browser bundle cannot be opened or is not a directory
- **THEN** stderr SHALL name the config key and corrective action without the
  configured path

### Requirement: Doctor makes stable Vercel status and recovery steps clear

Doctor SHALL NOT label stable Sprites or Vercel environments experimental. When
Vercel results remain unpulled, its report SHALL name a command that pulls or
preserves those results: `thegn env pull --worktree <path>` or
`thegn env down --worktree <path>`.

#### Scenario: Vercel has unpulled results

- **WHEN** Doctor reports a nonzero Vercel unpulled-results count
- **THEN** the report SHALL include both supported recovery commands

#### Scenario: Stable Vercel lifecycle has not been live-verified

- **WHEN** Doctor reports Vercel lifecycle verification status
- **THEN** it SHALL state the verification limitation without calling Vercel experimental

### Requirement: Doctor flags path settings with control characters

Doctor SHALL flag configured filesystem path settings containing control
characters, including newlines, and identify the affected setting. The displayed
value SHALL escape control characters so they cannot create extra terminal lines.

#### Scenario: Worktrees path contains shell text and a newline

- **WHEN** `worktrees_dir` contains shell text and a newline
- **THEN** Doctor SHALL name `worktrees_dir`, show the newline escaped, and recommend removing control characters

### Requirement: Plain diagnostic fields obey the selected color policy

The diagnostic formatter SHALL suppress formatter-generated ANSI styling in
structured event fields when plain output is selected, including file logs and
redirected CLI stderr. The field formatter SHALL obey that policy independently
of the outer layer color default or ambient NO_COLOR environment variable.

#### Scenario: Plain file and redirected stderr contain structured fields

- **WHEN** a plain timestamped file event or plain CLI stderr event contains a message and structured fields
- **THEN** the rendered fields SHALL retain their values without formatter-generated ANSI escapes

#### Scenario: Explicit terminal color remains enabled

- **WHEN** colored terminal output is selected
- **THEN** the formatter SHALL preserve the existing branded color output

#### Scenario: JSON fields remain unstyled

- **WHEN** a JSON event is emitted through a color-capable outer layer
- **THEN** it SHALL remain valid JSON without formatter-generated field styling

### Requirement: Persisted diagnostics redact secret-bearing text

Before writing tracing events or audit records to logs, the diagnostic pipeline
SHALL redact secret-shaped assignments, authorization headers, URL userinfo,
and PEM private-key blocks. Crash reports and support bundles SHALL apply the
same redaction to captured and retained text, including multi-line values.
Merge gate error details persisted in the state DB SHALL apply the same
redaction before they are written.

#### Scenario: A log event contains secret-shaped values

- **WHEN** a log event contains an environment assignment, bearer header, URL
  userinfo, or PEM private key
- **THEN** persisted logs, crash reports, and support-bundle copies SHALL omit
  each sentinel secret while retaining surrounding safe text

#### Scenario: A persisted merge diagnostic contains a secret-bearing value

- **WHEN** a merge gate error detail contains a secret-shaped assignment, bearer
  header, URL userinfo, or PEM private key
- **THEN** the state DB SHALL omit each sentinel secret while retaining
  surrounding safe text

### Requirement: Doctor reports execution cgroup placement

`thegn doctor` and `thegn doctor --json` SHALL report the current process's
execution placement. On Linux the report SHALL parse the unified entry in
`/proc/self/cgroup` and report the cgroup path, v2 CPU delegation, `cpu.max`,
`cpu.weight`, and throttling counters when readable. A v1-only hierarchy SHALL
be reported without claiming v2 delegation. On macOS the report SHALL show the
process nice level.

#### Scenario: Linux process uses delegated cgroup v2

- **WHEN** the unified cgroup path has the `cpu` controller
- **THEN** doctor reports that path, the CPU settings, and throttling counters

#### Scenario: Linux process uses a v1-only hierarchy

- **WHEN** `/proc/self/cgroup` has no unified entry
- **THEN** doctor does not claim delegated v2 CPU control

#### Scenario: Doctor runs on macOS

- **WHEN** doctor runs on macOS
- **THEN** it reports the current process nice level without cgroup values

### Requirement: Doctor reports observable workload cgroups

On Linux, Doctor SHALL report observable cgroup placement for the current
process and the fleet, verifier, and pane workload cgroups, together with their
governing `thegn.slice`. It SHALL resolve controller paths through the cgroup
mount root and identify unavailable observations as unavailable.

#### Scenario: Workload cgroup has a governing slice

- **WHEN** the mounted cgroup v2 hierarchy exposes a workload leaf beneath
  `thegn.slice`
- **THEN** Doctor reports the leaf and parent slice with available CPU limits
  and throttling counters
