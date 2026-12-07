# terminal-search Specification

## Purpose

Terminal history search: literal, regex and fuzzy matching with exact-case and
whole-word controls, in-memory recall of recent queries, and feedback that
explains empty or capped result sets.

## Requirements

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
the same core matcher as the overlay. Output lines SHALL pass through the
existing log redactor. MCP exposure SHALL require `[mcp] terminal_search =
true` and a client with `read` scope; it is disabled by default.

#### Scenario: Worktree search excludes other sessions

- **WHEN** a search is scoped to one worktree
- **THEN** sessions associated with other worktrees are not searched

#### Scenario: Search output is bounded

- **WHEN** matching output exceeds the result or byte limit
- **THEN** the response is cut and reports `truncated: true`

#### Scenario: Recent exited-session output remains searchable

- **WHEN** a session exits while its tombstone is retained and a matching
  line is searched
- **THEN** the result identifies the session, includes its close time, and
  does not claim a per-line capture time

### Requirement: Query controls and session history

Terminal history search SHALL expose literal, regex and fuzzy matching plus
exact-case and whole-word controls against its existing search model. `Alt+c`,
`Alt+w`, `Alt+r` and `Alt+f` SHALL toggle those controls without leaving the
overlay, and the header SHALL show each active control as an `Aa`, `ab`, `.*`
or `~` chip beside the scope. Exact-case and whole-word SHALL apply to literal
and regex matching and be ignored by fuzzy matching. An invalid regular
expression SHALL show an inline error instead of an empty result list. Recent
non-empty queries SHALL remain available in memory for the current session and
be recallable with `Ctrl+r`.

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

#### Scenario: Scope cycle has no profile step

- **WHEN** the user presses `Tab` repeatedly
- **THEN** the scope cycles pane, tab, worktree, workspace, then back to pane, with no `profile` scope

#### Scenario: Recent query is recalled

- **WHEN** the user reopens terminal search and presses `Ctrl+r`
- **THEN** the most recent non-empty query from this session is restored

### Requirement: History results are readable at terminal size

The history overlay SHALL preserve spaces in matched lines, center the visible
window on the first hit with context on both sides, and show a multi-line
preview around the selected hit. When visible results share a pane, its label
SHALL appear once as a group header. The overlay SHALL use most of the
available terminal area, adapt to terminal dimensions, and keep footer key hints
whole when space is limited.

#### Scenario: Shared pane results are easy to scan

- **WHEN** several visible results come from the same pane
- **THEN** the pane label appears once and the match text retains its spaces

#### Scenario: Selected history line has context

- **WHEN** a result is selected
- **THEN** the overlay centers its hit in the result row and shows several
  surrounding history lines with the selected line highlighted

#### Scenario: Footer narrows to available width

- **WHEN** the terminal is too narrow for every key hint
- **THEN** omitted hints remain whole and no key name is clipped mid-key

### Requirement: Category filters identify errors and agent panes

The history overlay SHALL provide `all`, `errors`, `agents` and `commands`
category chips. `Alt+e` SHALL toggle error lines, including common build error
prefixes and the existing agent error signatures; `Alt+a` SHALL toggle output
from panes whose configured program is an agent CLI. Commands SHALL be shown as
unavailable with the reason `OSC 133` until prompt-mark capture is supported.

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
