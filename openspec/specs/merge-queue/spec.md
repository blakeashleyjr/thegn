# Merge Queue

## Purpose

The merge queue lets a user assign worktree branches to a per-repo queue that
drains serially, folding each branch onto the target tip in the object database,
test-gating it, and atomically CAS-advancing the target ref (never a working-tree
merge) for clean branches. Conflicts and gate failures can be handed to a
headless CLI agent that fixes the branch in its own worktree, while thegn
always performs the land itself so object-DB coherence and the merge guard hold.
The whole queue is drivable from a `merge` CLI namespace.

## Requirements

### Requirement: Pipeline verification reports trusted gate authority

For an artifact-bearing pipeline dispatch, `dispatch verify` SHALL report
completion as unsuccessful unless a trusted gate attestation satisfies the
current repository, worktree, branch, commit, tree, and clean-state checks. A
worker-authored PASS or `gate:` citation SHALL remain a non-authoritative claim
and SHALL NOT make the completion result successful by itself.

#### Scenario: Worker report claims a passing gate without an attestation

- **WHEN** a pipeline report contains PASS and a successful-looking `gate:`
  citation but no current trusted attestation exists
- **THEN** `dispatch verify` returns an unsuccessful completion verdict and
  identifies the trusted gate refusal

#### Scenario: Known-invalid evidence is refused without observing cleanliness

- **WHEN** the newest trusted gate attestation failed, has no execution log, or
  is bound to another commit or tree, and the worktree index is unreadable
- **THEN** `dispatch verify` reports the trusted gate refusal for that failed or
  stale evidence without observing cleanliness, while an unreadable index still
  fails closed when the attestation matches HEAD

### Requirement: Pipeline gate overrides are auditable

When a user explicitly overrides pipeline gate admission with `merge add
--admin --why`, the durable dispatch note SHALL record the invoking OS account
identity and thegn process ID, the supplied reason, the prior gate verdict and
its reason, and the exact candidate commit admitted by the override.

#### Scenario: An operator overrides a missing pipeline gate

- **WHEN** a user admits a pipeline candidate with `merge add --admin --why` and
  no trusted gate attestation satisfies it
- **THEN** the dispatch audit note records the actor, supplied reason, missing
  prior verdict and target commit

### Requirement: Pipeline enrollment validates the issue Lead lease atomically

When a pipeline lane enrolls a captured local candidate, the enrollment SHALL
present its issue-scoped Lead lease name, holder and fencing generation, and
the worktree SHALL be an active lane for that issue. The database SHALL
validate both facts in the same write transaction that inserts or re-enqueues
the merge-queue row. A missing, foreign, stale or cross-issue proof SHALL leave
the queue unchanged. Dispatch claims SHALL retain the original holder and
generation so a terminal lane action presents the claim-time proof, even after
the live lease has expired or changed hands.

#### Scenario: A Lead that lost the lease cannot enroll its lane

- **WHEN** two Leads race for one issue lease and the losing Lead attempts to
  enroll that issue's lane with its lease proof
- **THEN** enrollment is refused and the merge queue contains no row written
  by the losing Lead

#### Scenario: A terminal lane cannot borrow a replacement Lead's proof

- **WHEN** a lane's Lead lease changes hands after its dispatch claim and the
  original Lead reaches the terminal enrollment path
- **THEN** the terminal path presents the saved claim-time proof, enrollment is
  refused, and the queue remains unchanged

#### Scenario: A valid Lead cannot enroll another issue's worktree

- **WHEN** a Lead presents a valid proof for one issue while enrolling a
  worktree with no active lane for that issue
- **THEN** enrollment is refused and the merge queue remains unchanged

### Requirement: Worktree branches can be assigned to the merge queue

thegn SHALL let a user assign worktree branches to a per-repo merge queue,
both explicitly (one or more named worktrees) and in bulk (every eligible
worktree branch), and SHALL let them list, remove, and clear queue entries. An
assigned branch MUST be recorded with a `queued` status keyed by its worktree
path, so the queue survives across invocations and is visible in the panel. Each
row MUST also record the worktree's location descriptor (the host it lives on),
so the queue can attribute a row to a host without resolving it against the local
filesystem.

#### Scenario: Explicitly assigning a worktree queues its branch

- **WHEN** a user runs `merge add <worktree>`
- **THEN** that worktree's current branch is recorded in the queue as `queued`
  against the repo's target branch, together with the worktree's location

#### Scenario: Assigning all eligible branches

- **WHEN** a user runs `merge add --all` in a repo
- **THEN** every eligible worktree branch (excluding the target branch and, absent
  `snapshot_dirty`, dirty worktrees) is queued

#### Scenario: Removing and clearing entries

- **WHEN** a user runs `merge rm <worktree>` or `merge clear`
- **THEN** the named entry (or every entry for the repo) is removed from the queue

#### Scenario: A queued worktree on another host is still attributed to its repo

- **WHEN** the queue lists rows for a repo and a queued worktree lives on another
  host (so it cannot be resolved by a local `git worktree list`)
- **THEN** that row is still attributed to its repo by its recorded `repo_path`
  and included in the repo's queue, instead of being silently dropped

### Requirement: Effective repository queue enablement is enforced before queue work

The effective `[merge_queue]` policy for a repository SHALL be the global
`[merge_queue]` table with a matching `[workspace.<slug>] merge_queue` overlay
applied on top. When the effective policy has `enabled = false`, queue
assignment, draining, integration, and queue-aware landing for that repository
SHALL be refused before any queue row is enqueued, gate runs, provider sandbox
is pulled, target ref advances, or worktree is folded — even when the global
`[merge_queue] enabled = true`. Manual `thegn land` SHALL remain available and
independent of queue enablement.

#### Scenario: A globally enabled queue is disabled for one repository

- **WHEN** `[merge_queue] enabled = true` globally and a repository's
  `[workspace.<slug>]` sets `merge_queue.enabled = false`
- **THEN** `thegn merge add`, `thegn merge land`, `thegn merge drain`,
  `thegn integrate`, and the in-app queue actions refuse before enqueueing,
  gating, pulling a provider sandbox, or advancing the target ref, while manual
  `thegn land` still lands the branch

### Requirement: Queue read failures hold integration during preparation

When enqueue is required, integration SHALL read queue membership successfully
before folding candidates. A database open or queue read failure SHALL hold the
integration during preparation and report the failure; it MUST NOT be treated as
an empty queue or reported as candidates that were not enqueued.

#### Scenario: The queue database cannot be read

- **WHEN** integration requires enqueue and opening the database or reading
  queue membership fails
- **THEN** integration holds during preparation and reports the database error
  without folding candidates

### Requirement: Worktree removal retires merge-queue state

When a worktree is closed by tab or removed from a workspace, thegn SHALL
remove its unclaimed merge-queue row and the row's audit events. A claimed row
MUST remain until the active drain releases its claim, and a recognized
`BranchRetained` cleanup hold MUST remain as retained history. Bulk workspace
removal applies this rule even when the user keeps the worktree files on disk.
Offline `thegn repo forget` SHALL retain the audit event it records when it
removes a queue row, even though the worktree registry is also removed.

#### Scenario: Closing a tab retires its unclaimed queue row

- **WHEN** a user closes a tab whose worktree has an unclaimed merge-queue row
- **THEN** the worktree registration, queue row, and that row's audit events
  are removed

#### Scenario: Worktree removal preserves claimed and retained rows

- **WHEN** a tab or workspace is removed while its queue row is claimed by an
  active drain or marked as a recognized cleanup hold
- **THEN** the claimed row remains for the drain to release and the cleanup
  hold remains as retained history

#### Scenario: Keep-files workspace removal retires queue rows

- **WHEN** a user removes a workspace while keeping its worktree files
- **THEN** unclaimed queue rows and their audit events are removed with the
  workspace registrations, while the worktree files remain on disk

#### Scenario: Offline forget keeps its removal history

- **WHEN** `thegn repo forget --apply` removes a workspace queue row
- **THEN** the queue row is removed and its forget audit event remains in
  merge-queue history

### Requirement: Re-enqueue atomically reaps expired landed claims

When an enqueue reaps an expired claim from a landed row before inserting or
updating that row, the reap and enqueue SHALL run in one write transaction when
the caller does not already own a transaction. If enqueue fails, the claim
release SHALL roll back with it.

#### Scenario: Failed re-enqueue preserves the expired landed claim

- **WHEN** enqueue reaps an expired landed claim and its upsert fails
- **THEN** the row remains landed with its claim intact, and no transaction is
  left open

### Requirement: The queue drains branches one at a time and auto-lands the clean ones

