---
id: pipeline-board
title: Pipeline board
parent: workflows
order: 6
actions: [open-pipeline-board]
---

# Pipeline board

A live picture of every agent thegn has dispatched, laid out **left to right**
as the pipeline it belongs to: one column per `[[pipeline.stages]]` entry, in
the order they are declared, with each stage's work under it.

`Alt b` opens it from anywhere, and pressing `Alt b` again closes it. You can
also run **Pipeline board** from the command palette, or press `↵` (or click)
on the **Pipeline** row the [[sidebar]] grows while any dispatch is live.

If nothing has ever been dispatched and no pipeline is configured, the board
says so in the status bar instead of opening an empty box.

## Reading it

The top two rows are the **stage rail**. The first names each stage and how
many of its rows are live against that stage's `concurrency` — `code 2/3` means
two workers running where the config allows three. The second names the agent
configured to run the stage, shows its effective model and source, and points a
`→` at whatever its `next` is. `entry: sonnet` means the agent entry supplied
the model; `stage: opus` means the stage overrode it; `model: none` means
neither supplied one. A resolution failure is shown as `model error`, never as
a blank. That arrow chain is the org chart: it is what makes the board read as
a pipeline rather than as a row of unrelated buckets.
Adjacent stage labels have a visible separator, and long names end in an
ellipsis when the rail runs short of room.

Every configured stage gets a column **even with no rows in it**, so a stage
nobody has reached yet is visibly waiting rather than missing. Stages that show
up on the roster but aren't in your config follow, by name; dispatches made
outside a pipeline (the `D` key, a hand-run agent) group last under
`unstaged`.

The Lead that drives a chart is an agent running the `pipeline` skill, and a
fleet over a batch of issues is `supervise`. They and `mq` are entries in the
embedded [[skills]] registry, compiled into the binary and seeded per worktree
into each configured harness's native project directory. Their gates are
unchanged: `pipeline` is eligible once a chart has a stage, `supervise` is
always eligible, and `mq` requires the merge queue. Stage workers are launched
with `thegn session open --agent <entry> --stage <stage>`, which applies the
stage's `model` / `env` / `permissions` overrides (see [[configuration]]).

Issue-free maintenance lanes can instead use `session open --brief-file <path>`
with repeatable `--vars key=value` bindings; a brief without bindings is passed
through verbatim, including literal braces.

Below the rail, each row is one dispatch: a status mark, the worktree it works
in, and how long it has been going.

- A `→` at the left of a row means its parent row's configured stage `next`
  names this row's stage. The stage name beside the arrow labels the source,
  including when columns are not neighbours or appear out of transition order.
  The parent carries a matching `→` at its right edge, so the flow reads in
  both directions. Column adjacency alone never creates a flow; if the parent's
  stage is historical or unconfigured, no cross-stage edge is drawn.
- Each active row also shows its effective model and source using the same
  `entry:` / `stage:` / `model: none` labels. A resolution failure is shown as
  `model error`.
- Rows fanned out inside a single stage hang off **tree connectors** under the
  row they came from.
- An age drawn in red means the row has been live longer than its stage's
  `timeout_secs`. That is a **cue only**: nothing in thegn fires that timer, and
  nothing here advances, starts or stops a stage. Stage transitions belong to
  whatever is supervising the run — the board is a view of the roster, never a
  controller of it.

On a terminal too narrow to give every stage a readable column, the board
**stacks**: the same stages, the same rows, one group after another down the
page, with more room for each row.

## Keys

| Key               | What it does                          |
| ----------------- | ------------------------------------- |
| `↑` `↓` / `k` `j` | move the row cursor within a stage    |
| `←` `→` / `h` `l` | move to the neighbouring stage column |
| `↵`               | open the selected row's worktree      |
| `Space`           | freeze / unfreeze the live view       |
| `x`               | hide / show finished rows             |
| `Esc` / `q`       | close                                 |

The footer legend names the letter form of each of these; the arrow keys are
aliases for `hjkl`. Anything the board does not bind falls through to your
normal keybindings, which is why `Alt b` toggles it shut and `Ctrl-g` still
toggles the key lock.

Clicking a row selects it; clicking the selected row again opens it. The mouse
wheel scrolls, and a click outside the box closes the board.

## `↵` — going to the work

`↵` on a row lands you in that dispatch's worktree, exactly as pressing `↵` on
its [[sidebar]] row would, and closes the board. If the worktree isn't open as
a tab but is registered here, this **switches to its project and opens it**;
only a worktree thegn has no record of at all reports a miss in the footer.

## Freezing and hiding

`Space` freezes the **view**, not the pipeline: the roster keeps moving
underneath, so unfreezing shows the current truth rather than a gap. While
frozen the board also stops re-reading the roster at all.

