# Issue Dispatch

## ADDED Requirements

### Requirement: Tracker and manual triggers share durable admission

Issue-triggered dispatch SHALL expose assignment, configured label addition,
and configured @mention as distinct, independently opt-in trigger kinds for
Linear, GitHub Issues, and Jira. Each kind SHALL name its configured target
(assignee, label, or mentioned account/agent policy) and eligibility rules,
including issue scope, current status, repository mapping, and actor
authorization. A provider adapter SHALL supply the authenticated triggering
actor and a stable identity for the underlying change or comment. If either
cannot be established, the event SHALL be held for review and SHALL NOT start
a worktree or agent. A current issue snapshot alone is not evidence of who
changed an assignee or label and cannot represent comment mentions.

Dispatch SHALL normalize eligible provider events and user-selected issue
actions into a canonical event containing provider, account, item, trigger
kind, stable event identity, actor, and receipt time. Before creating a
worktree or starting an agent, thegn SHALL authenticate the source, authorize
the actor, resolve repository and configured agent policy, and durably claim
the event. Repeated or reordered delivery of the same event SHALL NOT create a
second run. Manual selection SHALL use the same admission and journal after
the user confirms the resolved issue, repository, agent, and execution
placement.

Polling adapters MAY emit assignment or label triggers only when provider
history or an equivalent authoritative change record identifies the actor and
stable change identity. Snapshot diffs without that evidence SHALL be held,
not inferred as attributed events. Polling SHALL fetch detail/comments or
provider activity as needed for configured @mention triggers; a list snapshot
without comment evidence is insufficient.

#### Scenario: Each provider trigger kind has an explicit target

- **WHEN** assignment, label-addition, or @mention intake is enabled for
  Linear, GitHub Issues, or Jira
- **THEN** only the configured target and eligibility rules for that provider
  and trigger kind can admit an event

#### Scenario: Polling observes an unattributed label change

- **WHEN** a refresh snapshot shows a newly added configured label but the
  adapter cannot identify the actor and stable change identity
- **THEN** the change is held for review and does not start a run

#### Scenario: A mention is found in provider comment history

- **WHEN** a configured @mention event is present in a provider comment with
  an authenticated author and stable comment identity
- **THEN** it is admitted only if that author and the mentioned target satisfy
  workspace policy

#### Scenario: A retried webhook is accepted once

- **WHEN** a provider retries an already admitted trigger event
- **THEN** the existing run is returned and no second worktree or agent is
  created

#### Scenario: Manual dispatch uses automatic admission

- **WHEN** a user confirms an issue dispatch from the Issues view
- **THEN** the event records the authenticated user as its origin and follows
  the same repository, agent, authorization, and idempotency checks

#### Scenario: An unauthorized actor cannot start work

- **WHEN** an authenticated tracker event comes from an actor not allowed by
  workspace policy
- **THEN** the event is rejected or held for a human and no worktree or agent
  is created

#### Scenario: Actor evidence is unavailable

- **WHEN** a provider reports an otherwise matching trigger without an
  attributable actor or stable event identity
- **THEN** the event is held and no worktree or agent is created

### Requirement: Repository and agent selection come only from trusted policy

Dispatch SHALL resolve an issue to exactly one repository using configured
tracker-account, team/project, or explicit issue bindings. It SHALL refuse
missing or ambiguous mappings before creating a worktree. Agent selection
SHALL resolve only to configured and allowlisted agents, harnesses, stages,
and execution placements. An issue payload MAY select among explicitly
configured label policies but MUST NOT provide a command, argv, repository
path, credential, environment, sandbox grant, or unrestricted placement.
Each admitted run SHALL retain the resolved policy version.

#### Scenario: An issue maps to two repositories

- **WHEN** configured mappings resolve one issue to multiple repositories
- **THEN** dispatch is held for a human and no repository is selected

#### Scenario: An issue label selects an allowlisted role

- **WHEN** an issue has a label mapped to a configured agent role
- **THEN** that role is selected under the configured workspace policy

#### Scenario: Issue text attempts to choose an executable

- **WHEN** issue content names a binary or execution path
- **THEN** it remains task data and does not alter the configured launch

### Requirement: Local polling and headless webhooks share trigger policy

Local interactive dispatch SHALL discover tracker changes through the existing
refresh path without adding an event-loop timer or blocking provider I/O.
Headless webhook intake SHALL be opt-in, authenticate provider signatures or
equivalent source credentials, enforce payload and replay bounds, and persist
the event before acknowledging delivery. Webhooks and polling SHALL enter the
same durable admission path, and polling SHALL reconcile missed webhook
events. Providers without webhook support SHALL remain usable through
polling. Accepted work SHALL remain recoverable if the Lead or UI exits.

#### Scenario: Local polling finds a trigger

- **WHEN** a completed tracker refresh contains a newly eligible event
- **THEN** admission runs off-loop through the durable inbox and notifies the
  UI through the existing wake path

#### Scenario: Invalid webhook authentication is refused

- **WHEN** a webhook has an invalid signature, stale timestamp, replayed
  delivery, or oversized body
- **THEN** it is rejected before dispatch admission and the failure is audited
  without logging secret material

#### Scenario: Headless daemon accepts work without a Lead resident

- **WHEN** a valid trigger is durably admitted and the Lead is not running
- **THEN** the accepted run remains queued for the configured dispatcher and
  is not lost or duplicated

