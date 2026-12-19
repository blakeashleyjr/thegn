# Issue Dispatch

## ADDED Requirements

### Requirement: Tracker and manual triggers share durable admission

Issue-triggered dispatch SHALL normalize tracker polling, authenticated
webhooks, and user-selected issue actions into a canonical event containing
provider, account, item, event identity, actor, and receipt time. Before
creating a worktree or starting an agent, thegn SHALL authenticate the source,
authorize the actor, resolve repository and configured agent policy, and
durably claim the event. Repeated or reordered delivery of the same event
SHALL NOT create a second run. Manual selection SHALL use the same admission
and journal after the user confirms the resolved issue, repository, agent, and
execution placement.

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
journaled and idempotent. Automation-authored updates SHALL be recognizable
for loop suppression. A newer human-authored status change SHALL NOT be
overwritten by a stale automation update and SHALL be handled according to
configured pause or cancellation policy. Unsupported provider transitions
SHALL be surfaced without being represented as successful.

#### Scenario: Human changes status while an agent works

- **WHEN** a human changes the issue status after dispatch admission
- **THEN** thegn does not overwrite that newer status and applies the
  configured hold or cancellation policy

#### Scenario: Provider rejects a requested transition

- **WHEN** a provider does not support the configured transition
- **THEN** the run records the failure and reports the actual tracker status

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
