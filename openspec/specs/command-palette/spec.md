# Command Palette

## Purpose

The command palette is the in-process launcher and search surface: a single
keybind opens a fuzzy palette that can run any bound action, launch a program,
jump to any workspace/worktree, open files, and search file contents. It is a
native TUI with prefix-routed modes backed by an in-process fuzzy matcher and
ignore-aware content search.

## Requirements

### Requirement: Fuzzy palette over actions and navigation targets

A keybind SHALL open a fuzzy command palette that searches bound actions, launchable programs, and workspaces/worktrees, and selecting a result MUST run the action, launch the program, or switch to the target.

#### Scenario: Jump to a worktree

- **WHEN** the user opens the palette and selects a worktree result
- **THEN** the session switches to that worktree's tab

#### Scenario: Run a bound action

- **WHEN** the user selects an action result
- **THEN** that action runs

### Requirement: Class-ranked action search with snapshot providers

Palette search providers SHALL query in-memory snapshots through the
substrate-free core search contract. Non-empty action queries SHALL rank exact
label matches, label prefixes, word prefixes, then fuzzy subsequences, with
frecency breaking ties only within a class. A NaN supplied through
`with_frecency` SHALL be stored as 0.0; direct NaN values in the public field
SHALL compare as 0.0 at every ranking boundary. Empty action queries SHALL
retain their input frecency order. The section merge SHALL use the fixed order
Actions, Worktrees, Files, Terminal output, PRs and CI, Issues, Settings, Help,
with all-mode caps of 6, 4, 4, 3, 3, 3, 3, and 2 rows respectively. Help SHALL
be suppressed when an action or worktree has a word-prefix or better match.
Terminal output and issue body matches SHALL require a literal smart-case
substring. Smart case SHALL be decided once for the whole query: an uppercase
letter anywhere in it makes every match pass, including each word of the
word-prefix pass, case-sensitive. Frecency SHALL be ordered totally, with NaN
values treated as 0. Settings results SHALL use the generated
configuration-reference page from the existing help registry. Settings matching
SHALL use documented setting keys, their section names and the reference title,
not arbitrary prose from the page. A matching setting row SHALL identify its key
and open the generated reference when selected. Before query matching, the
All-mode Files snapshot SHALL include at most the ten highest-frecency distinct
usable recent-file paths, retaining the highest-ranked persisted line location
for each path. This candidate budget is separate from the four-row Files
section display cap.

In mixed All results, Actions with exact, label-prefix, or word-prefix scores
SHALL rank before non-action rows, with frecency breaking ties within a score
class. Prefixes SHALL select one source: `:` Actions, `?` Help, `=` Settings,
`^` PRs and CI, `&` Issues, and `|` Terminal output. A source prefix SHALL
exclude every other source and lift that source's All-mode section cap;
provider budgets still apply. A leading space and an unknown prefix character
SHALL remain ordinary query text. Tab SHALL cycle through All and every
prefix-routed mode, and the mode chip SHALL name the active source.

All-mode results SHALL render in source sections, in the fixed merge order,
with headers only for sections that contain hits. Section headers SHALL not be
selectable; the selected index SHALL continue to refer only to result rows.

#### Scenario: Find a common action before fuzzy matches

- **WHEN** the user searches actions for `new pane` or `split`
- **THEN** the matching new-pane or split action ranks before lower-class
  matches, regardless of frecency

#### Scenario: Preserve empty-query action order

- **WHEN** the action query is empty
- **THEN** actions remain in their existing input frecency order

#### Scenario: Bound recent-file candidates before matching

- **WHEN** more than ten distinct recent-file paths are persisted, including
  several line locations for one path
- **THEN** only the ten highest-frecency distinct usable paths are candidates
  for All-mode Files matches, with one dispatch location retained per path

#### Scenario: Search one source without its All-mode cap

- **WHEN** the user enters a source prefix and a query matching more than that
  source's All-mode cap
- **THEN** only that source's results are shown, up to its provider budget

#### Scenario: Reset an empty prefix or dismiss All

- **WHEN** the user presses Escape or Backspace while only a mode prefix is
  present
- **THEN** the palette returns to All mode with an empty query
- **WHEN** the user presses Escape in All mode
- **THEN** the palette closes and the underlying frame is restored unchanged

