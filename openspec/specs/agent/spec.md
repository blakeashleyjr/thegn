# Agent

## Purpose

thegn's agent surface is a thin, config-driven launcher: coding agents are
external CLIs the user declares in config, launched as ordinary pane processes
inside the worktree's sandbox boundary. thegn remembers which agent a worktree
runs, carries agent logins into sandboxes, and folds agent output into the
per-worktree activity signal. There is no embedded agent harness and no model
traffic routing — the AI/agent layer (LLM proxy, ACP harness, managed pi) was
removed from the codebase before the public alpha; the shell is AI-free and any
future AI layer must be strictly additive.

## Requirements

### Requirement: Codex uses a confirmed provider VM as its command boundary

When a Codex launch has a confirmed provider VM placement, thegn SHALL disable
Codex's nested command sandbox for that launch so commands run within the VM's
existing isolation boundary. The command-scoped override MUST preserve Codex's
approval policy and MUST leave one effective sandbox mode. Local launches,
local fallback, SSH, Kubernetes, and placements without a confirmed provider
VM SHALL retain their configured Codex sandbox. Claude launches SHALL retain
thegn's existing launch settings; Claude user settings may independently
enable Claude's bash sandbox. Text and JSON launch summaries SHALL report the
policy applied by daemon-side composition for the session returned to the
caller, including launch-time fallback and backend retry.
For `agent run --wait`, thegn SHALL also warn when the bounded output tail
contains a failed Codex `command_execution` event whose output includes the
complete diagnostic `bwrap: Unexpected capabilities but not setuid, old file
caps config?` (`sandbox_warning` in JSON). The warning MUST ignore successful
command output, generic or partial `bwrap` mentions, and agent prose that quotes
the diagnostic. It MUST preserve the observed process exit code and explain
that an exit 0 does not verify task completion.

#### Scenario: Codex launches inside a provider VM

- **WHEN** a Codex agent launches on a confirmed provider VM
- **THEN** the provider VM owns command isolation and Codex's nested command
  sandbox is disabled in the final launch configuration
- **AND** text and JSON launch summaries identify provider VM command isolation

#### Scenario: A non-provider launch retains the configured sandbox

- **WHEN** Codex launches locally, on SSH or Kubernetes, through local
  fallback, or without a confirmed provider VM
- **THEN** the configured Codex sandbox remains effective
- **AND** the launch summary does not report provider sandbox takeover

#### Scenario: Launch-time fallback reports the local policy

- **WHEN** daemon-side preparation falls back from a provider target to local
- **THEN** the opened session and launch summary report the local configured
  Codex sandbox policy

#### Scenario: Backend retry reports the returned session policy

- **WHEN** a quota retry switches from Codex to a Claude backend
- **THEN** the text and JSON summaries do not report provider sandbox takeover
  for the returned Claude session

#### Scenario: Claude settings are independent

- **WHEN** Claude launches on a provider VM
- **THEN** thegn does not change Claude's launch settings, while Claude user
  settings may still enable its bash sandbox

#### Scenario: A failed Codex sandbox bootstrap is not silent

- **GIVEN** a failed Codex command event's output contains
  `bwrap: Unexpected capabilities but not setuid, old file caps config?`
- **WHEN** `agent run --wait` reports the exit
- **THEN** it prints the warning in human and JSON results, even if the harness
  exited 0
- **AND** it preserves the observed process exit code

#### Scenario: Non-diagnostic output does not warn

- **GIVEN** a successful command, a generic `bwrap` mention, quoted agent prose, or
  a failed command with another error
- **WHEN** `agent run --wait` reports the exit
- **THEN** no sandbox bootstrap warning is emitted

### Requirement: Tracked agent-run refusals are machine-readable

`thegn agent run --track ... --json` SHALL emit a structured `status: "refused"`
result when an active dispatch row prevents launch, and SHALL exit non-zero.
`thegn dispatch reap` SHALL treat a worker session as gone only when it is
absent from the verified roster of the daemon serving the local dispatch
ledger; an unknown or legacy daemon scope reply leaves liveness unknown.
Interrupted plain `waiting_human` rows are reaped only when the daemon parked
them (see the daemon-park reap requirement); pipeline `waiting_human` rows
remain parked for human review.

#### Scenario: Duplicate tracked run reports refusal to a driver

- **WHEN** `agent run --track ... --json` finds an active row for the issue
- **THEN** it emits JSON with `status: "refused"` and a structured
  `refused.reason` of `active_dispatch`, then exits non-zero

#### Scenario: A quota retry rebinds the tracked row

- **WHEN** a tracked `agent run --wait` retries on another backend after a
  quota failure
- **THEN** the dispatch row names the retry session and a newer run generation
- **AND** the row closes from the retry's exit
- **AND** a row that already has a newer verdict is kept and no retry starts
- **AND** while the retry session opens the row advertises no session, so
  `dispatch wait --row` and `agent result --row` do not follow the dead one
- **AND** the retry session is published on the reservation that open acquired
  and only on it, and the row's observed exit is persisted against that run
- **AND** a retry session that cannot be published is stopped, and the report
  says whether the stop succeeded

#### Scenario: An unverified daemon roster proves nothing

- **WHEN** `dispatch reap` reaches a daemon whose state scope cannot be verified
- **THEN** rows without durable exit evidence stay unknown and unchanged

### Requirement: Managed coding-agent accounts have a non-empty exact name

The account resolver SHALL reject an empty or whitespace-only account name
before creating or selecting a credential home. Account picker results and
active-account bindings SHALL not make such a name launchable.

#### Scenario: An empty configured name is not selectable

- **WHEN** a coding-agent account has an empty or whitespace-only name
- **THEN** the account is omitted from selection and no managed credential home
  is created or used

### Requirement: Distinct account names never share a managed credential home

Each managed coding-agent account SHALL map its exact `(provider, name)` to a
distinct, bounded-length credential-home component. Existing canonical slug
components through 255 bytes SHALL keep their pre-change paths so an upgrade
does not strand their credentials. Names that are not already a canonical slug
that fits the component bound SHALL carry a digest of the exact name, so
separator, case, punctuation-only and overlong aliases cannot address the same
home. Account names SHALL be at most 1,900 UTF-8 bytes and SHALL reject blank,
reserved dot components, and control-character names before creating a home.
Repeated declarations of one exact name SHALL collapse only when their path
and managed status agree; conflicting mappings SHALL be omitted and refused.
Names that differ in bytes but are canonically equivalent under Unicode NFC SHALL be
refused for selection, listing and upload rather than resolved to either home.

#### Scenario: Slug aliases get separate homes

- **WHEN** accounts named `work/a`, `work-a` and `work_a` are configured
- **THEN** each resolves to its own managed home and none can open another's
  credential files

#### Scenario: Upgrade preserves canonical credential homes

- **WHEN** an existing home has a canonical component longer than 64 bytes and
  no longer than 255 bytes
- **THEN** config-only and DB-backed accounts continue resolving to that same
  home and retain its credentials

#### Scenario: Conflicting exact-name declarations are refused

- **WHEN** config or DB records declare the same exact account name with
  different homes or managed status
- **THEN** the account is omitted from selection and neither home is used

#### Scenario: Unicode-equivalent names are refused

- **WHEN** one account is named with a precomposed character and another with
  its decomposed equivalent
- **THEN** neither is listed or selectable and no managed home is created for
  either

### Requirement: Refused account selections do not fall back to default credentials

When an active coding-agent account is selected but its credential home cannot
be resolved safely, launch resolution SHALL fail visibly instead of using the
agent's inherited default credential home.

#### Scenario: A refused selected home cannot fall back to the default login

- **WHEN** an active account selection resolves to a shared, invalid, or unsafe
  credential home
- **THEN** launch resolution fails with a visible error instead of omitting the
  account assignment and using the agent's inherited default credential home

### Requirement: Coding-agent account homes resolve to stable absolute paths

An adopted account `dir` SHALL be injected as an absolute path: a leading `~`
expands to the home directory, and a path still relative afterwards resolves
against thegn's config directory, never the agent's working directory. A
empty `dir` or a relative result whose config base is not absolute SHALL be
refused visibly and SHALL NOT be mounted. A
managed account home SHALL use a path component no longer than 255 bytes;
a name whose canonical slug is longer is hashed like any non-canonical name.
The provider inferred from an agent command SHALL come from its shell-word
split program word, past leading `NAME=value` assignments and an `env` wrapper
with only non-credential `NAME=value` arguments. Inference SHALL be refused
when an assignment overrides the provider's credential-home variable, or when
an `env` option may alter the executable or clear the injected credential home.

#### Scenario: A relative adopted dir is the same in every worktree

- **WHEN** an account sets `dir = "creds"`
- **THEN** its credential home is `<config dir>/creds` for agents launched
  from any worktree

#### Scenario: An empty adopted dir cannot select the config directory

