# terminal-search Specification

## Purpose

Terminal history search: literal, regex and fuzzy matching with exact-case and
whole-word controls, in-memory recall of recent queries, and feedback that
explains empty or capped result sets.

## Requirements

### Requirement: Capture command boundaries from OSC 133

The host SHALL recognize fragmented OSC 133 prompt and command marks in pane
output. A completed command span between prompt-end and command-start marks
SHALL produce one bounded command record with its pane-history position;
ordinary output outside that span SHALL NOT produce command records. Command
capture SHALL be reported unavailable until an OSC 133 `B` input-boundary mark
is seen,
and records whose history positions have been evicted SHALL be removed.

#### Scenario: Capture completed commands only

- **WHEN** a pane receives OSC 133 prompt-end and command-start marks around an echoed command
- **THEN** one record is kept for that command at its starting history position
- **AND** matching text printed outside the marked span does not create another record

#### Scenario: Capture is unavailable without integration

- **WHEN** a pane has received no OSC 133 `B` input-boundary mark
- **THEN** command capture reports unavailable

#### Scenario: Evicted history removes its command records

- **WHEN** the bounded pane history evicts the line position associated with a command
- **THEN** the corresponding command record is removed

### Requirement: Search daemon session history through operator surfaces

The capability `sessions.search` SHALL search retained terminal output in the
daemon using the same matcher as the in-app terminal search. The CLI SHALL
provide `thegn session search <query>` with `worktree|workspace` scope, regex
mode, and JSON output. The local HTTP and gRPC control APIs SHALL expose the
same operation.
Replies SHALL include session id, worktree, pane, matching line and capture
time; hits from retained tombstones SHALL include their close time and omit
the unavailable per-line capture time. Search SHALL include the daemon's
bounded recent tombstone tails as well as live histories. Result count and
serialized output bytes SHALL be bounded, and replies SHALL indicate
truncation. Matching SHALL use rendered terminal history and
the same core matcher as the overlay. History stripping SHALL recover from
interrupted or canceled CSI and control sequences, SHALL consume complete
intermediate escape sequences even when ordinary controls or DEL are
interleaved, and SHALL still recognize an alternate-screen switch that follows
an interrupted CSI. Output lines SHALL pass through the
existing log redactor. MCP exposure SHALL require `[mcp] terminal_search =
true` and a client with `read` scope; it is disabled by default.

A `sessions.search` reply to a Lead-confined caller SHALL additionally
redact complete credential shapes (pairing codes and control tokens) within
each returned hit line, using the same `lead_confine` credential redaction
as the Lead-confined pane snapshot. An ordinary caller's hit lines SHALL
remain unchanged. This covers complete credentials within an individual
returned hit line; a credential split across retained history entries is
not covered by this requirement.

#### Scenario: A Lead search cannot read back a credential

- **WHEN** a Lead-confined caller searches retained history for a token
  prefix and a returned hit line contains a complete pairing code or
  control token
- **THEN** that credential shape is replaced by the redaction marker in the
  returned hit line

#### Scenario: An ordinary search hit is unchanged

- **WHEN** a caller that is not Lead-confined runs the same search
- **THEN** the returned hit line shows the credential shape unchanged

#### Scenario: Both control transports redact Lead search hits

- **WHEN** the same search is issued by a Lead-confined caller over HTTP or
  gRPC
- **THEN** both replies redact complete credential shapes in the hit lines
  identically

The control service SHALL also provide a tombstone-only query for the current
daemon profile. Each match SHALL include the closed pane identity, display
label, close time and a stable locator made from the daemon id, session id,
close time and retained-tail line index. A replay-tail lookup SHALL return
only that unexpired tombstone's retained lines and match index; expired,
replaced, live or other-daemon identities SHALL resolve as not found. These
operations SHALL reuse the existing graveyard limits and SHALL NOT add
persisted history.

For worktree-scoped CLI search, the scope SHALL resolve to the Git root
containing the caller's current directory, including when invoked from a
subdirectory. A distinct nested Git checkout SHALL take precedence over an
ancestor `$THEGN_WORKTREE`; failure to read the current directory SHALL be
reported instead of issuing an empty relative scope. Human-readable search
output SHALL escape terminal control and Unicode format characters in hit
fields; JSON output SHALL remain valid terminal-safe JSON and preserve values.