#### Scenario: Explain a configuration key

- **WHEN** the user selects Explain configuration key and enters a setting key
- **THEN** the key's effective value, contributing layers, and applicable
  reload or repository clamp status are shown for the active or selected repo

### Requirement: Prefix-routed search modes

The palette SHALL support prefix-routed modes (e.g. All, Files, Content, Git, Symbols). Files search MUST use a synchronous, gitignore-aware in-process walk and the pure-Rust fuzzy matcher, with gitignored paths available as a second pass. Content search MUST use the in-process ignore walker and regex matcher rather than shelling out to an external palette process. Search work runs off the event loop. Symbols search MUST query only language servers that are already running for the worktree, in parallel, and MUST NOT start one; without a running server it serves the tree-sitter index and regex results.

#### Scenario: Content search mode

- **WHEN** the user enters the content-search prefix and a query
- **THEN** the palette returns ripgrep matches across the workspace

#### Scenario: Content search honours the hidden-files setting

- **WHEN** `[palette] content_search_hidden` is false (the default)
- **THEN** content search skips dotfiles and dot-directories
- **AND** when it is true, dotfiles are searched too; gitignored paths and `.git` are skipped either way

#### Scenario: Superseded content search is cancelled

- **WHEN** the user edits the content query while the previous query's search is still walking the tree
- **THEN** the previous search is cancelled and stops walking, and only the current query's matches are shown

#### Scenario: Symbols search starts no language server

- **WHEN** the user searches symbols in a worktree with Rust and Python files where only the Rust server is running
- **THEN** only the Rust server is asked for workspace symbols, and no Python server is started

#### Scenario: Open a result with a non-UTF-8 path

- **WHEN** a Files or Content result has a path that is not valid UTF-8,
  including a git-ignored Files result
- **THEN** selection and editor launch preserve the exact OS path bytes while
  the palette may display a lossy replacement-character label
- **AND** distinct paths with the same display label retain separate file
  frecency identities

### Requirement: Opt-in local Atuin history source

When `[palette] atuin_history = true`, Search Everywhere SHALL provide an `h:` source that searches history through the local public Atuin CLI with bounded arguments, a result limit, and a short timeout. Unless the query uses the all-history toggle, search SHALL be scoped to the active worktree path. Results SHALL contain only single-line commands without control characters; selecting one SHALL insert it into a local shell prompt without submitting it. The source SHALL be unavailable by default and disabled for remote worktrees or stream panes.

- **WHEN** the setting is false, Atuin is unavailable, or the active worktree is remote
- **THEN** the History mode shows one explanatory row and does not expose command history
- **WHEN** a user selects a history result
- **THEN** thegn pastes the command into the local pane and does not send Enter

#### Scenario: Disabled History states

- **WHEN** History is disabled, Atuin is unavailable, or the target pane is remote or sealed
- **THEN** the History mode shows one explanatory row and exposes no commands

#### Scenario: Safe History insertion

- **WHEN** a user selects a History result for the same eligible local shell pane and worktree
- **THEN** thegn inserts the command at an idle shell prompt without submitting it

### Requirement: Bounded file provider work

File search SHALL run outside the event loop. If a focused-worktree file query
has not completed within 150 ms of dispatch, including time spent queued or
waiting for a cold file index, the palette SHALL display a dim `partial` marker
in a visible row and continue accepting input. Editing the query SHALL clear
the previous file rows and partial state. A result or timeout from an older
query generation SHALL not replace the current query's state, and file-index
readiness SHALL only restart a query for the focused root.

#### Scenario: File search exceeds its budget

- **WHEN** the file provider takes longer than 150 ms
- **THEN** the palette displays a dim `partial` marker without blocking input

#### Scenario: A stale file timeout arrives

- **WHEN** a timeout belongs to an older query generation
- **THEN** the palette discards it without changing the current result state

#### Scenario: A cold file index exceeds its budget

- **WHEN** a file query is dispatched while the focused worktree index is cold
  and index preparation takes longer than 150 ms
- **THEN** the palette displays `partial` while keeping the event loop
  responsive

#### Scenario: A file index for another root completes

- **WHEN** a file index build for a worktree other than the focused root
  completes while the palette is open
- **THEN** the palette does not use it to restart the focused file query

### Requirement: Quick-Open two-pass ranking

