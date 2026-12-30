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

### Requirement: Failed background env pull feedback states the failure

When the panel's background `thegn env pull` child fails, the toast SHALL name
its last non-empty stderr line, or the child's exit status when stderr is empty
or whitespace-only, and never show a bare `pull failed:` prefix. The background
pull SHALL pass the worktree with the `--worktree` flag spelling so a value
starting with `-` still reaches the worktree selector.

#### Scenario: A pull child fails with empty stderr

- **WHEN** the `thegn env pull` child exits nonzero without any non-empty
  stderr line
- **THEN** the failure toast names the child's exit status after `pull failed:`

#### Scenario: A pull child targets a dash-prefixed worktree path

- **WHEN** the background pull targets a worktree path beginning with `-`
- **THEN** the parsed command reaches the env pull worktree selector with that
  exact path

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

### Requirement: Doctor marks unavailable UDisks temperatures

When Doctor reports Linux disk health from UDisks2, a drive with no valid
temperature reading SHALL display `n/a` for temperature.

#### Scenario: UDisks has no valid temperature reading

- **WHEN** all UDisks temperature properties are unavailable or report an
  unknown value
- **THEN** Doctor SHALL display `n/a` for that drive's temperature

### Requirement: Vercel unpulled results count only marker files

Doctor SHALL count only regular files with valid sandbox names in the Vercel
unpulled marker directory. The Environments panel SHALL treat a sandbox as
marked only when its entry is a regular file; directories and symlinks are not
markers.

#### Scenario: The marker directory contains stray entries

- **WHEN** the marker directory contains a validly named directory, a symlink,
  or an invalidly named file alongside a valid marker file
- **THEN** Doctor SHALL count only the valid marker file and the Environments
  panel SHALL show only that sandbox as unpulled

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
The file sink and the `thegn logs` reader SHALL open only regular files without following a leaf symlink.
The reader SHALL distinguish a genuinely absent leaf from a refused one, so a dangling leaf symlink is reported unreadable rather than treated as a missing log.
Writers targeting the same active path SHALL coordinate rotation and reopen
the active path before appending. A rotation failure SHALL preserve a usable
writer and accurate size accounting while reporting an actionable diagnostic.

#### Scenario: Embedded newline cannot replace a worktree-scoped error row

- **WHEN** a worktree-scoped ERROR event's message contains a newline followed by a Brand-shaped ERROR line tagged with another worktree
- **THEN** the text sink SHALL write one line with the newline escaped, and reading it back SHALL retain one ERROR row with its original worktree and no injected row attributed to the other worktree

#### Scenario: Continuation line mentions an error

- **WHEN** a non-timestamped text line such as "the error was retried" is parsed
- **THEN** its level SHALL be Info

#### Scenario: Oversized event into an empty log file

- **WHEN** the active log file is empty and a single event exceeds the rotation cap
- **THEN** the event SHALL be appended without rotating, leaving the existing `.1` generation intact

#### Scenario: Two writers share one active log

- **WHEN** two processes write to the same configured log path while one rotates it
- **THEN** both SHALL append to the active generation after coordinating through the shared path lock

#### Scenario: Configured log path is not a regular file

- **WHEN** the active log path is a symlink or FIFO
- **THEN** the file sink SHALL reject it without following the link or blocking while opening the FIFO

#### Scenario: Log reader refuses a symlinked, dangling or non-regular leaf

- **WHEN** `thegn logs tail` or `thegn logs count` targets a leaf that is a symlink (including a dangling symlink), FIFO, device or directory
- **THEN** the reader SHALL report it as unreadable without following the leaf link, blocking, reading another file, or reporting a missing or zero-line log
- **AND** a genuinely absent leaf SHALL still report the missing-log message for tail and zero for count

### Requirement: Persisted log files are owner-only

On Unix, the default log directory SHALL be created with mode `0700`, and
stderr, tracing, and audit log files SHALL be created with mode `0600`. Before
reusing an existing owned regular log file, each sink SHALL restrict the opened
file to mode `0600`. Replacement tracing logs and files reopened after startup
rotation SHALL use mode `0600`. Startup rotation SHALL restrict an existing
owned regular stderr or audit log through its opened handle before moving it to
the `.1` generation. A configured log destination SHALL retain its path and
the mode of its parent directory.

#### Scenario: Existing loose log is reopened

