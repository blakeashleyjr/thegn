# pr-queue Specification

## Purpose

TBD - created by archiving change add-watched-pr-comment-tasks. Update Purpose after archive.

## Requirements

### Requirement: Explicit review watches derive durable per-thread tasks

On the existing off-loop PR-queue refresh cadence, thegn SHALL derive review
tasks only for a durable, explicitly queued pull-request row whose resolved
`watch` contains `review`. It SHALL consume THE-27's last complete
`PrReviewSnapshot` model and SHALL perform source-key, revision, prompt, and
transition derivation in substrate-free core code. The feature MUST NOT add an
all-PR watcher, automatic watch default, second timer, `review_trigger`,
PR-wide unresolved-comments blocker, or per-PR thread fingerprint. A transient
conversation or diff fetch failure MUST preserve the previous cache and roster
rather than treating missing data as resolution.

When a provider supplies no review threads, a PR-level `CHANGES_REQUESTED`
review with a body SHALL remain actionable until the same known reviewer later
approves or dismisses it. A different reviewer's approval SHALL NOT withdraw
that request. If the provider reports that more review pages exist, fallback
work SHALL remain unchanged until the review history is complete.

#### Scenario: An explicitly watched row produces thread tasks

- **WHEN** an explicitly queued pull request has `review` in its resolved watch
  list and a successful complete snapshot contains two unresolved provider
  threads
- **THEN** thegn reconciles two durable review tasks on the existing queue
  worker and schedules no additional timer

#### Scenario: Review data is not fetched for an unwatched row

- **WHEN** a queued pull request's resolved watch list does not contain
  `review`
- **THEN** thegn does not deep-fetch review data or derive review tasks for that
  row

#### Scenario: A transient fetch cannot erase work

- **WHEN** a watched row already has a durable review task and the next review
  fetch fails
- **THEN** the prior snapshot and task remain unchanged and unresolved

#### Scenario: A same-reviewer approval resolves PR-level fallback work

- **WHEN** a PR has no provider review threads, a reviewer with a known login
  later approves after requesting changes, and a PR-level fallback task exists
- **THEN** the fallback request is no longer actionable and its existing task
  resolves

#### Scenario: Another reviewer's approval preserves the fallback request

- **WHEN** a PR has no provider review threads and a different reviewer
  approves after a reviewer with a known login requested changes
- **THEN** the original request remains actionable and its fallback task stays
  unresolved

#### Scenario: An incomplete review page preserves fallback work

- **WHEN** the provider reports another review page after a change request and
  a PR-level fallback task already exists
- **THEN** thegn leaves that task unchanged until it can inspect the complete
  review history

### Requirement: Thread identity deduplicates and revisions update in place

thegn SHALL create at most one active roster task for each canonical
forge-host/repository/pull-request/provider-thread identity. Legacy rows whose
host cannot be established SHALL not be resolved by another host's snapshot.
It SHALL compute a bounded deterministic revision from that thread's current
snapshot, SHALL make
an unchanged revision a no-op, and SHALL revise the same durable row when its
anchor or comments change. A new revision SHALL requeue terminal or
human-parked work while retaining the admission state of a running task. A
provider thread observed resolved SHALL transition its existing task to done
and record the resolved thread's revision and observation time, so an older
unresolved snapshot cannot reopen the task and a later un-resolve with no new
comment and the same head requeues it. A complete thread list SHALL require a
present, valid node list and an explicit no-next-page result. When a provider
reports that complete list, a task of that pull request whose thread is absent
SHALL transition to done; an incomplete or unknown list SHALL leave such tasks
unchanged. When a running task's thread returns to the
revision the run is working on, a different pending revision SHALL be
discarded rather than promoted when the run ends. A long thread's revision
SHALL cover its newest comments and comment IDs, so an edit or delete-plus-add
past the first window still revises the task.