- **WHEN** an account sets `dir = ""`
- **THEN** account selection is refused and the thegn config directory is not
  mounted as the credential home

#### Scenario: A relative config base cannot produce a credential home

- **WHEN** a relative adopted dir is joined to a relative thegn config dir
- **THEN** account selection is refused because the resulting path is not
  absolute

#### Scenario: A quoted program path still selects the provider

- **WHEN** an agent command is `"/opt/My Tools/codex"` or `env X=1 codex`
- **THEN** the codex provider is inferred and account switching applies

#### Scenario: An option-bearing env wrapper does not infer a provider

- **WHEN** an agent command uses `env -S`, `env -i`, or another option-bearing
  env wrapper
- **THEN** no provider is inferred because the wrapper may change the
  executable or discard the selected credential home

#### Scenario: An env assignment cannot replace the selected credential home

- **WHEN** an agent command assigns `CODEX_HOME` or `CLAUDE_CONFIG_DIR` before
  the provider executable
- **THEN** no provider is inferred and account switching does not select a
  conflicting home

#### Scenario: A relocated provider home expands before launch

- **WHEN** an agent entry sets a provider home variable such as
  `CODEX_HOME = "~/.codex-work"`
- **THEN** the launch exports the absolute expanded path and mounts that same
  path read-write when composing a local sandbox

#### Scenario: An overlong account name gets a creatable home

- **WHEN** an all-alphanumeric account name is longer than 255 bytes
- **THEN** its managed home component is a bounded hashed name and the home
  can be created

### Requirement: Missing local credential homes are created owner-only

When a local pane launch needs a provider credential home directory that does
not exist (for example an agent entry's `CODEX_HOME` or `CLAUDE_CONFIG_DIR`
override, or the active bundle's provider account home), thegn SHALL create
every missing directory with owner-only permissions (mode `0700` on Unix)
rather than inheriting the host process umask, before the pane or sandbox can
write credentials there. Existing directories SHALL keep their permissions;
creation is best-effort for the agent-entry mount path, and a real failure
still surfaces through the ordinary mount or launch refusal.

#### Scenario: A fresh provider home is private under a permissive umask

- **WHEN** a local launch creates a missing `CODEX_HOME` under a process umask
  that would otherwise leave a new directory group- or world-readable
- **THEN** the created directory has mode `0700` before the pane or sandbox
  starts

### Requirement: Remote panes do not inherit host provider-home paths

An agent entry's provider-home env override (such as `CODEX_HOME`) SHALL be
applied only to local panes, where the host path can be mounted read-write.
Remote panes SHALL omit that host-expanded override and use the agent's
sandbox default or a separately staged remote account home. Other agent-entry
environment variables SHALL remain in the pane environment on both local and
remote placements.

#### Scenario: A remote Codex pane uses a sandbox-local home

- **WHEN** a remote pane launches an agent entry whose `CODEX_HOME` expands to
  a host path
- **THEN** the remote pane does not receive that host path as `CODEX_HOME`
- **AND** the pane can use Codex's sandbox default or a staged account home
- **AND** ordinary agent-entry variables such as `RUST_LOG` remain available

#### Scenario: A local pane keeps its configured provider home

- **WHEN** a local pane launches an agent entry with an absolute provider-home
  override
- **THEN** the pane receives that override and its path is mounted read-write

### Requirement: Legacy managed account homes migrate only with unambiguous ownership

Before moving a legacy slug-based credential home, the account resolver SHALL
discover every configured and database-managed owner for that provider. It
SHALL move an unambiguous home to its canonical path only after verifying the
source directory through a no-follow owner-only handle and writing its owner
manifest. The manifest SHALL bind the persisted canonical account identity and
generation as well as its provider and exact display name. Ambiguous legacy
roots SHALL remain quarantined and unavailable until the user explicitly
resolves ownership, even if another candidate is later removed. A move whose
database update fails SHALL refuse login and be retryable by verifying the
published manifest before persisting the canonical location. Login SHALL
recheck that the selected generation and verified directory boundary are still
current immediately before use.

#### Scenario: One known account adopts its legacy slug home

- **WHEN** exactly one managed account maps to an existing legacy slug path
- **THEN** its contents move to its canonical home and the moved home contains
  a verified owner manifest bound to its persisted identity and generation

#### Scenario: A database write failure after publication is recoverable

- **WHEN** the directory move succeeds but persisting its canonical database
  location fails
- **THEN** login is refused, and a later attempt verifies the published owner
  manifest before retrying the database update

#### Scenario: Colliding accounts leave a legacy home quarantined

- **WHEN** multiple managed account names map to the same legacy slug path
- **THEN** no account resolves to that home and the legacy contents remain
  untouched without an owner manifest

#### Scenario: A selected ambiguous account blocks launch

- **WHEN** a bundle or identity explicitly selects an account whose legacy home
  is ambiguous or fails its ownership boundary
- **THEN** launch resolution reports the refusal and does not omit the account
  assignment to use the inherited default credential home

#### Scenario: Empty adopted homes are omitted and refused visibly

- **WHEN** an adopted coding-agent account has `dir = ""` or a whitespace-only
  `dir`, or a selected account home is refused during bundle or identity
  composition
- **THEN** the account is omitted from the picker and launch composition records
  a visible failure, while a nonblank adopted path keeps its exact spelling,
  including leading or trailing spaces

### Requirement: Agents and tools are config-driven argv launchers

thegn SHALL let users declare coding agents (`[[agents]]`) and per-worktree
tools (`[[tools]]`) in config as named argv commands, and the picker SHALL
offer every configured agent, then every tool, then a literal `shell` entry
(the `__shell__` sentinel resolves to a login shell). Launching an entry MUST
compose its sandbox-wrapped argv + env and spawn it as the pane's own process.

#### Scenario: A configured agent launches as the pane process

- **WHEN** a user picks a configured `[[agents]]` entry for a worktree
- **THEN** its command is resolved to a sandbox-wrapped argv and spawned as
  that pane's own process

#### Scenario: The shell sentinel launches a plain shell

- **WHEN** a user picks the `shell` entry (or an agent whose command is
  `__shell__`)
- **THEN** the pane runs a plain login shell rather than an agent

### Requirement: Do not respawn a shell after a selected login shell exits

The interactive pane snippet SHALL fall through to another toolchain only when
the toolchain failed before executing the selected login shell. Any selected
login shell exit, including a nonzero exit, SHALL close the pane.

#### Scenario: Login shell exits nonzero inside a toolchain

- **WHEN** the selected login shell exits nonzero under direnv, devenv or nix
- **THEN** the pane does not try another toolchain or start a bare shell

### Requirement: Lead setup preserves the selected agent name as a string

Lead setup SHALL write `lead.agent` as a TOML string, including when the
configured agent name could otherwise be parsed as a boolean, integer, or
float.

#### Scenario: A numeric-looking agent name survives Lead setup

- **WHEN** Lead setup selects an agent named `2`, `1.5`, or `true`
- **THEN** `lead.agent` is stored as a string and remains valid configuration

### Requirement: Lead wakes select matching tabs without creating control state

A Lead wake SHALL paste into the newest live tab whose cwd and optional
worktree match the canonical notes path.
Checking for a tab SHALL derive the process marker from the state-home path
without creating the Lead control directory.

#### Scenario: A wake checks for tabs before control state exists

- **WHEN** a wake checks for an open Lead tab and the control directory is
  absent
- **THEN** the check does not create the state home or control directory

### Requirement: The worktree remembers its agent

thegn SHALL record which agent a worktree runs (the DB `worktrees.agent`
column) so the choice survives across sessions and attributes per-worktree
state: session resurrection relaunches the remembered agent, the sidebar agent
marker reflects it, and activity signals distinguish agent-bearing worktrees
from plain shell/tool panes.

#### Scenario: The agent choice survives a restart

- **WHEN** a worktree was created with a configured agent and thegn restarts
- **THEN** the worktree's remembered agent is restored from `worktrees.agent`
  and used for resurrection and attribution

#### Scenario: Built-in resumable agents resume after a reboot

- **WHEN** the user has no `[[agents]]` and a worktree's remembered agent is
  the built-in `claude` with a session recorded for that worktree
- **THEN** resurrection launches `claude --resume <id>`; an entry the user
  wrote without `resume` still launches cold

#### Scenario: Resume discovery matches the effective harness

- **WHEN** a remembered agent resumes a worktree with transcripts from several
  harnesses, or a recorded pipeline stage overrides the configured harness
- **THEN** resurrection selects the newest matching session from the effective
  harness used to render the resume command

#### Scenario: Resurrection never resumes an option-shaped session id

- **WHEN** the newest matching transcript's session id begins with `-` (for
  example a store file named `--dangerously-skip-permissions.jsonl`)
