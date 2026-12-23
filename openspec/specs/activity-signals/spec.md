# activity-signals Specification

## Purpose

The sidebar's per-worktree activity dots and the signal model behind them: what "running", "idle", "blocked" and "finished" mean, how they are derived (live process set + CPU, spawn argv vs foreground probe, tier-derived states), and the grace/cadence rules that keep a dot honest instead of flickering. The contract exists so a dot never claims activity the process table can't back up.

## Requirements

### Requirement: Pane program detection recognizes shell invocation forms

Pane program detection SHALL recognize login shells whose argv[0] begins with
`-` as interactive shells. When a shell is invoked with a short option cluster
containing `c`, the detected pane program SHALL come from the first word of
the shell command argument, as it does for `-c`. Only shell option words before
the `--` option terminator or first positional operand SHALL be considered;
flags appearing in script arguments SHALL NOT be treated as shell options.

#### Scenario: Login shell is treated as a shell prompt

- **WHEN** a pane's foreground process has argv[0] `-bash` or `-zsh`
- **THEN** foreground detection treats it as an interactive shell

#### Scenario: Combined shell flags expose the command program

- **WHEN** a pane starts `sh -ec "exec yazi"` or `bash -xc "exec yazi"`
- **THEN** its detected program is `yazi`

#### Scenario: Script arguments do not become shell options

- **WHEN** a pane starts `sh ./script.sh -ec yazi` or `sh -s -- -ec yazi`
- **THEN** its detected program remains `sh`

### Requirement: A needs-attention dot requires a real agent

A worktree's activity state SHALL only reach a needs-attention state
(`waiting`/`read`) when a real agent is bound to or observed running in it. A
worktree positively known to carry no agent — a plain terminal, whose stored
agent is a `shell`/`local` placeholder and in which no agent process is observed
— MUST return to the settled no-dot state when it goes quiet, and a
needs-attention state it somehow holds MUST self-heal to settled.

Evidence of an agent SHALL come from either the stored per-worktree agent (with
tool drawers excluded) or a live observation that an agent program is running in
one of the worktree's panes, so an agent the user started by hand still raises
its alert. A worktree with no evidence either way MUST retain the pre-existing
behaviour rather than being treated as agent-less.

Busy-ness itself MUST NOT be agent-gated: a worktree burning CPU is reported
busy regardless, because lifecycle and hibernation decisions read that state.

#### Scenario: A plain terminal goes quiet

- **WHEN** a worktree with no agent runs a command, goes busy, and then falls
  quiet past the grace
- **THEN** its dot shows working while the command runs and returns to no dot,
  and never shows a needs-attention state

#### Scenario: An agent started by hand still alerts

- **WHEN** an agent is started by hand in a shell pane of a worktree whose stored
  agent is a placeholder, and it later goes quiet
- **THEN** the worktree is treated as agent-bearing and its dot reaches the
  needs-attention state

#### Scenario: An unclassified worktree keeps its dot

- **WHEN** a worktree is absent from the agent evidence altogether
- **THEN** its activity transitions are unchanged by this rule

### Requirement: Arming a needs-attention dot requires confirmed quiet

A worktree SHALL leave the working state for a needs-attention state only after
at least two consecutive non-busy observations **and** the configured quiet
grace measured from the start of that quiet streak. A single non-busy
observation MUST NOT arm the dot, however long the interval it covered, and any
busy observation MUST restart the streak.

The quiet timestamp exposed to consumers SHALL be the start of the quiet streak
rather than the moment of the transition, so ranking and acknowledgement see an
honest "waiting since".

#### Scenario: One quiet observation mid-turn

- **WHEN** a working worktree reports a single non-busy observation covering an
  interval longer than the quiet grace
- **THEN** its dot stays in the working state

#### Scenario: A busy blip restarts the streak

- **WHEN** a worktree reports quiet, then busy, then quiet again
- **THEN** the grace is measured from the later quiet observation

### Requirement: CPU is attributed per process

The activity scan SHALL compare CPU counters per process between samples. A
process observed for the first time contributes no advance and only establishes
a baseline; a process that has disappeared contributes nothing rather than a
negative or saturated delta; and a counter that has decreased for a known
process identifier MUST be treated as reuse and re-baselined. The configured
CPU busy threshold SHALL be clamped to a usable band, and a NaN threshold
(`cpu_percent = nan` loads with a warning) MUST fall back to the default 3%
rather than disabling CPU-based busy detection.