Fuzzy file open SHALL rank candidates in two passes so that tracked files appear
in a first pass and gitignored or untracked files surface in a second pass after
them, ensuring a tracked file outranks a gitignored file at an equal fuzzy score
while still keeping gitignored files reachable; this ranking uses the existing
fuzzy matcher and depends on no AI/agent layer.

File ranking MAY apply best-effort frecency and exact-query completion boosts
from the existing SQLite state database. Failure to read or write those cache
tables MUST leave file search available without the boosts.

#### Scenario: Tracked files rank before gitignored at equal score

- **WHEN** a tracked file and a gitignored file have the same fuzzy score for the
  query
- **THEN** the tracked file is listed before the gitignored file

#### Scenario: Gitignored files surface in the second pass

- **WHEN** the query matches only gitignored or untracked files
- **THEN** those files are still listed, appearing in the second pass

#### Scenario: No gitignored matches

- **WHEN** the query matches only tracked files
- **THEN** the results contain just the first-pass tracked files with no empty
  second segment shown

### Requirement: Every palette row is an action

Every command-palette row SHALL be either an `ActionSpec` (dispatched through `Action::from_key`) or a user `[[actions]]` entry; the palette MUST NOT dispatch any row by a string key outside the keymap registry. Navigation and wizard verbs (connect to root, clone and open, new environment, setup wizard) are ordinary actions with no default chord.

#### Scenario: A string-keyed row is rejected

- **WHEN** a palette row is pushed whose key is not an action id or a user action name
- **THEN** `every_palette_key_is_an_action` fails naming the key

#### Scenario: Palette verbs are rebindable

- **WHEN** the user sets `[keybinds] connect-root = "Alt ."`
- **THEN** that chord performs connect-to-root and the palette row shows it

### Requirement: Worktree CLI aliases find their typed UI actions

The command palette SHALL index the `wt new`, `wt new --from-issue`, and `wt rm`
task names with their typed UI actions. Selecting a result MUST use the
registered action dispatch and its normal context, validation, confirmation,
and result handling; a search alias MUST NOT invoke the CLI as a subprocess.
Other CLI task names require their own mapped-action coverage before they are
claimed as discoverable in the palette.

#### Scenario: Find worktree creation by its CLI spelling

- **WHEN** the user searches the palette for `wt new`
- **THEN** the registered New worktree action is selectable and runs its
  existing worktree creation flow

#### Scenario: Find worktree removal by its CLI spelling

- **WHEN** the user searches the palette for `wt rm`
- **THEN** the registered Remove worktree action is selectable and runs its
  existing confirmation and cleanup flow

#### Scenario: Find issue-based worktree creation by its CLI spelling

- **WHEN** the user searches the palette for `wt new --from-issue`
- **THEN** the registered action uses the selected issue in Issues or My Work
  and runs the existing linked-worktree creation flow; from another screen it
  opens Issues and asks the user to select an issue before running it again

### Requirement: System CLI names find their existing read-only sections

The command palette SHALL index `keys list`, `keys validate`, and `keys hints`
to the typed action that opens System → Keys, and `logs tail` and `logs count`
to the typed action that opens System → Logs. Selecting these results MUST
navigate to the existing in-process views and MUST NOT execute the CLI.

#### Scenario: Find keybindings from a CLI command name

- **WHEN** the user searches the palette for `keys validate`
- **THEN** the System keybindings action is selectable

#### Scenario: Find diagnostic logs from a CLI command name

- **WHEN** the user searches the palette for `logs tail`
- **THEN** the System diagnostic logs action is selectable

### Requirement: CLI spellings discover their equivalent UI actions

Where a public CLI operation has an equivalent typed UI action, each client’s
command palette SHALL match that action by its task name and the corresponding
CLI command path. Selecting the match MUST dispatch through the existing typed
action route, preserving its context checks, prompts, validation,
authorization, confirmation, and result handling. A command without an
equivalent UI operation MUST be documented in the CLI/UI inventory with its
reason for exclusion or the parity owner.

#### Scenario: Search by a CLI command path

- **WHEN** the user searches for `thegn ci runs`, `thegn merge list`,
  `thegn diff`, or `thegn search`
- **THEN** the corresponding CI, merge queue, diff, or search UI action is
  available and runs through its existing action route
