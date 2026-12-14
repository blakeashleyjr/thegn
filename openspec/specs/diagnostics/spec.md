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

### Requirement: Text log records cannot forge or lose rows

The plain text log sink SHALL write each event as exactly one physical line,
escaping embedded carriage returns and newlines (after redaction) so a message
or field value cannot inject a Brand-shaped row. The log parser SHALL take a
level from a text line only when the line is Brand-shaped (a leading
timestamp); any other text line SHALL read as Info. The size-capped file sink
SHALL NOT rotate while its active file is empty, so a single event larger than
the cap never displaces a rotated generation.

#### Scenario: Embedded newline cannot replace a worktree-scoped error row

- **WHEN** a worktree-scoped ERROR event's message contains a newline followed by a Brand-shaped ERROR line tagged with another worktree
- **THEN** the text sink SHALL write one line with the newline escaped, and reading it back SHALL retain one ERROR row with its original worktree and no injected row attributed to the other worktree

#### Scenario: Continuation line mentions an error

- **WHEN** a non-timestamped text line such as "the error was retried" is parsed
- **THEN** its level SHALL be Info

#### Scenario: Oversized event into an empty log file

- **WHEN** the active log file is empty and a single event exceeds the rotation cap
- **THEN** the event SHALL be appended without rotating, leaving the existing `.1` generation intact

### Requirement: Persisted log files are private to their owner

On Unix, the default `$XDG_STATE_HOME/thegn/logs` directory SHALL have mode
`0700`. Active stderr, tracing, and audit log files SHALL have mode `0600`
when created and before an existing owned regular log is reused. A tracing
rotation replacement SHALL also be created with mode `0600`. Startup rotation
of stderr and audit logs SHALL secure an existing owned regular log before
renaming it to `.1`. A configured log destination SHALL keep its configured
path and the mode of its parent directory while its log file remains private.

#### Scenario: A loose existing log is reopened

- **WHEN** stderr, tracing, or audit opens an existing owned regular log with
  group or other permission bits
- **THEN** the opened log SHALL be tightened to `0600` and prior records SHALL
  remain available

#### Scenario: A loose startup log is rotated

- **WHEN** an oversized stderr or audit log is rotated at startup
- **THEN** the `.1` generation SHALL have mode `0600` and retain its records,
  and any replacement active log SHALL have mode `0600`

#### Scenario: A configured log uses a shared parent

- **WHEN** tracing writes to a configured log directory with shared access
- **THEN** the configured directory path and its mode SHALL be preserved while
  the active log file has mode `0600`

### Requirement: Persisted diagnostics redact secret-bearing text

Before writing tracing events or audit records to logs, the diagnostic pipeline
SHALL redact secret-shaped assignments, authorization headers, URL userinfo,
and PEM private-key blocks. Crash reports and support bundles SHALL apply the
same redaction to captured and retained text, including multi-line values.
Merge gate error details persisted in the state DB SHALL apply the same
redaction before they are written. The support bundle's redacted config SHALL
mask values under sensitive key names, values at the canonical
credential-bearing config paths (calendar account URLs, usernames, `env`
values and command arguments after `argv[0]`), every value of an `env` map,
and the userinfo and query/fragment of any URL; the bundle archive SHALL be
created owner-only.

#### Scenario: A log event contains secret-shaped values

- **WHEN** a log event contains an environment assignment, bearer header, URL
  userinfo, or PEM private key
- **THEN** persisted logs, crash reports, and support-bundle copies SHALL omit
  each sentinel secret while retaining surrounding safe text

#### Scenario: A support bundle config contains a private calendar feed

- **WHEN** the effective config has a `[[calendar.accounts]]` entry whose URL,
  username, `env` values and command arguments carry sentinel secrets, or an
  `env` map holds `DATABASE_URL = "postgres://user:pass@host/db"`
- **THEN** `thegn doctor bundle` SHALL write an owner-only archive whose
  `config.redacted.toml` omits each sentinel while keeping the account name,
  the program name and the env variable names

#### Scenario: A persisted merge diagnostic contains a secret-bearing value

- **WHEN** a merge gate error detail contains a secret-shaped assignment, bearer
  header, URL userinfo, or PEM private key
- **THEN** the state DB SHALL omit each sentinel secret while retaining
  surrounding safe text