thegn SHALL drain the queue serially, one branch at a time, oldest-queued
first. For each branch it SHALL fold the branch onto the repo's current target
tip in the object database and test-gate the result; a branch that merges clean
and passes the gate SHALL be landed by an atomic compare-and-swap of the target
ref when `auto_land` is on, or held at a `ready` status when it is off. The
target ref MUST only advance through the object-DB fold + CAS (never a
working-tree merge), and the main checkout SHALL be fast-forwarded without
clobbering uncommitted work.

#### Scenario: A clean branch lands automatically

- **WHEN** the driver drains a queued branch that folds clean and gates green
  with `auto_land = true`
- **THEN** the target ref is CAS-advanced to include the branch and the row is
  marked `landed`

#### Scenario: auto_land off holds at ready

- **WHEN** the same branch is drained with `auto_land = false`
- **THEN** the target ref is not advanced and the row is marked `ready` for a
  later explicit land

#### Scenario: A missing queued branch ref is treated as absent

- **WHEN** the drain looks up a queued branch ref that no longer exists
- **THEN** it records no expected OID and does not warn that the OID is
  unreadable, even if the checkout contains a file whose path matches the ref

#### Scenario: An unresolvable default branch refuses instead of writing HEAD

- **WHEN** the default-branch probe fails during `merge drain` or any enqueue
  (`merge add`, lead enqueue, remote enqueue, or the panel add)
- **THEN** the command refuses with `merge target unavailable` and no queue
  row's `target_branch` is written

### Requirement: Queue views prioritize actionable rows

Thegn SHALL order merge-queue view rows by status priority, then by enqueue
time oldest first within a priority. Blocked rows precede working rows, which
precede queued or ready rows; landed and unrecognized statuses follow those
active rows. This view ordering does not change the drain's oldest-queued-first
processing order.

#### Scenario: Higher-priority rows precede older lower-priority rows

- **WHEN** a queue view contains a newer blocked row and an older ready row
- **THEN** the blocked row is shown first, with rows of the same priority ordered
  oldest enqueue time first

### Requirement: Expired merge claims recover at their lease boundary

A claim whose lease deadline is at or before the drain's current time SHALL be
treated as expired for recovery and admission. A live-owner check SHALL require
the deadline to be strictly later than the current time. Recovery of an expired
`folding` or `verifying` row SHALL preserve its queue status for the new drain;
an expired `agent_running` row SHALL remain held because a fixer may still be
writing the worktree.

#### Scenario: A claim expiring exactly now is recoverable

- **WHEN** a recoverable claim's lease deadline equals the admission clock
- **THEN** the new drain may acquire the claim without asking the user to remove
  and re-add the queued row

#### Scenario: An expired agent row is not recovered

- **WHEN** a claim expires while its row is `agent_running`
- **THEN** the drain leaves the row held because the fixer may still be active

### Requirement: Host-run merge gate results are labeled untrusted

When a merge gate runs without an isolated runner, user-facing gate results
SHALL include `untrusted: ran on host, not isolated`. Results from a sealed
runner SHALL remain unlabelled. The merge queue SHALL run the sealed sandbox
by default and run host gates only when the user explicitly sets
`gate_sandbox` to `off`.

#### Scenario: Sealed gate is the default

- **WHEN** a merge gate runs and no `gate_sandbox` value is configured
- **THEN** the gate, setup and regeneration commands run in the sealed sandbox

#### Scenario: OCI backend cannot mount a not-yet-created gate workspace

- **WHEN** a sealed gate resolves to a local OCI backend
- **THEN** it is held as an infrastructure error with guidance to install
  bubblewrap if needed and configure `[sandbox] backend = "bwrap"`

#### Scenario: No supported local sandbox is available

- **WHEN** a sealed gate cannot resolve or start because no supported local
  runtime is available
- **THEN** it is held as an infrastructure error with guidance to install
  bubblewrap if needed and configure `[sandbox] backend = "bwrap"`, or set
  `gate_sandbox = "off"` to opt out

#### Scenario: Host-run gate result is labeled

- **WHEN** a merge gate runs on the host and reaches a user-facing result
- **THEN** the result includes `untrusted: ran on host, not isolated` and JSON
  includes `isolated: false`

#### Scenario: Sealed gate result is not labeled

- **WHEN** a merge gate runs in the sealed runner and reaches a user-facing result
- **THEN** no untrusted label is shown

#### Scenario: A retained mount that can expose a host socket holds the gate

- **WHEN** a sealed gate has a retained configured directory mount containing a
  host socket, or its bounded socket scan cannot inspect the full tree
- **THEN** resolution refuses the gate as an infrastructure hold before any
  command runs, never falls back to the host, and does not blame the branch
- **AND** a socket inside the main checkout does not cause a refusal because
  that mount is discarded before the gate starts
- **AND** mounts reaching `/run`, `/var/run`, `/dev`, `/tmp/.X11-unix`,
  `/tmp/.ICE-unix` or `/tmp/ssh-*` remain unconditionally refused

### Requirement: Gate output, deadlines, and cancellation preserve infrastructure holds

The merge gate SHALL stream stdout and stderr into independent fixed-capacity
byte tails. `[merge_queue] gate_setup_timeout_secs` and `gate_timeout_secs`
SHALL bound their respective commands; `gate_setup_timeout_secs` SHALL default
to 1800 seconds and `gate_timeout_secs` to 3600 seconds; zero SHALL explicitly
disable that deadline. Setup failure, timeout, capture or
reader failure, and child reap failure SHALL be infrastructure holds, never a
red verdict or a pass. The configured shell command and argv semantics SHALL
remain unchanged. On Windows, host gate commands SHALL use the resolved local
shell dialect so commands such as `npm test` and shell builtins resolve. A
PowerShell command-not-found failure SHALL remain a spawn infrastructure hold,
while a command that starts and exits unsuccessfully SHALL remain a red gate
verdict. Cancellation SHALL retain child/group ownership through
termination and direct-child reap, and retain the workspace lease until output
readers settle. If a descendant keeps a pipe open past a configured deadline,
the readers SHALL be stopped and joined, the reused workspace SHALL be marked
quarantined, and future gates SHALL allocate a fresh workspace; `thegn doctor`
SHALL report quarantined workspaces. A process group containing only exited
zombie members SHALL count as drained for workspace-lease purposes when the
host can establish that condition conclusively. On Linux, this requires a
trustworthy procfs view in the caller's PID namespace and inspection of every
visible thread; an inaccessible, incomplete, or ambiguous procfs observation
SHALL remain inconclusive and the workspace lease SHALL stay quarantined.
Other platforms retain their kernel process-group presence result. The gate
runner SHALL NOT signal a reaped or reused process identity. Filesystem calls
that the OS cannot interrupt and processes stuck in uninterruptible I/O can
delay completion past the command deadline; their workspace lease remains
quarantined while ownership is unresolved.

#### Scenario: Zero explicitly disables the command deadlines

- **WHEN** both gate timeout settings are zero
- **THEN** neither setup nor gate command receives a deadline

#### Scenario: Timed out setup or gate holds without candidate blame

- **WHEN** a configured setup or gate command exceeds its nonzero deadline
- **THEN** the result is `gate_error`, the target does not advance, and the
  command is never classified as a red candidate gate

#### Scenario: A Windows shell cannot resolve the configured command

- **WHEN** a PowerShell host gate cannot resolve a configured command
- **THEN** the gate records a spawn infrastructure error and does not classify
  the candidate as red

#### Scenario: A resolved Windows command exits unsuccessfully

- **WHEN** a PowerShell host gate resolves and runs a command that exits with a
  nonzero status
- **THEN** the gate records a red verdict

#### Scenario: Cancellation records an active gate error and leaves later rows queued

- **WHEN** cancellation stops a gate already running for a queued row
- **THEN** the active row is recorded as `gate_error` with class `cancelled`,
  later rows remain queued, and no candidate is blamed

#### Scenario: Cancellation after a failed fold does not start a fixing agent

- **WHEN** cancellation arrives while a row's fold or gate is running and that
  attempt still reports a conflict or a red gate, agent handoff is enabled, and
  an agent attempt remains
- **THEN** no fixing agent is started, the row is held `agent_blocked` without
  spending an agent attempt, and later rows remain queued

- **WHEN** cancellation arrives for a conflict with notify handoff, or for a
  red gate after one or more fixer attempts exhaust the budget
- **THEN** the existing outcome is recorded (`deferred` for a conflict with
  notify handoff, `needs_human` for an exhausted red-gate handoff), without
  entering the cancellation hold

#### Scenario: A descendant retains a reused gate pipe

- **WHEN** a command's direct child exits but a descendant retains stdout or
  stderr past the configured deadline
- **THEN** the result is `gate_error`, the gate workspace is quarantined and
  reported by `thegn doctor`, and a later gate does not reuse or delete it