Each create/revision SHALL capture the current configured `[pr_queue] agent`
role and resolved review prompt, using `TaskKind::PrReview` validation and
THE-27's bounded thread formatter. The stored prompt SHALL stay within 48 KiB
of UTF-8 bytes: remote metadata SHALL be bounded before interpolation, the
formatter's balanced feedback and thread location plus the template's trailing
rules SHALL remain intact, and an oversized template expansion SHALL omit or
close data frames rather than expose partial framing. Only after the upsert is
durable, thegn SHALL emit a bounded event named `pr.thread_unresolved`
containing the source key, source revision, PR/thread identity, anchor, head,
role, prompt, and worktree.

#### Scenario: A reply revises one task rather than duplicating it

- **WHEN** another comment is added to an unresolved provider thread that
  already has a roster task
- **THEN** its source revision and bounded prompt are updated on the same task
  id, the task becomes queued if it was parked, and no second source row is
  created

#### Scenario: Oversized remote review text stays bounded and framed

- **WHEN** multibyte PR metadata and review comments, or an oversized custom
  prompt template, expand the rendered review prompt past 48 KiB of UTF-8 bytes
- **THEN** the stored and emitted prompt stays within 48 KiB, metadata is
  bounded before interpolation, the thread location and trailing rules survive,
  and every review data frame remains balanced

#### Scenario: A reopened thread is re-tasked

- **WHEN** a thread observed resolved, whose task became done, is un-resolved
  with no new comment and the same PR head
- **THEN** the same task id returns to queued

#### Scenario: A thread missing from a complete snapshot

- **WHEN** the provider reports every review thread and an earlier thread with
  an active task is no longer among them
- **THEN** that task transitions to done; a truncated list leaves it unchanged

#### Scenario: An unchanged snapshot is idempotent

- **WHEN** two successful refreshes contain the same thread snapshot
- **THEN** the second reconciliation writes no revision and emits no duplicate
  `pr.thread_unresolved` event

#### Scenario: Current role and prompt are captured

- **WHEN** a new or revised thread is reconciled after the repository's queue
  role or review prompt changes
- **THEN** that task and event carry the currently resolved role and bounded
  rendered prompt

### Requirement: Handling a review task is explicit and push-verified

thegn SHALL expose the same TUI-only `pr-review-task-handle` behavior through
panel key `h` on a queued thread row and the command palette. Refresh SHALL only
create or revise durable tasks and MUST NOT automatically launch their agents.
Handling SHALL run off the event loop using the saved prompt, exact configured
role/command with no default-role fallback, and the existing PR-queue sandbox
floor and timeout.

Agent exit MUST be advisory. Before resolving a thread, thegn SHALL establish
all of the following: the provider head matched the task baseline before launch;
the task revision remained unchanged; the provider head moved from that
baseline; the moved provider head exactly equals the task worktree's local
HEAD; and a fresh provider conversation still reports the same thread
unresolved. A failed condition SHALL leave the provider thread unresolved and
park the task for a human.
An unsupported headless platform SHALL expose the typed
`unsupported_headless_platform` hold and reason while leaving the task queued,
with no claim or attempt consumed.

#### Scenario: Unsupported platform preserves a queued review task

- **WHEN** a user handles a queued task on a platform without the headless runner
- **THEN** the action result and status view expose `unsupported_headless_platform` and its reason
- **AND** the task remains queued without a claim or consumed attempt

#### Scenario: A verified push can advance to provider resolution

- **WHEN** a user handles a queued task, its agent pushes a new head that
  exactly matches the task worktree, the task revision is unchanged, and the
  provider still reports the thread unresolved
- **THEN** thegn may invoke the provider's review-thread reply/resolve operation
  and records the task done only after resolution succeeds

#### Scenario: Agent exit without a verified push is not completion

- **WHEN** the selected agent exits but the provider head did not move or does
  not match the task worktree's local HEAD
- **THEN** thegn leaves the review thread unresolved and parks the task for a
  human

#### Scenario: A concurrent revision is requeued

- **WHEN** polling revises the same task while its agent is running
- **THEN** the old invocation cannot resolve the newer feedback and the latest
  revision is queued for another explicit handle

### Requirement: Review-thread resolution is capability-gated and audited