- **WHEN** tracing or audit appends to an existing owned regular file with
  group or other permissions
- **THEN** the sink SHALL retain existing records and restrict the opened file
  to mode `0600`

#### Scenario: Loose stderr or audit log rotates at startup

- **WHEN** an oversized owned stderr or audit log has loose permissions at
  startup
- **THEN** the rotated `.1` generation SHALL be mode `0600`, and the next
  active file SHALL be created with mode `0600`

#### Scenario: A configured log directory is shared

- **WHEN** stderr is written under a configured directory with shared mode bits
- **THEN** the log file SHALL be mode `0600` while the directory retains its
  configured mode and the destination path remains unchanged

#### Scenario: Audit log is write-only in a shared state directory

- **WHEN** `audit.log` is an owned, write-only regular file beneath a writable
  state directory
- **THEN** audit SHALL append without changing the directory mode, retain prior
  records, and restrict the opened file to mode `0600`

#### Scenario: Startup rotation opens logs without read access

- **WHEN** an oversized owned stderr or audit log is write-only or read-only
- **THEN** startup SHALL rotate the opened regular file without blocking on a
  special file and retain its bytes in the `.1` generation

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

#### Scenario: A support bundle is written

- **WHEN** `thegn doctor bundle` writes its archive
- **THEN** the archive SHALL be owner-only (mode 0600 on Unix) and SHALL never
  exist at a wider mode while it holds content
- **AND** each log tail SHALL read at most the final 1 MiB of its sink and SHALL
  replace invalid UTF-8 rather than omitting the tail
- **AND** a byte-truncated tail SHALL redact conservatively from an unknown
  initial PEM state through the first private-key end marker
- **AND** a log sink that is a symlink or not a regular file SHALL not
  contribute the content it resolves to; it SHALL contribute an empty tail or
  be omitted when unavailable
- **AND** each archive entry SHALL carry owner-only mode bits (0600)

#### Scenario: A config string holds more than one URL

- **WHEN** a config string joins URLs without whitespace (a comma-separated
  list, or a proxy URL whose path is another URL) and a later URL carries
  userinfo
- **THEN** `config.redacted.toml` SHALL mask the userinfo of every URL in it

#### Scenario: A persisted merge diagnostic contains a secret-bearing value

- **WHEN** a merge gate error detail contains a secret-shaped assignment, bearer
  header, URL userinfo, or PEM private key
- **THEN** the state DB SHALL omit each sentinel secret while retaining
  surrounding safe text

#### Scenario: Doctor reports a secret-bearing MCP argument or cache URL

- **WHEN** an MCP server's launch arguments or binary-status text (from thegn
  config or a pipeline stage's Codex settings) carry a secret-named flag value,
  inline assignment, URL userinfo or secret-named URL query parameter, or a
  provider env's `binary_cache_url` carries URL userinfo or such a query
  parameter
- **THEN** `thegn doctor` and `thegn doctor --json` SHALL show the placeholder
  in place of each secret while keeping the program name, the other arguments,
  URL query parameters and the URL host
- **AND** the text report SHALL escape terminal control characters in MCP
  server names, arguments and binary-status rows and in quarantined worktree
  rows

### Requirement: Log tailing keeps a working directory watch

The log tailer SHALL keep its log-directory watch when registering the optional
grandparent watch fails. A failed primary log-directory watch SHALL remain an
error so the tailer can retry, and a successfully registered grandparent watch
SHALL continue to detect log-directory resets.

#### Scenario: The grandparent watch cannot be registered

- **WHEN** the log directory watch succeeds and the optional grandparent watch
  fails
- **THEN** the primary watch SHALL remain active and continue to nudge the
  tailer on log-file changes

#### Scenario: The primary watch cannot be registered

- **WHEN** registration of the log directory watch fails
- **THEN** watcher setup SHALL fail so the tailer can retry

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

### Requirement: Captured stderr follows the admitted log configuration

At startup, the compositor SHALL rotate `thegn-stderr.log` in the admitted
`[log] dir` when it exceeds `[log] stderr_cap_mb`, then redirect stderr to that
same destination. The stderr destination SHALL be opened without following a
leaf link or waiting on a special file, and capture SHALL proceed only when the
opened handle names a regular file.

#### Scenario: TOML config sets the stderr directory and cap

- **WHEN** the TOML `[log]` table sets `dir` and `stderr_cap_mb` without
  environment overrides