#### Scenario: Native gate verification failure is reported by doctor

- **WHEN** a native gate retains its workspace after snapshot or workspace-input
  verification fails
- **THEN** the retained workspace is quarantined and reported by `thegn doctor`

#### Scenario: An already-merged branch is a no-op

- **WHEN** a queued branch's tip is already an ancestor of the target
- **THEN** the driver records it as landed without creating a redundant merge

### Requirement: Lane scratch paths are stripped from folded trees

The merge queue SHALL remove every path matched by `[merge_queue] strip_paths`
from each resulting fold tree, whether the merge was initially clean or was
resolved. The default SHALL remove paths under `.lane/`. A conflict whose
non-empty path list is entirely matched by `strip_paths` SHALL fold clean;
conflicts that also include a non-matching path SHALL remain conflicts. An
empty `strip_paths` list SHALL disable stripping and preserve the prior conflict
behavior. Matching SHALL support exact paths, `**/<path>` at the root or under
any directory, and `<dir>/**` for paths strictly under that directory.

#### Scenario: Incoming lane scratch is removed from a clean fold

- **WHEN** an incoming branch adds `.lane/report.md` and a normal source file
- **THEN** the branch lands and the resulting tree contains the source file but
  no `.lane/` entries

#### Scenario: A modify/delete conflict confined to lane scratch folds clean

- **WHEN** the target deletes `.lane/report.md` while the incoming branch
  modifies it
- **THEN** the fold lands cleanly and the resulting tree contains no `.lane/`
  entries

#### Scenario: A mixed conflict remains deferred

- **WHEN** the incoming branch changes lane scratch and also conflicts on a
  non-strip path
- **THEN** the branch remains deferred with the non-strip conflict reported

#### Scenario: Empty strip paths restore previous behavior

- **WHEN** `strip_paths` is empty
- **THEN** a clean incoming `.lane/` addition is retained, and a
  `.lane/` modify/delete conflict remains deferred

### Requirement: Conflicts and gate failures are handed to a headless agent

When `conflict_handoff` is `"agent"` and an agent is configured — either as an
`agent_command` template or as the name of a configured `[[agents]]` entry — the
driver SHALL admit a headless CLI agent through the configured isolation floor
to fix a branch that has a textual merge conflict or fails the test gate. The
agent SHALL run in that branch's own worktree with a task prompt rendered from
the configurable template for that failure kind, defaulting to thegn's built-in
instructions when the user has not supplied one. The built-in prompt SHALL
include the target branch and the target base commit OID used by the failed
attempt, plus the conflicted paths for a conflict or bounded gate-log tail for
a red gate. A custom template MAY omit any available field. Gate output is available
only when the fold succeeds and a gate is enabled; a textual conflict returns
before gate execution. A sandbox admission refusal SHALL hold the row without
spending an agent attempt. After the agent finishes, the driver SHALL
re-attempt the fold and gate;
it SHALL retry up to `agent_max_attempts` and mark the branch `needs_human` if it
still cannot land. The agent MUST NOT be relied on to merge into the target —
thegn performs the land itself, so the object-DB coherence guarantee and the
merge guard hold. Each agent invocation SHALL be bounded by
`agent_timeout_secs`.

Cancellation of the owning drain SHALL be forwarded to an active fixer so the
fixer's process group is stopped and reaped without waiting for the agent
timeout.

#### Scenario: The agent resolves a conflict and the branch lands

- **WHEN** a queued branch conflicts with the target and the agent resolves it in
  the worktree
- **THEN** the built-in task contains the target branch, target base commit OID,
  and conflict paths, the driver re-folds the branch, and runs an enabled gate
  only after a clean fold; the target advances only after the configured gate
  passes or no gate is enabled

#### Scenario: A gate failure carries its log into the agent task

- **WHEN** a clean fold fails the configured gate and the agent is admitted
- **THEN** the built-in task contains the target branch, target base commit OID,
  and bounded gate-log tail, and the fold and enabled gate run again after the
  agent finishes

#### Scenario: Unsupported headless platforms hold merge agent handoffs

- **WHEN** a conflict or gate failure needs a headless agent on an unsupported
  platform
- **THEN** the row remains eligible for a supported runner, spends no agent
  attempt, retains a human-readable reason, and exposes the typed
  `unsupported_headless_platform` hold in the merge queue read model

#### Scenario: Sandbox admission refuses an agent task

- **WHEN** the configured isolation floor cannot admit the merge-queue agent
- **THEN** the row is held as `agent_blocked`, no agent starts, and no attempt is
  spent

#### Scenario: The systemd scope cannot connect to the user bus

- **WHEN** the outer systemd scope wrapper cannot connect to the user bus before
  the queued agent starts
- **THEN** the row is held as `agent_blocked` with the wrapper diagnostic, and
  no fixer attempt is spent

#### Scenario: Sandboxed queue fixer can commit its repair

- **WHEN** an admitted merge-queue fixer resolves a conflict in the queued
  worktree, including a top-level branch
- **THEN** it can write the commit and branch metadata needed to land the repair
  while writes outside its sandbox mounts remain denied

#### Scenario: The agent cannot fix it within the attempt budget

- **WHEN** the agent fails to make the branch landable within `agent_max_attempts`
- **THEN** the branch is marked `needs_human` and the target is left unchanged

#### Scenario: Drain cancellation stops an active fixer

- **WHEN** shutdown or user cancellation reaches a drain while its fixer is
  running
- **THEN** the fixer is interrupted and reaped without waiting for
  `agent_timeout_secs`

#### Scenario: Agent handoff disabled defers instead

- **WHEN** `conflict_handoff` is not `"agent"` or no agent is configured and a
  branch conflicts or fails the gate
- **THEN** the branch is left `deferred` / `gate_failed` with its reason recorded,
  and no agent is run

#### Scenario: A custom prompt template replaces the built-in instructions

- **WHEN** a user configures a prompt template for the conflict or gate-failure
  kind and the driver dispatches the agent for that kind
- **THEN** the agent receives the user's rendered template instead of thegn's
  built-in prompt

#### Scenario: No configured template preserves today's prompt

- **WHEN** no prompt template is configured for a failure kind
- **THEN** the agent receives thegn's built-in prompt for that kind, unchanged

### Requirement: The merge queue is driven from the CLI

thegn SHALL expose a `merge` command namespace (`add`, `list`, `rm`, `clear`,
`drain`, `land`) that assigns and drains the queue programmatically, honoring the
`--json` output convention. The batch fold-everything path SHALL remain available
as the `integrate` command.

`merge conflicts --decision KEY=TEXT` SHALL match `KEY` against the longest
valid conflicted item key followed by `=`, so paths containing `=` and file
paths that prefix another item's hunk key are reconciled without shadowing.

#### Scenario: Draining from the CLI reports outcomes

- **WHEN** a user runs `merge drain`
- **THEN** each branch's outcome (landed / ready / deferred / needs a human) is
  reported, and `--json` emits a machine-readable summary

#### Scenario: Decision keys use the longest valid item prefix

- **WHEN** a conflict path contains `=` or prefixes another item's hunk key
- **THEN** the decision text is assigned to the longest valid `path[:line]`
  key followed by `=`, and `merge drain --json` emits one document on errors

#### Scenario: Landing a ready branch

- **WHEN** a user runs `merge land <worktree>` for a branch held at `ready`
- **THEN** the branch is folded and CAS-advanced into the target

### Requirement: Prompt and command templates are validated before use

thegn SHALL validate agent prompt and command templates against the variables
available for their task kind, and SHALL report an unknown placeholder as a
configuration error rather than expanding it to nothing. Command templates MUST
use bare placeholders, because every substituted value is shell-quoted when the
command line is composed; a placeholder written inside quotes in a command
template SHALL be reported as a configuration error, since quoting it a second
time would deliver the value with literal quote characters attached.

#### Scenario: An unknown placeholder is rejected

- **WHEN** a configured prompt template references a variable that its task kind
  does not provide
- **THEN** configuration validation reports the unknown placeholder and names the
  variables that kind does provide

#### Scenario: A double-quoted placeholder is rejected

- **WHEN** a configured command template wraps a placeholder in quotes
- **THEN** configuration validation reports it, because the value is already
  shell-quoted during substitution

### Requirement: Submodule pointer conflicts are explicit

A gitlink fold conflict SHALL be classified as a submodule pointer conflict,
name the path and both competing SHAs in operator/agent-facing output, and MUST
NOT be sent through text conflict drivers or automatic rerere resolution.

#### Scenario: Two pointer updates conflict

- **WHEN** queue folding finds different gitlinks for the same submodule path
- **THEN** the disposition reports `submodule pointer conflict` with both SHAs
  and requires an explicit resolution

### Requirement: Admitted cross-host branch tips are fetched into the target store before folding

