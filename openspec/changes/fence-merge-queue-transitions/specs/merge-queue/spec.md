# Merge queue

## ADDED Requirements

### Requirement: Merge-queue mutations follow one typed transition table

The merge queue SHALL use one authoritative typed transition contract for
database, driver, CLI, TUI, control API, MCP, and plugin mutations. The known
statuses are `queued`, `folding`, `verifying`, `ready`, `landed`, `deferred`,
`gate_failed`, `gate_error`, `agent_blocked`, `agent_running`, and
`needs_human`. Unknown persisted statuses SHALL remain distinguishable and
unchanged until explicit recovery; they SHALL NOT be interpreted as `queued`.

Every mutation SHALL compare the expected status and monotonic row version in
the same transaction that changes the row. Driver writes SHALL additionally
compare claim owner and generation; operations whose result depends on a
candidate or folded result SHALL compare the corresponding commit OID. A stale
comparison SHALL return a typed conflict and SHALL NOT change queue state or
commit provenance. The complete legal source/destination pairs are defined by
the transition table in this change's design document; an omitted pair is
illegal.

| Operation | Legal source | Destination/effect |
| --- | --- | --- |
| Enqueue new | absent | `queued` |
| Re-enqueue | `landed` or a retryable held status | `queued` |
| Claim | `queued` | `folding` |
| Drive fold/gate | `folding` | `verifying`, `ready`, `landed`, `deferred`, `gate_failed`, `gate_error`, `agent_running`, `agent_blocked`, or `needs_human` |
| Drive gate completion | `verifying` | `ready`, `landed`, `deferred`, `gate_failed`, `gate_error`, `agent_running`, `agent_blocked`, or `needs_human` |
| Drive agent completion | `agent_running` | `folding`, `deferred`, `gate_failed`, `gate_error`, `agent_blocked`, or `needs_human` |
| Retry | `deferred`, `gate_failed`, `gate_error`, `agent_blocked`, or `needs_human` | `queued` |
| Queue-aware land | `ready` | `landed` |
| Remove | Any known unclaimed status | Row absent |
| Clear | Each known unclaimed status | Row absent; claimed rows retained and reported |
| Raw/manual land | No queue transition | No queue readiness or approval |

#### Scenario: Retry accepts an explicitly retryable held row

- **WHEN** an operator retries an unclaimed row in `deferred`, `gate_failed`,
  `gate_error`, `agent_blocked`, or `needs_human` with its expected version
- **THEN** the row transitions to `queued` and records the typed operation

#### Scenario: Retry refuses all other and unknown statuses

- **WHEN** an operator retries a `queued`, `folding`, `verifying`, `ready`,
  `landed`, removed, or unknown row
- **THEN** retry returns a typed conflict and changes no row or commit provenance

#### Scenario: Stale driver loses the status and version compare-and-swap

- **WHEN** a driver transition presents an old status or row version, even with
  the current claim owner and generation
- **THEN** the database rejects the write and preserves the newer row state

#### Scenario: Remove or clear encounters a live claim

- **WHEN** remove or clear encounters a row owned by an active claim
- **THEN** it returns or reports a typed claimed conflict, retains that row,
  and does not cancel the owner's work

#### Scenario: Queue-aware land validates the exact ready candidate

- **WHEN** `merge land` operates on a row that is not `ready`, whose candidate
  or result OID changed, or whose row version is stale
- **THEN** it refuses before privileged landing with a typed conflict and
  leaves the target ref and queue row unchanged

#### Scenario: Raw land does not imply queue approval

- **WHEN** a user invokes the distinct raw/manual `thegn land` workflow
- **THEN** it does not create or claim a `ready` transition and its output does
  not describe the result as queue-approved

### Requirement: Merge-queue transition audit is complete and readable

The queue SHALL audit successful and rejected operator transitions and
successful driver transitions with actor, operation, old and new status, row
version, candidate/result/target-base commit identity where available, outcome,
and timestamp. Rejected operations SHALL record the conflict category without
claiming a state change. Queue mutation and its success event SHALL commit
atomically. CLI history and the control API SHALL expose the same event fields
in the same order and respect bounded per-worktree retention.

#### Scenario: A rejected transition is visible without changing the row

- **WHEN** an operator submits a stale or illegal transition
- **THEN** history records the actor, observed row identity, and conflict
  outcome while the row status, version, and commit provenance remain intact

#### Scenario: CLI and control API history agree

- **WHEN** a caller reads the same worktree's audit history through either
  surface
- **THEN** it receives the same ordered event identities and fields