`x` hides rows whose work has finished (merged, done, abandoned, failed). The
stage headers keep counting every row, so a stage never under-reports itself
while you are looking at a filtered view. A visible same-stage child of a
hidden finished row has no child connector to the missing parent; a cross-stage
child keeps its inbound stage marker. Roster reads retain every active row
and the newest 2048 finished rows; older finished lanes are dropped. When the
board hits that limit, its footer says "newest 2048 finished".

Neither toggle is remembered between openings. Both are reading postures for
the session you are in, not preferences — a board that reopened with finished
rows hidden would hide the thing you came back to check.

## Cost

The board re-reads the roster **only while it is open and unfrozen**, off the
UI loop, a couple of seconds apart. Closing it stops that entirely. A change
made elsewhere — an agent pane exiting, a dispatch recorded by a supervising
agent through `thegn dispatch put` — still reaches an open board immediately.

See [[configuration]] for the `[[pipeline.stages]]` keys, and
[[workflows]] for what the stages are for.

## Worktree setup in a pipeline

`[[pipeline.stages]]` is a structure-only roster: it validates and describes
the chart, but it does not create worktrees or execute lifecycle commands.
External supervisors should create worktrees with `thegn wt new` or the
existing `worktrees.create` control operation. Those doors use the shared
`pre_create`/`post_create` lifecycle, and the same `pre_destroy`/
`post_destroy` hooks apply when the worktree is later removed. There is no
pipeline-specific hook configuration.

For `pipeline.start` launches, `[pipeline].exec_env` chooses the named
`[env.<name>]` for a newly created lane worktree. A stage's `exec_env` overrides
that default. The selected environment must exist and remain available on the
running channel; configurations that drop an env on the running channel are
refused by config validation or launch. `pipeline.start` reuses an issue-linked
worktree when one is already registered, and pins that worktree to the selected
environment before opening the stage.

`thegn wt folder <worktree> <name>` assigns a repo-local sidebar folder;
`thegn wt folder <worktree> --clear` unfiles it without deleting the folder.
Control clients use the Git-scoped `folders.assign` capability: pass exactly one
of `folder` (a name) or `clear: true`; neither, or both, is rejected. Over MCP
the `folders_assign` tool needs `--scopes git`.

## Asking for an approval

An agent (or the Lead) asks a human to approve a stage with
`approvals.request` (`{"issue_id", "stage", "commit_sha", "worktree"?,
"reason"?}`; a Write-scoped MCP tool). The request is an `agent_attention`
inbox row, `Approval requested: <issue> <stage> @ <sha7> — <reason>`; asking
again while it is unanswered returns the same row. `approvals.list` shows the
recorded approvals and the requests still pending. A request stops being
pending once a live approval covers that commit; an approval of an older
commit (superseded), an expired one or a revoked one leaves it pending.

Only a person answers: `thegn api call approvals.resolve --params
'{"issue_id":"<issue>","stage":"<stage>","commit_sha":"<sha>","decision":"approve","approver":"<name>"}'`
(`decision` is `approve` or `reject`) needs
admin scope and is not an MCP tool, so an agent cannot approve its own
request. Approving records the same commit-bound approval as
`thegn supervise approve`; rejecting revokes the stage's approvals. Both clear
the inbox row.

## Finishing a stage

A worker reports with `thegn dispatch report <row>` and text that starts with
`verdict:` and `gate:` lines (see the pipeline skill). A PASS without a gate
result is not accepted as proof. Completion of a stage with an artifact is
refused while thegn cannot read the worktree's git status; retry when it can,
or record an explicit forced completion.

A report is stored only for the run it was verified against. If the row is
republished while the report is being filed, the report is refused with "was
republished while its report was being filed" and the old run's report is never
attached to the new run; re-file it for the current run.

Remote stage workers should treat the worktree and committed artifact as their
handoff. They can report the commit, summary, validation status and any
unverified checks in the stage artifact. The host-side Lead then reads that
artifact and records the roster report with `thegn dispatch report <row>
--text $'verdict: ...\ngate: <cmd> -- <result>'`. The `$'...'` quoting matters:
inside plain single quotes `\n` stays two literal characters, the report is
stored as one line, and its `gate:` line is never found. A provider shell must not assume host paths
such as `$THEGN_BIN` or the host's `CODEX_HOME` are mounted there; use the
daemon-backed report route when the worker environment provides it, otherwise
have the Lead submit the report from the host.