#### Scenario: Worktree search excludes other sessions

- **WHEN** a search is scoped to one worktree
- **THEN** sessions associated with other worktrees are not searched

#### Scenario: Worktree search from a nested checkout stays in that checkout

- **WHEN** `THEGN_WORKTREE` names an enclosing checkout and the caller runs
  worktree-scoped search inside a distinct nested Git checkout
- **THEN** the nested checkout's root is sent as the scope and enclosing
  checkout sessions are excluded

#### Scenario: Worktree search reports an unavailable current directory

- **WHEN** worktree-scoped search cannot read the caller's current directory
  and no usable worktree environment value is available
- **THEN** the command returns an I/O error instead of a successful empty result

#### Scenario: Human output is terminal safe

- **WHEN** a matching history line contains terminal control or Unicode format
  characters
- **THEN** human-readable output escapes them before writing to the terminal

#### Scenario: Rendered history recovers from interrupted and intermediate escapes

- **WHEN** terminal output contains an interrupted or canceled CSI or control
  string, or a complete intermediate escape sequence with interleaved controls
  or DEL
- **THEN** history strips the sequence and keeps the visible text after it
- **AND** an alternate-screen switch that follows an interrupted CSI is still
  recognized

#### Scenario: Search output is bounded

- **WHEN** matching output exceeds the result or byte limit
- **THEN** the response is cut and reports `truncated: true`

#### Scenario: Recent exited-session output remains searchable

- **WHEN** a session exits while its tombstone is retained and a matching
  line is searched
- **THEN** the result identifies the session, includes its close time, and
  does not claim a per-line capture time

#### Scenario: Closed-pane match opens retained history at its line

- **WHEN** a tombstone-only search returns a locator for a retained line
- **THEN** replay-tail lookup returns the retained tail and the exact matched
  line index

#### Scenario: Closed-pane lookup is profile and retention bound

- **WHEN** a locator belongs to another daemon profile, has changed identity,
  or its tombstone has expired
- **THEN** search in the active profile returns no other-profile content and
  replay-tail lookup reports not found

### Requirement: Past scope is available after workspace

The in-app terminal search SHALL expose a `past` scope after `workspace`.
Selecting `past` SHALL search retained closed-pane history in the active daemon
profile, show the closed pane and close time, and open retained replay at the
matched line. Collection SHALL run off the UI loop, and responses from a prior
scope or profile SHALL not repopulate the current view.

#### Scenario: Scope cycling includes past

- **WHEN** the user presses `Tab` repeatedly
- **THEN** the scope cycles pane, tab, worktree, workspace, past, then pane

### Requirement: Query controls and session history

Terminal history search SHALL expose literal, regex and fuzzy matching plus
exact-case and whole-word controls against its existing search model. `Alt+c`,
`Alt+w`, `Alt+r` and `Alt+f` SHALL toggle those controls without leaving the
overlay, and the header SHALL show each active control as an `Aa`, `ab`, `.*`
or `~` chip beside the scope. Exact-case and whole-word SHALL apply to literal
and regex matching and be ignored by fuzzy matching. An invalid regular
expression SHALL show an inline error instead of an empty result list. Recent
non-empty queries SHALL remain available in memory for the current session and
be recallable with `Ctrl+r`. Search SHALL default to literal matching with
smart-case behavior; `Alt+f` SHALL switch to fuzzy matching and back to literal
matching.

#### Scenario: Regex matches only matching history lines

- **WHEN** the user enables regex mode and searches `err(or)?:`
- **THEN** only lines matching that expression are listed

#### Scenario: Whole-word matching excludes larger words

- **WHEN** the user enables whole-word mode and searches `log`
- **THEN** a line containing `login` without a standalone `log` is not listed

#### Scenario: Active controls are visible

- **WHEN** the user toggles exact case, whole word, regex or fuzzy
- **THEN** the matching `Aa`, `ab`, `.*` or `~` chip appears in the header
  until the control is toggled off

#### Scenario: Invalid expression is reported

- **WHEN** the query is not a valid regular expression
- **THEN** the overlay shows an inline regex error instead of an empty-results
  state

#### Scenario: Opening the overlay lists recent lines

