# Design — issue-triggered agent dispatch

## Shape and ownership

Treat tracker events as requests to begin a durable dispatch, not as
instructions to execute. A source adapter authenticates and normalizes an
event. The admission service resolves repository and policy, checks actor and
resource authority, and atomically records the event and run. The Lead asks
for permitted actions through its scoped control surface. Thegn creates the
worktree and dispatch record, invokes the configured agent, routes requested
builds/tests, and applies the approved tracker and forge effects.

The state machine and journal own progress across restarts. The Lead may
interpret an issue and choose among configured actions, but cannot bypass
admission, fabricate a provider identity, or advance a stage by claiming it
finished. Keep the existing operator-driven issue dispatch usable without the
Lead and without automatic trigger intake.

## Trigger delivery: local polling and headless webhooks

Use the existing provider polling/cache path for local interactive mode. The
local process evaluates eligible changes after a completed refresh, records a
stable provider/account/item/event identity, and admits work through the same
deduplication boundary as manual issue selection. The idle event loop gains no
timer or blocking I/O; provider requests, journal operations, and dispatch
work run off-loop and notify the UI through its existing channel and waker.

For unattended operation while user devices are offline, allow a reachable
headless daemon to accept provider webhooks. Webhook endpoints are disabled by
default, require provider signature verification (or an equivalent
credential-bound verification supported by that provider), enforce timestamp,
body-size, and replay limits, and persist an authenticated envelope before
acknowledging receipt. The durable inbox feeds the same admission service as
polling. Polling remains a reconciliation path for missed or reordered
webhooks. Do not create a per-agent listener or require the Lead to stay
resident for accepted work to survive.

At-least-once delivery is expected. A unique source event key plus canonical
provider/account/item identity prevents duplicate runs; provider updates that
are not new trigger events update the current projection. If a provider lacks
webhooks, polling is its supported path. The UI's manual “dispatch” action
creates an explicit user-origin event and joins the same journal after
confirmation.

## Mapping and agent policy

Resolve repository by exact configured tracker-account/team/project mapping,
then an explicit issue-to-repository binding. Permit a repo-local tracker
binding only when it agrees with workspace policy. Do not infer repository
from issue title/body or accept a repository path supplied by the event.
Missing or multiple matches become a visible `needs_human` decision before
worktree creation.

Choose an agent from trusted configuration keyed by the resolved workspace
and optionally narrowed by tracker team, project, or allowlisted label. Resolve
only a configured agent/harness name and approved stage. The issue's labels
may select among explicitly configured policy entries; they cannot name a
binary, alter argv, select an environment, change sandbox policy, or provide
credentials. Validate the final agent, model, execution placement, and
resource limits before launch. Persist the resolved policy version with the
run so later config changes do not silently change an admitted job.

## Status, approvals, and effects

Represent source status and automation status separately. A configured
mapping may write a tracker item to an in-progress state on accepted dispatch,
and later to a configured review or completed state only after the associated
PR queue reports the corresponding durable outcome. Include run identity in
automation-authored comments or metadata where supported. Ignore matching
automation echoes and never overwrite a newer human-authored status update.
Status values are provider-resolved transitions; unsupported transitions are
surfaced and do not stop code work.

Status changes from a human are inputs to the run policy. A configured
cancellation state requests cancellation and stops new effects; a pause or
assignment removal can hold dispatch for review. Unrecognized or conflicting
changes put the run in `needs_human`. All writes are idempotent and journaled
with their provider result.

Human approval is required before any configured boundary that publishes
source or merges it. The agent cannot approve its own output. The existing PR
queue's approval setting and forge branch protection remain authoritative for
PR readiness and merge. The dispatcher can stop a run, but cannot waive an
approval, merge a PR, or mark a draft ready. If no reviewer is authorized, the
run parks with a clear status and notification.

## Execution, failure, and reporting

One accepted issue maps to one run and one issue-linked worktree unless an
explicit future policy defines decomposition. The agent receives issue
content as untrusted task data and runs through the configured agent/task
engine and sandbox. Build and test requests use the workspace's approved
execution placement; Sprites/Vercel routing is an implementation of the
existing placement/job seams, not a special issue-trigger bypass. Each job
records its input revision, placement, result, and cost source.

Journal state distinguishes queued, preparing, working, awaiting approval,
PR-open, shepherding, completed, failed, cancelled, and `needs_human`. Retry
uses bounded attempts and stable effect ids. Provisioning, agent, build/test,
tracker-write, forge, and callback failures retain their stage and diagnostic;
transient failures may retry only when the effect is idempotent. Uncertain
side effects park for reconciliation instead of repeating a push or PR
creation. On restart, reconcile worktree, agent session, job, tracker, and PR
state before continuing. Preserve worktrees and artifacts for human recovery.

Report state transitions to the issue using provider comments/status where
enabled, and show the same run in thegn's issue/dispatch views. Store the PR
URL once opened. Report cost only from measured provider/job/session usage;
identify unavailable or partial cost as unknown rather than estimate it.
Avoid sending source, prompts, credentials, or secret-bearing logs to tracker
comments. Make notification and comment writes opt-in and configurable by
workspace policy.

## Security boundary

The workspace owner enables intake and decides which actors can trigger it.
Default to disabled. An accepted trigger requires an authenticated source and
an actor allowed by the configured tracker policy; repository maintainers
must restrict label, assignment, and webhook administration accordingly.
Manual selection requires an authenticated local user and confirmation of
the issue, repository, agent, and execution placement.

The event payload is untrusted. It cannot expand the configured repository,
agent, tool, environment, network, credential, or cost budget. The agent gets
only the workspace-scoped sandbox grants. Tracker and forge credentials stay
with their provider adapters and are never projected into agent processes or
build workers. Webhook secrets are stored through the existing secret
reference mechanism and compared without logging. Enforce per-workspace
concurrency, spend limits, payload bounds, retention, and audit attribution
before dispatch.

## Delivery slices

1. **Contract and journal:** normalized trigger identity, dispatch state,
   idempotency, recovery, and offline conformance fixtures.
2. **Manual and local intake:** confirmed Issues-view dispatch and tracker
   polling, repository mapping, agent allowlists, and run visibility.
3. **Lead dispatch:** scoped dispatcher tools consuming the same journal and
   policy; no new Lead privilege or independent scheduler.
4. **Lifecycle and approvals:** two-way status handling, human review gates,
   PR queue handoff, cancellation, and bounded recovery.
5. **Headless ingress:** authenticated webhook adapters and durable inbox,
   followed by polling reconciliation and multi-instance claims if the state
   authority supports them.
6. **Remote jobs and reporting:** configured Sprites/Vercel build placement,
   run progress, PR link, measured cost, and audit views.

These are separate implementation issues. Do not start webhook intake before
the durable journal, authority model, and recovery contract are implemented.

## Event loop, rendering, schema, and help

Provider I/O and journal changes happen off the host event loop. Local polling
reuses tracker refresh completion; headless webhook ingestion is an HTTP
request path that commits to the durable inbox before queueing work. UI state
updates use the existing notification/waker path. Run-state changes affect
issue/dispatch chrome and therefore request a `Full` render; pane output alone
remains `Panes`. No new event-loop timeout or ticker is introduced.

The journal and durable inbox require an additive SQLite migration and a
`user_version` bump, assigned by the implementation wave. The migration must
preserve existing issue, dispatch, and PR-queue rows. No exact version is
reserved by this design.

The design adds no interactive surface in this lane. Implementation actions
must identify their help context (`panel:issues` for issue selection and the
relevant CLI/control capability docs for dispatch operations) and update the
capability/action/help ratchets.
