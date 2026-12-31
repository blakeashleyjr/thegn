# CLI

## Purpose

thegn's command-line surface exposes noun-verb namespaces (`wt`, `repo`,
`merge`, etc.) that drive the worktree lifecycle and workspace focus headlessly,
reusing the same core pipelines as the TUI. It keeps legacy bare verbs working
(hidden from help), emits machine-readable `--json` on list-shaped reads under a
documented exit-code contract, groups top-level help semantically, and generates
shell completions from the live clap definition.

## Requirements

### Requirement: The worktree lifecycle is drivable headlessly through a `wt` namespace

thegn SHALL expose a `wt` noun-verb namespace (`wt list|new|rm|diff|disk|clean`)
whose `new` and `rm` verbs create and remove worktrees headlessly, reusing the
same core pipeline as the TUI wizard (branch naming, base resolution, git
worktree add/remove under the serial git-mutation lock, DB registration and
cleanup). New worktree registrations MUST record their creation time; `wt list`
MUST display `?` for rows whose creation time is unknown (`created_at = 0`).
`wt new` MUST NOT provision sandboxes (the compositor prepares
lazily), MUST print the created worktree's absolute path as its only plain
output, and MUST roll back the git worktree if registration fails. `wt rm`
MUST refuse to remove a main worktree, MUST prompt unless `--yes`, and MUST
clean the worktree's DB rows including its tab-group rows so a removed
worktree is never resurrected at next launch. `--yes` MUST skip only the
confirmation prompt. A provider sandbox whose Git pull or provider file-sync
pull fails, or that has uncommitted changes, MUST remain with its row unless
`--discard-sandbox` is supplied;
without `--yes`, that flag MUST require an interactive confirmation naming the
sandbox and possible loss. `wt rm` MUST keep local uncommitted and untracked
files, and let Git refuse the removal, unless `--discard-changes` or deprecated
`--force` is supplied; `--yes --discard-sandbox` MUST NOT discard local checkout
changes. Deprecated `--force` MUST warn and behave as `--yes --discard-sandbox
--discard-changes`. The combined flags MUST retain forced removal's hook-veto
override and offline remote branch resolution for this compatibility period.
`--discard-sandbox` MUST NOT override uncertain sandbox identity,
ownership, or provider presence. A provider-confirmed not-found sandbox MAY be removed under `--yes` and
MUST be reported as already gone. A `wt rm` short-name target that matches a
local worktree's `{branch_prefix}{target}` branch MUST resolve without live
reads of remote rows; in ordinary mode that local match takes precedence over
a remote row whose live branch is literally `target`, while among local rows
an exact branch match still wins over a prefixed one. With `--force` or
`--yes --discard-sandbox`, an offline remote row recorded with the exact branch
name MUST retain legacy exact-match precedence over a local prefixed match.
An explicitly supplied `--repos` filter for `wt new --program` MUST contain at
least one non-empty member name; an empty filter is a public usage refusal.

#### Scenario: Headless creation

- **WHEN** `thegn wt new fix-parser --repo <root>` runs with no TUI
- **THEN** a new branch + worktree exist under the configured worktrees dir,
  the worktree is registered in the DB with a recent `created_at`, and stdout
  is exactly the new path

#### Scenario: Unknown creation time

- **WHEN** `thegn wt list` displays a row with `created_at = 0`
- **THEN** its AGE column is `?`

#### Scenario: Yes refuses a failed sandbox pull

- **WHEN** `thegn wt rm <path> --yes` cannot pull commits or synced files from its provider sandbox
- **THEN** the sandbox and worktree row remain, and the error names `--discard-sandbox`

#### Scenario: Explicitly discard a sandbox

- **WHEN** `thegn wt rm <path> --yes --discard-sandbox` cannot pull commits or synced files
  from a proven-present sandbox, or finds uncommitted changes
- **THEN** the sandbox is destroyed and the warning says that unpulled work is lost

#### Scenario: Keep local untracked files when discarding a sandbox

- **WHEN** `thegn wt rm <local> --yes --discard-sandbox` runs on a checkout with an untracked file
- **THEN** removal is refused, the file survives, and the error names `--discard-changes`

#### Scenario: Refuse dirty local removal before closing anything

- **WHEN** `thegn wt rm <local>` runs without `--discard-changes` on a checkout with uncommitted changes
- **THEN** removal is refused before session-end hooks, pre-destroy hooks, or runtime teardown run
- **AND** the error names a dirty path and says to commit or stash first

#### Scenario: Already missing sandbox

- **WHEN** `thegn wt rm <path> --yes` finds that the provider sandbox is not found
- **THEN** the row is removed and the command says the sandbox was already gone

#### Scenario: Legacy force alias

- **WHEN** `thegn wt rm <path> --force` runs
- **THEN** it warns on stderr and behaves as `--yes --discard-sandbox --discard-changes`

#### Scenario: Missing local folders remain visible in reconciliation output

- **WHEN** a registered local worktree's folder is absent and Git no longer
  lists that worktree
- **THEN** `thegn wt list` includes it with `folder_gone: true` in JSON and a
  `folder gone` marker in human-readable output

#### Scenario: Removal cleans resurrection state

- **WHEN** `thegn wt rm <path> --force` completes
- **THEN** the checkout is gone, the branch remains (absent `--delete-branch`),
  and no worktree/tab-group rows for it remain in the DB

#### Scenario: Unknown target

- **WHEN** `wt rm` is given a target matching no known worktree or branch
- **THEN** it lists candidates and exits with code 3

#### Scenario: Local short-name match skips remote reads

- **WHEN** `wt rm fix-one` matches a local worktree on `<branch_prefix>fix-one`
- **THEN** it resolves that local worktree without reading any remote row's
  live branch, so an unreachable host cannot stall the removal

#### Scenario: Offline force retains exact remote precedence

- **WHEN** `wt rm fix-one --force` or `wt rm fix-one --yes --discard-sandbox`
  sees a local `tg/fix-one` row and an offline remote row recorded as `fix-one`
- **THEN** it resolves the recorded remote exact match before the local short
  match without reading the remote branch live

#### Scenario: Empty program repo filter is refused

- **WHEN** `thegn wt new feature --program example-program --repos ""` or
  `--repos ,` runs
- **THEN** it exits non-zero with `--repos needs at least one member name`
  before looking up the program or probing member repositories

#### Scenario: Unknown remote branch is not reported as torn down early

- **WHEN** `wt rm <remote path> --delete-branch` cannot learn the row's branch
- **THEN** it warns that the branch will be kept for the matched checkout path
  before confirming, and leaves sandbox outcome reporting to the lifecycle

### Requirement: Worktree creation filing retries locks against the registered identity

When `wt new` files a newly registered worktree into an explicit or configured
folder, it SHALL retry transient SQLite busy/locked failures only around the
folder filing step. The retry SHALL use the exact registered worktree path and
repo identity, and SHALL leave a worktree in any different folder assigned by
another actor untouched. If filing still fails, the command SHALL report the
created worktree path and provide a `wt folder <path> <name>` recovery command;
it MUST NOT repeat checkout creation or setup.

#### Scenario: Concurrent lane creates share a folder

- **WHEN** multiple isolated `wt new` calls create worktrees into the same
  repo-scoped folder concurrently
- **THEN** each call registers and files its own exact worktree path into the
  shared folder without duplicate setup

#### Scenario: Filing recovers after a transient lock

- **WHEN** the folder database write is briefly locked after checkout
  registration
- **THEN** filing retries for that registered path, preserving a folder
  assignment made concurrently by a user

#### Scenario: Filing remains recoverable after a persistent lock

- **WHEN** folder filing remains locked past its retry budget
- **THEN** creation reports the exact created path and `wt folder <path>
<name>` can complete filing later

### Requirement: Legacy bare verbs remain functional but hidden