### Requirement: The Lead dispatches through thegn-owned policy and journal

The Lead MAY request configured worktree, agent, and build actions only
through scoped capabilities. thegn SHALL revalidate workspace scope, event
identity, policy, approvals, and current run state for each action. The Lead
MUST NOT execute a shell command on behalf of an issue, access provider
credentials, create an unjournaled run, or advance lifecycle state solely from
its own response. The durable journal SHALL permit dispatch recovery after a
Lead restart.

#### Scenario: Lead restarts during a run

- **WHEN** the Lead restarts while an issue run is active
- **THEN** it resumes from the durable run and effect records without creating
  duplicate work

#### Scenario: Lead requests an unconfigured agent

- **WHEN** the Lead names an agent absent from the resolved allowlist
- **THEN** thegn refuses the action before spawning a process

### Requirement: Status synchronization preserves human authority

Configured provider status transitions and run-state updates SHALL be
journaled and idempotent. An automation status write SHALL use a provider-side
revision precondition or an equivalent atomic conditional transition tied to
the revision read during reconciliation. A read followed by an unconditional
write is insufficient. When an adapter cannot guarantee this conditional
write, automated status writes SHALL be held or suppressed and surfaced for
human action; the run may continue only under policy that does not require
that write. Automation-authored updates SHALL be recognizable for loop
suppression. A newer human-authored status change SHALL NOT be overwritten by
a stale automation update and SHALL be handled according to configured pause
or cancellation policy. Unsupported provider transitions SHALL be surfaced
without being represented as successful.

#### Scenario: Human changes status while an agent works

- **WHEN** a human changes the issue status after dispatch admission
- **THEN** thegn does not overwrite that newer status and applies the
  configured hold or cancellation policy

#### Scenario: Provider rejects a requested transition

- **WHEN** a provider does not support the configured transition
- **THEN** the run records the failure and reports the actual tracker status

#### Scenario: Human edits status between read and write

- **WHEN** a human status edit advances the provider revision after thegn
  reads it but before an automation transition is applied
- **THEN** the conditional write fails and thegn preserves the human status
  while applying the configured hold or cancellation policy

#### Scenario: Adapter cannot conditionally write status

- **WHEN** a provider adapter has no revision precondition or equivalent
  conditional transition
- **THEN** thegn holds or suppresses automated status writes and reports that
  capability gap rather than risking a stale overwrite

### Requirement: Publishing and merging remain approval-gated

Issue dispatch SHALL preserve configured human approval before publication or
merge. The agent and Lead MUST NOT approve their own output, merge a pull
request, bypass branch protection, or promote a draft pull request to ready.
The existing PR queue and forge protection SHALL remain authoritative for
approval and merge. If required approval is unavailable, the run SHALL pause
with a visible needs-human state and SHALL NOT perform the gated effect.

#### Scenario: No reviewer approval is available

- **WHEN** an issue run reaches a configured approval boundary without a valid
  reviewer decision
- **THEN** the run pauses for a human and does not perform the gated effect

#### Scenario: Lead asks to merge without approval

- **WHEN** the Lead requests merge while the required approval is absent
- **THEN** thegn refuses and leaves the pull request under the existing queue
  and forge policy

### Requirement: Failures and outcomes remain inspectable and recoverable

Runs SHALL persist their current stage, policy version, attempt count,
idempotent effect receipts, worktree, agent session, build/test jobs, PR link,
and failure reason. Retry SHALL be bounded and limited to retry-safe effects.
After restart, thegn SHALL reconcile uncertain effects before repeating them.
Progress, PR URL, and cost SHALL be reported from recorded outcomes; cost
without a measured source SHALL be shown as unknown. Provider comments SHALL
not contain prompts, source content, credentials, or secret-bearing logs.

#### Scenario: PR creation result is uncertain

- **WHEN** a request to create a pull request times out after the forge may
  have accepted it
- **THEN** thegn reconciles the forge state before retrying creation

#### Scenario: Cost data is unavailable

- **WHEN** a run completes without a measured cost receipt
- **THEN** progress and PR result remain visible and cost is reported as
  unknown rather than estimated

Active runs SHALL be reconciled by stable provider/account/issue identity,
including a direct issue fetch when an issue no longer appears in
active-only or assignee-filtered lists. Assignment removal, status changes,
and cancellation SHALL therefore remain observable.

On a human cancellation or hold after PR-queue handoff, thegn SHALL reconcile
the active agent, queue entry, and outstanding forge effects. It SHALL stop
new work, cancel or hold queue processing where supported, and disable or
reconcile forge auto-merge when supported. It SHALL record an explicit
needs-human outcome if merge completion or cancellation cannot be confirmed;
if the merge already happened, it SHALL report that fact and must not claim
the change was cancelled.

#### Scenario: Human cancels after queue handoff

- **WHEN** a human cancels or holds an issue after its pull request entered
  the PR queue
- **THEN** thegn reconciles the agent, queue entry, and forge auto-merge state,
  stops eligible effects, and records whether cancellation succeeded, merge
  already completed, or human confirmation is needed

#### Scenario: Active issue disappears from filtered refresh results

- **WHEN** an active run's issue is omitted from an active-only or
  assignee-filtered list after its status or assignment changes
- **THEN** reconciliation fetches that issue by its stored identity and
  observes the change before continuing the run