The forge seam SHALL advertise an optional object-safe
`resolve_review_thread` operation that posts a bounded audit reply and resolves
the identified thread as one semantic provider action. Providers that do not
implement it SHALL report unsupported. Unsupported, unauthenticated,
not-configured, stale, offline, or rate-limited outcomes MUST NOT be represented
as resolved; the task SHALL wait for a human, with durable retry cooldown where
the failure is transient.

thegn SHALL record once-keyed notification audit for task creation/revision,
successful resolution, and needs-human outcomes. This feature SHALL NOT add a
CLI verb or completion slot, control schema/route, capability-catalog entry,
gRPC/MCP operation, or plugin call.

#### Scenario: Unsupported resolution remains human work

- **WHEN** a verified agent push reaches a forge provider that does not support
  `resolve_review_thread`
- **THEN** the provider thread remains unresolved, the task is parked for a
  human, and the failure is recorded without an automatic retry loop

#### Scenario: Rate limiting preserves remote truth

- **WHEN** the provider rate-limits the post-agent thread recheck or resolution
- **THEN** the thread remains unresolved, the task records a durable cooldown
  and needs-human audit, and polling does not claim completion

#### Scenario: Successful resolution is auditable

- **WHEN** the provider confirms reply/resolution after every verified-push
  condition passes
- **THEN** the roster task becomes done and a once-keyed resolved notification
  records the thread, source revision, and verified head

### Requirement: Pull requests can be assigned to a per-repo PR queue

thegn SHALL let a user assign pull requests to a per-repo queue, both by naming a
worktree (resolving the PR opened from its branch) and by PR number for a pull
request with no local checkout, and SHALL let them list, remove, and clear
entries. An entry MUST be recorded against the repository and PR number rather
than a worktree path, so a queued PR without a checkout is representable, and the
queue MUST survive across invocations.

An admission refusal from the shared PR-agent safety policy SHALL be stored on
the queue row as its typed reason plus the head it was observed at. The CLI JSON
row, the CLI text row, and the sidebar section SHALL expose that reason and SHALL
still expose it after a restart. A later agent admission, a new observed head, or
a re-queue SHALL clear the prior refusal.

#### Scenario: A refusal is still readable after a restart

- **WHEN** an agent admission is refused and thegn is restarted before anything
  else moves the pull request's head
- **THEN** the row still reports the typed refusal and its detail

#### Scenario: A stale refusal cannot outlive its head

- **WHEN** the pull request's head advances past the head a refusal was recorded
  against
- **THEN** the row no longer reports that refusal

#### Scenario: Queueing the current worktree's pull request

- **WHEN** a user runs `pr queue add` inside a worktree whose branch has an open
  pull request
- **THEN** that pull request is recorded in the repo's queue with a `watching`
  status and the worktree it was queued from

#### Scenario: Queueing a pull request with no local checkout

- **WHEN** a user runs `pr queue add --pr <number>`
- **THEN** the pull request is queued with no worktree recorded

#### Scenario: Removing and clearing entries

- **WHEN** a user runs `pr queue rm <number>` or `pr queue clear`
- **THEN** the named entry (or every entry for the repo) is removed

#### Scenario: Sidebar removal and clear feedback

- **WHEN** a user presses `x` to remove a row or confirms `c` to clear the
  sidebar queue
- **THEN** the completed operation or its refusal is reported in both the
  status line and a toast

Rebinding a row's verified identity or checkout SHALL require the explicit
`pr queue rebind` command.

#### Scenario: Re-adding with a changed checkout is refused

- **WHEN** a user adds a queued PR whose bound checkout has changed
- **THEN** the add is refused and directs the user to `pr queue rebind --pr <number>`

#### Scenario: A verified duplicate legacy row is dropped during full migration

- **WHEN** a full migration finds both a legacy `{root}#{number}` row and an
  identity-keyed row verified to belong to the same repository and pull request
  (an older build wrote the legacy row under the allow-old-build override)
- **THEN** the legacy row is removed, the identity-keyed row is kept unchanged,
  and the database opens instead of failing on the key collision