thegn SHALL keep the legacy top-level verbs `list`, `diff`, `disk`,
`clean`, `repos`, and `recent` working with output byte-identical to their namespaced
equivalents (`wt …`, `repo …`), and SHALL be hidden from `--help`. Their flags
MUST be shared definitions with the namespaced forms so the two spellings
cannot drift.

#### Scenario: Old scripts keep working

- **WHEN** `thegn list` runs after the namespaces land
- **THEN** its output is byte-identical to `thegn wt list` and no deprecation
  breaks the invocation

### Requirement: Diff defaults resolve the repository's current default ref

When `thegn wt diff` or the in-app diff viewer chooses a default base, it SHALL
preserve the fully qualified ref selected from `origin/HEAD` or the local
`main`/`master` fallback through merge-base resolution. It MUST NOT reduce the
selected ref to an ambiguous short name that Git could resolve to a same-named
tag. When a local branch is absent or strictly behind its origin-tracking ref,
the remote-tracking ref SHALL be used as the default base.

#### Scenario: A same-named tag cannot shadow the default branch

- **WHEN** the selected local default branch is newer than a tag with the same
  short name
- **THEN** CLI and in-app diffs use the selected branch ref's merge-base

### Requirement: Recent repo counts are non-negative and rows are complete

`thegn repo recent [count]` and the hidden legacy spelling `thegn recent
[count]` SHALL accept only non-negative counts. The command MUST return an
error if any database row cannot be read instead of silently omitting it.

#### Scenario: Negative recent count is rejected

- **WHEN** the user runs `thegn repo recent -- -1` or `thegn recent -- -1`
- **THEN** clap rejects the count and the command does not list every repo

#### Scenario: Recent row errors are returned

- **WHEN** reading a selected recent-repo row fails
- **THEN** the command exits with an error rather than returning a partial list

### Requirement: List-shaped read commands emit machine-readable JSON

thegn SHALL accept `--json` on every list-shaped read surface (`wt
list`/`list`, `env list`, `host list`, `ci runs`, `share list`, `forward
list`, `disk`) and
emit a single compact JSON document on stdout with no ANSI sequences. The CLI
SHALL honor a documented exit-code contract: 0 success, 1 error, 2
transient/retryable, 3 target not found.

Human-readable output from `thegn automations runs`, `thegn autopilot status`,
`thegn list`, and `thegn lead status`/`thegn lead pause` SHALL neutralize
terminal control characters and Unicode format controls in provider-,
tracker-, repository-, daemon-, or reply-sourced fields before displaying them.
Embedded error fields SHALL remain on one line. Their `--json` output SHALL
preserve the machine-readable field values without applying display escaping.

Human-readable `thegn plugin list`, `thegn plugin check`, `thegn plugin status`,
`thegn pair list`, `thegn pair direct redeem`, `thegn pair direct me`, and the
`thegn placement` read commands SHALL neutralize terminal controls and
bidi/invisible format characters in manifest-, peer-, config-, and ledger-sourced
text, and SHALL redact secret-shaped values in that text before printing. Their
`--json` output SHALL escape those characters inside JSON strings without
changing the parsed value, except that direct-pairing replies SHALL redact
credential-shaped token strings on both human and JSON output so an echoed
bearer is never printed; legitimate metadata keeps its parsed value.

#### Scenario: Untrusted human output cannot control the terminal

- **WHEN** an automation run or autopilot issue field contains terminal control
  characters
- **THEN** human output displays escaped, inert text without executing controls
- **AND** JSON output retains the original field value

#### Scenario: Untrusted inspection output cannot control the terminal

- **WHEN** a plugin manifest, a direct-pairing reply, or a stored placement row
  contains terminal control or bidi characters
- **THEN** human-readable output prints inert escaped or replaced text without
  emitting the raw control sequence
- **AND** `--json` output escapes those characters inside JSON strings while
  preserving the parsed value

#### Scenario: Direct pairing replies never echo a bearer credential

- **WHEN** a direct peer returns a pairing reply or `/v1/me` metadata containing
  a credential-shaped token
- **THEN** human-readable and `--json` output replace the token and never print
  the bearer
- **AND** legitimate metadata fields remain parseable with their original
  values

#### Scenario: Repository and daemon text cannot forge list or lead rows

- **WHEN** a worktree/agent field, daemon reply field, or lead error contains
  terminal controls, Unicode format controls, newlines or tabs
- **THEN** human `thegn list` and `thegn lead status`/`pause` output displays
  inert single-line text without executing controls or forging another row
- **AND** intentional TTY styling emitted by the CLI itself may remain

#### Scenario: JSON is parseable

- **WHEN** `thegn wt list --json` runs
- **THEN** stdout parses as one JSON array and contains no escape sequences

#### Scenario: Scripts can branch on exit codes

- **WHEN** `thegn open no-such-repo --no-launch` fails to resolve
- **THEN** the process exits with code 3

### Requirement: Lead kill-switch verbs act on the selected server

`thegn lead pause`, `thegn lead resume` and `thegn lead status` SHALL act on the
remote server selected by `THEGN_CONNECT`, or by `THEGN_CONTROL_ADDR` with
`THEGN_CONTROL_TOKEN`, and on the local machine only when neither selects one.
They SHALL name the server they addressed. With a remote server selected they
SHALL NOT read or write the local pause flag, budgets or lanes, and SHALL exit
non-zero when the selection cannot be resolved or the server cannot be reached.
Remote `status` SHALL need the pairing's `lead` topic grant
(`thegn pair new --allow-topic lead`), which no scope implies. When the server
refuses the topic, the error SHALL name that grant.

#### Scenario: Pause reaches the selected server only

- **WHEN** `THEGN_CONNECT` names a reachable server, with an admin token for it,
  and the user runs `thegn lead pause`
- **THEN** the pause flag is set on that server
- **AND** the local pause flag is unchanged

#### Scenario: An unreachable server is not reported as paused

- **WHEN** `THEGN_CONNECT` names a server that cannot be reached and the user runs
  `thegn lead pause`
- **THEN** the command exits non-zero and names the server
- **AND** the local pause flag is unchanged
- **AND** with `--json` it still emits one document, with `halted` and `flag_set`
  false and an `error` that names the server

#### Scenario: An unresolved selection is not reported as paused

- **WHEN** `THEGN_CONNECT` is set without a token and the user runs
  `thegn lead pause --json`
- **THEN** the command exits 1 and emits one document, with `halted` and
  `flag_set` false and an `error` that says what is missing
- **AND** the local pause flag is unchanged

#### Scenario: Status without the topic grant explains the fix

- **WHEN** the token for the selected server has the admin scope but no `lead`
  topic grant and the user runs `thegn lead status`
- **THEN** the command exits non-zero and says to pair again with
  `--allow-topic lead`

### Requirement: Human CLI output neutralizes repository and container text

Human-readable output that quotes untrusted repository or container text —
`thegn search` matches and replace previews, `thegn repo trust` pending
requests and recorded decisions, and `thegn sandbox logs` — SHALL neutralize
terminal control characters, DEL, C1 controls, and invisible formatting
characters (including bidirectional overrides) before writing them to the
terminal. Single-row fields SHALL collapse line breaks so hostile text cannot
spoof additional rows; log output SHALL preserve ordinary line breaks and tabs.
`--json` output SHALL retain the machine-readable field values.

#### Scenario: A repository file or container log contains terminal escapes

- **WHEN** a `thegn search` match, a `thegn repo trust` request summary, or a
  `thegn sandbox logs` line contains terminal control sequences or bidi controls
- **THEN** human output makes them inert without executing them and keeps
  ordinary text intact

### Requirement: Top-level failures hide internal error details

When a command fails, the CLI SHALL print a concise actionable message without
rendering an error chain, debug dump, SQL, secret, or absolute filesystem path.
The message SHALL give a safe cause when one is known and a recovery step that
the caller can perform. It SHALL NOT direct users to diagnostics that the
current command role cannot retrieve.