- **THEN** startup SHALL rotate an oversized stderr log in that configured
  directory using that configured cap, then capture stderr there

#### Scenario: The configured stderr destination is not a regular file

- **WHEN** `thegn-stderr.log` is a symbolic link or a FIFO
- **THEN** startup SHALL refuse stderr redirection without following the link
  or blocking while opening the FIFO

### Requirement: The interactive host honors its admitted log settings

The interactive host SHALL initialize its file sink from the admitted layered
`[log]` configuration, including the configured directory and rotation limits.
An explicit `THEGN_LOG` filter SHALL continue to force file output because the
interactive host does not write tracing logs to stderr.

Doctor SHALL report a file sink as stale when its modification time predates
the recorded start of its live writer. If the writer start time is unavailable,
doctor SHALL report that state without claiming the sink is stale. The text and
JSON identification reports SHALL expose the stale state.

#### Scenario: File logging is enabled in configuration

- **WHEN** an admitted config sets `[log] file = true` without `THEGN_LOG`
- **THEN** the interactive host SHALL write to the configured log file using
  that config's directory and rotation limits

#### Scenario: A tracing filter requests host logs

- **WHEN** `THEGN_LOG` is set and `[log] file = false`
- **THEN** the interactive host SHALL enable its file sink

### Requirement: Serve mirrors its log to a non-terminal stderr

`thegn serve` SHALL write its filtered tracing output to stderr when stderr is
not a terminal, whether or not a file sink is configured. When no level is
configured, serve SHALL log at WARN. A level set by `[log] level` (including an
explicit `info`), by `--set log.level`, by `THEGN_LOG_LEVEL` or by a `THEGN_LOG`
filter SHALL win over that default, and `THEGN_LOG` SHALL win over `[log] level`.
`[log] format = "json"` SHALL make those lines JSON. Standard output SHALL carry
only the serve banner. A plain `thegn daemon` SHALL NOT write tracing output to
stderr and keeps its `[log] level` default of INFO.

#### Scenario: Serve warns under a log collector

- **WHEN** `thegn serve` runs with default log settings and piped stderr, and
  startup logs a warning
- **THEN** the warning SHALL appear on stderr and SHALL NOT appear on stdout

#### Scenario: Serve with an unconfigured level

- **WHEN** `thegn serve` runs with piped stderr and no `[log] level`,
  `THEGN_LOG_LEVEL` or `THEGN_LOG`, and logs an INFO event
- **THEN** the INFO event SHALL NOT appear on stderr

#### Scenario: Serve with an explicit info level

- **WHEN** `thegn serve` runs with `[log] level = "info"` or `THEGN_LOG_LEVEL=info`
- **THEN** INFO events SHALL appear on stderr

#### Scenario: Serve runs in a terminal

- **WHEN** `thegn serve` runs with stderr attached to a terminal
- **THEN** no stderr tracing layer SHALL be installed

#### Scenario: The plain daemon starts

- **WHEN** `thegn daemon` starts with default log settings
- **THEN** it SHALL install neither a stderr nor a file sink

### Requirement: Every daemon start and exit is recorded

Independent of `[log]`, each pane daemon and `thegn serve` SHALL append one
lifecycle record when it starts and one when it tears down, to an owner-only
file in the state directory that is rotated to one backup at a fixed size. An
exit record SHALL carry the daemon id, pid, version, reason (`rpc`, `idle`,
`sigterm`, `sigint` or `error`), live session count and uptime. A start that
finds a same-scope registry row whose process is gone, and that has no exit
record, SHALL record once that the daemon vanished without teardown, with its
last heartbeat. A spawning client that observes a non-zero or signalled wait
status SHALL log it at WARN and record it. `thegn doctor` SHALL print the most
recent exit, and `doctor --json` SHALL carry it as
`identification.last_daemon_exit`. A failure to write the record SHALL NOT stop
a daemon from starting or exiting.

#### Scenario: A graceful stop

- **WHEN** a daemon with default settings stops by RPC, SIGTERM or idle exit
- **THEN** its exit record SHALL name `rpc`, `sigterm` or `idle` respectively

#### Scenario: A killed daemon

- **WHEN** a daemon is killed with SIGKILL and a new daemon starts
- **THEN** the new daemon SHALL record that the previous one vanished without
  teardown