If the identity-key collision belongs to a different repository or pull
request, the legacy row SHALL remain under its legacy key with `needs_human`
status and collision detail.

### Requirement: Queued pull requests are polled and classified off the event loop

thegn SHALL refresh each queued pull request's remote state on a bounded
interval and whenever a push is observed, and SHALL classify what is blocking it
— draft, failing checks, conflict with the base, requested changes, or awaiting
review. Refresh MUST run off the event loop and pulse the terminal waker,
preserving the idle-CPU invariant, and MUST be skipped entirely while the feature
is disabled or the session is offline. A fetch failure MUST back off and leave
the last known classification intact rather than recording a false blocker.

#### Scenario: A red check run blocks the pull request

- **WHEN** a queued pull request's check rollup contains a failure
- **THEN** the entry is classified as blocked on CI with the failing check named

#### Scenario: A pull request behind its base is a conflict

- **WHEN** a queued pull request reports a dirty or behind merge state
- **THEN** the entry is classified as blocked on a conflict with the base

#### Scenario: A fetch failure does not fabricate a blocker

- **WHEN** the forge cannot be reached while refreshing a queued pull request
- **THEN** the entry keeps its previous status, the failure is recorded as a note,
  and the next attempt is backed off

### Requirement: Blockers can be handed to a configurable headless agent

When an agent is configured and the blocker's kind is one the user has enabled,
thegn SHALL dispatch a headless agent in that pull request's worktree with a
prompt describing the blocker, then re-evaluate. It SHALL retry up to the
configured attempt budget and mark the entry as needing a human beyond it. The
agent MUST NOT merge the pull request — thegn or the forge performs the merge —
and thegn MUST NOT dispatch an agent for a pull request the user did not author
while `own_prs_only` is set, nor for an entry with no worktree to work in.
While an agent runs, thegn SHALL renew its durable lease before expiry. If
database contention prevents renewal before expiry, the dispatcher SHALL stop
the agent, and a delayed renewal SHALL NOT revive the expired lease.

When the shared headless runner is unsupported, PR conflict and failed-CI
dispatches and automatic or human-triggered CI autofix SHALL report the typed
`unsupported_headless_platform` hold. PR queue rows SHALL expose the code in
JSON, CLI text and the sidebar; CI autofix action results and notifications
SHALL expose the same code. These holds SHALL preserve the blocker status and
consume no CI rerun reservation, candidate claim or agent attempt.
Machine-readable `overview.get`, `notifications.list`, and
`pr queue drain --json` replies SHALL carry the code in a dedicated field. The
code SHALL come from trusted hold state, not from forge-supplied check names or
job names in display text.

Where config names `[pr_queue] agent_isolation_floor` or
`agent_on_floor_miss`, production admission SHALL reject unknown values. A
tolerant load that skips admission SHALL warn and fail closed: an unknown floor
becomes `guest-kernel`, the strictest class, and an unknown miss policy becomes
`fail`. In a per-repo PR-queue overlay, an absent key or an explicit `null`
inherits the base policy, while a present unknown string fails closed the same
way. Known spellings, including an explicit `off` floor or `degrade` miss
policy, remain honoured.

#### Scenario: Unsupported PR dispatch is held before queue accounting

- **WHEN** a PR conflict or failed-CI dispatch needs a headless agent on an
  unsupported platform
- **THEN** the row reports `unsupported_headless_platform` with its matching
  blocker status, without reserving a CI rerun, claiming the PR, or spending an
  agent attempt

#### Scenario: Unsupported CI autofix reports its capability hold

- **WHEN** automatic or human-triggered CI autofix reaches the headless handoff
  on an unsupported platform
- **THEN** it reports `unsupported_headless_platform` and leaves the candidate
  unclaimed with no agent attempt spent

#### Scenario: The agent fixes a red build and the pull request goes green

- **WHEN** a queued pull request is blocked on CI, an agent is configured, and the
  agent pushes a fix
- **THEN** the next refresh sees green checks and the entry leaves the blocked state

#### Scenario: Unknown PR-agent floor and miss policy fail closed