#### Scenario: Internal command failure is concise

- **WHEN** a command fails with an internal error containing a path or database
  detail
- **THEN** stderr gives the user a concise next step without exposing that detail

### Requirement: Top-level help renders commands in semantic groups

`thegn --help` SHALL render non-hidden commands grouped (Projects & worktrees,
Forge, Environments, Session, Control plane, Meta) with names and descriptions
sourced from the live clap definitions. A unit test MUST fail when a non-hidden
command is not assigned to exactly one group. Subcommand help
(`thegn wt --help`) MUST be unaffected by the grouping template.

#### Scenario: Grouped help

- **WHEN** `thegn --help` is rendered
- **THEN** the Projects & worktrees, Forge, Session, and Control plane headings
  appear and hidden commands do not

#### Scenario: Ungrouped command fails CI

- **WHEN** a new visible top-level command is added without a group assignment
- **THEN** the drift-guard unit test fails

### Requirement: Shell completions are generated from the CLI definition

thegn SHALL provide `completions <shell>` generating shell completions from the
live clap definition, using the invoked binary name (thegn / tg) as the
completion target, so one binary serves both names with no special casing.

The **default** output SHALL be a registration script that resolves candidates
by calling back into the binary at completion time: it contains no command
names, so the completions it produces cannot go stale against the installed
binary, and it costs nothing at shell startup because the shell loads it lazily
on the first completion for that command.

`--static` SHALL emit a self-contained script generated from the command tree
instead — structure only, no live values — as the documented degradation path if
the dynamic mechanism is unavailable. Both forms MUST be buffered before being
written, so a consumer closing the pipe early is not a panic.

#### Scenario: Bash completions

- **WHEN** `thegn completions bash` runs
- **THEN** a completion script for the invoked binary name is written to stdout

#### Scenario: The default output asks the binary rather than naming commands

- **WHEN** `thegn completions zsh` runs
- **THEN** the emitted script registers a completion for `thegn` that invokes
  `thegn` at completion time, and contains no subcommand names

#### Scenario: The registration invokes the command by name

- **WHEN** a completion script is generated by a packager, in a build sandbox or
  a temporary directory
- **THEN** the script invokes the command by its plain name, resolved through
  `PATH` — never by the absolute path the script was generated from

#### Scenario: `--static` still emits a self-contained script

- **WHEN** `thegn completions zsh --static` runs
- **THEN** a self-contained completion script for the invoked binary name is
  written to stdout, covering the command tree without invoking the binary

### Requirement: `open <repo>` remote-controls or launches the compositor

`thegn open <repo>` SHALL resolve its argument (path, or unique basename/slug
match against known repos), and: when a live instance holds the profile
singleton lock, enqueue a `focus_workspace` intent in the DB `intents` mailbox
(consumed by the compositor's model refresh, claim-and-delete, last intent
wins); otherwise set the active-workspace pointer and launch the compositor,
which lands on that workspace via the existing startup resolution. Intent
consumption MUST tolerate a DB missing the `intents` table. Resolution misses
MUST list candidates and exit 3.

#### Scenario: Focus a running instance

- **WHEN** `thegn open myrepo` runs while a compositor is running
- **THEN** an intent row is enqueued and the running instance switches to that
  workspace within approximately one model-refresh tick

#### Scenario: Launch focused

- **WHEN** `thegn open myrepo` runs with no live instance
- **THEN** the active-workspace pointer is set and the compositor launches on
  that workspace

#### Scenario: Older DB without the mailbox

- **WHEN** the compositor hydrates against a DB lacking the `intents` table
- **THEN** hydration proceeds normally with no intents consumed

#### Scenario: Unreadable mailbox rows remain available for recovery

- **WHEN** the compositor claims intents of one kind and the mailbox contains
  both readable and unreadable rows
- **THEN** readable intents are returned in FIFO order and deleted in the same
  transaction, while unreadable rows remain in the mailbox for a later binary
  that can decode them

### Requirement: Machine-readable output goes through one emitter

`--json` output SHALL be printed through `cmd::emit_json` (one compact document per invocation); files that print JSON any other way are pinned in `test/json-emit-ratchet.txt` (shrink-only) until routed through it or through a deliberate pretty emitter.

#### Scenario: New hand-rolled JSON

- **WHEN** a command prints `serde_json::to_string_pretty(..)` directly and its file is not pinned
- **THEN** `just lint`'s `json-emit` ratchet fails

### Requirement: CLI worktree creation uses the shared submodule initializer

After `wt new` creates a checkout, it SHALL invoke the same `[git].submodules`
post-checkout initializer as UI and remote creation. In `auto`, initialization
SHALL run only for valid metadata and after the repository's current submodule
request is approved; in `off`, it SHALL be skipped. Failure SHALL be surfaced
without deleting the successfully-created worktree.

#### Scenario: Initialization is pending approval

- **WHEN** `wt new` creates a worktree whose repo declares submodule URLs not
  yet approved
- **THEN** the worktree remains created, init does not run, and the CLI reports
  the pending trust action

### Requirement: Local API calls verify and identify the daemon instance

`thegn api call` SHALL reject a local daemon whose reported release channel
differs from the CLI's resolved channel. It SHALL preserve the capability's
raw JSON result by default. With `--json`, when the daemon reports its local
scope identity, the reply SHALL include the daemon's channel and opaque
state-scope identity alongside the capability result.

#### Scenario: The CLI reaches a daemon from another channel

- **WHEN** a dev CLI resolves a local control socket served by a stable daemon
- **THEN** the CLI reports the channel mismatch and does not call the capability

#### Scenario: A local API call reports its instance

- **WHEN** `thegn api call sessions.list --json` succeeds against a daemon
  with a scope identity
- **THEN** its JSON object includes `instance.channel`,
  `instance.state_scope` and `result`

### Requirement: Generic API calls accept a caller-chosen idempotency key

`thegn api call` SHALL accept `--idempotency-key <key>` and send it as the
`Idempotency-Key` header on every control transport. It SHALL NOT send the header
without the flag and SHALL NOT generate a key. Before connecting, it SHALL refuse
a capability that is not keyed, naming the capability, and a key outside the
capability's rule: 16 to 64 URL-safe characters for `sessions.input`, 22 to 32
for every other keyed capability.

#### Scenario: A create is retried with the same key

- **WHEN** `thegn api call worktrees.create` is run twice with the same
  parameters and the same `--idempotency-key`
- **THEN** the daemon creates one worktree and both calls print the same reply

#### Scenario: The capability is not keyed

- **WHEN** `--idempotency-key` is given with `worktrees.list`
- **THEN** the CLI names the capability in its refusal and opens no connection

#### Scenario: The key is malformed

- **WHEN** `--idempotency-key` is given a key outside the capability's rule
- **THEN** the CLI states the accepted length and characters and opens no
  connection

### Requirement: Agent orchestration is drivable from the CLI

thegn SHALL expose the orchestration loop headlessly: `session open` launches a
configured agent by name into a worktree (prompt, headless/interactive, and
worktree-binding flags mirroring the control-plane launch), `wt new
--from-issue <id>` creates and links a worktree from a tracker issue,
`dispatch list` and `dispatch set-status` read and advance the durable roster,
and `issue list` accepts status and limit filters. Tracker-mode `issue list`
SHALL apply the `[issues]` overlay of the repository containing the current
directory (falling back to the global configuration outside a repository), and
an explicit `--worktree <path>` SHALL select that repository's overlay. An
explicit target that does not resolve to a git repository SHALL fail with an
error instead of listing every globally configured account. List-shaped reads
MUST emit `--json` through the one-emitter convention under the documented
exit-code contract, so a supervisor can drive the whole loop with no MCP
transport.