The merge queue folds each admitted branch into the target repo's object store.
Canonical-history admission SHALL happen before any transport is contacted. A
remote or provider source that canonical-history admission does not support
SHALL be held as `gate_error` before bundle ingestion. If an admitted queued
branch's worktree lives on a different host from the target repo, its tip commit
exists only in that branch host's own object store and is therefore absent from
the target. thegn SHALL make the tip present in the target store before folding,
by creating a git bundle of the branch on its own host, transferring it to the
target host, and fetching it under a synthetic ref
(`refs/thegn/mq/<row-key>/<generation>`, unique per source row, claim
generation and nonce) that the fold then merges. The ref is fetched into a
transient `<generation>-staging` ref and published create-only; the orphan
sweep and the pre-ingest prune SHALL treat a staging ref like its ingest ref,
so neither removes another drain's in-flight fetch for a live row or a newer
claim generation. A branch that already shares the target store SHALL be folded
directly from `refs/heads/<branch>` with no transfer. If the admitted branch
host is unreachable or the transfer fails, the branch SHALL be deferred with
the reason recorded and MUST NOT be silently dropped, so a transient failure is
retried on the next drain.

#### Scenario: An admitted off-host branch lands via a fetched tip

- **WHEN** canonical-history admission accepts a queued branch whose worktree is
  on another host and its host is reachable
- **THEN** the branch's tip is bundle-fetched into the target store under
  `refs/thegn/mq/<row-key>/<generation>`, folded onto the target, and landed like a same-host
  branch

#### Scenario: An unsupported remote source is held before transport

- **WHEN** canonical-history admission does not support a queued SSH or provider
  source
- **THEN** the row is held as `gate_error` before bundle ingestion contacts its
  transport

#### Scenario: A same-host branch needs no transfer

- **WHEN** the driver drains a queued branch whose worktree shares the target's
  object store
- **THEN** it is folded directly from `refs/heads/<branch>` with no bundle/fetch

#### Scenario: An unreachable branch host defers the row

- **WHEN** a queued branch's host is unreachable or its tip cannot be fetched in
- **THEN** the row is marked `deferred` with the reason, is not dropped, and is
  retried on a later drain

### Requirement: The drain is anchored to the target repo's host

Because the fold, test-gate, and CAS-advance all operate in the target repo's
object store and working tree, the drain SHALL run on the host where the target
repo lives. When a drain, land, or integrate command is invoked for a repo whose
target store lives on another host, thegn SHALL decline to fold in place and
SHALL tell the user which host to run the drain on, rather than attempting a
partial fold or failing obscurely.

#### Scenario: Draining a remote-target queue guides to the target host

- **WHEN** a user runs `merge drain`, `merge land`, `land`, or `integrate` for a
  repo whose target branch lives on another host
- **THEN** thegn declines to fold locally and reports the host on which the drain
  must be run (where off-host branch tips are fetched in automatically)

#### Scenario: A malformed target location fails closed

- **WHEN** the target repo has a non-empty, non-local location descriptor that
  cannot be parsed
- **THEN** drain, land, and integrate fail with an invalid-location error rather
  than treating the target as local

### Requirement: The ambient queue signal lives on the project row, not the bottom bar

thegn SHALL surface each repo's merge-queue state as a token on that
workspace's header row in the full sidebar: red with a count while any of the
repo's entries is blocked (deferred / gate-failed / gate-error / needs-human),
amber while the queue is working (folding / verifying / agent running), quietly
dim while entries are merely queued or held at ready, and absent when the
repo's queue is empty. The token MUST reflect the row's own repo — including
dormant workspaces — never the globally focused repo. Activating the token
SHALL open the merge-queue detail for that repo, and the activation MUST have
a keyboard equivalent. The token MUST yield to the workspace label under
width pressure (count first, then the token) rather than wrapping or
truncating the label, and its colors and glyphs MUST resolve through the
theme/caps chokepoints (no draw-site literals). In rail mode the token SHALL
degrade to an urgency tint on the workspace cell for the red and amber tiers
only.

The statusbar SHALL NOT show the merge-queue chip by default. An `mq` widget
id SHALL be available to the `[bars]` slots so the chip (with its overlay
activation) can be restored to any bar position by configuration.

#### Scenario: A background repo's blocked queue is visible

- **WHEN** a dormant workspace has a queue entry marked `needs_human` while
  the user works in another repo
- **THEN** that workspace's header row shows a red token with the blocked
  count, and no merge-queue chip appears in the default statusbar

#### Scenario: Activating the token opens that repo's queue

- **WHEN** the user activates the token on a workspace header (mouse or the
  keyboard equivalent)
- **THEN** the merge-queue detail opens scoped to that repo's entries

#### Scenario: An empty queue is silent

- **WHEN** a repo has no merge-queue entries
- **THEN** its header row shows no token and reads exactly as today

#### Scenario: The chip is restorable via bars config

- **WHEN** the user adds `"mq"` to a `[bars]` slot
- **THEN** the merge-queue chip renders in that slot with its red/amber/dim
  grammar and overlay activation, in addition to the project tokens

#### Scenario: A narrow sidebar never corrupts the header

- **WHEN** the sidebar is at its 12-column floor and a repo's queue is red
- **THEN** the workspace label stays legible and the token drops its count
  (or itself) rather than wrapping the row

### Requirement: The queue lifecycle organizes worktrees into sidebar folders

When `[merge_queue] organize_folders` is on (the default), thegn SHALL file a
branch's worktree into a sidebar folder as the branch moves through the queue:
into `queued_folder` (default "Merging") on enqueue, into `failed_folder`
(default "Needs attention") when it cannot land (conflict, red gate, agent
gave up), and — per `on_landed` — into `merged_folder` (default "Merged") when
it lands under the `move`/`expire` arms, with `expire` additionally letting
the sweep collect the worktree after `merged_ttl_secs`. A plain dequeue
(`merge rm` / `merge clear` or the in-app remove) SHALL return the worktree to
the ungrouped repo root, but MUST only clear membership of a folder the
lifecycle itself manages — a folder the user filed the worktree into by hand
is never touched. Folder bookkeeping MUST be best-effort (a DB failure never
fails a merge), MUST never file or remove the home/main checkout, and MUST
honor the per-repo `[workspace.<slug>.merge_queue]` overlay. Diagnostics for
failed bookkeeping (terminal warnings, the `thegn land` degraded line) MUST
neutralize control characters and bound the rendered error, because the error
can embed an untrusted repo or worktree path; cleanup audit events MUST record
worktree paths escaped (debug-quoted) so the identity is kept but terminal
instructions are not. With
`organize_folders = false` the whole lifecycle SHALL be inert.

#### Scenario: Enqueue files into the queued folder

- **WHEN** a worktree branch is enqueued with `organize_folders = true`
- **THEN** its worktree is filed into the `queued_folder` sidebar folder
  (created if absent) under its own workspace

#### Scenario: A queue land files into the merged folder

- **WHEN** a drained branch lands cleanly with `on_landed = "move"` or
  `"expire"`
- **THEN** the worktree is re-filed from the queued folder into
  `merged_folder`, and under `expire` it remains a sweep candidate once
  `merged_ttl_secs` elapses

#### Scenario: A zero grace period keeps merged worktrees like move

- **WHEN** `on_landed = "expire"` and `merged_ttl_secs = 0`, and a sweep runs
  on the clock, with `thegn merge sweep --force`, or from the panel's clear
- **THEN** no merged worktree is removed, the same as `on_landed = "move"`;
  the panel's clear removes only the landed rows

#### Scenario: Dequeue leaves user folders alone

- **WHEN** a queued worktree that the user had hand-filed into their own
  folder is removed from the queue
- **THEN** its folder membership is unchanged; only lifecycle-managed folder
  memberships (queued / failed / merged) are cleared by a dequeue

#### Scenario: The master toggle disables everything

- **WHEN** `organize_folders = false` and a branch is enqueued, lands, or
  fails
- **THEN** no folder is created and no worktree is filed or un-filed

### Requirement: A fold-actor land files the worktree into the merged folder

A successful `thegn land` (including the already-in-target no-op) SHALL file
the landed worktree into `merged_folder` when `on_landed` is `move` or
`expire`, and — because `thegn land`'s contract is leave-in-place, it is
routinely invoked from inside the worktree being landed — SHALL also file
rather than remove under the destructive `remove`/`detach` arms. It MUST NOT
remove the worktree or delete the branch under any `on_landed` value. With
`on_landed = "off"` it SHALL clear a lifecycle-managed folder membership
(the stranded-in-"Merging" cleanup) and otherwise leave the worktree where it
is. Because `thegn land` records no queue row, a worktree it files MUST NOT
become an expiry-sweep candidate.