- **WHEN** a tolerant load sets `agent_isolation_floor` to an unknown value
  such as `"shared_kernel"`, or `agent_on_floor_miss` to an unknown value such
  as `"warn"`, in the global block or a per-repo overlay
- **THEN** it warns and uses `guest-kernel` for the floor and `fail` for the
  miss policy, never the enum defaults `off` and `degrade`

#### Scenario: A null or absent overlay floor inherits the base policy

- **WHEN** a per-repo `[project.<slug>.pr_queue]` overlay omits the floor or
  miss policy, or sets it to `null`
- **THEN** the base `[pr_queue]` floor and miss policy remain in force

#### Scenario: An entry with no worktree cannot be fixed by an agent

- **WHEN** a blocked entry has no local worktree recorded
- **THEN** it is marked as needing a human, naming the missing checkout as the
  reason, and no agent is dispatched

#### Scenario: Someone else's pull request is watched but never written to

- **WHEN** a queued pull request was authored by another user and `own_prs_only`
  is enabled
- **THEN** its state is tracked and displayed but no agent is dispatched

#### Scenario: The attempt budget refills when the branch moves and is not held

- **WHEN** a new commit that thegn did not create appears on a queued pull
  request's head and `pause_on_foreign_push` is disabled
- **THEN** its agent attempt budget is reset so a long-lived pull request is not
  permanently stuck

#### Scenario: Database contention cannot extend an expired agent lease

- **WHEN** a database writer holds the write lock through a running agent's
  lease expiry
- **THEN** the dispatcher stops the agent by expiry and releasing the lock
  cannot renew that expired lease

#### Scenario: A held foreign push preserves the attempt budget

- **WHEN** a new commit that thegn did not create appears on a queued pull
  request's head and `pause_on_foreign_push` is enabled
- **THEN** the entry is held for a human with its existing agent attempt budget
  unchanged

### Requirement: A green pull request is merged under the forge's own rules

thegn SHALL treat a queued pull request as ready only when it is not a draft, has
no failing checks, and — when approval is required — carries an approving review
decision. By default thegn SHALL delegate the merge to the forge's auto-merge so
branch protection, required reviews, and any server-side merge queue remain
authoritative; it SHALL merge directly only when explicitly configured to, and
SHALL never merge when configured to stop at ready.

#### Scenario: A ready pull request is handed to the forge's auto-merge

- **WHEN** a queued pull request becomes ready and `merge_mode` is `auto_merge`
- **THEN** thegn enables auto-merge on it and records the entry as ready, leaving
  the merge itself to the forge

#### Scenario: Direct merge only on request

- **WHEN** the same pull request becomes ready and `merge_mode` is `thegn`
- **THEN** thegn merges it with the configured method

#### Scenario: Production admission refuses an unknown merge mode

- **WHEN** admitted config sets `merge_mode` to a value thegn does not recognise
  (for example `"readyy"`)
- **THEN** config admission refuses the value before PR queue behavior runs

#### Scenario: A tolerant load never enables a merge for an unknown mode

- **WHEN** a tolerant deserialization sets `merge_mode` to a value thegn does
  not recognise (for example `"readyy"`)
- **THEN** it warns and treats the value as `ready`, so it makes no merge write
  to the forge

#### Scenario: A draft is never merged

- **WHEN** a queued pull request is a draft, even with green checks and an approval
- **THEN** it is not merged and remains blocked as a draft

#### Scenario: Missing approval holds a pull request

- **WHEN** `require_approval` is set and a queued pull request has green checks but
  no approving review
- **THEN** it is not merged and is reported as awaiting review

Every direct or auto-merge SHALL be fenced to the evaluated PR head; a forge
that cannot fence the head SHALL refuse the merge.

The queue SHALL report a server merge-queue acceptance separately from a
pending direct request, an armed auto-merge, an unknown result, and a confirmed
merge. The `merged` JSON field SHALL contain only confirmed completions; the
additive `confirmed` field mirrors it for callers that prefer an explicit name.
UI and inbox merge notifications SHALL likewise report a PR as merged only
after the same PR identity is observed merged at the reviewed head. Pending
requests, armed auto-merge, and server-queue acceptance SHALL remain pending
notifications or status text.