When more than one configured tracker account can serve an issue id,
`wt new --from-issue <id> --account <name>` SHALL fetch through the named
account. For recognized Linear issue keys, `wt new --from-issue <id>` SHALL
infer an account only when exactly one eligible account contains the key's team
prefix and every eligible account lookup succeeds. An unavailable lookup SHALL
leave account selection unresolved. The selected account SHALL be persisted
with the worktree's issue link.

`session open --track <id> --account <name>` and `agent run --track <id>
--account <name>` SHALL qualify the roster identity with the selected account;
omitting `--account` SHALL preserve the legacy id-only identity.

Generic `issues.comment` and `issues.update` API calls SHALL accept `account`
and `repo` in `--params`; both values SHALL be routed as query parameters on
the write request and applied by the issue handler.

When a Linear `issues.update` operation fails with a GraphQL error, the control
API SHALL return a safe diagnostic category derived from up to three tracker
messages, each inspected only up to 256 characters. The control API SHALL NOT
include raw provider text in the diagnostic.

#### Scenario: Linear update rejection explains the tracker refusal

- **WHEN** Linear rejects an `issues.update` mutation with a GraphQL error
- **THEN** the control API error includes a safe reason for the refusal
- **AND** sensitive and arbitrary provider text is not returned

#### Scenario: Account-qualified worktree creation

- **WHEN** `thegn wt new --from-issue linear:THE-1 --account a` runs
- **THEN** it fetches through account `a`, derives the branch from that issue,
  and persists an account-qualified issue link

#### Scenario: Team-prefix resolution

- **WHEN** an eligible Linear account lookup succeeds and exactly one account
  contains team prefix `THE`
- **THEN** `wt new --from-issue linear:THE-1` selects that account
- **AND** a lookup failure or a second account containing `THE` leaves the
  selection unresolved

#### Scenario: Account-qualified tracking

- **WHEN** `session open --track linear:THE-1 --account a` or
  `agent run --track linear:THE-1 --account a` records a roster row
- **THEN** its identity includes account `a`, allowing the same key on account
  `b` while refusing another active row for account `a`

#### Scenario: Account-qualified generic writes

- **WHEN** `thegn api call issues.comment --params
'{"id":"linear:THE-1","account":"a","repo":"/repo-a","body":"x"}'`
  is dispatched
- **THEN** the request applies both account `a` and repo `/repo-a` to the
  write handler and posts comment `x`

#### Scenario: Opening a worker headlessly

- **WHEN** `thegn session open --agent claude --prompt <p> --worktree <w>
--headless` runs against the daemon
- **THEN** the agent launches through the same composition as a TUI launch and
  the session id is printed (JSON when requested)

#### Scenario: Invalid open state returns an error

- **WHEN** session open cannot resolve its required worktree, agent stage, or
  prompt state, or a brief file has an invalid binding or placeholder
- **THEN** the command returns an actionable error naming `--vars` or the brief
  path and reason, without echoing binding values or unvalidated placeholder
  text, instead of panicking

#### Scenario: Dispatch-only flags require an issue

- **WHEN** `thegn session open` uses `--parent`, `--parent-artifact` or
  `--chunk` without `--issue`
- **THEN** the command refuses before connecting because a plain open cannot
  record those dispatch fields or enforce chunk scope

#### Scenario: The roster is scriptable

- **WHEN** `thegn dispatch list --json` runs
- **THEN** every dispatch row is emitted with its issue, worktree, agent, and
  parseable status

#### Scenario: Filtering issues for the next batch

- **WHEN** `thegn issue list --status todo --limit 3 --json` runs
- **THEN** at most three issues with the requested status are emitted,
  machine-readable

#### Scenario: Tracker listing honours an explicit worktree

- **WHEN** `thegn issue list --status todo --worktree <repo> --json` runs
- **THEN** it selects that repository's `[issues]` account overlay instead of
  every globally configured account

#### Scenario: Tracker listing refuses an unresolved explicit worktree

- **WHEN** `thegn issue list --status todo --worktree /missing/checkout --json`
  runs and the path is not inside a git repository
- **THEN** the command exits non-zero with an error naming the unresolved path
  instead of widening the listing to the global accounts

#### Scenario: An invalid explicit issue status is refused

- **WHEN** `thegn issue list --status in-progress` runs with a configured
  tracker
- **THEN** the command exits non-zero and reports that the status is unknown
  together with the supported status names

#### Scenario: A blank explicit issue status is refused

- **WHEN** `thegn issue list --status ', ,'` runs with a configured tracker
- **THEN** the command exits non-zero and asks for at least one supported status
  instead of listing every issue

#### Scenario: A duplicate tracked open is refused before any session exists

- **WHEN** `thegn session open --track <issue>` or `thegn agent run --track
<issue>` names an issue that already has an active dispatch row
- **THEN** the command refuses before the session is opened, names the active
  dispatch row id, names `--supersede`, and launches no worker
- **AND** it also names the row-specific
  `thegn dispatch set-status <id> abandoned --why '<reason>'` recovery command

#### Scenario: An exited parked row does not block a re-run

- **WHEN** the issue's only active row is `waiting_human` and its worker has an
  exit stamp
- **THEN** the new tracked run is admitted
- **AND** the old row is abandoned in the same transaction with the note
  `superseded by dispatch <new id>`

#### Scenario: Supersede replaces a live row

- **WHEN** `thegn agent run --track <issue> --supersede` names an issue whose
  active row is live and not bound to a Lead lease
- **THEN** the old row is abandoned with the same note and the new run starts
- **AND** the old worker session is not stopped

#### Scenario: A tracked publication refusal reports cleanup outcome

- **WHEN** a tracked open writes a reservation before opening the session and
  publishing the new session id fails because the row moved concurrently, no
  longer accepts a session, or is bound to another session
- **THEN** the command kills only the session it opened, fails only its own
  queued or spawning reservation, and preserves any concurrent verdict or
  competing session binding
- **AND** the refusal names the dispatch row and the validated new session id,
  reports whether teardown succeeded or the session may still be running, and
  keeps raw daemon or database diagnostics out of the public message

#### Scenario: A tracked wait closes its row at the observed exit

- **WHEN** `thegn agent run --track <issue> --wait` observes its session exit
- **THEN** the row the run opened is closed `done` on exit 0 and `failed`
  otherwise, fenced on the run that opened it so a republished session or a
  supervisor verdict is never overwritten, and a timeout leaves the row running

#### Scenario: A waited run outlives a lost stream

- **WHEN** the attach stream of `thegn agent run --wait` ends while the session
  is still live
- **THEN** the command reattaches with bounded backoff until its original
  deadline and reports the session's real exit code, including an exit that
  happened while it was detached

#### Scenario: The daemon dies under a waited run

- **WHEN** the stream is lost, the process that hosted the session is known to
  be gone, and the session stays missing for the whole grace period: the local
  daemon has no listener, or the daemon that answers does not list it
- **THEN** the command exits with the retryable code and states that the agent
  did not finish; `--json` emits one object with `"error": "daemon_lost"`, the
  session and the row
- **AND** a tracked row closes `failed` under the same run fence, `--pull` runs
  as after an exit, and the machine is stopped only if no live session uses the
  worktree, the waited session included

#### Scenario: An exit recorded before contact was lost wins

- **WHEN** contact is lost but the daemon's listing or the tracked row holds the
  session's exit code
- **THEN** the command reports that exit code, even when the final screen cannot
  be read in time

#### Scenario: The daemon stays unreachable under a waited run

- **WHEN** the stream is lost and the deadline passes without an answer about
  the session or before the grace period is over, the daemon refuses the
  caller's credentials, or it leaves the session out of its listing for the
  whole grace period while its host process is not known to be gone
- **THEN** the command exits with the retryable code, says that the session may
  still be running, and `--json` emits one object with
  `"error": "daemon_unreachable"`, the session and the row
- **AND** the row stays running and the stop for when the session exits is
  recorded, as after a timeout

#### Scenario: A remote daemon never receives this host's dispatch state