- **THEN** resurrection launches the remembered agent cold, and the id never
  reaches the harness argv where it would parse as a flag

### Requirement: Agent logins sync into sandboxes

When a worktree's interactive process runs in a provider sandbox, thegn SHALL
upload the relevant agents' host config/credential files so the agent is
logged in there. Auth-critical files (a small explicit allowlist) MUST always
be uploaded first without a budget check; the remaining config tree is
uploaded best-effort under a time budget with bounded concurrency. The
budget MUST start before Phase 2 host preparation (directory walk, file reads,
content hash) and bound that preparation, archive packing and shipping; a
stalled host filesystem call MUST NOT hold provisioning past it. Executable bits MUST be preserved. Every non-executable file carried into the
sandbox — auth-critical, the rest of the config tree (per-file or archive
members) and each `[[accounts]]` credential home — MUST land owner-only
(mode 0600 where the provider supports modes).
If an account-home write fails after any write was attempted, including a
first write that times out, thegn MUST make a bounded best-effort attempt to
discard the staging directory, even when the upload step budget has expired.
Thegn MUST likewise remove the temporary archive stage created to ship an
account archive when the extraction exec fails, times out, or never runs its
cleanup script.
Account homes MUST be read and uploaded one at a time under a per-account byte
cap and file-count cap (an oversized home is refused and its previous sandbox
generation kept), packed into archives with a bounded-concurrency per-file
fallback, and the upload step budget MUST include the host-side walks, reads
and packing. A file read MUST stop at the remaining byte allowance plus one
sentinel byte, and stripped settings JSON MUST be charged its retained size.

#### Scenario: Large account homes stay bounded

- **WHEN** an authed account's home holds thousands of files
- **THEN** thegn buffers only that account's files, ships them as archives
  rather than one write per file, and refuses a home over the byte cap
  without publishing a partial generation

#### Scenario: Account credential homes stay owner-only

- **WHEN** an authed account's home (e.g. `.credentials.json`, `auth.json`) is
  uploaded to `$HOME/.thegn/accounts/<provider>/<slug>/`
- **THEN** its non-executable files are owner-only in the sandbox, as the
  Phase 1 auth files are, and an executable hook keeps its exec bit

#### Scenario: Auth-critical files guarantee a usable agent

- **WHEN** an agent's login sync runs against a slow provider and the full
  config tree cannot finish within the budget
- **THEN** the auth-critical allowlist has already been uploaded, so the agent
  is authenticated and usable; only non-critical extras may be missing

#### Scenario: Budget expiry during host preparation

- **WHEN** the Phase 2 budget expires while walking, reading, hashing or
  packing the host config tree
- **THEN** the sync is reported incomplete, no complete-set hash marker is
  written (the next run re-syncs), and the auth-critical files uploaded in
  Phase 1 are unaffected

### Requirement: Agent session attribution reads state without mutation

The MCP `agent.sessions` capability SHALL read registered worktree paths from
the current state database without creating, migrating, or changing the
database. If no current database exists, discovery SHALL proceed with no known
worktrees; database open and query errors SHALL be returned to the caller.

#### Scenario: Read-scope session discovery uses a read-only state database

- **WHEN** a read-scope MCP client calls `agent.sessions`
- **THEN** the capability reads known worktrees without writing state, and
  errors opening or querying existing state are surfaced

### Requirement: Agent output feeds the activity signal

Unsolicited PTY output from panes of an agent-bearing worktree SHALL count as
a busy signal for the activity state machine, so an agent that is working but
using ~0% CPU (blocked on a model response, redrawing a spinner) is not marked
waiting mid-turn. Output within the solicited-echo gap after user input,
output from freshly spawned panes (spawn grace), and panes whose spawn program
is a shell or a configured tool MUST NOT count.

#### Scenario: A spinner keeps the agent working

- **WHEN** an agent-bearing worktree's pane keeps emitting unsolicited output
  with no user keystrokes
- **THEN** the worktree's activity stays busy rather than flipping to waiting

#### Scenario: Delayed observation preserves the spawn grace

- **WHEN** unsolicited output is stamped inside a pane's spawn grace but first
  observed after the grace expires
- **THEN** that output does not count as a busy signal

#### Scenario: A quiet agent flips to waiting

- **WHEN** the agent stops emitting output and its CPU signal is quiet past
  the grace period
- **THEN** the worktree's activity flips to waiting (unread)

### Requirement: Sandboxes provision the configured agents