#### Scenario: A head that moved before the merge is not merged

- **WHEN** the PR head changes after evaluation and before the merge
- **THEN** the PR is not merged, the row returns to watching, and thegn reports
  that the head moved before the merge and is refreshing

#### Scenario: A live lease observed during pre-effect re-attestation is not reported as needing a human

- **WHEN** pre-effect re-attestation reads a live PR-agent lease
- **THEN** that merge, CI rerun or agent dispatch is skipped, no status is
  written under the observed live lease, and the pass reports the row as blocked
  with an `agent_running` step rather than `needs_human`

#### Scenario: Server merge queue accepts the reviewed head

- **WHEN** a merge request is accepted and the same PR still reports the
  reviewed head with merge state `QUEUED`
- **THEN** the queue reports it under `queued`, leaves it pending confirmation,
  and does not count it as merged or as a generic direct request

#### Scenario: A follow-up read that omits the PR head is classified by the operation result

- **WHEN** a direct or auto-merge request succeeds and the follow-up read omits
  the PR head (empty `headRefOid`)
- **THEN** the queue reports the direct request as requested or the auto-merge as
  armed, not as stale, queued, or merged
- **WHEN** a direct or auto-merge request is definitively refused and the
  follow-up read omits the PR head
- **THEN** the outcome is reported as rejected
- **WHEN** the operation result is ambiguous and the follow-up read omits the PR
  head
- **THEN** the outcome is reported as unknown
- **WHEN** the follow-up read reports merge state `QUEUED` without reporting
  the reviewed head
- **THEN** the queue does not report server-queue acceptance and classifies the
  request from the operation result
- **WHEN** the follow-up read reports the PR `MERGED` but omits the head, or both
  the expected and observed heads are empty
- **THEN** the outcome is reported as unknown rather than confirmed

#### Scenario: A pull request closed during the merge request is recorded closed

- **WHEN** a direct or auto-merge request returns and the follow-up read of the
  same PR reports it `CLOSED` without a merge
- **THEN** the row is recorded `closed` with "closed on the forge without
  merging", counted as dropped, and not reported as requested, armed, merged, or
  needing a human; `pr merge` reports that the PR is closed and nothing was merged

#### Scenario: A row held for a human mid-pass receives no effect

- **WHEN** another dispatcher moves a queued row to `needs_human` after the pass
  loaded it and before a merge, CI rerun, or agent dispatch
- **THEN** the pre-effect re-attestation refuses the effect, the row stays
  `needs_human`, and the other dispatcher's reason stays in its detail

#### Scenario: Settled rows require explicit re-watch before effects

- **WHEN** a queue pass receives a row already in a settled status
- **THEN** merge, CI rerun, and agent dispatch are refused until a user
  explicitly re-watches the row

#### Scenario: An ambiguous merge result stays unknown

- **WHEN** a merge request may have reached the forge but no matching outcome
  can be read
- **THEN** the queue reports it under `merge_unknown` and does not count it as
  requested or merged

#### Scenario: A pending merge does not send a merged notification

- **WHEN** auto-merge is armed but the PR remains open
- **THEN** the inbox records the ready/pending state without a merged notification

#### Scenario: A confirmed merge sends a merged notification

- **WHEN** a later poll observes the same PR merged at the reviewed head
- **THEN** the inbox records a merged notification for that PR

### Requirement: The PR queue is driven from the CLI and visible in the UI

thegn SHALL expose a `pr queue` command namespace (`add`, `list`, `rm`, `clear`,
`status`, `drain`) honoring the `--json` output convention, and SHALL surface the
queue as a panel section with per-row actions, a statusbar badge, and
notifications for settled transitions. Every surface MUST be inert while the
feature is disabled.

#### Scenario: Draining from the CLI reports each outcome

- **WHEN** a user runs `pr queue drain`
- **THEN** each pull request's outcome is reported and `--json` emits a
  machine-readable summary

#### Scenario: An unreadable local queue is reported as a failure