- **WHEN** `THEGN_CONTROL_ADDR` and `THEGN_CONTROL_TOKEN` name an address other
  than the Lead listener this host's own daemon published, and `thegn agent run`
  is given `--track`, `--env` or `--pull`, or a plain `thegn session open` is
  given `--track`
- **THEN** the command refuses before opening a session, names the flags and the
  address, changes no dispatch row or env selection, and `agent run --json`
  emits `status: "refused"` with `refused.reason` of `remote_daemon`
- **AND** an `agent run` without those flags opens the session with no dispatch
  row id, and does not pin an env, provision a sandbox or stop a machine from
  this host
- **AND** if the address does not answer, the error names the address instead of
  the Lead listener

#### Scenario: A pane that refused to start is a failed run

- **WHEN** `thegn agent run --wait` observes its session exit and the last
  output line, apart from ssh's `Connection to … closed.` notices, is the SSH
  pane's `thegn: refusing to start this ssh pane` refusal
- **THEN** the run is reported as failed even if the transport reported exit 0
  or no code: the exit code is 125 (or the non-zero code that did arrive), the
  process exits 1, a tracked row closes `failed`, and `--json` adds
  `"error": "pane_refused"` with the refusal line in `message`

### Requirement: The roster is writable from the CLI, pipeline columns included

The CLI SHALL append a dispatch row — issue, worktree, agent — and SHALL accept
the pipeline fields (stage, parent row, session, artifact path) on that same
command, so recording a pipeline dispatch needs no second verb and no HTTP
transport. A parent that names no existing row MUST be rejected before anything
is written. The command SHALL support machine-readable output under the CLI's
one-document `--json` convention, and the human roster listing SHALL show each
row's stage and parent.

#### Scenario: Recording a chunk dispatch

- **WHEN** `thegn dispatch put <issue> <worktree> <agent> --stage code --parent
<id> --session <s> --artifact <p> --json` runs
- **THEN** one row is appended and emitted with its new id, its queued status,
  and all four pipeline fields

#### Scenario: Atomic admission of overlapping chunk claims

- **WHEN** two chunk claims with overlapping `files:` scopes contend for a
  stage with capacity for both
- **THEN** the serialized admission grants at most one row, the other receives
  a retryable refusal, and no refused row is left queued

#### Scenario: A forced overlap is auditable

- **WHEN** `thegn dispatch claim --chunk <file> --allow-scope-overlap <reason>`
  admits an overlapping chunk
- **THEN** the non-empty reason is recorded on the row and is visible in the
  claim output and roster JSON

#### Scenario: A parent that does not exist

- **WHEN** `thegn dispatch put … --parent <unknown-id>` runs
- **THEN** the command fails naming that id, and no row is written

#### Scenario: Listing a mixed roster

- **WHEN** `thegn dispatch list` runs over a roster holding both pipeline and
  plain dispatches
- **THEN** each row shows its stage and parent, with absent values rendered as a
  placeholder so the table stays aligned

### Requirement: A CLI-launched agent can be adopted into a pane

`thegn session open` SHALL accept a flag asking a running compositor to graft the
new session into a real pane, instead of leaving it headless. The flag SHALL
default to off, so a fan-out never takes over the user's screen unasked, and
requesting it MUST remain a nudge rather than a dependency: with no compositor
running the session still opens and stays headless.

#### Scenario: Opening a watchable stage agent

- **WHEN** `thegn session open --agent <a> --worktree <w> --adopt` runs against
  the daemon
- **THEN** the session opens and the request to graft it into a pane is recorded
  for the compositor

#### Scenario: Opening with no compositor attached

- **WHEN** the same command runs with no compositor attached
- **THEN** the session still opens headless and the command succeeds

### Requirement: Session open dispatches a pipeline stage

`thegn session open` SHALL accept `--stage <name> --issue <id>`, which selects
a configured `[[pipeline.stages]]` entry and performs one atomic stage dispatch
(insert the row, render the prompt from the stage's template, refuse an empty
render, open the session — the daemon launch layers the stage's overrides —
stamp the row, mark it running) as specified in the agent spec. `--stage`
WITHOUT `--issue` stays THE-83's overlay open: a plain launch with the stage's
`model` / `env` / `permissions` layered over the agent entry. An explicit
`--prompt` SHALL be refused on the dispatch form (the template owns the task)
and SHALL be honoured on the overlay form. The verb SHALL print the row id,
session id and artifact path it produced, and on failure SHALL name the roster
row it left `failed`.

#### Scenario: A dispatched stage prints its handles

- **WHEN** `session open --stage <name>` succeeds
- **THEN** the output names the roster row id, the daemon session id and the
  sanitized artifact path, and the row is readable back with those values

#### Scenario: A stage whose prompt renders empty is refused

- **WHEN** the stage's rendered prompt is empty
- **THEN** the verb exits non-zero naming the stage, opens no session, and
  leaves no running row

### Requirement: Dispatch reports expose a leading verdict consistently

Stored dispatch reports SHALL derive their verdict from the first non-empty
line's leading token. The optional `verdict` label SHALL be followed, with
optional whitespace and Markdown emphasis, by a colon or dash. Markdown
emphasis around the verdict token SHALL also be ignored. The
recognized verdict tokens SHALL be `pass`, `passed`, `approved`, `done`,
`complete`, `revise`, `fail`, `failed` and `blocked`, case-insensitively. Plain
prose beginning `Verdict passed ...` SHALL NOT be treated as a labeled verdict.
`dispatch verify` and `dispatch list` SHALL use this parsed verdict for stored
reports.

#### Scenario: A Markdown or dashed PASS is parsed

- **WHEN** a report begins with `PASSED`, `**PASS**`, `Verdict - PASS` or
  `**Verdict:** PASS`
- **THEN** its verdict is `pass`

#### Scenario: Verdict prose is not a verdict label

- **WHEN** a report begins with `Verdict passed to the Lead for review`
- **THEN** its verdict is `none`

### Requirement: The roster's done outcome is gated at the CLI

`thegn dispatch set-status <id> done` SHALL verify the row's artifact through
the run-completion contract (exists under the worktree, tracked by git) before
writing `done`, SHALL show a concise public summary selected from typed
completion evidence on refusal, SHALL report an uncommitted-worktree state
without blocking on it, and SHALL leave
`failed`/`abandoned`/`merged` and artifact-less rows ungated. Every other
status SHALL behave exactly as before.

The public `set-status done` summary SHALL omit raw artifact paths and internal
diagnostics. `dispatch verify` remains the detailed inspection command and
continues to report its sanitized artifact path, evidence flags, and refusal
reasons. An unpublished stage reservation SHALL direct the caller to wait for
session publication; an uncommitted artifact SHALL direct the caller to commit
it; a missing trusted attestation SHALL name that requirement.

#### Scenario: An uncommitted artifact refuses done

- **WHEN** a roster row's artifact is written but not committed
- **THEN** `set-status done` exits non-zero with a safe summary directing the
  caller to commit the artifact, without exposing its path

#### Scenario: A no-artifact row is set done as before

- **WHEN** a row carries no artifact
- **THEN** `set-status done` is not gated and behaves exactly as it did before
  this change

#### Scenario: Reap closes a plain tracked run by its exit code

- **WHEN** `dispatch reap --apply` or the daemon's periodic reaper plans a
  `running` row that has no stage and no artifact path, and whose worker has a
  durable exit stamp
- **THEN** exit code 0 closes the row `done` without an artifact, report or gate
  attestation, fenced on the observed run and status
- **AND** a non-zero exit code is closed `failed` by the CLI and parked in
  `waiting_human` by the daemon, with a note that says so
- **AND** an unobserved exit code is parked in `waiting_human` by both, with a
  note that names a possible daemon restart, and a later reap does not fail it
- **AND** a session that reported 0 but whose retained output ends in the SSH
  pane refusal is stamped with the refusal exit code before any reap reads it