Before `thegn dispatch set-status <row> done` on a stage row with a worktree,
the Lead runs
`thegn dispatch gate <row>` to record an attestation for the committed HEAD;
without a satisfied attestation, normal completion is refused. If a worker is
gone and its report claims PASS without an attestation for its HEAD, the reaper
returns the row as `needs-decision` for the Lead. A live Lead lease binds claims
and status changes to its owner; see [[cli]] for `--lease`, `--owner`,
`--lease-gen` (all three are required together), and the audited
`--admin --why` override. If the stage or effective agent configuration
changes between claim and launch, launch is refused and the row is marked
`failed` for retry. Changes to the `[sandbox]` policy in that window do not
refuse launch; the daemon applies the policy it resolves at launch.

`[pipeline.transport_retry]` is off by default and inert even when enabled.
The daemon has no trusted typed exit category yet, so it never relaunches a
worker: every nonzero exit is parked `waiting_human` as an unknown worker exit
category.
`thegn config validate` and `thegn doctor lead` warn when it is enabled.

Daemon exit handling, retry parking/publication, and reaping apply checked
transitions. Retry parking and settling require the current `running` or
`spawning` state; publication requires a current `spawning` reservation. A stale
run is checked against its session and run generation, and an illegal edge
leaves the row untouched. Successful retry publication increments the
generation.
`thegn dispatch lease acquire --name <issue-id>` derives a repository-scoped
canonical lease name and prints it with the lease generation,
including as `generation` in `--json`. Each new acquisition gets a higher
generation; a live same-owner reacquire returns the current generation. An
unqualified id requires a unique provider and account in the roster; qualify
the issue before its first roster row exists or when aliases are ambiguous.
Linked worktrees share repository authority and distinct repositories do not.
During upgrade, acquisition fails closed while a live legacy-key lease remains;
existing dispatch rows retain their prior lease binding.

A daemon restart, upgrade, crash or reboot ends the workers that daemon was
hosting. The hosting daemon records its epoch with each run publication,
including `session open --track`. The next daemon records those rows as
exited, with the note `daemon restarted; worker lost`, and the reaper then
closes each one, parks it or leaves it for your decision, based on its
committed handoff and report. For a headless `claude` worker the note also ends
in a `thegn session open … --resume <id>` command that continues the same
conversation, and names the env it ran in; the resumed session is not tied to
the old row. `thegn dispatch list` shortens notes, so read the command with
`thegn dispatch status <row>`. Rows launched before upgrading to a version that
records the hosting daemon stay open for you to reconcile. A live daemon keeps
its workers protected while its process is alive, even if its heartbeat is
stale.

If the daemon reaper parked an interrupted worker in `waiting_human`,
`thegn dispatch reap --apply` closes that row as failed only after the daemon
confirms its recorded session is gone. It uses the latest dispatch note as the
park evidence and fences apply against the observed run and note, so a later
parked replacement is left alone. Review the dry run first. Ordinary
human-parked rows and rows whose session liveness is unknown remain open. If
reap leaves a row open and you have confirmed its worker session is gone, close
that specific row with
`thegn dispatch set-status <id> abandoned --why 'worker session is gone'`.

Progress notes are limited to 2,000 notes and 2 MiB of text per dispatch row.
Further `thegn dispatch note` requests are refused with a pointer to
`thegn dispatch report`, and status JSON marks a truncated note list. Terminal
controls and invisible format characters become U+FFFD (`�`) instead of being
removed; reports keep line breaks, while notes replace line breaks with spaces.

A pipeline row receives its own handoff path when its row is inserted, including
through daemon/API creation paths that do not go through `dispatch claim`. The
path is committed with the reservation and stays fixed for that row. The worker
publishes the session against that identity; until a real handoff, report and
gate evidence exist, the done gate refuses completion. A pipeline row uses its
own handoff file,
`.thegn/pipeline/<provider-and-issue>/<stage>/<row>.md`. Provider identity is
part of the directory so two trackers with the same issue key cannot share a
handoff. Prefixed and unprefixed issue aliases still resolve to one admitted
row. Existing rows keep their recorded handoff paths through migration.
`thegn dispatch verify`,
`set-status done` and the wake handoff refuse a different artifact or an
empty committed handoff. `dispatch put` and `dispatch claim` refuse
`--artifact` on a staged row; the path is always assigned for you.
Chunk-scope refusals use a safe summary, keeping the requested repository-relative
chunk name and conflicting dispatch row ids while omitting raw chunk metadata.
Plain dispatch rows keep their existing behavior except
that a `spawning` reservation needs a published session before `set-status done`
succeeds. A handoff must be valid text no larger than 1 MiB or 8,192 lines;
binary data, invalid UTF-8, terminal controls and bidi overrides are refused with
a reason.
A pipeline row's handoff that contains a well-known credential format (a private
key block, a URL with a password, a JWT, an AWS access key id or a provider
token) is also refused; the reason names the kind and never echoes the value.
This is a bounded deny-list scan, not a redaction service or proof that a
handoff is free of secrets. Workers must omit credentials and personal data;
replace any necessary example with a clearly synthetic value or `[REDACTED]`.
If the verifier recognizes a credential format, it refuses completion, but
verification happens after the artifact is already committed. The verifier
does not prevent `dispatch commit` from publishing the value. Remove or redact
sensitive data before committing; if a credential was committed, treat it as
exposed and follow the repository's credential-rotation and history-remediation
process. Never use `--force` to mark a handoff containing known sensitive data
as verified.
Symlinked handoff files are not followed, and a handoff path reached through a
symlinked or `..` parent directory is refused too.