- **WHEN** a CLI queue operation or host refresh cannot read the local PR queue
- **THEN** the CLI returns an error or the host reports a failed pass, rather
  than treating the queue as empty

#### Scenario: Disabled leaves no surfaces behind

- **WHEN** `[pr_queue] enabled` is false
- **THEN** the command refuses with guidance, no polling occurs, and the panel
  section, badge, and palette actions are hidden

#### Scenario: Adding from the UI honours the repository's queue policy

- **WHEN** a user queues the current worktree's pull request from the UI in a
  repository whose resolved `[pr_queue]` turns the queue off, or whose trusted
  workspace overlay is refused
- **THEN** the UI reports the refusal and queues nothing, as `pr queue add` and
  the daemon's `pr_queue.add` do

#### Scenario: A refresh pass that dies still ends

- **WHEN** a UI refresh pass's worker ends without reporting a result (for
  example, it panics)
- **THEN** the UI receives a failed result and clears its refresh latch, so the
  ticker and a manual refresh can start the next pass

#### Scenario: A failed mutation does not end an active refresh

- **WHEN** a one-shot queue mutation is refused while a refresh pass is in flight
- **THEN** the UI shows an informational refusal toast and keeps the refresh
  latch set until the refresh reports its own terminal result

#### Scenario: A refused re-watch is informational

- **WHEN** a user tries to re-watch a PR that is missing or belongs to another
  repository
- **THEN** the UI shows the refusal in an informational toast and does not report
  the re-watch as successful

#### Scenario: A refresh reports rows that left the queue visibly

- **WHEN** a refresh finds rows that merged or closed on the forge and no other
  outcome
- **THEN** the completion toast shows how many rows left the queue within its
  visible text

### Requirement: Authenticate own-PR handoff authorship

When own-only PR policy is enabled, automatic agent handoffs SHALL require current provider-authenticated author and viewer stable identities for the selected location's repository and PR head. Missing or inconsistent proof SHALL hold without launching an agent or consuming an attempt or candidate claim. Repository namespaces and review-comment authors SHALL NOT substitute for PR authorship.

#### Scenario: Authored organization PR

- **WHEN** current author and viewer IDs match for the selected repository, PR and head
- **THEN** an organization-owned PR passes the ownership gate subject to existing policy gates

#### Scenario: Someone else authored a PR in the viewer's namespace

- **WHEN** the current author ID differs from the authenticated viewer ID
- **THEN** automatic handoff is held regardless of the repository URL owner

#### Scenario: Authority changes during preparation

- **WHEN** author, viewer, provider, repository, PR or head proof changes after preparation starts
- **THEN** revalidation holds before dispatch budget or claim consumption

#### Scenario: Legacy or unsupported ownership evidence

- **WHEN** author evidence is absent, malformed, bot/deleted, partial, or unsupported by the selected provider
- **THEN** own-only handoff remains held with an actionable diagnostic

#### Scenario: Explicit broader policy

- **WHEN** own-only policy is disabled
- **THEN** existing broader handoff policy remains effective without requiring a new GitHub identity proof

#### Scenario: Another owner changes a review task during preparation

- **WHEN** a preclaim identity or preparation gate holds
- **THEN** the stale invocation returns its diagnostic without updating or reparking the current durable task row

#### Scenario: Interactive review falls back to a headless agent

- **WHEN** a review handoff selects the headless fallback with own-only policy enabled
- **THEN** a blocking worker verifies the selected worktree, repository URL, PR number, branch and head through shared fresh authorship admission before sandbox preparation, and revalidates before launch
- **AND** unavailable or changed evidence holds without starting an agent or modifying a durable claim or attempt count

#### Scenario: Review feedback is pasted into an existing agent pane

- **WHEN** the handoff selects an existing live agent pane
- **THEN** feedback remains pasted without submission under the existing interactive behavior

#### Scenario: Unsupported headless review handoff

- **WHEN** the selected headless runner reports an unsupported platform
- **THEN** the TUI exposes the `unsupported_headless_platform` code and human-readable reason
- **AND** proof preparation and agent launch do not run