- **AND** a row that names an artifact path keeps the handoff classification

#### Scenario: Reap does not auto-close a row the done gate would refuse

- **WHEN** `dispatch reap --apply` (or the daemon's periodic reaper) plans a
  row whose artifact, report, and trusted attestation all look complete, but
  the row's typed dispatch kind refuses a gated close or its report is bound to
  an older or changed artifact commit
- **THEN** neither path closes the row `done`; the CLI reports `needs_decision`
  for a refusal and `unknown` when the kind or binding cannot be read, while
  the daemon leaves those verdicts untouched

### Requirement: Dispatch put and row identity reject ambiguous input

`thegn dispatch put` SHALL refuse `--force-reason` when no `--chunk` is given,
since only a chunk put has a gate to override. The dispatch identity path used
by `put` and `claim` SHALL reject a canonical worktree root that cannot be
represented as UTF-8 before storing it. Other roster writers are outside this
requirement.

#### Scenario: A put without a chunk refuses a force reason

- **WHEN** `dispatch put` is given `--force-reason` without `--chunk`
- **THEN** it exits non-zero naming the flag and writes no row

### Requirement: Dispatch verification is a read-only CLI verb

`thegn dispatch verify <id>` SHALL report the run-completion verdict for one
roster row — ok, the artifact path, exists / tracked / dirty flags and the
refusal reasons — without mutating the row, and SHALL be drivable in JSON for a
supervisor's consumption. For artifact-bearing rows, the verdict SHALL also
require a current trusted pipeline gate attestation; worker-authored PASS and
`gate:` text are claims and SHALL NOT satisfy this requirement.

#### Scenario: A supervisor checks a claim before recording it

- **WHEN** `dispatch verify` runs against a row whose artifact is missing or
  untracked
- **THEN** the verdict is not-ok with the same reasons the gated
  `set-status done` would print, and the row is unchanged

#### Scenario: A worker gate claim without an attestation does not verify

- **WHEN** `dispatch verify` runs against an artifact-bearing row whose report
  claims PASS and cites a successful-looking `gate:` command but has no current
  trusted attestation
- **THEN** the verdict is not-ok with a trusted-gate refusal, and the row is
  unchanged

#### Scenario: A contradictory failed gate citation is refused despite an attestation

- **WHEN** `dispatch verify` runs against an artifact-bearing row whose report
  claims PASS, cites a successful-looking `gate:` command and also cites a
  `gate:` line recording an explicit failure, and a current trusted attestation
  exists
- **THEN** the verdict is not-ok refusing the report's gate evidence, and the
  row is unchanged

### Requirement: Merge admission gives actionable pipeline guidance

When merge admission refuses a worktree because of its newest pipeline row,
the refusal SHALL suggest running `dispatch gate` only when the row is
finished and a trusted gate attestation can resolve the refusal. For unfinished
or unrecognized rows, it SHALL direct the operator to finish or reconcile the
row with `dispatch verify` and an allowed `dispatch set-status` transition.

#### Scenario: An unfinished row does not suggest running its gate

- **WHEN** merge admission is refused because the newest pipeline row is
  unfinished
- **THEN** the refusal directs the operator to finish or reconcile the row and
  does not suggest `dispatch gate`

#### Scenario: An unrecognized row does not suggest running its gate

- **WHEN** merge admission is refused because the newest pipeline row has an
  unrecognized status
- **THEN** the refusal directs the operator to finish or reconcile the row and
  does not suggest `dispatch gate`

#### Scenario: A worktree whose pipeline rows all ended unsuccessfully is refused

- **WHEN** every pipeline row for a worktree is failed, abandoned or superseded
- **THEN** merge admission refuses it rather than treating it as a worktree
  without pipeline rows, and the refusal directs the operator to finish or
  reconcile the row or to use `thegn merge add <worktree> --admin --why <reason>`
- **AND** `land --trust-gate` refuses attestation reuse and runs the normal gate

### Requirement: Dispatch wait blocks on live workers

`thegn dispatch wait` SHALL block until the exit of the session behind one
explicit roster row, or — with `--any` — of every current spawning/running row
that carries a session, composing the routed `sessions.wait` primitive with its
timeout semantics. Selection and refusals SHALL follow the wake primitive's
named errors (no such row / not spawning-running / no session / nothing
active), printed verbatim.

#### Scenario: A wait on a live worker returns at its exit

- **WHEN** `dispatch wait <id>` targets a spawning/running row with a session
- **THEN** the verb blocks in its own process until that session exits and
  reports the row it woke for (id, stage, issue)

#### Scenario: A wait with nothing live refuses honestly

- **WHEN** `dispatch wait --any` finds no spawning/running row with a session
- **THEN** the verb exits non-zero with the nothing-active message rather than
  waiting forever or returning instantly against a parked row

### Requirement: Dispatch wait joins a set of rows

`thegn dispatch wait --rows <id>,<id>,… --all` SHALL return only when the
session behind every listed roster row has exited, and SHALL report each listed
row's exit status. Every listed id SHALL name a roster row: an unknown row SHALL
be refused before any waiting starts. A listed row already past
spawning/running SHALL count as exited with the exit code the roster recorded;
a queued row and a spawning/running row without a session SHALL be refused by
name. `--rows` and `--all` SHALL be given together and SHALL NOT combine with
`--row` or `--any`.

#### Scenario: A join returns when the last row exits

- **WHEN** `dispatch wait --rows 12,13,14 --all --json` targets three running
  rows and their sessions exit one after another
- **THEN** the verb returns after the last exit with exit code 0 and JSON whose
  `rows` lists each row with its `exit_code`

#### Scenario: A join that times out names the rows still running

- **WHEN** `--timeout` elapses while some listed rows are still running
- **THEN** the verb exits 2 and its output lists the rows still running

#### Scenario: A join refuses an unknown row

- **WHEN** one of the listed ids names no roster row
- **THEN** the verb exits non-zero naming that id without waiting on any row

### Requirement: Dispatch commit concludes a pending merge and does not retry a plain hook rejection

`thegn dispatch commit` SHALL conclude a pending merge even when staging leaves
its result tree equal to `HEAD`, creating a merge commit with the pending
merge's parents and clearing `MERGE_HEAD`. When the first commit attempt is
rejected by a pre-commit hook that rewrites no files and leaves the tree
unchanged, the verb SHALL report that first failure, run the hook once, and
SHALL NOT re-stage or retry.

#### Scenario: A clean pending merge is concluded

- **WHEN** `dispatch commit` runs in a worktree with a pending merge whose
  result tree matches `HEAD`
- **THEN** it creates a merge commit with both parents, clears `MERGE_HEAD`, and
  reports `committed: true` with `retried: false`

#### Scenario: A hook that rejects a clean pending merge is not retried

- **WHEN** a pre-commit hook rejects the commit of a clean pending merge
  without rewriting files or staging anything
- **THEN** the verb reports the original `git commit failed` error, runs the
  hook once, and does not re-stage or retry

### Requirement: Session liveness is visible and closable by name

`thegn session list` SHALL surface each session's liveness — including exited
sessions with their exit time, exit code and final state from the daemon's
tombstones — and `thegn session list --live` SHALL restrict the listing to
live sessions. `thegn session close <id>` SHALL close a session by name over
the existing `sessions.kill` control capability (no new capability row), so a
supervisor never has to hand-assemble a JSON body against the control plane.

#### Scenario: An exited session is reported, not vanished

- **WHEN** a worker's session exits and the supervisor lists sessions
- **THEN** the exited session still appears with its exit time and exit code
  (tombstone-backed), and `--live` filters it out

#### Scenario: Closing a session is one named verb

- **WHEN** a supervisor wants a worker stopped
- **THEN** `thegn session close <id>` ends that session without the caller
  writing raw control-plane JSON

### Requirement: Completions are installed by the packager, not the user's shell rc

A packaged install SHALL place completion files for **both** installed command
names (the channel binary and its short alias) into the platform completion
directories for bash, zsh and fish, generating each script through the name it
targets. A build that cannot execute the binary it just built (cross
compilation) MUST skip completion generation rather than fail the build.
Releases SHALL additionally publish the generated scripts as a single
arch-independent asset, since the command tree does not vary by target.

The documented install instructions MUST NOT require an rc-file `eval` (the
`eval "$(thegn completions zsh)"` pattern), because thegn spawns a shell per
pane and a warm reattach restores many panes at once — an rc-file `eval` would
add a `thegn` process launch to every pane restore. Documentation SHALL instead
give, per shell, the single command that writes the file to that shell's
completion directory, for installs no packager owns.

#### Scenario: A packaged install completes both names

- **WHEN** the package is built on a platform that can execute the host binary
- **THEN** completion files for the channel binary **and** its short alias are
  installed for bash, zsh and fish, and each script targets the command name it
  is installed under

#### Scenario: A cross build skips completions rather than failing

- **WHEN** the package is built for a host platform the build platform cannot
  execute
- **THEN** the build succeeds with no completion files installed

#### Scenario: A release ships completions once

- **WHEN** a release is published
- **THEN** a single arch-independent completions asset is attached, covering
  both command names, rather than a copy inside each per-target archive

#### Scenario: Doctor's repair command preserves the destination path

- **WHEN** `thegn doctor` reports a stale or absent Fish completion beneath an
  `XDG_CONFIG_HOME` containing consecutive backslashes
- **THEN** its repair command redirects to that exact destination under Fish
  quoting rules, and a non-UTF-8 destination is reported for manual repair
  without substituting replacement characters into a command

### Requirement: A completion request is bounded and never mutates state

Serving a completion is a process launch on a keypress. The completion path
SHALL be dispatched before the normal subcommand path and MUST NOT load the
layered configuration, open the state database read-write, run migrations,
install logging, or publish sandbox policy. When the process is not serving a
completion, the check MUST cost no more than a single environment read.

A completion request:

- MUST NOT create, migrate, or write to the state database, and MUST NOT create
  its directories — reading state SHALL use a read-only open with a short busy
  timeout;
- MUST NOT perform network or forge I/O, and MUST NOT run subprocesses;
- MUST exit 0 with no output on any error, timeout, missing state, or panic, so
  the shell falls back to its own filename completion;
- MUST NOT print warnings, errors, backtraces or crash notices on any stream;
- MUST honour `--profile <name>` given on the command line being completed, so
  candidates come from that profile's state rather than another's;
- MUST evaluate value sources lazily and independently — a request that needs
  only command structure reads neither the database nor the configuration;
- SHALL be bounded by a deadline (configurable, defaulting to a fraction of a
  second) checked between sources and during database query execution and row
  scanning; on expiry it emits what it has gathered and stops. Database
  sources SHALL apply the candidate cap after value-prefix filtering,
  sanitization, alias expansion and de-duplication; descriptions are metadata,
  not selectable values;
- SHALL check the same deadline between local theme directory entries, file
  reads and theme processing: an already-expired request skips the theme
  source entirely, and a local theme scan whose deadline expires partway SHALL
  yield the built-in presets alone rather than a partial local list, so
  colliding themes are never offered from an incomplete catalog.

#### Scenario: Completing on a machine that has never run thegn

- **WHEN** a completion is requested with an empty state directory
- **THEN** the process exits 0 and the directory is still empty

#### Scenario: A completion never speaks out of turn

- **WHEN** a completion is requested against unreadable, unmigrated or missing
  state
- **THEN** nothing is written to stdout or stderr, the exit status is 0, and
  command structure still completes

#### Scenario: An exhausted budget completes nothing, quietly

- **WHEN** a completion is requested with the deadline set below the cost of its
  sources
- **THEN** the process exits 0 having printed no error, no partial line and no
  diagnostic

#### Scenario: A profile-scoped completion reads that profile

- **WHEN** a completion is requested for a command line carrying
  `--profile <name>`
- **THEN** the candidates come from that profile's state, not the default
  profile's

#### Scenario: A half-typed profile name is not a profile

- **WHEN** a completion is requested with the cursor on the value of
  `--profile` (for example `thegn --profile wo<TAB>`)
- **THEN** the partial word is not treated as the selected profile, and no
  profile directory is created for it

#### Scenario: A positional after the command terminator is not a profile

- **WHEN** a completion request has its cursor on `--` and a later positional
  word looks like `--profile=work`
- **THEN** the positional word is not treated as a profile selector

### Requirement: Completion value sources are implemented or reserved

Each value-taking slot in the CLI tree — identified by its command path and
argument id — SHALL be bound to a value source, declared structural (completed
by the command tree itself), or pinned in a shrink-only ratchet file with the
gap recorded. A drift check over the live command tree MUST fail when a new slot
is neither bound, declared, nor pinned, and MUST also fail on a pin for a slot
that no longer exists.

Every value source kind SHALL be either implemented or `reserved`, and a
`reserved` kind SHALL carry the reason it is not served. Kinds whose values
would require git or network I/O — branch, pull request and issue candidates —
SHALL be `reserved`, because the fast-path contract forbids that work.
`thegn doctor` SHALL project those declarations — how many kinds are served, and
every `reserved` kind with its reason — so that a value which deliberately does
not complete is visible as a decision rather than as a defect.

Candidate output SHALL be de-duplicated, prefix-filtered and capped, and values
that cannot be represented in the line-oriented shell protocols MUST be dropped
rather than emitted, since such a value would split one candidate into two
rather than merely render badly.

#### Scenario: A new uncompletable slot fails the drift check

- **WHEN** a new value-taking argument is added to the CLI tree without a source
  binding, a structural declaration, or a ratchet pin
- **THEN** the completion slot drift check fails

#### Scenario: A `<TAB>` never calls the forge

- **WHEN** a completion is requested for a slot that takes a pull request or an
  issue
- **THEN** no forge or network call is made and the slot completes nothing

#### Scenario: Doctor names the reserved value sources

- **WHEN** `thegn doctor` runs
- **THEN** the completions section reports the number of value sources served
  and lists each reserved kind with the reason it is not served

#### Scenario: `--profile` completes profiles that exist only on disk

- **WHEN** a completion is requested for `--profile` and a profile root exists
  under `<base>/profiles/<name>` with no `[profiles.<name>]` config table
- **THEN** `<name>` is offered, merged with the configured profile tables, from
  a bounded read-only directory listing that creates nothing

#### Scenario: Unset config tables still complete as keys

- **WHEN** a completion is requested for a config key and the config leaves an
  empty-by-default top-level key such as `profile_order` unset
- **THEN** that top-level key is still offered, and no map entry whose name
  contains `.` is offered as an ambiguous dotted path

### Requirement: Completion freshness is diagnosable

`thegn doctor` SHALL report, per shell and per installed command name, where
completion files are found and whether they are current: `fresh` when the
installed file matches what the running binary generates, `stale` when it
differs, `dynamic` when it is a registration script (which asks the binary and
therefore cannot go stale), and `absent` when no file is found. A `stale` or
`absent` entry SHALL print the exact command that fixes it, with the destination
path filled in. Detection MUST compare content, never modification times, since
packaged installs normalise timestamps. The same data SHALL be available in
`thegn doctor --json`. Missing or unreadable completion files MUST be reported,
never treated as a doctor failure.

#### Scenario: A hand-installed file has drifted

- **WHEN** `thegn doctor` runs with a completion file that no longer matches
  what the binary generates
- **THEN** the entry is reported `stale` with its path and the command that
  regenerates it

#### Scenario: A registration script is not called stale

- **WHEN** `thegn doctor` runs with a registration script installed
- **THEN** the entry is reported `dynamic` rather than compared for staleness

#### Scenario: Nothing installed is a report, not a failure

- **WHEN** `thegn doctor` runs on a machine with no completion files anywhere
- **THEN** every entry is reported `absent` with its fix command and the command
  exits 0

#### Scenario: An absent zsh entry names a directory zsh will load

- **WHEN** `thegn doctor` reports a zsh entry `absent`
- **THEN** its fix creates the destination directory and writes to `~/.zfunc`,
  the directory the CLI guide gives hand-installers
- **AND** it prints the shell-quoted `fpath=(… $fpath)` setup separately from
  the install command, to add before `compinit` because no user-writable
  directory is on zsh's default `fpath`
- **AND** an existing completion in an earlier search location keeps lookup
  priority over a later `~/.zfunc` copy

### Requirement: Doctor explains active-network classification

`thegn doctor` SHALL report provider support, the selected interface/medium,
whether selection came from default-route or sole-interface evidence, and the
reason for a generic fallback. It SHALL distinguish a quiet connected route
from absent or ambiguous platform facts.

#### Scenario: Default-route evidence is available

- **WHEN** doctor observes a supported physical default-route interface
- **THEN** it names the interface, its Ethernet or Wi-Fi medium, and default-route evidence

#### Scenario: Classification is ambiguous

- **WHEN** doctor cannot select a physical medium because the route is VPN/unknown, multiple candidates remain, permissions fail, or the provider is unsupported
- **THEN** it reports the precise fallback reason and the generic outcome rather than claiming Ethernet or Wi-Fi

### Requirement: `open --preset` applies a terminal preset on arrival

`thegn open <repo> --preset <name>` SHALL validate the preset name against the
configured `[[presets]]` (a miss lists candidates and exits 3, the `open`
resolution convention) and enqueue a launch-preset intent — carrying the
preset **name only** — after the focus intent in the DB `intents` mailbox. A
live compositor SHALL consume it claim-and-delete and apply the preset against
the focused workspace's active worktree; with no live instance the compositor
SHALL launch focused on that workspace and apply the preset after the first
frame (never before it). The flag without a live instance MUST NOT provision
sandboxes eagerly — panes resolve lazily exactly as interactive launches do.

#### Scenario: Remote preset launch into a running instance

- **WHEN** `thegn open myrepo --preset dev` runs while a compositor is running
- **THEN** the running instance focuses `myrepo` and applies the `dev` preset
  to its active worktree within approximately one model-refresh tick

#### Scenario: Headless start applies after first frame

- **WHEN** `thegn open myrepo --preset dev` runs with no live instance
- **THEN** the compositor launches on `myrepo`, renders its first frame, and
  then applies the preset

#### Scenario: Unknown preset

- **WHEN** `thegn open myrepo --preset nope` runs and no preset is named
  `nope`
- **THEN** the command lists the configured preset names and exits with code
  3, and no intent is enqueued

### Requirement: Select an installed instance

The CLI SHALL accept `thegn [global options] --instance stable|dev <command>`
(or `--instance=<value>`) and route to the corresponding managed installation
before configuration, migration or daemon resolution. The selector MAY follow
global options, including value-taking options such as `--config`, `--log-level`,
`--profile`, `--set` and `--connect`, but MUST precede the command and any `--`
separator. It SHALL clear inherited instance-routing variables and
credential-like environment variables, set the account home, and preserve
command arguments without shell parsing.
`thegn instance env stable|dev [--json] [--unset]` SHALL describe the same
environment and redact credential-like values. `thegn instance exec
stable|dev -- <command...>` SHALL run the command with that clean environment
and preserve its exit status. The selected `PATH` SHALL lead with the stable
binary's directory for stable and SHALL omit the dev binary's directory for dev,
so `thegn` on `PATH` never names the dev binary.

#### Scenario: One name per instance

- **WHEN** the dev binary is installed by `just live` or `just update dev`
- **THEN** `~/.local/bin/thegn-dev` and `tg-dev` run it with `--instance dev`,
  and an existing file of either name that the installer did not write is kept
- **AND** neither the dev launcher nor the repository's dev shells put a
  directory holding a dev or debug `thegn` on `PATH`

#### Scenario: Stable command from a dev shell

- **WHEN** a caller runs `thegn --instance stable api call issues.list` with
  dev overrides in its environment
- **THEN** the stable binary sees stable config and state paths, and none of
  the inherited `THEGN_*` instance overrides

#### Scenario: Global options may precede the selector

- **WHEN** a caller runs `thegn --connect <origin> --config <path> --instance dev
api call issues.list`
- **THEN** the selector is accepted after the global options, no option value
  is treated as the command, and the global options and command are forwarded
  unchanged

#### Scenario: Hook executes a command without a shell

- **WHEN** a hook runs `thegn instance exec stable -- git push`
- **THEN** git and its hooks receive the stable environment and the command's
  exit status is returned unchanged

#### Scenario: Unix no-shell program lookup

- **WHEN** `thegn instance exec` runs a bare program name on Unix
- **THEN** it searches the child's `PATH` in order, treating an empty program as
  not found and skipping entries that are missing or not directories
- **AND** an explicitly empty `PATH` or empty element names the current
  directory, while a `PATH` absent from the effective environment searches
  `/bin:/usr/bin`
- **AND** a program containing `/` is executed as named and reports its own
  error, including `ENOTDIR`

#### Scenario: Unknown or uninstalled instance

- **WHEN** an unknown instance is selected or its binary is unavailable
- **THEN** the CLI exits with status 3 and reports known instance names or an
  installation hint

#### Scenario: Non-absolute PATH entries never select an installation

- **WHEN** `PATH` contains a relative or drive-rooted (non-absolute) entry that
  holds a `thegn` executable
- **THEN** discovery ignores that entry, falling back to the managed stable
  binary when no absolute PATH installation exists, and selects an absolute
  PATH installation when one is present

### Requirement: Debug builds refuse installed state roots

The instance installers SHALL mark an instance's state root with a
`thegn.instance` entry beside its `thegn` directory. A build without the
approved release stamp, or with test helpers enabled, MUST refuse a marked
root: it SHALL exit non-zero
naming the root and the marker, before any migration, database open or crash
report, and MUST write nothing there. Writable database opens at any explicit
path under a marked root, including filesystem aliases and compatibility lease
creation, SHALL be refused the same way. Help, version and
embedded-output commands open no state and SHALL still run.

#### Scenario: Debug build in a stable shell

- **WHEN** a debug build runs a state-opening command, or no command, and the
  state root is marked
- **THEN** it exits non-zero with a message naming `thegn`, `thegn-dev` and
  `thegn-debug`, and the root is unchanged

#### Scenario: Unmarked root

- **WHEN** a debug build runs with a state root that has no marker
- **THEN** it starts as before

#### Scenario: Unstamped optimized build

- **WHEN** an optimized build without the approved release stamp opens a
  marked root
- **THEN** it refuses before writing there

#### Scenario: Test helpers veto the release stamp

- **WHEN** a build has the approved release stamp and `test-utils` is enabled
- **THEN** it still refuses a marked root

#### Scenario: Authorized release build

- **WHEN** an approved release build opens its marked instance root
- **THEN** it may open that root

### Requirement: Worktree listing uses the configured Git read backend

`wt list` SHALL read status and default-branch-relative ahead/behind metadata
through the configured Git read backend. With the native `gix` backend, it
MUST NOT start a separate Git process for each local worktree. The command
SHALL resolve the default branch once per repository, enumerate Git worktrees
once per repository, and reuse that listing for display and gone-folder
reconciliation. It MUST preserve uncapped dirty and divergence counts,
including for detached HEADs, and MUST NOT probe remote registry rows or
enumerate repository roots sourced only from remote rows as local checkouts.

#### Scenario: Listing many worktrees

- **WHEN** `thegn wt list` reads a repository with many registered local worktrees
- **THEN** it reuses the repository's worktree listing and obtains each row's
  status metadata through the configured Git backend