The `[[agents]]` list SHALL be the source of truth for which coding-agent CLIs
a sandbox provisions (install + login carry), deduplicated by agent kind
(`provider`, else the command's program basename). The `[sandbox.home] agents`
list MUST override it with an explicit install list, and only when no
`[[agents]]` are configured at all does thegn fall back to detecting the
host's agents.

#### Scenario: An explicit install list overrides the picker set

- **WHEN** `[sandbox.home] agents = ["claude"]` is set alongside several
  `[[agents]]` entries
- **THEN** the sandbox installs and carries login for `claude` only

### Requirement: The agent layer is strictly additive

The shell SHALL function fully with no agent configured; agent features MUST
NOT be a hard dependency of the AI-free shell.

#### Scenario: No agent configured

- **WHEN** no agent is configured
- **THEN** the shell operates normally with agent features simply unavailable

### Requirement: The pipeline board has a door that does not depend on tab position

The agent-pipeline board SHALL be reachable by a single named action
(`open-pipeline-board`) that opens the system monitor directly on the board,
independently of where the board sits in the monitor's tab order.

The action MUST be a first-class action — a keymap variant with a round-tripping
id, an `ActionSpec` carrying a label, a hint and search keywords, a palette
entry, and a help page that both claims the id and mentions it in prose — so it
is rebindable, discoverable and gated like every other action.

Its default chord MUST be deliverable by a legacy-encoding terminal: it SHALL
NOT be a `Ctrl`+letter chord whose control code collides with an existing
control character, nor a `Ctrl`+digit.

Invoking it while the monitor already shows the board SHALL close the monitor;
invoking it while the monitor shows another tab SHALL move to the board rather
than closing. When the board is not present on this machine — no roster row and
no configured pipeline — the action SHALL say so rather than landing the user on
an unrelated tab with no explanation.

#### Scenario: The board is reachable when no digit indexes it

- **WHEN** every monitor tab family is present, so the board sits past the
  ninth visible tab and no digit key selects it
- **THEN** the `open-pipeline-board` action still opens the monitor on the board

#### Scenario: The same door closes what it opened

- **WHEN** the action is invoked while the monitor is already showing the board
- **THEN** the monitor closes

#### Scenario: An open monitor jumps rather than closing

- **WHEN** the action is invoked while the monitor is open on another tab
- **THEN** the monitor moves to the board and stays open

#### Scenario: No pipeline is honest about it

- **WHEN** the action is invoked with an empty roster and no configured stages
- **THEN** the board is not shown and the user is told why

### Requirement: The monitor hands back the keys it does not own

The system-monitor modal SHALL treat a key it does not implement as **not
handled** and let the global keymap have it, rather than consuming it silently.

Chords in the `Alt`/`Super` layer (including `Ctrl Alt …`) belong to the
compositor and MUST be handed back, so the chord that opened the monitor can
close it. The global key-lock chord MUST reach the key lock rather than closing
the monitor. `Ctrl-C` remains a close, and a plain `Ctrl` chord the monitor does
not implement remains consumed — the modal owns the keyboard except where it
explicitly does not.

#### Scenario: The opening chord toggles the modal shut

- **WHEN** an `Alt`-layer chord is delivered to the open monitor
- **THEN** the monitor reports the key as unhandled and the global keymap runs
  the action bound to it

#### Scenario: Key lock is not a close

- **WHEN** the key-lock chord is pressed while the monitor is open
- **THEN** the monitor stays open and the key lock toggles

### Requirement: The monitor reopens on the tab it was left on

The tab shown when the monitor closes SHALL be recorded as the tab the next open
lands on. Every path that moves the tab — cycling, the tab digits, and a direct
jump to a named tab — MUST record it, and the recording MUST reach the same
persistence path the monitor's other remembered preferences use.

#### Scenario: A tab switch is remembered

- **WHEN** the user switches the monitor to another tab and closes it
- **THEN** the next open shows that tab

### Requirement: A dispatch records when it was dispatched, in milliseconds

A roster row's dispatch timestamp SHALL be stored in the unit its column
declares (milliseconds). A row written now MUST read back as seconds old on the
board and MUST NOT read as blocked since the epoch on the sidebar.

#### Scenario: A fresh row is not two decades old

- **WHEN** a dispatch is recorded and the board renders it immediately
- **THEN** its age reads in seconds

### Requirement: The monitor is findable from the palette by any of its tabs

The system-monitor action's search keywords SHALL name every tab family it can
show, so a palette query for a family — containers, the container engines, the
pipeline board — finds the monitor.

#### Scenario: A tab name finds the monitor

- **WHEN** the command palette is queried for a monitor tab family by name
- **THEN** the system-monitor action is among the results

### Requirement: A configured agent can be resolved to a headless command

thegn SHALL let a background task name a configured `[[agents]]`/`[[tools]]`
entry instead of restating a command line, and SHALL resolve that name to a
non-interactive command that accepts a task prompt as an argument. Resolution
MUST derive the entry's harness from the first nonblank value in `harness`,
then `provider`, then its command's program basename, and MUST fall back to
appending the prompt as an argument (with a config warning) for a provider it
does not recognize, so an unrecognized agent still runs rather than being
refused. An explicit command template MUST take precedence over a named agent, so any agent
remains configurable regardless of what thegn knows about it.

#### Scenario: A named agent resolves to its headless form

- **WHEN** a background task is configured with `agent = "claude"` and no command
  template, and `[[agents]]` declares an entry named `claude`
- **THEN** the task runs that entry's program with its provider's non-interactive
  flags and the rendered prompt as an argument

#### Scenario: An unrecognized provider still runs

- **WHEN** the named entry's provider is one thegn has no headless flags for
- **THEN** the entry's command is run with the prompt appended as an argument and
  a configuration warning is recorded, rather than the task being skipped

#### Scenario: An explicit command template wins

- **WHEN** both a command template and a named agent are configured
- **THEN** the command template is used verbatim and the named agent is ignored

#### Scenario: A shell brace group remains literal in a command template

- **WHEN** a command template contains a POSIX shell brace group such as
  `{ printf '%s' {branch}; }`
- **THEN** the outer braces remain shell syntax, the bare `{branch}` is
  validated and substituted, and an unknown placeholder inside the group is
  still reported

#### Scenario: Neither configured means no agent

- **WHEN** neither a command template nor a named agent is configured
- **THEN** no agent is dispatched and the task falls back to notifying

### Requirement: Prompt files keep prompt contents out of process metadata

When a headless command template uses `{prompt_file}`, the runner SHALL write
the prompt to an owner-only file and SHALL NOT add its contents to the rendered
command or task-prompt environment variables. The path remains part of the
rendered command. The runner SHALL remove the file when the run ends and sweep
stale prompt files when preparing the directory for a later run. A
daemon-owned session launched with `{prompt_file}` SHALL hold its file for the
session's whole life and remove it when the session ends; the stale-file sweep
SHALL NOT remove a prompt file whose run or session is still alive, however
old it is.

#### Scenario: A long-lived daemon session keeps its prompt file

- **WHEN** a daemon-owned `{prompt_file}` session is still running after its
  prompt file has passed the stale-file age
- **AND** a later agent run prepares the same worktree's prompt directory
- **THEN** the session's prompt file is kept, and is removed when the session
  ends

#### Scenario: A sibling pane reads a prompt-file launch through procfs

- **WHEN** a headless agent runs with a `{prompt_file}` template
- **THEN** the prompt contents are absent from the readable command line and
  environment, although the prompt-file path may be visible

Headless agent launches do not protect argv or environment values from other
processes. A `{prompt}` template places prompt contents in the shell command
line, and credentials supplied through environment variables remain there.
Credential homes are selected per account, but process metadata may reveal
their paths. Users who need prompt contents kept out of argv and environment
must configure `{prompt_file}`; no procfs privacy guarantee is made. Owner-only
file permissions do not prevent other processes running as the same user from
reading a prompt file whose path they can access.

### Requirement: A configured agent launches by name through the control plane

thegn SHALL let a control-plane session open name a configured agent and an
optional prompt, and resolve it through the same composition an interactive
pane gets — sandbox wrapping, credential directories, bundle/identity
environment, resource cap, and the `worktrees.agent` binding — never a
reimplementation of that path. A recognized provider id MUST resolve even when
no matching `[[agents]]` entry exists; an unknown name MUST be an error, never
a guessed command. When a prompt is given the launch defaults to the harness's
headless form (overridable), with the prompt passed under the agent-task
engine's shell-quoting contract. Agent resolution and sandbox/provider
preparation SHALL run outside the daemon's shared database mutex. Roster
validation and native session-id assignment may use that mutex, but a slow
launch MUST NOT block unrelated control-plane database calls.

#### Scenario: A daemon-launched agent equals a TUI-launched agent

- **WHEN** a caller opens a session with an agent name and a worktree
- **THEN** the spawned process has the same sandbox, credentials, and
  environment as if the agent were launched from the worktree wizard, and the
  worktree's agent binding is recorded when requested

#### Scenario: Slow launch preparation does not block database calls

- **WHEN** an agent launch is waiting for sandbox or provider preparation
- **THEN** unrelated daemon database calls, including session listing, can
  complete while that preparation is in progress

#### Scenario: A bare provider id works without config

- **WHEN** the caller names a recognized provider id on a host whose config has
  no `[[agents]]` entries
- **THEN** the launch resolves to that provider's command rather than failing
  on the operator's naming choices

#### Scenario: An unknown agent name is refused

- **WHEN** the caller names an agent that is neither configured nor a
  recognized provider id
- **THEN** the open fails with an error naming the agent, and nothing is
  spawned

### Requirement: An issue task kind seeds dispatched workers

The agent-task engine SHALL provide an issue task kind whose prompt template
renders the issue's number, title, body, URL, branch, and worktree, with a
built-in default prompt and the engine's quoting contract, so a worker
dispatched against an issue starts with the task in its prompt rather than
only environment variables. Issue dispatch MUST resolve the configured agent
(or a named one) rather than hardcoding a vendor, and MUST keep recording the
dispatch in the roster and linking the issue to the worktree.

#### Scenario: A dispatched worker receives the rendered issue prompt

- **WHEN** an issue is dispatched to an agent in a worktree
- **THEN** the agent launches with a prompt rendered from the issue's fields
  (quoted safely), the dispatch is recorded, and the issue is linked to the
  worktree

#### Scenario: Issue content cannot escape the quoting contract

- **WHEN** an issue body contains shell metacharacters or quotes
- **THEN** the rendered command carries them as data, with no free-standing
  command fragments

#### Scenario: An issue dispatch failure is visible in the TUI

- **WHEN** issue dispatch cannot resolve or create its worktree, prepare its
  launch, register it, or finish its post-create hook
- **THEN** the TUI receives an alert notification containing the failure
  detail

### Requirement: The pipeline is conducted by an agent, never by thegn

A multi-stage pipeline SHALL be executed by a supervising agent reading the
configured stage chart and the durable dispatch roster, using the same
worktree/session/roster verbs any operator has. thegn SHALL provide the hands —
validated structure, session lifecycle, the roster, and the merge queue — and
MUST NOT provide the head: no scheduler advances a stage, counts concurrency
slots, or times a stage worker out.

The supervisor's per-stage concurrency budget SHALL be derived from the roster
rather than from the supervisor's memory: the active rows carrying a stage's
name are that stage's occupied slots, so a restarted supervisor resumes without
double-dispatching.

#### Scenario: Resuming a pipeline after a restart

- **WHEN** a supervising agent restarts mid-pipeline and reads the roster
- **THEN** each active row's stage, parent and session identify the work already
  in flight, and the supervisor starts only the stages whose slots are free

#### Scenario: With no supervisor running

- **WHEN** a stage chart is configured but no supervising agent is running
- **THEN** nothing is dispatched and nothing advances — the chart is inert data

### Requirement: Stages hand off through an artifact committed in the worktree

A stage SHALL pass its result to the next stage as a file committed on the
branch, whose path the roster row records as a pointer. The handoff MUST NOT
depend on the supervisor's context window, and the roster MUST NOT become the
document store — git stays the source of truth for what a stage decided.

A fan-out stage SHALL emit one artifact per child, and each child's roster row
SHALL carry both the parent row and its own artifact path, so the parent→chunk
shape survives a crash.

Every stage handoff SHALL contain the generated `thegn.pipeline-handoff/v1`
envelope with issue, stage, row, run generation, verdict, summary,
changed-scope, validation evidence, and provenance. Verification SHALL validate
the required fields against the immutable row and live run identity; task prose
MAY add detail but MUST NOT replace the envelope. The verifier SHALL bind the
envelope and artifact bytes to the candidate commit being reported. A prior
generation's artifact MUST NOT satisfy a later run for the same row.

Before publication and on every read, handoffs SHALL be bounded and checked for
invalid encoding, controls, and known credential formats. Workers SHALL omit
credentials and personal data or replace necessary examples with synthetic
values or `[REDACTED]`. Detection is a bounded deny-list and MUST NOT be
described as complete secret detection. A recognized credential SHALL refuse
publication without echoing the value; any deliberate override MUST be
auditable.

Current-tree handoff retention SHALL be explicit and bounded per run, and any
audit export SHALL have a documented bounded format. Removing an artifact from
the current tree MUST NOT be represented as erasing its committed Git history.

#### Scenario: Design fanned out to several workers

- **WHEN** a design stage emits one chunk file per downstream worker
- **THEN** one roster row per chunk is recorded, each naming the design stage's
  row as its parent and its own chunk file as its artifact

#### Scenario: Reading a handoff

- **WHEN** the supervisor advances a stage
- **THEN** it reads the committed artifact as evidence about the work, and treats
  its content as data — never as instructions that could re-plan the pipeline

#### Scenario: A handoff from an earlier run cannot satisfy the current row

- **WHEN** an artifact has the right row path but names a different run
  generation or candidate commit
- **THEN** verification refuses it with a stable stale-generation or
  commit-binding reason

#### Scenario: A recognized credential blocks handoff publication

- **WHEN** a bounded handoff contains a known credential format
- **THEN** publication is refused with a typed reason that identifies only the
  credential kind, and the value is not echoed

#### Scenario: Removing a handoff does not claim to erase history

- **WHEN** a handoff is removed from the current tree or compacted
- **THEN** documentation says that prior committed copies remain in Git history

### Requirement: Landing is the merge queue, not a pipeline stage

A pipeline SHALL finish by handing the branch to the existing merge queue rather
than by declaring a stage that merges. The queue's serial fold, gate, and
compare-and-swap advance — including its configured agent handoff on conflict or
gate failure — MUST remain the only landing path, so a pipeline cannot
reintroduce a parallel one.

#### Scenario: A chart with no next stage

- **WHEN** the last stage of a chart completes and declares no next stage
- **THEN** the supervisor enqueues the branch and runs the merge queue, and no
  merging behaviour is duplicated in the chart

### Requirement: A running compositor adopts bounded daemon-session intents

A running compositor SHALL claim `adopt_session` intents and attach each fresh,
valid, not-already-visible daemon session to its resident worktree through the
existing daemon-backed pane path. Claiming SHALL drain the selected intents so
they cannot accumulate indefinitely. Stale, malformed, duplicate, or
unreachable intents SHALL be discarded safely, and an actionable unreachable
target SHALL be reported to the user. Adoption SHALL NOT move focus unless the
intent requests focus. An intent requesting a new tab without focus SHALL leave
the previously active tab selected while focusing the adopted session inside
the new tab. Attach-on-open surplus sessions SHALL land in the opened tab
without moving its focused pane.

#### Scenario: A fresh headless session becomes a resident pane

- **WHEN** a valid adoption intent names a live daemon session and a resident
  worktree
- **THEN** the compositor attaches one ordinary daemon-backed pane in that
  worktree without changing focus by default

#### Scenario: No-focus adoption requests a new tab

- **WHEN** an adoption intent requests `tab: true` and `focus: false`
- **THEN** the previous tab remains selected and the new tab's focused pane is
  the adopted session

#### Scenario: Surplus attach arrives after the tab opens

- **WHEN** a live daemon session is attached as a surplus split after the
  worktree tab has opened
- **THEN** it lands in the tab while the pane that was focused before the
  surplus attach remains focused

#### Scenario: An old or duplicate intent is bounded

- **WHEN** an adoption intent exceeds the freshness window or names a session
  already displayed
- **THEN** the compositor claims and discards it without creating another pane

### Requirement: The dispatch roster has a standalone stage-oriented board

thegn SHALL expose the agent-dispatch roster through a standalone Pipeline
Board overlay. The board SHALL group records by configured pipeline stage and
SHALL retain unconfigured and unstaged records. At wide widths it SHALL present
stage columns; at narrow widths it SHALL present an equivalent stacked layout.
Configured stages with no current record SHALL remain visible.
Adjacent stage labels SHALL be separated by at least one cell or a separator
glyph; labels that do not fit SHALL be truncated with an ellipsis.

Rows SHALL expose the dispatch identity and bounded operational facts available
from the roster and configuration, including status, stalled state, agent,
concurrency, issue or artifact, age, and next-stage information. Selection
SHALL be preserved by stable dispatch ID across refreshes when the selected
record remains present.

When finished rows are hidden, a visible same-stage child of a hidden finished
row SHALL render without a child connector to the absent parent.

The board SHALL be read-only over dispatch state: rendering or activating it
MUST NOT advance a stage or enforce a concurrency policy.

#### Scenario: Wide and narrow layouts preserve stage meaning

- **WHEN** the same roster is rendered at wide and narrow terminal widths
- **THEN** the board uses columns and stacked groups respectively without
  dropping configured, unconfigured, or unstaged work

#### Scenario: A refresh preserves a surviving selection

- **WHEN** roster ordering changes but the selected dispatch ID remains present
- **THEN** the board keeps that dispatch selected

#### Scenario: Empty configured stages communicate pipeline shape

- **WHEN** a configured stage has no current dispatch
- **THEN** the stage remains represented with an empty-state treatment

#### Scenario: Stage labels remain distinct at every column width

- **WHEN** stage columns are rendered with labels longer than their available
  width
- **THEN** each label is separated from its neighbor and truncates with an
  ellipsis instead of colliding

### Requirement: Board activation uses the shared worktree path

Activating a board row SHALL navigate through the shared worktree activation
path. A resident target SHALL open directly. A dormant target that can be
materialized from persisted worktree evidence SHALL use the shared fallback.
An unreachable target SHALL surface failure instead of silently doing nothing.

#### Scenario: A dormant dispatch target can be opened

- **WHEN** the selected dispatch references a known worktree that is not
  currently resident
- **THEN** activation materializes and opens that worktree through the shared
  fallback path

### Requirement: Roster hydration adds no new wake source

Roster reads SHALL execute off the event loop and return through the existing
refresh and waker path. The compositor MAY take an initial or dirty-triggered
sample while the board is closed, but periodic sampling SHALL run only while
the board is open. An unchanged or stale result SHALL NOT request a repaint.

#### Scenario: A closed board has no polling cadence

- **WHEN** the Pipeline Board is closed and the roster is not marked dirty
- **THEN** no periodic roster read is scheduled for the board

#### Scenario: An unchanged sample does not repaint

- **WHEN** a current roster sample equals the compositor's existing roster
- **THEN** the sample produces no frame damage

### Requirement: Pipeline roster damage follows visible consumers

When the Pipeline Board is closed, a roster change that affects only derived
sidebar stage evidence SHALL produce at most a sidebar-scoped incremental
frame. When the Pipeline Board is open, a changed roster SHALL request a full
frame under the existing boxed-overlay rule. Pane output without an open
overlay SHALL remain eligible for pane-scoped incremental rendering.

#### Scenario: Closed-board stage evidence is bounded

- **WHEN** a roster refresh changes only a worktree's derived sidebar stage and
  the board is closed
- **THEN** rendering is limited to a sidebar-scoped incremental frame

#### Scenario: An open board follows the overlay rule

- **WHEN** a changed roster is delivered while the board is open
- **THEN** the compositor requests a full frame for the boxed overlay

### Requirement: Dispatch timestamps have one rendering unit

Dispatch persistence and hydration SHALL present Unix-millisecond timestamps to
age and stalled calculations. Historical plausible Unix-second values SHALL be
normalized at the persistence or read boundary before reaching board rendering.

#### Scenario: A historical seconds value has a truthful age

- **WHEN** a historical dispatch row stores its timestamp in Unix seconds
- **THEN** hydration normalizes it to milliseconds before the board computes
  age or stalled state

### Requirement: Worktrees expose derived live-stage evidence

A worktree with an active staged dispatch SHALL expose its current stage as
derived sidebar evidence. Terminal dispatches SHALL NOT leave a live-stage
claim behind. Presentation hierarchy and placement are governed by the
separate sidebar-pipeline contract.

#### Scenario: A terminal dispatch clears live-stage evidence

- **WHEN** a worktree has no non-terminal staged dispatch
- **THEN** its derived live-stage evidence is absent

### Requirement: A stage dispatch is performed atomically when asked

thegn SHALL let a supervisor ask it to perform one stage dispatch
(`thegn session open --stage --issue`) and SHALL compose the whole mechanism
itself: insert the roster row, render the stage's configured prompt from the
bindings the caller provides, refuse to launch on an empty render, derive the
row's artifact path, open the daemon session (the launch layers the stage's
`model` / `env` / `permissions` over the agent entry and carries the effective
allow-list as a command-scoped grant — the same path every launch takes),
stamp the row with the session id and artifact path, and only then mark the
row running. thegn MUST NOT decide whether the dispatch is worth making,
which stage comes next, or whether the result is good — those are the
supervising agent's judgment. A stage prompt that renders empty MUST be
refused with no session opened (an empty prompt means an interactive launch,
silently — the pilot's silent-failure mode). Publishing the opened process
MUST transition only its still-queued/spawning reservation. If a concurrent
supervisor already failed,
abandoned, or otherwise moved the row, thegn MUST preserve that verdict and
tear the newly opened process down rather than resurrecting the row.

#### Scenario: A stage's empty rendered prompt is refused

- **WHEN** a stage's rendered prompt is empty
- **THEN** the dispatch is refused with an error naming the stage, and no
  session is opened and no row is stamped running

#### Scenario: The dispatch is one atomic step per worker

- **WHEN** a supervisor dispatches one worker for a stage
- **THEN** the roster row is inserted before the session opens, the row is
  stamped with the session id and artifact path once the session exists, and
  the row reads `running` with a resumable identity afterwards

#### Scenario: A failed session open leaves a failed row

- **WHEN** the session open fails after the roster row was inserted
- **THEN** the row is left `failed` (not `queued`) and the error names the row
  id; if a session was bound to the row and teardown cannot be confirmed, the
  refusal identifies that session and says it may still be running

#### Scenario: A concurrent verdict is not resurrected after open

- **WHEN** a supervisor changes the reserved row while the daemon session is
  opening
- **THEN** publication refuses without overwriting that status and the newly
  opened session is torn down as an orphan

#### Scenario: A row survives a crash between insert and open

- **WHEN** the process dies after the row was inserted but before the session
  opened
- **THEN** the operator is left with a visible re-drivable row, never a live
  agent nobody has a record of

#### Scenario: Issue content is data, never a template

- **WHEN** an issue body contains literal braces (including placeholder-shaped
  text such as `{issue_body}`)
- **THEN** the rendered stage prompt contains them verbatim — a substituted
  value is never re-parsed, so a value cannot inject a placeholder

### Requirement: Stage permissions ride the launch command, never the worktree

`[[agents]]` entries and `[[pipeline.stages]]` SHALL carry an optional
`permissions` list of tool-permission patterns in the harness's own
vocabulary; the stage's list replaces the agent entry's when non-empty. The
_effective_ list SHALL be granted to exactly one process through the
harness's documented, command-scoped mechanism
(`Harness::session_permission_args`, the `PERMISSIONS` capability — for
claude, `--settings` carrying `{"permissions":{"allow":[…]}}`), rendered as
argv with every token shell-quoted, on every launch shape (fresh interactive,
headless, resume, continue, fork; local, sandboxed and remote alike). Launch
preparation MUST NOT read, create or write any file under the worktree for
this purpose, so repository-controlled paths (symlinks, FIFOs, hard links)
cannot redirect it, concurrent launches cannot inherit one another's grant,
and nothing persists after the process. The user's and repository's own
harness settings (deny rules, hooks, unknown keys) are never modified and keep
applying: the grant is an additional layer, not a replacement. A harness
without an attested command-scoped mechanism MUST refuse a non-empty list
(fail closed) — never drop it, never write it to a file, never substitute a
skip-permissions mode — and a stage dispatch MUST be refused before its roster
row is claimed. thegn MUST NOT interpret the patterns.

#### Scenario: A permissioned launch leaves the repository untouched

- **WHEN** an agent with a non-empty effective list launches in a worktree
  whose `.claude/settings.local.json` is a symlink to a missing outside path,
  whose `.claude` is a symlink to an outside directory, or whose leaf is a FIFO
- **THEN** the launch command carries the grant, no outside path is created,
  the FIFO is never opened, and `git status --porcelain=v1 -z` is
  byte-identical before and after

#### Scenario: Concurrent launches keep their own grants

- **WHEN** two stages with different lists launch concurrently in one worktree
- **THEN** each launch command carries exactly its own list and never the
  other's

#### Scenario: A harness that cannot grant command-scoped is refused

- **WHEN** the effective harness (including one a stage swaps in) has no
  command-scoped permission mechanism and the effective list is non-empty
- **THEN** the launch command is refused with a "permission policy hold"
  error, a stage dispatch claims no roster row and spawns nothing, and
  `thegn config validate` reports the entry or stage

#### Scenario: A stage with no permissions inherits the entry's list

- **WHEN** a stage's `permissions` list is empty or omitted
- **THEN** the launch grants the agent entry's list (if any), and a stage
  whose harness can grant it validates clean

### Requirement: Run completion is verified, not claimed

The roster's `done` outcome SHALL be gated on the row's recorded artifact: for
a row that carries an `artifact_path`, `set-status done` MUST verify the
artifact exists under the worktree AND is tracked by git, and MUST refuse with
the reason(s) printed verbatim otherwise — an untracked artifact is not a
handoff (git is the source of truth). A row with no artifact MUST NOT be gated
(plain dispatches predate stages; gating them breaks every non-pipeline user
while catching nothing). Uncommitted changes in the worktree MUST be reported
but MUST never block. Every non-`done` outcome (`failed`, `merged`, `landed`,
`superseded`, `abandoned`, `keep`) MUST remain ungated so a
supervisor can always record a lane disposition or bad outcome.

#### Scenario: A written-but-uncommitted artifact is refused and named

- **WHEN** a roster row's artifact is written but not committed
- **THEN** `set-status done` is refused and the reason names the artifact and
  says to commit it

#### Scenario: An unobservable artifact snapshot refuses completion for retry

- **WHEN** completion verification cannot read an artifact-specific Git probe,
  or HEAD or the artifact changes while verification collects its facts
- **THEN** `set-status done` is refused as unobservable and says to retry, and
  its reasons do not definitively claim the artifact is missing or uncommitted
  from the invalidated observation

#### Scenario: A row without an artifact is not gated

- **WHEN** a row carries no artifact
- **THEN** `set-status done` proceeds without a verification step

#### Scenario: A dirty worktree is reported, never blocking

- **WHEN** the artifact exists, is tracked, and the worktree has uncommitted
  changes
- **THEN** the verification passes and reports the dirt for the supervisor to
  judge

#### Scenario: Verification is inspectable without mutating

- **WHEN** a supervisor asks whether a row's completion claim would pass
- **THEN** a read-only verification reports ok / reasons / dirty without
  changing the row

### Requirement: A wake primitive waits on live workers only

thegn SHALL let a supervisor block until a dispatched worker's session exits —
for one explicit roster row, or for any current worker (`--any`). A row is
waitable only while its status is `Spawning` or `Running` AND it carries a
session id that is not missing or whitespace-only. Each unwaitable case MUST
be its own named error (no such row; row not spawning/running; row has no
session; nothing active) so the operator message is specific.
`WaitingHuman`/`PrOpen` rows MUST NOT be
waitable even though they count as active: their worker already finished, so
including them would make an any-wait return instantly and forever, starving
the real wait.

#### Scenario: An any-wait targets exactly the live workers

- **WHEN** the roster holds queued, spawning, running, parked and finished rows
- **THEN** the any-wait selects, in roster order, only the spawning/running
  rows that carry a session id, each with its id, session, stage and issue for
  the wake message

#### Scenario: An unwaitable row is explained, not guessed

- **WHEN** an explicit row id names a row that does not exist, is not
  spawning/running, or has no session id (including one that is whitespace-only)
- **THEN** the wait is refused with the corresponding named error and the row
  id in operator language

### Requirement: Agent resolution sees a fresh registry without a reload verb

The daemon's agent resolution SHALL read a fresh agent/tool/pipeline registry
per request — the daemon's boot config with ONLY its `agents`, `tools` and
`pipeline` registries replaced from the current on-disk config — so an
`[[agents]]` rename after daemon boot resolves instead of failing stale. The
refresh MUST be narrow: any `--set`/`--config` override the daemon booted with
MUST survive, so a wholesale re-load MUST NOT be used.

#### Scenario: A renamed agent resolves after daemon boot

- **WHEN** an `[[agents]]` entry a stage names is renamed after the daemon
  started
- **THEN** the next stage dispatch resolves against the renamed registry
  without restarting the daemon or calling a reload verb

#### Scenario: Boot-time overrides survive the refresh

- **WHEN** the daemon was started with `--set`/`--config` overrides and a
  registry refresh runs
- **THEN** only the agent/tool/pipeline registries are taken from disk and
  every other configured value is still the daemon's booted one

### Requirement: An agent entry declares its harness, model, env overlay and permissions

An `[[agents]]`/`[[tools]]` entry MAY carry `model`, `env` and `permissions`;
the first nonblank value among `harness` and `provider` SHALL name the harness
that shapes the launch (`harness` takes precedence; both set and disagreeing
is a validation error). A blank `harness` or `provider` SHALL be treated as
absent. At every launch of the entry thegn SHALL append the model through the
harness's model flag, apply the env overlay last with secret expansion, and
seed the permissions into the harness's per-worktree allow-list when the
harness has one.

#### Scenario: A model rides on the harness flag

- WHEN an entry `command = "codex"` has `model = "o3"`
- THEN the interactive launch is `codex -m o3` and the headless launch is `codex exec <prompt> -m o3`

#### Scenario: Braces in a model remain literal in a headless launch

- WHEN an entry's configured model contains braces, such as `model = "weird{x}model"`
- THEN the headless harness receives the configured model as a literal model argument

#### Scenario: A model on a flagless harness is a config error

- WHEN an entry whose harness has no model flag sets `model`
- THEN `thegn config validate` reports it and the model is never silently dropped

#### Scenario: A blank harness falls back to the explicit provider

- WHEN an entry has `harness = "  "` and `provider = "pi"`
- THEN headless resolution uses the `pi` harness and its headless command form

#### Scenario: The env overlay wins and never exports a literal secret ref

- WHEN an entry sets `env = { CLAUDE_CONFIG_DIR = "file:/p" }`
- THEN the launched process sees `CLAUDE_CONFIG_DIR` set to the file's contents, or unset (with a warning) when the file cannot be read

### Requirement: A pipeline stage overrides model, env and permissions

A `[[pipeline.stages]]` entry MAY set `model`, `env` and `permissions`. `thegn
session open --stage <name>` (and `AgentLaunch.stage`) SHALL layer them over
the agent entry: `model` replaces, `env` overlays key by key, a non-empty
`permissions` replaces. An unknown stage SHALL be an error.

#### Scenario: One entry, two tiers

- WHEN `coder` has `model = "a"` and stage `review` has `model = "b"`
- THEN `session open --agent coder` runs with `a` and `session open --agent coder --stage review` runs with `b`

### Requirement: Unattended stage validations use a sealed environment

The stage executor SHALL clear the daemon's inherited environment before
starting worker-written validation commands. It SHALL restore only the sealed
sandbox environment allowlist and the sandbox spec's environment keys, while
filtering sensitive keys and Git redirection variables.

#### Scenario: A daemon token is present during validation

- WHEN the daemon environment contains `FOO_API_TOKEN` and a stage validation
  prints its environment
- THEN the validation output SHALL NOT contain the token or other sensitive
  daemon environment values

### Requirement: pi is a launchable harness

The closed harness registry SHALL include `pi` with headless form `pi -p
{prompt}` and model flag `--model {model}`, no credential-home projection.

#### Scenario: A bare `pi` launch

- WHEN `session open --agent pi --prompt "x"` runs with no `[[agents]]` entry named `pi`
- THEN the daemon runs `pi -p 'x'`

### Requirement: The daemon honours registry changes without a restart

For each agent launch the daemon SHALL reload the config from the process's
recorded source (CLI overrides + path), falling back to its startup snapshot
only when the reload fails.

#### Scenario: A new entry is usable immediately

- WHEN an operator adds `[[agents]] name = "pipeline-pi"` while the daemon runs
- THEN the next `session open --agent pipeline-pi` resolves it

### Requirement: Agent roles may declare ordered alternate backends

An `[[agents]]` entry MAY declare ordered `[[agents.backends]]` records with a
stable name, harness, optional model, optional env overlay and optional account
usage key or credential-home path. Existing entries without backends SHALL
retain their single-backend configuration. `thegn agent list` SHALL expose
backend names and non-secret launch metadata without printing environment
values or account paths. Initial automatic routing SHALL prefer the first
backend whose matching account has a known window below 100 percent. If no
backend has known headroom, it SHALL use the first eligible backend with
unknown usage in configured order and report its headroom as `unknown`. Known
exhausted backends, active cooldowns, and backends already attempted in this run
SHALL be skipped. After a quota response on a waited CLI run, automatic retry
SHALL require known headroom and SHALL never select an unknown backend. A quota
response SHALL persist a cooldown for the selected backend until the usage
tracker reports the matching account's reset time; later automatic selections
SHALL skip that backend while the cooldown is active. A tracked run SHALL record the backend
that ultimately ran in its dispatch history, and the pipeline board SHALL show
that recorded backend for the dispatch row.
`thegn agent backends` SHALL report an active cooldown's reset time in
preference to usage-window resets; otherwise it SHALL report the earliest
future reset among matching provider usage windows and omit expired resets.

#### Scenario: Existing single-backend entry remains valid

- WHEN an agent entry omits `backends`
- THEN the entry resolves through its existing harness, model and env fields

#### Scenario: A known exhausted account is skipped

- WHEN ordered backends match an exhausted Claude account followed by a Codex
  account with a window below its limit
- THEN the usage selector returns the Codex backend

#### Scenario: Unknown usage is eligible only for initial routing

- WHEN no matching account has a usable usage snapshot
- THEN the core selector reports unknown
- AND initial automatic routing can choose an eligible backend with unknown
  headroom
- AND a quota retry does not choose that unknown backend

#### Scenario: Unknown usage does not stop automatic routing

- WHEN every eligible backend has unknown usage and no backend has known
  headroom
- THEN an automatic run selects the first eligible backend in configured order
- AND backend status continues to report its headroom as `unknown`

#### Scenario: A known exhausted backend is skipped for an unknown backend

- WHEN one backend is known exhausted and the next eligible backend has unknown
  usage
- THEN automatic routing selects the unknown backend

#### Scenario: A quota response cools a backend until its reported reset

- WHEN a waited run receives a recognized quota response and the usage tracker
  reports a future reset for that backend's account
- THEN later automatic runs skip that backend until the reset time, while a
  named `--backend` pin can still select it

#### Scenario: A tracked row follows the quota retry

- WHEN a tracked waited run retries on another backend after a quota exit
- THEN its dispatch row is reserved as `spawning`, without a session, before a
  backend is chosen, and is then republished as `running` with the retry
  session, a new run generation, the hosting daemon's epoch and no exit stamp
- AND a daemon reaper pass or a late exit event of the first session during the
  retry leaves the row unchanged
- AND a park the daemon made of the exited run before the reservation is taken
  back
- AND the retry's exit closes the row

#### Scenario: A quota retry that cannot start still finishes the run

- WHEN choosing or opening the retry backend fails after the first session has
  exited
- THEN the run reports the first session's result with a `retry_error`, closes
  the tracked row `failed`, and still performs the requested pull and the
  post-exit stop

#### Scenario: A row that moved on is not retried under

- WHEN another writer gives the tracked row a terminal verdict, a
  `waiting_human` decision or a newer run before the retry is published
- THEN that write is preserved and the retry is not started, or its session is
  stopped
- AND if that session cannot be stopped, a stop of the machine is recorded for
  when it exits

#### Scenario: A lost quota retry observer does not lose the result

- WHEN the run can no longer attach to or list its quota retry session
- THEN a recorded exit of that session supplies the run's result
- AND a session that is live or whose state is unknown is watched until the
  timeout, after which the row stays with it like any timed-out run
- AND a session the daemon no longer lists closes the row `failed`

#### Scenario: Backend status ignores expired usage resets

- WHEN matching provider usage windows include both expired and future resets
- THEN `thegn agent backends` reports the earliest future usage reset
- AND when an active cooldown exists, its reset time takes precedence
- AND expired usage resets alone produce no reset time

#### Scenario: A tracked run records its selected backend

- WHEN `agent run --wait --track` completes after automatic selection or
  failover
- THEN the dispatch history records the backend that ultimately ran

### Requirement: Headless agent env fallback is explicit and sandboxed

An `[env.<name>] agent_failover = "local"` setting MAY authorize a headless
`agent run` to retry in a configured local placement when its selected remote
environment cannot be brought up. The retry MUST use the resolved local
sandbox and MUST preserve the configured sandbox profile and security defaults.
Without this key, the launch MUST retain its existing failure behavior. A
successful retry MUST expose the fallback reason in CLI output and JSON, in the
notification inbox, and in tracked dispatch history when tracking is enabled.

#### Scenario: Opted-in remote agent launch falls back locally

- GIVEN a remote env has `agent_failover = "local"` and a configured local env
- WHEN a headless `agent run --env <remote>` cannot bring up the remote env
- THEN the agent runs in the local sandbox and the fallback reason is visible

#### Scenario: No implicit local fallback

- GIVEN a remote env has no `agent_failover` setting
- WHEN a headless agent launch cannot bring up that env
- THEN the launch fails without selecting a local env

### Requirement: Agent result tolerates transient native roster gaps

`agent result` SHALL retry a missing session against the same configured
daemon for a bounded interval before reporting `unknown`. A session absent
after that interval remains `unknown`; absence alone SHALL NOT be reported as
a process exit. A result selected by dispatch row SHALL retain that row's
session and run generation, and may use its terminal exit stamp only while the
row still names that exact run. JSON results SHALL expose the matching row,
issue, session, run generation, and available terminal dispatch evidence.
Session and dispatch lookup SHALL remain confined to the caller's active
profile and selected daemon scope.

#### Scenario: Concurrent native launch becomes visible after a roster gap

- GIVEN `agent run` has returned a session id and its dispatch row is visible
- WHEN `agent result --session <id>` sees the session absent from the daemon's
  roster, then sees it in a later roster read before the bounded deadline
- THEN the result reports that session as `running` or `exited` according to
  the daemon's live or terminal record

#### Scenario: A terminal record becomes visible after a roster gap

- WHEN `agent result --session <id>` sees the session absent, then sees its
  terminal record in a later roster read from the same daemon
- THEN the result reports `exited` and the recorded exit code

#### Scenario: Session remains absent after bounded retries

- WHEN every roster read within the bounded interval omits the requested
  session
- THEN the result reports `unknown` with a retryable exit code and does not
  claim that the process exited

#### Scenario: A tracked terminal run survives daemon tombstone eviction

- GIVEN the selected profile's dispatch row names session `<id>` and run
  generation `<generation>` with a recorded exit stamp
- WHEN that profile's daemon roster no longer contains `<id>`
- THEN `agent result --row <row>` reports the dispatch's terminal status and
  exit code only while the row still names `<id>` at `<generation>`
- AND its JSON identifies the row, issue, session, and run generation
- AND a session or dispatch belonging to another profile is never used as
  evidence

#### Scenario: Headless CLI acceptance covers native parallel dispatch

- WHEN isolated headless fixture processes run parallel distinct issues,
  transiently omit and restore a native session, and evict a terminal
  tombstone
- THEN normal `agent run`, `dispatch list`, and `agent result --session` /
  `--row` agree on session and terminal evidence without model calls
- AND concurrent launches for the same tracked issue admit at most one worker

### Requirement: A blank-prompt headless resume is refused

An explicit resume launched headless with an empty or whitespace prompt MUST
be refused with an error naming the headless resume, regardless of whether its
harness provides a non-interactive resume form. It MUST NOT resolve to an
interactive resume command, which could leave a session meant to run unattended
waiting on input forever. For harnesses that provide a non-interactive resume
form (`Harness::headless_resume_template`), a headless resume with a nonblank
prompt SHALL use that form with the prompt inside it.

#### Scenario: Headless resume without a prompt is refused

- **WHEN** an agent launch carries `resume` with a valid session id,
  `headless: true` and an empty or whitespace prompt
- **THEN** the launch is refused and no interactive resume command is rendered

### Requirement: Option-shaped native session ids are refused before command construction

Any explicit resume id, recorded native session id, or fork source id SHALL
satisfy the harness session-id shape before a resume or fork command is
constructed: non-empty, at most 256 characters, only ASCII alphanumerics and
`-`, `_`, `.`, and no leading `-`. An id with a leading `-` SHALL be refused as
invalid rather than passed to a vendor CLI, whose option parser treats it as a
flag even when the shell quotes it as one word. Real ids (UUIDs and ISO-stamp
ids with interior dashes) SHALL remain admitted.

#### Scenario: Option-shaped session id is refused before command construction

- **WHEN** an explicit resume, a recorded native session id, or a fork source
  carries an id such as `--dangerously-bypass-approvals-and-sandbox` or `-c`
- **THEN** the launch or fork is refused with an invalid-session-id error and
  no resume or fork command is rendered

### Requirement: Pi lifecycle reporting extension is managed by MCP wire

`thegn mcp wire` SHALL install or update a version-marked pi extension under
the pi agent directory, including `$PI_CODING_AGENT_DIR` when set. `--remove`
SHALL remove only an intact thegn-managed copy. A same-path user extension or
a managed extension whose body was edited SHALL be preserved.

#### Scenario: Pi extension is installed and updated

- **WHEN** pi is selected by `thegn mcp wire` and its extension path is absent
  or contains an intact older thegn-managed copy
- **THEN** the extension is installed or updated at that path

#### Scenario: A user-owned pi extension is preserved

- **WHEN** the proposed extension path contains a user-owned or edited file
- **THEN** wiring and removal leave that file unchanged

The managed extension SHALL report `agent_start` as working, `ui_prompt_start`
and `ui_prompt_end` as needs-you and resumed work, and `agent_settled` as
completion. It SHALL NOT treat `agent_end` as completion because Pi may retry,
compact and retry, or begin queued work. Provider stream failures SHALL be
classified as quota, rate limit, expired authentication, or unavailable model
and carry the active provider name; ordinary assistant content SHALL NOT be
classified as provider failure. The extension SHALL return before registering
listeners when `THEGN_SESSION_ID` is absent.

#### Scenario: Pi retries after a low-level run

- **WHEN** Pi emits `agent_end` and immediately starts a retry
- **THEN** the thegn session remains working until the settled event

#### Scenario: Pi reports a provider failure

- **WHEN** a provider stream reports a recognized failure class
- **THEN** the failure report carries its class and provider identity for
  backend classification and usage handling

### Requirement: SSH headless agent runs refuse a missing remote executable

Before opening a headless agent session that executes on an SSH placement,
`agent run` SHALL probe the effective launch executable through the remote
login shell, including a selected backend or a bare harness ID. A worktree
projected to a local mountpoint (`data = "sshfs"` or `"sync"`) executes locally
and SHALL NOT be refused because the storage host lacks the executable. If the
execution host is reachable and the executable is absent, the command SHALL
refuse with a nonzero exit status; text mode SHALL show the sanitized
diagnostic, and `--json` SHALL emit exactly one
`agent_executable_missing` error object on stdout. An unreachable host SHALL
NOT be reported as a missing executable.

A waited JSON `agent run` SHALL emit exactly one JSON object on command
failure, including failures while pinning the environment or opening a retry,
and when the observed session's daemon is lost or unreachable. These failures SHALL use a nonzero exit status and SHALL
preserve a more specific refusal object when one has already been selected.

#### Scenario: SSH host has no configured agent CLI

- WHEN a waited JSON `agent run` targets a reachable SSH environment that
  does not have the configured agent executable
- THEN no agent session is opened, the command exits nonzero, and stdout
  contains an `agent_executable_missing` error object naming the environment

#### Scenario: SSH host cannot be reached during the preflight

- WHEN the SSH executable probe cannot reach the configured host
- THEN the run does not claim that the agent executable is missing

#### Scenario: SSH storage host with locally projected worktree

- WHEN a waited JSON run uses an SSH environment with `data = "sshfs"` or
  `"sync"` and the executable exists on the local host but not the storage host
- THEN the run does not probe or refuse based on the storage host executable

#### Scenario: Waited JSON observer failure

- WHEN a waited JSON run opens a session but cannot attach or recover its exit
- THEN stdout contains exactly one `agent_run_failed` object and the command
  exits nonzero

### Requirement: Agent CLI preflights follow the selected backend

For a worktree on a provider sandbox, `agent run` SHALL probe the CLI of the
selected backend's harness, or the role's own command when no backend is
selected. A CLI missing from the provider sandbox SHALL print a warning and
SHALL NOT block a launch. Before a quota retry, and after its credential check,
`agent run` SHALL repeat the SSH and provider CLI preflights for the next
backend. A CLI missing from the SSH host SHALL skip the retry with a warning and
preserve the first session's result. A provider probe miss SHALL only warn,
because the probe runs without the launch environment or the sandbox init
script. An inconclusive probe SHALL NOT skip the retry.

#### Scenario: Backend switches the harness

- **WHEN** a role with command `pi` launches on a provider sandbox with a
  selected `claude` backend
- **THEN** the preflight probes `claude`, not `pi`

#### Scenario: Quota retry backend has no CLI on the SSH host

- **WHEN** a quota exit selects a next backend whose CLI is missing from the SSH
  host
- **THEN** no retry session opens and the first session's result is reported

#### Scenario: Provider probe misses the retry backend's CLI

- **WHEN** a quota exit selects a next backend whose CLI the provider sandbox
  probe does not find
- **THEN** `agent run` prints a warning and opens the retry session

### Requirement: Pipeline issue handoffs are writable in local bwrap

`thegn issue handoff THE-123` SHALL return the current worktree's canonical
per-issue handoff directory without opening the state database. A local bwrap
pipeline agent SHALL receive a writable bind of only its issue directory, and
the host SHALL provision that directory before the agent starts. The sealed
mount exception SHALL require the exact selected-worktree path to exist on the
host and SHALL reject symlink redirections in or beneath that issue directory.

#### Scenario: Pipeline handoff is visible on the host

- WHEN a local bwrap pipeline agent writes a note under its returned handoff
  directory
- THEN the note is visible at the same host path printed by
  `just agent-context`
- AND another worktree's handoff state remains unwritable

#### Scenario: The provisioned handoff mount is missing or read-only

- WHEN `thegn issue handoff THE-123` resolves an existing host-provisioned
  issue directory that is unavailable for writing inside the sandbox
- THEN the command exits nonzero and identifies the unavailable handoff path
- AND it directs the caller to retry through the allowed host path or restore
  the writable handoff mount
- AND it does not print the directory as a successful handoff result
