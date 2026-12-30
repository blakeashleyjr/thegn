# Vercel selected runner

## ADDED Requirements

### Requirement: A project-selected Vercel Sandbox executes pinned selected Jobs without a double run

The Vercel selected runner SHALL execute only `Recipe::argv` for a pinned source
on a fresh sandbox it creates for that one attempt, for at most the deadline the
route forwards (clamped to the binding's maximum). Before any ledger write or
request the provider's Vercel team and project MUST equal the binding's, and the
ledger directory MUST be pinned to the first team and project it served. The
runner MUST reserve the attempt number and spend cap in a durable ledger before
any provider call, MUST persist the sandbox name before the create request, MUST
write a dispatch fence before starting the command, and MUST persist the sandbox
and command handles before it trusts a result. A failure to persist the command
handle MUST read back as indeterminate. An unclear command start MUST NOT be
dispatched again. The command request MUST carry no environment and the provider
token, agent home and model credentials MUST NOT enter the sandbox.

#### Scenario: Identity mismatch is refused before any create

- **WHEN** the provider's team or project differs from the binding's
- **THEN** the attempt is refused with no ledger write and no request to Vercel

#### Scenario: Success reports exit, digest and cleanup

- **WHEN** the recipe exits
- **THEN** the root digest of the materialized checkout equals the pinned source,
  the exit code is reported, the sandbox is stopped and deleted, and cleanup is
  done only when the delete was confirmed (otherwise pending, for the reaper)

#### Scenario: Snapshot uploads are archived and verified before dispatch

- **WHEN** the runner materializes a pinned snapshot into a fresh checkout
- **THEN** ustar-compatible files are uploaded in tar archives, and one or more
  verification commands compare the complete file set, sizes and hashes with
  the snapshot before dispatch; any missing, unexpected or changed file refuses
  the attempt

#### Scenario: Deadline stops owned work

- **WHEN** the forwarded deadline passes before the recipe exits
- **THEN** the runner kills the command, stops the session, deletes the sandbox,
  reports `TimedOut` and does not read outputs

#### Scenario: A dropped log stream resumes exit polling and marks output truncated

- **WHEN** the log stream ends before it reports the command's exit
- **THEN** the runner polls the command until its exit or deadline, tolerates up
  to two consecutive exit-poll failures, and reports an indeterminate outcome
  after the third consecutive failure; it kills the command if the deadline
  passes and marks the receipt's output as truncated

#### Scenario: A failed sandbox create or upload leaves no orphan

- **WHEN** Vercel accepts a sandbox create but returns a server error, or a
  snapshot upload fails after creation
- **THEN** the runner reports a not-started refusal and deletes the sandbox;
  cleanup stays pending for reconciliation if deletion cannot be confirmed

### Requirement: Recorded attempts are reconciled and cancelled only for the recorded identity

Cancel and reconcile SHALL verify the recorded Vercel team and project against
the provider, and the controller tag on the sandbox, before any provider call
that changes state. A live attempt MUST become cancelled or indeterminate and
MUST NOT be rerun. A non-terminal row younger than its staleness age (deadline
plus transfer budget, kill budget and a clock margin) MUST be refused, and every
recovery write MUST be a compare-and-swap under the ledger lock that leaves a
changed row as it is. Every other ledger write MUST take the same lock, and
waiting for it MUST be bounded: a holder that keeps it past the bound is a
retryable error.

#### Scenario: An owner's ledger write waits for a recovery holding the lock

- **WHEN** a running attempt publishes its row while a recovery holds the ledger
  lock between reading the row and writing it
- **THEN** the owner's write waits and lands after the recovery's, never between
  the recovery's check and its write

#### Scenario: Recovery under another team is refused

- **WHEN** a recorded attempt names a team the provider is not bound to
- **THEN** reconcile and cancel refuse before any request and leave the record
  unchanged

#### Scenario: A stale Reserved sandbox is cleaned and its priced commitment is settled

- **WHEN** a stale `Reserved` row names a sandbox, has cleanup pending, and has
  no recorded command handles
- **THEN** the pending recovery pass verifies and deletes the sandbox; after
  deletion is confirmed, a configured price settles the reservation to the
  elapsed spend estimate so later reservations can use the unused commitment
- **AND** when pricing is unknown or deletion is unconfirmed, the whole cap
  remains committed
