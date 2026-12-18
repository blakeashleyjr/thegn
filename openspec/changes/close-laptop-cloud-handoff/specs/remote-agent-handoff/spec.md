# remote-agent-handoff Specification

## Purpose

Define durable cloud ownership of worktree agent tasks, reconnectable progress,
completion notifications, and safe read-only status sharing.

## Requirements

### Requirement: Handoff preserves one task owner

Thegn SHALL persist a durable run identity bound to its repository, worktree,
task source, provider, and base revision before dispatch. A queued task MAY be
dispatched to a provider that advertises the required durable-run capabilities.
A running local task SHALL transfer only through a supported checkpoint or
resume contract. Thegn MUST NOT start a second run while ownership of the
original is uncertain, and MUST refuse a handoff that cannot prove transfer,
leaving the original task running.

#### Scenario: Queued task is handed off

- **WHEN** an operator hands off a queued task to a provider with the required
  capabilities
- **THEN** thegn records its durable run identity and dispatches it once
- **AND** the client may disconnect without cancelling the provider run

#### Scenario: Create response is lost

- **WHEN** provider creation may have succeeded but its response is lost
- **THEN** thegn reconciles by idempotency identity or provider inventory
- **AND** does not launch a duplicate run while the result is uncertain

#### Scenario: Running local task has no resume contract

- **WHEN** a running local task is handed off without a supported checkpoint
  or resume operation
- **THEN** thegn refuses before remote dispatch and leaves the local task
  running

### Requirement: Provider capabilities gate handoff operations

Providers SHALL advertise durable start, resume, status/event replay,
needs-input, output replay, and result collection capabilities separately.
Thegn MUST reject an operation before provider effects when its required
capabilities are absent. A detached command session alone MUST NOT be treated
as proof of worktree task ownership, notifications, or safe result collection.

#### Scenario: Provider lacks a required capability

- **WHEN** a requested handoff operation needs a capability the provider does
  not advertise
- **THEN** thegn returns a typed refusal naming the missing capability
- **AND** sends no provider mutation request

### Requirement: Durable state and events recover after disconnect

The service SHALL persist normalized run state and deduplicated bounded events.
It SHALL reconcile non-terminal runs after restart and resume event delivery
from a cursor without starting the task again. Provider output SHALL be treated
as untrusted data and bounded before storage and display.

#### Scenario: Client disconnects during active work

- **WHEN** the client disconnects while a durable provider run is active
- **THEN** the provider run continues and the service retains its latest state
  and event cursor
- **AND** a later client can resume the stream from that cursor

#### Scenario: Service restarts during active work

- **WHEN** the service restarts with a non-terminal run
- **THEN** it reconciles that run with the provider and resumes event tracking
- **AND** it does not create another provider run

### Requirement: Terminal and needs-input changes notify the owner

Thegn SHALL route one notification per transition into completed, failed, or
needs-input through the existing notification system. Notifications SHALL
identify the run and worktree, link to the authenticated owner view, and exclude
credentials and unredacted output. Existing notification routing and quiet-hour
settings SHALL apply.

#### Scenario: Run reaches a notifyable state

- **WHEN** a run transitions into completed, failed, or needs-input
- **THEN** one notification is raised for that transition
- **AND** replaying the same provider event does not duplicate it

### Requirement: Shared status links are read-only and revocable

An operator MAY create an expiring, revocable capability scoped to one run. An
unauthenticated share request SHALL return only run state, update time, bounded
redacted recent output, aggregate diff statistics, and reported cost or an
explicit unknown value. It SHALL NOT expose raw diffs, files, local paths,
credentials, provider control operations, or arbitrary provider URLs. Share
capabilities SHALL be stored as verifiers, shown only once, rate limited, and
served with non-cacheable responses.

#### Scenario: Valid share link reads status

- **WHEN** a client presents a valid unexpired capability
- **THEN** it receives only the fixed read-only projection for that run
- **AND** output is bounded and redacted before it is returned

#### Scenario: Capability expires or is revoked

- **WHEN** a capability is expired or revoked
- **THEN** the status endpoint refuses access without disclosing run data

#### Scenario: Shared client attempts a control operation

- **WHEN** a share capability is used for input, approval, cancellation, or
  result collection
- **THEN** the operation is refused and no provider mutation occurs

### Requirement: Reattach is authenticated and bound to the worktree

An authenticated client SHALL be able to reattach to a durable run using its
run identity from another machine. Thegn SHALL verify repository and worktree
ownership before resuming events or collecting results. When the checkout is
not present, it MAY show status but MUST NOT collect changes into an unrelated
worktree. Collection SHALL verify the repository identity and base revision.

#### Scenario: Reattach from another machine

- **WHEN** an authenticated client requests a run it owns
- **THEN** thegn resumes event delivery without starting the agent again
- **AND** offers status even when the bound checkout is not currently present

#### Scenario: Checkout binding does not match

- **WHEN** result collection targets a checkout with a different repository
  identity or base revision
- **THEN** thegn refuses collection before modifying that checkout