- **WHEN** the overlay opens over a pane that has printed output
- **THEN** its most recent lines are listed before the user types anything

#### Scenario: Output after a progress redraw returns to the live line

- **WHEN** output moves the cursor up to redraw history lines and then moves
  down to the live line before completing another line
- **THEN** each completed output line is appended to history once, without
  replacing an earlier line or losing partial text when cursor-down is clamped

#### Scenario: Recent query is recalled

- **WHEN** the user reopens terminal search and presses `Ctrl+r`
- **THEN** the most recent non-empty query from this session is restored

### Requirement: Category filters identify errors and agent panes

The history overlay SHALL provide `all`, `errors`, `agents` and `commands`
category chips. `Alt+e` SHALL toggle error lines, including common build error
prefixes and the existing agent error signatures; `Alt+a` SHALL toggle output
from panes whose configured program is an agent CLI. `Alt+d` SHALL toggle
captured command runs when any pane in the current scope has reported OSC 133
prompt marks. The command category SHALL return one result per captured run,
including the originating pane and stable run identity. Ordinary output that
mentions the same text SHALL NOT create a command result. When no pane in scope
has reported OSC 133 prompt marks, the commands chip SHALL remain visibly
unavailable and name `OSC 133` as the missing capability.
Pressing Enter on a command result SHALL offer copy and rerun choices. The
confirmation SHALL show the pinned command and its originating pane; `v` SHALL
open a command view that uses arrow keys to inspect multiline and horizontally
clipped text. Copy SHALL send the exact captured command to the
existing clipboard action. Rerun SHALL require a separate Enter confirmation
and SHALL write the command only to the originating pane when that pane still
exists, still holds the same complete run and pane incarnation, and OSC 133
reports that its shell is at an untouched prompt. A prompt is not eligible after
user input, command start, a foreground command, or a fresh-session fallback.
The rerun SHALL use literal paste encoding in one queued write; if the command
cannot be pasted literally by that terminal, only copy SHALL be offered. Closing
the overlay or losing or replacing that pane or run SHALL cancel the rerun
without writing input. A fresh-session fallback SHALL invalidate old command
results and discard rerun input queued for the previous shell.

#### Scenario: Error filter finds failed build lines

- **WHEN** the user selects errors in a pane containing compiler output
- **THEN** matching error lines are listed and ordinary output is excluded

#### Scenario: Agent filter excludes plain shells

- **WHEN** the user selects agents in a scope containing agent and shell panes
- **THEN** only lines from configured agent CLI panes are listed

#### Scenario: Commands explain missing shell integration

- **WHEN** shell prompt marks are unavailable
- **THEN** the commands chip is visibly unavailable and names `OSC 133` as the
  missing capability

#### Scenario: Commands find each captured run

- **WHEN** the query matches a command captured from a pane with OSC 133 marks
- **THEN** one result is listed for each captured run with the pane and run
  identity
- **AND** matching text in ordinary output does not create a command result

#### Scenario: Commands enable only when shell integration is reported

- **WHEN** at least one pane in the current scope has reported the OSC 133 `B` input-boundary mark
- **THEN** the commands chip is enabled

#### Scenario: Command result can be copied or deliberately rerun

- **WHEN** the user presses Enter on a captured command result
- **THEN** the overlay offers copy and rerun choices without sending pane input
- **WHEN** the user chooses copy
- **THEN** the exact captured command is sent to the clipboard
- **WHEN** the user chooses rerun and confirms with Enter
- **THEN** the command is sent only to its originating eligible pane
- **AND** a closed overlay, removed or replaced pane, changed run, or unavailable capture
  cancels the rerun without writing input
- **AND** a busy shell or a prompt with user input rejects the rerun
- **AND** a multiline command is replayed as one literal paste or remains copy-only

### Requirement: Search feedback explains empty and capped results

A pane-scoped search with no matches SHALL suggest widening the scope with
`Tab`. When the result limit is reached, the footer SHALL say there are too
many results and suggest narrowing the query or scope.

#### Scenario: Pane search has no matches

- **WHEN** no lines match in the pane scope
- **THEN** the empty state suggests using `Tab` to widen the scope

#### Scenario: Result limit is reached

- **WHEN** matching history exceeds the configured result limit
- **THEN** the footer says there are too many results and suggests narrowing
  the query or scope