#### Scenario: thegn land moves the worktree to Merged

- **WHEN** `thegn land` CAS-advances the target with the default config
  (`organize_folders = true`, `on_landed = "expire"`)
- **THEN** the worktree is filed into `merged_folder` — not returned to the
  ungrouped repo root — and the worktree directory and branch are left in
  place

#### Scenario: Integration tracking canonicalizes whitespace worktree names

- **WHEN** `thegn land` or `thegn integrate` records an outcome from a
  worktree named `fix login:`
- **THEN** the roster records the outcome under canonical issue id
  `local:fix-login-` and does not report tracking as unavailable

#### Scenario: Destructive on_landed degrades to filing for a land-in-place

- **WHEN** `thegn land` lands a branch with `on_landed = "remove"`
- **THEN** the worktree is filed into `merged_folder` and neither the
  worktree nor the branch is deleted

#### Scenario: A land-in-place is never swept

- **WHEN** a worktree filed into `merged_folder` by `thegn land` passes
  `merged_ttl_secs` in age
- **THEN** the expiry sweep does not collect it, because only queue-recorded
  `landed` rows are sweep candidates

#### Scenario: A main-checkout alias creates no landed queue row

- **WHEN** `thegn land` succeeds from the main checkout through a relative,
  symlinked, or otherwise non-canonical path
- **THEN** the main checkout remains unregistered, is not filed, and creates no
  landed queue row

### Requirement: Push mode lands locally and pushes origin

When `[merge_queue] remote_mode = "push"`, a remote/provider worktree SHALL
enqueue into its local queue, fold/gate/advance its local target clone, and push
the advanced target to `origin`. A rejected/non-fast-forward push MUST surface
the failure and MUST NOT report the branch landed upstream.

#### Scenario: Push converges through origin

- **WHEN** a conflict-free sprite queue drains in push mode
- **THEN** its local target advances and is pushed to origin

#### Scenario: Rejection is not success

- **WHEN** origin rejects the target update
- **THEN** drain exits with the push reason and origin remains unchanged

### Requirement: Route-to-host writes only the target host queue

When a worktree is off-host and `remote_mode = "route_to_host"`, merge add
SHALL call the target host's control plane using the host-canonical worktree ID
and SHALL create the row only in the host-owned queue with the registered
remote location. Missing/unreachable endpoint, invalid authorization, unknown
worktree, stale location, or remote branch failure MUST be explicit and MUST
NOT fall back to a sprite-local row. On-host worktrees remain local.

#### Scenario: A true remote enqueue is host-owned

- **WHEN** merge add runs from a provisioned off-host worktree
- **THEN** only the host DB receives a row containing its remote location

#### Scenario: Forwarding failure has no fallback

- **WHEN** the host endpoint cannot be reached
- **THEN** add fails with recovery guidance and neither DB gains a fallback row

### Requirement: Provisioning supplies least-privilege return credentials

Provider provisioning or user-managed SSH launch SHALL supply a revocable token
scoped only to `MergeAdd` plus the reachable host control URL. For SSH, the
secret SHALL stream off argv into an isolated owner-only per-worktree file;
ownership SHALL bind account, host, connection identity, and worktree. A valid
installed token for the same origin and binding SHALL be reused so opening a
second pane does not invalidate the first. Mismatch or expiry SHALL rotate it
atomically, and provider destroy/recycle or SSH worktree deletion SHALL revoke
it before owner metadata disappears. The secret MUST NOT appear in argv, logs,
DB audit text, transcripts, or generated artifacts, and the endpoint MUST
satisfy the remote control confidentiality policy. A serving-daemon registry
row is live only when its heartbeat is not in the future and is within the
heartbeat freshness window. Rotation progress SHALL persist secret-free
pending, verified, active, and retiring states. On restart, a pending successor
that is authenticated by remote read-back SHALL resume through the normal
retirement lifecycle. A remote credential generation SHALL be staged and
verified before a fenced activation can replace the active generation. The
predecessor SHALL remain reachable until the successor is verified, and an
ambiguous activation SHALL retain enough durable state to finish or roll back
without revoking the only known-good grant. Recovery SHALL bind read-back to
the expected origin, exact `MergeAdd` scope, owner, worktree, and remote
generation, and SHALL preserve storage errors as retryable failures rather than
treating them as invalid credentials.

Cleanup SHALL name the exact remote generation being retired. A stale cleanup
MUST NOT remove a newer generation, and its ledger record and target identity
SHALL remain until fenced removal confirms that generation is gone or provider
teardown confirms the resource is gone. Lifecycle entry points SHALL return
secret-free, generation-scoped status and typed refresh and cleanup outcomes
that distinguish reuse, rotation, recovery, deferral, completed cleanup, and
cleanup requiring retry. SSH credential installation SHALL complete or
fail within 60 seconds. A failed or timed out installation SHALL preserve any
previous grant and revoke the newly minted grant.

#### Scenario: Destroy revokes the sprite token

- **WHEN** the remote worktree/provider environment is destroyed
- **THEN** its return token can no longer enqueue and no broader scope was ever
  granted

#### Scenario: Reopening a user-managed SSH worktree preserves live panes

- **WHEN** another pane opens for an SSH worktree whose installed credential is
  still valid for the same origin, account/host, and worktree
- **THEN** the credential is reused without exposing it in argv or revoking the
  token already exported by a live pane

#### Scenario: SSH credential reads skip non-UTF-8 login output

- **WHEN** SSH login output contains non-UTF-8 bytes before the credential
  protocol marker and a valid credential payload after it
- **THEN** the credential is parsed and reused, while malformed or non-UTF-8
  credential payloads are rejected

#### Scenario: Restart recovers a published successor

- **WHEN** a process restarts after remote publication but before recording the
  active state
- **THEN** authenticated read-back promotes that successor and the old grant is
  retired only after the successor is verified

#### Scenario: Restart discards an unpublished successor

- **WHEN** a process restarts with a pending successor that is absent from the
  remote credential file
- **THEN** only the successor grant is revoked and the predecessor remains
  usable

#### Scenario: Stale cleanup preserves a successor generation

- **WHEN** cleanup for a retiring generation races with activation of a newer
  generation
- **THEN** the cleanup removes only the retiring generation and retains the
  successor credential and its active status

#### Scenario: SSH credential installation stalls

- **WHEN** the SSH connection or remote filesystem stalls while installing a
  replacement credential
- **THEN** installation fails within 60 seconds, the previous grant remains
  live, and the newly minted grant is revoked

### Requirement: Host enqueue resolves registered remote metadata

The host merge-add handler SHALL resolve target repository membership, current
branch, and remote location from registered DB/provider metadata for a
non-local worktree. It MUST NOT invoke local filesystem or Git operations on
the remote path. Branch lookup failures and stale metadata SHALL fail before a
queue row is committed.

#### Scenario: The remote path is absent on the host

- **WHEN** the registered worktree path exists only in the provider environment
- **THEN** host enqueue uses registered/remote metadata and never stats or runs
  Git against that host-local path

### Requirement: Route-to-host is proven end to end

Tests SHALL use distinct host and remote filesystem paths to enqueue through a
serving host, observe the row only in the host DB, ingest the remote tip during
drain, and verify final disposition. Documentation SHALL cover configuration,
serving/TLS prerequisites, token boundary/recovery, explicit failures, and the
push alternative.

Route credential storage SHALL bind each operation to canonical controller,
remote target, repository and worktree generations. The host lock root and
remote credential root SHALL be private, and publication or deletion SHALL be
conditional on the operation generation. Credential reads and lifecycle locks
SHALL have explicit resource bounds; interrupted locks SHALL be recoverable.

#### Scenario: Identity replacement retires the old slot

- **WHEN** a controller alias resolves to an already-bound controller and
  repository, or a target instance or registered worktree is replaced at the
  same display ID or path
- **THEN** aliases select the same credential slot and replacement generations
  select a new slot
- **AND** the old generation cannot be reused by the replacement

#### Scenario: Stale publication and cleanup are rejected

- **WHEN** a delayed publisher or cleanup reaches the remote root after a
  successor generation has been published
- **THEN** the remote root compares and mutates under one serialized operation
  using the captured generation
- **AND** the stale operation leaves the successor's credential and lock intact

#### Scenario: Interrupted lifecycle operation recovers

- **WHEN** an operation exits or expires while holding a lifecycle lock
- **THEN** a later operation can recover within the configured bound
- **AND** live lock contention remains serialized without deleting or replacing
  the live owner's lock inode

#### Scenario: Credential reads reject substituted entries and overflow

- **WHEN** a credential directory or leaf is replaced by a symlink, FIFO, or
  non-owner-only file, or the credential exceeds its byte limit