Handoffs are ordinary tracked files under `.thegn/pipeline`. The current tree
retains them until a user removes them; there is no automatic compaction or
external audit export. Removing a handoff from the current tree does not erase
committed copies from Git history. Treat every committed handoff as durable
repository data and follow the repository's normal history-retention policy.

Stage prompts include a generated `thegn.pipeline-handoff/v1` YAML envelope
with issue, stage, row, verdict, summary, changed-scope, validation, and
provenance fields. The completion gate currently checks bounded text and
credential patterns but does not validate those envelope fields or bind an
envelope to the worker run generation. Review the committed handoff and report
before advancing a stage.

`thegn dispatch verify` reads the worktree's HEAD before and after it collects
its facts and re-reads the handoff at the end. If HEAD or the handoff changed
meanwhile, the result is the worktree-unknown refusal rather than a verdict
about two different states; run it again once the worktree is quiet.

Wait for the session to publish or open one; `--force --why '<reason>'` records
an explicit override.

`thegn dispatch commit <row> --msg-file F [--trailer "Key: value"]... [--json]`
commits a finished worker's changes in one step: it stages everything in the
row's worktree and commits with the message in `F` plus the trailers (a trailer
already in the message is not repeated). If a formatter pre-commit hook rewrites
files and fails the first attempt, the verb re-stages and retries exactly once;
a second failure shows the hook output and exits non-zero. It never skips hooks.
It refuses a row with no worktree, a missing worktree, or a worker that is still
`spawning` or `running`. With nothing to commit it prints `nothing to commit` and
exits 0; a pending merge is still concluded with a merge commit, even when it
stages no changes. `--json` prints `{committed, sha, retried}`. This command publishes
before the artifact verifier runs and does not scan or redact handoff contents.
Review and redact sensitive content before invoking it; a refusal by the later
completion gate cannot remove a credential from the new commit.

A parent row must belong to the same issue as its child. Issue ids are compared
case-insensitively and a missing provider prefix matches any provider, so
`ABC-74`, `linear:abc-74` and `LINEAR:ABC-74` are one issue; the same key under
two different providers is a different issue and is refused as a cross-issue
parent.

A chunk's `after:` names resolve only to rows in the same stage. The newest
attempt of each chunk name governs, and a done or merged row satisfies the
dependency. If same-stage rows make a name ambiguous, admission is refused
and names every matching row.

Dispatch identity fields reject terminal control and Unicode format characters.
`dispatch put` and `dispatch claim` also refuse a missing, cross-issue,
ineligible or later-stage parent row;
the control API reports identity text as an invalid argument and parent
refusals as failed preconditions. A new dispatch row is refused before
write once 4,096 rows are active (`queued`, `spawning`, `running`,
`waiting_human` or `pr_open`); finish, fail or abandon rows before dispatching
more.

Over the control API, `GET /v1/dispatches` returns one newest-first page.
`limit` defaults to 2048 and accepts 1 to 4096; `before` is the last row id of
the previous page. The reply includes `truncated` and `next_before`. An invalid
limit is rejected, and an unknown `before` row returns not found.

`dispatch claim`, `dispatch put` and `session open --stage --issue` require the
path of an existing local git worktree root; missing paths and worktree
subdirectories are refused. Issue ids are stored trimmed, with a lowercased
provider prefix. Duplicate, sibling and lease checks match ids
case-insensitively when providers match or either id has no provider prefix.
The control API's `dispatches.put` applies the same normalization before
writing, storing the trimmed issue id with a lowercased provider prefix and
the canonical worktree root. A malformed issue id or a missing path,
subdirectory, or non-worktree root is rejected as an invalid argument naming
the problem, and no row is written.

The control API's `dispatches.put` and `dispatches.set_status` accept an
optional `lead` object with `lease`, `owner`, and optional `lease_gen`. Omitting
`lease_gen` gives the unfenced lease check; supplying it adds generation fencing,
as with the CLI's `--lease`, `--owner`, and `--lease-gen` proof. A row or issue
bound to a live Lead lease is refused as a failed precondition without a proof,
or with a stale generation or a proof from another holder. An empty or
over-long lease or owner is an invalid argument. There is no admin override
over the control API.