#### Scenario: A NaN CPU threshold falls back to the default

- **WHEN** the activity CPU threshold is configured as `cpu_percent = nan`
- **THEN** the busy threshold uses the default 3% and CPU advances still
  register as busy

#### Scenario: A short-lived command is invisible

- **WHEN** a command starts and exits between two samples
- **THEN** it contributes no CPU advance and cannot by itself mark the worktree
  busy

#### Scenario: A child exits mid-work

- **WHEN** a busy child process exits while another process under the worktree
  keeps working
- **THEN** the surviving process's advance is still reported, with no false idle
  window

### Requirement: Activity attribution ignores empty worktree paths

The activity scanner SHALL NOT attribute any process to a managed worktree
whose path is empty. Empty paths remain representable in snapshots, but SHALL
NOT act as a prefix matching every process working directory.

#### Scenario: An empty worktree path claims no process

- **WHEN** the activity scan receives a managed worktree with an empty path
- **THEN** it records no process CPU for that worktree and leaves other
  worktrees' attribution unchanged

### Requirement: Persisted activity dots recover from a missing or corrupt snapshot

Activity snapshot publication SHALL sync each temporary snapshot file before
atomic replacement. A write that changes any worktree's dot (its tab, state,
quiet-since or busy-since mark, or the set of tracked worktrees) SHALL also
sync the containing directory after replacement and, before replacing a valid
snapshot, publish a separately synced backup containing the exact validated
previous bytes. A poll that changes no dot (only the poll time, CPU baselines
or last-active time) SHALL verify that the backup is readable, matches the
live dots and carries the current recovery timestamp for every active or
running worktree (its last-active time, or the poll time when it has none).
When that backup is missing, unreadable or stale, the poll SHALL publish a
synced matching backup and sync the containing directory before replacing the
live snapshot; when it is current, the poll SHALL skip rewriting the backup
and the live directory sync. Readers SHALL try that backup
when the live snapshot is missing or unreadable; when both files are absent,
the reader SHALL treat the state as a first run and return the default snapshot.

#### Scenario: A corrupt live snapshot recovers the last-good dot

- **WHEN** the live activity snapshot becomes unreadable while its backup is
  valid
- **THEN** the persisted activity state is read from the backup

#### Scenario: A missing live snapshot recovers the last-good dot

- **WHEN** the live activity snapshot disappears while its backup remains
- **THEN** the persisted activity state is read from the backup

#### Scenario: A poll that changes no dot does not rewrite a current backup

- **WHEN** an activity poll leaves every worktree's dot unchanged and the
  backup is readable, matches the live dots and carries the current recovery
  timestamp for every active or running worktree
- **THEN** the live snapshot records the new poll time and the backup is left
  as it was

#### Scenario: A stable poll repairs a stale or missing backup

- **WHEN** an activity poll leaves every worktree's dot unchanged but the
  backup is missing, unreadable, has different dots or has a stale recovery
  timestamp for an active or running worktree
- **THEN** a synced matching backup is published before the refreshed live
  snapshot

#### Scenario: Both activity snapshots are absent on first run

- **WHEN** neither the live snapshot nor its backup exists
- **THEN** activity starts with the default empty state

### Requirement: Solicited repaints are not agent output

Output a pane produces in direct response to a user or transport action SHALL
NOT count as unsolicited agent activity. A real geometry change and a reattach
that replays scrollback MUST both mark the pane's ensuing output solicited, as
keystroke echo already is.

#### Scenario: Toggling the sidebar

- **WHEN** a layout change resizes panes and full-screen programs redraw
- **THEN** the redraw does not mark their worktrees busy

#### Scenario: A transient reconnect

- **WHEN** a pane's session drops and reattaches, replaying scrollback
- **THEN** the replayed burst does not count as agent output

### Requirement: Activity thresholds are configurable

The busy threshold, the quiet and resume graces, the spawn and echo suppression
windows, the output freshness floor, the agent gate, and the set of recognized
agent program names SHALL be configurable, with defaults that preserve the
documented behaviour.

#### Scenario: Tuning the quiet grace

- **WHEN** a user sets a different quiet grace
- **THEN** the needs-attention transition uses it, still subject to the
  confirming observation

#### Scenario: Nonsensical values

- **WHEN** a configured grace or threshold is zero or negative where a positive
  window is required
- **THEN** it is clamped to a usable minimum rather than collapsing the state
  machine

### Requirement: An explicit OSC attention signal is live state, not an inbox event