- **THEN** both provider and SSH transports reject the entry without following
  it, blocking on it, or capturing output beyond the configured limit

#### Scenario: Full route-to-host lifecycle

- **WHEN** a true remote branch is enqueued and drained through the host
- **THEN** host ownership, remote tip ingestion, gate/advance, and final row
  disposition are verified without a bind-mounted fake-local path

### Requirement: Automatic merge operations require canonical local history

Automatic candidate preparation, fold results and destructive merged-worktree
cleanup SHALL require an admitted local history observation. Admission SHALL
refuse replacement refs, legacy graft metadata, shallow metadata, unsupported
ambient history overrides, unknown metadata and unsupported nonlocal placement.
Admission SHALL NOT alter user refs, configuration or history to obtain proof.

#### Scenario: Replacement history would forge a no-op

- **WHEN** replacement refs make a candidate appear already merged
- **THEN** automatic integration reports infrastructure unavailability
- **AND** it does not publish UpToDate or advance the target

#### Scenario: A callback changes history before its verdict

- **WHEN** a merge, snapshot or gate callback changes observed history
- **THEN** original-identity revalidation refuses continuation
- **AND** an ordinary failure is not published as candidate blame
- **AND** earlier authorized callback side effects may remain without rollback

#### Scenario: Destructive cleanup cannot verify ancestry semantics

- **WHEN** canonical history admission or later revalidation fails
- **THEN** automatic cleanup retains worktree, source refs and queue evidence
- **AND** it reports the refusal rather than a successful collection

#### Scenario: Nonlocal transport lacks canonical-history proof

- **WHEN** an automatic operation targets a remote or provider Git location
- **THEN** it reports unsupported infrastructure before contacting that transport
- **AND** a local repository observation is not substituted for remote authority

#### Scenario: OCI cleanup cannot verify every listed container

- **WHEN** automatic cleanup's OCI inspection returns fewer or more terminated
  container records than requested, or its mount sources cannot be decoded
- **THEN** cleanup refuses collection because ownership could not be verified
- **AND** the worktree and queue evidence are retained

### Requirement: History observation limitations remain explicit

The implementation SHALL retain original admitted identities across callbacks
and SHALL revalidate before publishing no-op or gate evidence and before target
advancement or physical removal. It SHALL NOT claim atomic isolation from an
external same-UID writer or treat a fixed query deadline as a bound on OS calls.

#### Scenario: External writer race remains outside the observation contract

- **WHEN** another process changes and restores history between observations
- **THEN** documentation identifies that race as unproven rather than claiming
  an atomic filesystem or Git transaction

### Requirement: Own private cross-host bundle storage through fetch

The local merge-queue bundle receiver SHALL create an unpredictable private directory and an exclusive regular bundle leaf, retaining their identities until the actual Git fetch completes or fails. Unix directories and leaves SHALL be created with owner-only modes. Windows directories SHALL receive a protected owner-only DACL at creation and retain no-follow handle identity. Existing paths SHALL NOT be adopted or overwritten.

#### Scenario: Existing or path-like hostile leaf cannot be adopted

- **WHEN** an existing regular file, hard link, symbolic link, directory or FIFO occupies a proposed leaf
- **THEN** exclusive creation refuses it without overwriting or blocking on it

#### Scenario: Fetch succeeds or fails

- **WHEN** a private bundle is consumed by the actual Git fetch command
- **THEN** its owner remains alive through command completion and performs checked nonrecursive cleanup on success and failure

### Requirement: Preserve replacements during bundle cleanup

Cleanup SHALL compare retained parent and leaf identities before removing an entry, SHALL remove only the owned leaf and empty owned directory, and SHALL surface cleanup failures on the primary path. Failed construction SHALL retain descriptor custody through fallible post-create work. The implementation SHALL NOT claim an atomic filesystem lease against arbitrary same-user replacement.

#### Scenario: An observed identity changes

- **WHEN** a parent or leaf no longer matches its retained identity
- **THEN** cleanup refuses to delete the replacement and reports the unresolved cleanup

#### Scenario: Writing, flushing or construction fails

- **WHEN** a failure occurs after exclusive creation
- **THEN** the retained descriptor is closed and cleanup checks ownership without recursive removal or pathname-only fallback

### Requirement: Remove verified scratch trees with inaccessible owned directories

Descriptor-relative removal of an owned scratch tree SHALL repair owner access
to an owned child directory before opening or enumerating it. Permission repair
SHALL use the retained parent descriptor without following symlinks, and the
opened child SHALL match the observed device, inode and owner before recursion.
Symlinks SHALL remain leaves, and identity mismatches SHALL refuse removal.

#### Scenario: An owned child directory has no read or search permission

- **WHEN** a verified scratch tree contains a populated owned child directory
  with mode `0444`, `0000` or `0300`
- **THEN** removal repairs access and removes the tree while leaving symlink
  targets outside the tree unchanged

#### Scenario: A child directory changes identity during permission repair

- **WHEN** a child directory no longer matches its observed identity after
  access repair or reopen
- **THEN** removal refuses to recurse into it

### Requirement: Publish only observed final queue outcomes

The system MUST capture queue and registry observations before folding and MUST
persist only final outcome states atomically per row. Observable reassignment,
duplicate contradictory projections, or failed writes MUST NOT trigger lifecycle.

#### Scenario: A failed fold becomes an infrastructure hold

- **WHEN** a prepared fold is held
- **THEN** another connection cannot observe a synthetic queued state during final
  persistence, and the final row clears stale result fields without resetting its
  nomination time or attempt budget.

#### Scenario: Another actor changes the queue during the gate

- **WHEN** the current row differs from the captured pre-fold observation
- **THEN** the delayed outcome refuses without overwriting that actor or applying
  lifecycle to the reassigned worktree.

#### Scenario: Pre-fold observation is unavailable

- **WHEN** observation fails before Git work begins
- **THEN** the Git outcome is reported separately from degraded bookkeeping and no
  fresh post-fold observation authorizes persistence or lifecycle.

### Requirement: Snapshot only selected and confirmed local candidates

Candidate discovery MUST NOT create snapshots. Queue selection and confirmation
MUST precede snapshot mutation. The CLI and UI MUST use the same selected-only
admission and MUST refuse unknown dirty state or changed local Git identity.

#### Scenario: A dirty unqueued worktree exists

- **WHEN** integration selects only queued worktrees with snapshotting enabled
- **THEN** unqueued worktree refs, index and contents remain untouched.

#### Scenario: Dry-run or missing confirmation

- **WHEN** the CLI previews or refuses an unconfirmed noninteractive integration
- **THEN** neither queued nor unqueued worktrees are snapshotted, the queue is
  unchanged, and missing confirmation returns a nonzero exit status.

#### Scenario: Snapshot identity changed

- **WHEN** a selected worktree changes branch, HEAD, repository or placement
- **THEN** snapshot admission refuses instead of resolving a new mutation target.

#### Scenario: An operation is in progress in the worktree

- **WHEN** a selected worktree has `MERGE_HEAD`, `CHERRY_PICK_HEAD` or
  `REVERT_HEAD`, including a clean worktree left by `merge --no-commit -s ours`
  or an operation whose conflicts are resolved and staged
- **THEN** the snapshot refuses and leaves HEAD, the index and the in-progress
  operation untouched rather than committing (and so concluding) it.

#### Scenario: Relative Git backlink identifies the same checkout

- **WHEN** strict snapshot admission reads a relative Git backlink from a
  worktree's administrative directory
- **THEN** it resolves that backlink against the administrative directory and
  accepts it only when it identifies the same checkout.

### Requirement: Preserve exact drain outcome metadata

Drain status transitions SHALL distinguish result OIDs, actual conflict paths
and diagnostics, clearing superseded fields through an explicit replacement
contract. Existing partial-update store semantics SHALL remain unchanged.

#### Scenario: Infrastructure error after a conflict

- **WHEN** a later attempt is held by an infrastructure or canonical-history error
- **THEN** its diagnostic is stored in error_detail and stale conflict paths are cleared
- **AND** no speculative successful result OID is retained

#### Scenario: Progress reaches the panel

- **WHEN** a drain publishes progress with exact metadata
- **THEN** the panel applies those fields without interpreting human prose as paths or OIDs
- **AND** a gate-error-only result is reported as held or failed, not successful emptiness

### Requirement: Isolation refusal stops the current retry

A refused agent isolation admission SHALL terminate the current item's attempt
loop without consuming agent attempts or dispatching an agent.

#### Scenario: Required isolation remains unavailable

- **WHEN** admission returns an infrastructure hold
- **THEN** the drain reports one held/deferred result for that item and returns from its retry loop
- **AND** it neither immediately repeats admission nor blames the branch

#### Scenario: Hold permits later independent drain and next item

- **WHEN** a conflict or red-gate branch receives an isolation infrastructure hold in a multi-item drain
- **THEN** that item stops once without spending its remediation budget and the next selected item is processed
- **AND** a later independent drain can re-enumerate the held row and proceed after admission recovers

#### Scenario: Admitted agent makes no source change

- **WHEN** an admitted fixing-agent attempt returns without repairing the branch
- **THEN** immediate refolding consumes the already-incremented finite local attempt budget
- **AND** no advisory agent exit result refunds attempts or creates an unbudgeted immediate retry

### Requirement: Gate only an exclusively admitted exact local checkout

A nonempty local gate MUST establish supported locking and physical linked-Git
identity before preparation. Admission failures MUST be infrastructure errors,
not branch failures or permission to continue unlocked. A reused gate MUST NOT
recursively purge an unknown path or globally prune registrations for repair.
Gate-owned Git operations and the inherited setup/gate Git environment MUST use
the original objects of pinned OIDs, not mutable replacement objects, without
editing the user's replacement refs or configuration.

#### Scenario: Another gate owns the reusable checkout

- **WHEN** nonblocking lock acquisition reports contention or failure
- **THEN** the request holds without changing checkout HEAD or running its gate.

#### Scenario: Gate path, registration or root repository is substituted

- **WHEN** physical identity or a retained Git association cannot be verified
- **THEN** the request holds and preserves unknown content for explicit inspection.

#### Scenario: Gate-owned worktree adds retain absolute registration paths

- **WHEN** Git is configured with `worktree.useRelativePaths = true` and the
  merge gate creates a private worktree
- **THEN** the gate-owned add writes absolute `.git` and admin `gitdir`
  registrations so strict checkout admission can verify the association.

#### Scenario: Gate-owned Git preparation suppresses repository hooks

- **WHEN** Git has an operator-configured absolute `core.hooksPath` or the
  candidate commit contains hooks under a relative `core.hooksPath`, and gate
  preparation adds a fresh checkout or checks out a reused one
- **THEN** gate-owned Git operations suppress those hooks on the host, including
  preparation for a sealed gate, while configured filters and setup/gate
  commands retain their operator-authorized behavior.

#### Scenario: Failed native preparation remains discoverable

- **WHEN** native gate preparation fails after Git has registered its worktree
- **THEN** the registered path is quarantined and appears in `thegn doctor` so
  the operator can inspect and repair the leftover worktree.

#### Scenario: Setup or gate changes the commit

- **WHEN** a configured command exits successfully but HEAD no longer matches
  the exact requested commit
- **THEN** the result is infrastructure error and cannot authorize target advance.

#### Scenario: Throwaway cleanup is uncertain

- **WHEN** the owned child identity cannot be revalidated after execution
- **THEN** no recursive fallback cleanup is attempted and the path is retained.

### Requirement: Fresh tracked-entry materialization under retained ownership

Before checkout and before gate execution, sparse configuration and hidden index
flags MUST be refused as infrastructure. They MUST NOT be cleared automatically. Read-only
probes MUST share the bounded cleanup/gate capture capacity; inability to complete
a bounded probe MUST NOT be interpreted as safe materialization. Tracked entries
MUST be materialized using a fresh private index populated from the pinned commit,
without replacing the real index. Configured gate filters retain existing operator
authority; cleanup's filter policy MUST NOT be relaxed as a consequence.

#### Scenario: Cached stat metadata hides stale bytes

- **WHEN** ordinary index tags and checkout report no change despite stale bytes
- **THEN** fresh-index materialization restores the parent tracked entries before
  configured setup, preserving ignored/untracked artifacts and the real index.

#### Scenario: Materialization child wait becomes unknown

- **WHEN** the owned blocking child wait returns an error
- **THEN** the process poisons further materialization and retains the entire
  child/workspace/index lease rather than returning a writable checkout to reuse.

This does not claim supervision of detached operator-filter descendants,
recursive submodule preparation or byte-for-byte immutability after authorized
filter/setup transformations. Tracked mtimes may change on every attempt.

### Requirement: One operator transition table for retry, remove and clear

Merge-queue operators SHALL follow the authoritative transition matrix:
claimed rows refuse every operator operation; retry re-queues only held
statuses; remove and clear delete known unclaimed rows. Unknown rows SHALL be
retained and reported as typed conflicts, including during clear. Clear SHALL
remove every known unclaimed row in the repo and report each claimed or unknown
row it keeps. Row identity SHALL remain unique across deletion and re-enqueue,
so a stale operator request cannot act on a replacement row.

#### Scenario: Retry refuses a ready row

- **WHEN** an operator retries an unclaimed row with ready status
- **THEN** the operation is refused and the row remains unchanged

#### Scenario: Retry refuses landed and unknown rows

- **WHEN** an operator retries an unclaimed row with landed or an unrecognised
  status
- **THEN** the operation is refused and the row, including its commit
  provenance, remains unchanged

#### Scenario: Clear removes known unclaimed rows and reports retained rows

- **WHEN** a repo clear encounters one claimed row among unclaimed rows
- **THEN** it removes every known unclaimed row and retains claimed and unknown rows
- **AND** it reports the removed count and each retained worktree with its conflict

#### Scenario: Clear reports progress when a later dequeue fails

- **WHEN** a repo clear removes or retains rows and a later dequeue fails
- **THEN** it reports the removed count, retained claimed rows, and the dequeue
  cause while preserving the cause for control-API error classification

### Requirement: The merge queue is manageable from the panel section

thegn SHALL let a user manage the merge queue from the Work ▸ Merge queue
panel section without leaving the TUI: enqueue the active worktree's branch or
every eligible branch, remove an entry, retry a blocked (deferred /
gate-failed / needs-human) entry, land a `ready` entry, clear landed entries,
and drain the queue. Every mutation MUST run off the event loop and report its
outcome to the user (toast or status line). The section MUST be reachable via a
default keybinding and the command palette, and its rows MUST be cursor-
addressable so per-row actions target the selected entry.
When a landed row has a nonzero merged-worktree grace period, the section MUST
show its remaining expiry time (or `due`) in compact widths and in the selected
row's Full detail.

#### Scenario: Enqueueing from the section

- **WHEN** the user presses `a` (or `A`) in the Merge queue section
- **THEN** the active worktree's branch (or every eligible worktree branch) is
  recorded as `queued` and the row appears without waiting for a periodic
  refresh

#### Scenario: Retrying a blocked row

- **WHEN** the user presses `r` on a saved row with a non-empty target branch
  and status `deferred`, `gate_failed`, or `needs_human`
- **THEN** the entry is re-queued (status reset to `queued`, failure details
  cleared) for the next drain

#### Scenario: Retry refuses a projected or incomplete held row

- **WHEN** the displayed held row is only a live projection and has not been
  saved, or its saved target branch is empty
- **THEN** the panel does not create or overwrite a queue row
- **AND** a projected row reports that it is still loading or was removed and
  asks the user to refresh
- **AND** a saved row with no target branch explains that its queue record must
  be repaired or removed before retrying

#### Scenario: Landing a ready row

- **WHEN** the user presses `l` on a row whose status is `ready`
- **THEN** the branch is landed through the same fold/gate/CAS core as
  `merge land` and the row records the outcome; on any other status the key
  explains itself instead of acting

#### Scenario: Clear confirmation accounts for repo-specific sweep policy

- **WHEN** the user starts clearing landed rows in the panel
- **THEN** the prompt states that repo policy controls worktree sweeping,
  regardless of whether the global or repo-specific policy enables expiry

### Requirement: An in-app drain streams live status transitions

thegn SHALL run the full agent-driven queue drain (the same driver as
`merge drain`, including headless-agent conflict handoff) from inside the TUI,
off the event loop. Every per-branch status transition SHALL be streamed back
to the loop and painted on the next frame by patching the panel's queue row in
place — the user MUST NOT have to wait for the periodic model refresh to see
`folding`, `agent_running`, or a settled state. The batch fold and the queue
drain SHALL be mutually exclusive (they advance the same target ref), and a
second dispatch while one is running MUST be refused with an explanation.

#### Scenario: Watching a drain live

- **WHEN** the user triggers a drain (section `D`, the `merge-drain` palette
  action, or a bound chord) with queued branches present
- **THEN** each branch's row transitions visibly through the driver's states as
  they happen, and a summary toast reports landed/ready/deferred/needs-human
  counts when the drain completes

#### Scenario: Drain refused while one is inflight

- **WHEN** the user triggers a drain or batch fold while either is already
  running
- **THEN** the dispatch is refused with an "already integrating" notice and no
  second driver starts

#### Scenario: Worker panic releases the in-app drain lock

- **WHEN** an in-app land or drain worker ends unexpectedly before reporting
  its result