A raised hand from `OSC 9` / `OSC 777;notify` SHALL be recorded as live
per-session state and MUST NOT append a notification to the inbox by default. It
MUST be lowered when the user's input reaches the process, when the session ends,
and when the worktree's needs-you signal is acknowledged or cleared. It MUST
raise the same blocked demand an explicit `agent_attention` notification raises,
through the same attention reason, so no surface distinguishes them. A signal
from a session bound to no worktree SHALL record nothing, because an
unattributed hand can light no sidebar row. Recording an additional inbox row
SHALL be opt-in (`[notifications] agent_attention_inbox`, default off), and when
enabled MUST hold at most one current row per session rather than one per signal.

For `OSC 9`, the first text segment after the OSC number SHALL be joined with
any later semicolon-separated segments as notification text, including when the
first segment is numeric. One-digit numeric values SHALL remain reserved as
control parameters for compatibility; recognized multi-digit ConEmu command
IDs `10`, `11`, and `12` SHALL also remain reserved. Other numeric text, such as
`42`, SHALL be treated as notification text. An abandoned OSC payload that
encounters a fresh `ESC ]` introducer SHALL be discarded and scanning SHALL
resume at that new introducer. CAN (`0x18`) or SUB (`0x1a`) SHALL cancel an OSC
payload that has not yet been dispatched, discarding any attention signal it
would have raised and returning to normal scanning. Other C0 controls inside an
otherwise valid OSC attention payload SHALL be discarded rather than recorded
as notification text.

#### Scenario: A raised hand marks the worktree needs-you and leaves the inbox empty

- **WHEN** a process in a worktree's pane emits `OSC 9` with the default
  configuration
- **THEN** the worktree reaches the blocked needs-you state through the same
  reason an `agent_attention` notification uses — the sidebar dot, the `✋` chip
  and the needs-you ring all count it — and no notification row is written

#### Scenario: Numeric OSC 9 notification text is preserved

- **WHEN** a process emits `OSC 9 ; 42 ; retry`
- **THEN** `42;retry` is recorded as the notification body

#### Scenario: ConEmu OSC 9 commands remain control sequences

- **WHEN** a process emits an `OSC 9` command with a reserved numeric ID,
  including `4`, `9`, `10`, `11`, or `12`
- **THEN** the sequence does not raise attention

#### Scenario: A fresh introducer recovers from an abandoned OSC

- **WHEN** an unterminated OSC payload is followed by a fresh `ESC ]` and a
  complete attention signal
- **THEN** the abandoned payload is discarded and the fresh signal is recorded

#### Scenario: CAN or SUB cancels an OSC attention payload and scanning recovers

- **WHEN** an unterminated OSC attention payload encounters CAN or SUB, is
  followed by ordinary output ending in `BEL`, and then a complete attention
  signal
- **THEN** the cancelled payload raises no attention signal, and the later
  complete signal is recorded

#### Scenario: C0 controls inside an attention payload are dropped

- **WHEN** a complete OSC attention payload contains other C0 control bytes
  such as `\r` or `\n`
- **THEN** those bytes are discarded from the recorded notification body

#### Scenario: Answering the agent lowers the hand

- **WHEN** the user types into a pane whose process had raised a hand
- **THEN** the live per-session state is deleted, the worktree stops being
  blocked on the next hydration, and no inbox row was created or marked read in
  the process

#### Scenario: A failed raised-hand lookup preserves notification edges

- **WHEN** reading live raised hands fails before the first successful
  snapshot, or between two identical successful snapshots
- **THEN** the failed lookup does not seed or clear the edge baseline, and the
  next successful snapshot does not notify again for an unchanged hand

#### Scenario: A deliberate push still records an inbox row

- **WHEN** an `agent_attention` notification is pushed deliberately
  (`thegn notify push --kind agent_attention`, or `notify.push` over the control
  API with `urgency` `alert` or `critical`)
- **THEN** it is recorded in the inbox and scores as it always has: this
  requirement changes the ambient OSC path only

#### Scenario: The opt-in holds one current row per session

- **WHEN** `[notifications] agent_attention_inbox = true` and one session raises
  its hand repeatedly across several turns
- **THEN** the inbox holds exactly one current `agent_attention` row for that
  session, replaced each time, rather than one row per signal

#### Scenario: A signal from a session with no worktree records no row

- **WHEN** a session that is not bound to a worktree emits an attention signal
- **THEN** no per-session state row and no notification row is written, and the
  live session feed state is unchanged