- **THEN** it reports a worker failure so a later land, drain, or batch fold
  can run

### Requirement: Queue state is visible outside the section

thegn SHALL surface merge-queue state ambiently: a statusbar chip that is
red when any entry is blocked (deferred / gate-failed / needs-human), amber
while the queue is working (folding / verifying / agent running), and quietly
dim when entries are merely queued or held at ready — silent only when the
queue is empty. The chip's overlay SHALL list the entries with per-row actions
(focus the entry's worktree; open the panel section). Worktree rows in the
sidebar SHALL carry a merge-queue status chip on their detail line. Settled
transitions SHALL be routed as notifications — `queue_landed` (info),
`queue_ready` (notice), and `queue_needs_human` (alert) — through the standard
routing rules so they toast, sound, and land in the inbox per the user's
configuration.

#### Scenario: An idle queue is still discoverable

- **WHEN** branches are queued but nothing is running or failing
- **THEN** the statusbar shows a quiet dim `MQ` chip (instead of nothing), and
  activating it opens the queue overlay

#### Scenario: The agent gives up

- **WHEN** a drain marks a branch `needs_human`
- **THEN** the statusbar chip turns red, the branch's sidebar row shows the ✋
  chip, and a `queue_needs_human` alert notification is recorded (toast/sound
  per routing rules) with a bounded, single-line diagnostic. A host-run gate
  result in the notice retains the `untrusted: ran on host, not isolated` label.

#### Scenario: A persistence notice can be raised again after it is read

- **WHEN** a CLI or TUI drain reports the same persistence failure after its
  earlier inbox notice was read
- **THEN** the failure is recorded as a new unread inbox notice

#### Scenario: Distinct unread persistence messages remain distinct

- **WHEN** two persistence failures have messages where one is a prefix of the other
- **THEN** each exact message is recorded once while unread, and reading one allows
  that exact message to be recorded again

### Requirement: Only target advancement authorizes a landed outcome

The system MUST distinguish prepared fold objects from successfully CAS-landed
commits. Failed or unadvanced folds MUST NOT trigger landed bookkeeping, lifecycle
cleanup, success messages, or automatic expiry sweeps.

#### Scenario: Gate fails before target advancement

- **WHEN** the union gate fails or cannot run
- **THEN** the target and candidate worktrees remain intact, the CLI fails, and
  bounded phase-tagged diagnostics are retained without unsupported branch blame.

#### Scenario: Base is already red

- **WHEN** a red union is bisected and the base gate fails
- **THEN** no candidate is classified as an offender.

#### Scenario: Manual integration versus automatic readiness

- **WHEN** automatic landing is disabled
- **THEN** automatic attempts remain Ready while explicit manual integration can
  land only after a successful gate and target CAS.

### Requirement: Every landing is gated or attestation-bound

Every merge-queue landing door MUST run the configured gate on the exact folded
tip before target CAS. A missing gate command or `gate_on = false` MUST hold the
landing unless the explicit trusted-land path proves an attestation matches the
source commit and current target tip, and the fold preserves the attested tree.
The drain MUST pin the verified source tip through gate execution and landing;
any source movement MUST refuse the landing. Any attestation-based skip MUST be
labelled in user-visible output and retained in the audit record.

#### Scenario: Gate disabled without a matching attestation

- **WHEN** any landing door is asked to land with no active gate and no matching
  trusted attestation
- **THEN** the target remains unchanged and the caller receives a gate refusal

#### Scenario: Source tip moves after verification

- **WHEN** the verified source tip moves before the target CAS
- **THEN** the target remains unchanged and the landing is refused

#### Scenario: Trusted gate skip matches the current source and target

- **WHEN** an explicit trusted-land request has a commit- and target-bound
  attestation whose tree is preserved by the fold
- **THEN** the gate may be skipped and the output and audit trail identify the
  attestation used

### Requirement: Queued local branch identity is fenced through drain and lifecycle

When a local branch is enqueued, the queue SHALL atomically retain the
worktree-root, repository common-directory, and linked-worktree administrative
directory physical identities, their canonical paths, the full branch ref, and
candidate commit OID alongside the row. Enqueue SHALL refuse an unregistered,
aliased, detached, or internally inconsistent checkout, and SHALL recheck the
ref and physical identities across capture so concurrent changes write no row.
Under the row's active
claim generation, the drain SHALL re-read and compare this identity before each
fold and immediately before each fixer dispatch. A local path MUST be the
registered linked worktree captured at enqueue, currently on the queued full
branch ref at the expected candidate OID. Detached HEAD, branch changes,
registration replacement, repository replacement, path aliases, missing paths,
branch deletion, or an unexpected ref update SHALL create a typed identity hold
without dispatching an agent or consuming an attempt. The fixer SHALL never
switch or repair worktree identity. After the fixer exits, the drain SHALL
validate the same repository/worktree registration and branch before adopting
its resulting candidate, and SHALL write that candidate only if the active claim
generation and previous candidate pair still match. A branch fast-forward or
rewrite outside the claimed fixer SHALL remain held until explicit re-enqueue,
including on a retry of a held row; retry alone SHALL preserve the candidate
pin. Cross-host routing SHALL continue to use registered location metadata
without probing remote paths on the local host.

#### Scenario: A queued worktree changes identity before fixer dispatch

- **WHEN** the linked worktree is switched, detached, removed and recreated, or
  its repository/ref identity changes after enqueue
- **THEN** the drain records an identity hold, leaves the attempt budget
  unchanged, and does not launch the fixer

#### Scenario: A fixer changes the checkout identity

- **WHEN** a fixer exits with a replaced registration or a checkout that is no
  longer on the queued branch
- **THEN** the drain records an identity hold and does not fold the changed
  checkout

#### Scenario: A fixer result is recorded against the active claim and old candidate

- **WHEN** the fixer produces a verified commit on the captured checkout and
  the same claim generation still owns the previous candidate
- **THEN** the candidate advances to that commit before the next fold, while a
  stale claim or changed candidate cannot adopt it

#### Scenario: Retry preserves the candidate pin and the next drain holds moved tips

- **WHEN** an operator retries a held row after its branch fast-forwards or is
  rewritten outside the fixer
- **THEN** retry re-arms the row with its saved candidate pin, and the next drain
  holds it without spending an attempt until `merge add` captures the intended tip

#### Scenario: Lifecycle action uses an aliased or changed checkout path

- **WHEN** an automatic lifecycle action is about to file, unfile, detach, or
  remove a queued worktree whose pinned identity no longer matches
- **THEN** it refuses the action and retains the checkout and its evidence

### Requirement: Merge-guard hook installs only with consent

The system MUST NOT create or modify a repository's `pre-merge-commit` hook
without an owner "yes" recorded for that repository. Startup MUST NOT ask for
consent on the raw terminal; without recorded consent, hooks remain untouched
until the owner explicitly records a choice in the repository's common git dir. A
non-interactive start with no recorded answer MUST leave the hooks untouched.
A guard hook of ours already installed MAY keep being refreshed.
When a foreign hook occupies the installation slot and `.thegn-orig` already
preserves a different foreign hook, startup MUST preserve both files and skip
installation. The installer MUST NOT write through, create, or change the
permissions of a symlink target: it MUST atomically replace a symlinked slot or
`.thegn-orig` with a regular executable staged inside the hooks directory,
setting permissions before replacement, and MUST preserve a foreign hook
displaced from a symlink slot byte-for-byte as a regular executable backup.
`thegn doctor` MUST report this collision and explain that the
owner can combine both hooks' behavior into one executable before restarting.

#### Scenario: First interactive start in a repo

- **WHEN** thegn starts interactively in a repo with no recorded answer
- **THEN** it starts the TUI without a raw-terminal consent prompt and does not
  install or modify hooks

#### Scenario: Declined or non-interactive

- **WHEN** the recorded answer is no, or the start is non-interactive without an answer
- **THEN** the hooks directory is not modified

#### Scenario: Two distinct foreign hooks need preserving

- **WHEN** different foreign hooks occupy `pre-merge-commit` and
  `pre-merge-commit.thegn-orig`
- **THEN** startup leaves both hooks untouched and skips guard installation
- **AND** `thegn doctor` reports the collision and explains how to preserve
  both hooks' behavior before restarting

#### Scenario: A symlinked hook slot or backup is handled safely

- **WHEN** `pre-merge-commit` links to a user script or to `.thegn-orig`, or
  `.thegn-orig` is a symlink (including a dangling one)
- **THEN** startup preserves any displaced foreign hook as a regular executable
  backup and atomically replaces the link without creating, overwriting, or
  changing permissions on its target
- **AND** a `.thegn-orig` link to a different foreign hook still leaves both
  hooks untouched and skips installation
