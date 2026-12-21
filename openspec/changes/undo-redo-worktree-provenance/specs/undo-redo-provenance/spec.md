# Undo and redo provenance

## Requirements

### Requirement: Provenance is bound to immutable execution authority

Undo and redo events MUST be keyed by a canonical immutable repository and
worktree execution identity supplied by the mutation authority. A host cache
path and `GitLoc::path()` MUST NOT serve as the event identity. The identity
MUST distinguish provider and SSH authorities that share an in-environment
path and commit object IDs.

#### Scenario: Providers share path and object IDs

- GIVEN two provider worktrees with the same in-environment path and commit
  OIDs but different execution identities
- WHEN one worktree records a reset event
- THEN the other worktree MUST NOT read or classify that event as its own

#### Scenario: SSH hosts share path and object IDs

- GIVEN two SSH worktrees with the same in-environment path and commit OIDs
  but different execution identities
- WHEN one worktree records a reset event
- THEN the other worktree MUST NOT read or classify that event as its own

### Requirement: Each reset has durable directional event identity

Each Thegn reset MUST have an immutable operation ID, owner session, explicit
undo or redo direction, full before and after OIDs, canonical execution
identity, worktree generation, exact reflog selector/event identity, and
per-identity sequence and timestamp. Thegn provenance MUST match only the
unique exact event under the same execution identity and generation. Matching
by target SHA, OID prefix, or mutable neighboring reflog rows MUST NOT classify
an event as Thegn-owned. Direction MUST be persisted at mutation time or
derived transactionally once from the before/after state, never inferred later
from mutable rows.

### Requirement: No-movement reflog entries are transparent

The undo and redo planner MUST treat non-checkout entries that leave HEAD at
the same object ID as the next older entry as transparent, including rebase
finish and reset entries. Persisted reset marks MUST NOT make a no-movement
reset an undo or redo mark. A checkout between different branches MUST remain
an action even when both branches resolve to the same object ID.

#### Scenario: Rebase finish and a legacy marked reset do not hide a pick

- GIVEN a rebase finish and its preceding pick both record object ID C
- AND an older build persisted a reset-to-C mark for a reset that left HEAD at
  C
- WHEN undo and redo are planned from that history
- THEN undo MUST target the pick whose pre-state is B
- AND redo MUST return no action

#### Scenario: Reset that leaves HEAD unchanged is transparent

- GIVEN a reset entry and its next older entry record the same object ID
- WHEN the planner classifies that reset
- THEN it MUST NOT count the reset as an undo or redo mark, even if persisted

#### Scenario: Checkout switches branches at the same object ID

- GIVEN a checkout switches from one branch to another branch at the same
  object ID
- WHEN undo or redo is planned
- THEN the checkout MUST remain an action and preserve its branch direction

#### Scenario: Manual resets bracket a Thegn reset to the same SHA

- GIVEN a manual reset to OID X, a Thegn reset, and another manual reset to
  OID X
- WHEN the reflog is planned
- THEN both manual resets MUST remain distinct user actions and only the
  exact Thegn event may be classified as Thegn-owned

#### Scenario: Repeated undo and redo target the same OIDs

- GIVEN repeated undo and redo cycles that revisit the same OIDs
- WHEN the events are planned in sequence
- THEN each event MUST retain its persisted direction and chronological order

#### Scenario: OIDs share a prefix

- GIVEN distinct full OIDs with a common prefix
- WHEN one event contains a truncated OID or a reset target matches only that
  prefix
- THEN neither event may be classified as the other event's provenance

#### Scenario: Reflog record is malformed or truncated

- GIVEN a malformed, truncated, ambiguous, or collision-prone reflog record
- WHEN provenance is reconciled
- THEN the record MUST remain unclassified and MUST NOT advance or consume a
  Thegn event

### Requirement: Plans and confirmations are generation-bound

An undo or redo plan MUST retain its execution identity, generation, observed
HEAD, exact reflog boundary, action, and target. Confirmation MUST carry that
plan identity unchanged. Before reset, apply MUST revalidate the owner,
generation, HEAD, and reflog boundary while holding the mutation transaction.
A mismatch MUST invalidate the confirmation and require a new plan.

#### Scenario: Repository changes after confirmation

- GIVEN a confirmed action and target from generation G
- WHEN the worktree generation, HEAD, or reflog boundary changes before apply
- THEN apply MUST refuse the stale plan without resetting to its old target

### Requirement: Undo mutations preserve recoverable provenance

The logical reset operation MUST durably write an intent before Git reset and
commit an exact terminal event outcome while the generation-fenced mutation
owner remains held. If the intent cannot be committed, the reset MUST NOT run.
If Git may have reset but the terminal event cannot be proven or committed,
the operation MUST report provenance unavailable and MUST NOT claim a normally
undoable action. Pending intents MUST be reconciled by exact event identity;
ambiguous outcomes MUST remain unavailable rather than becoming a fabricated
normal plan.

#### Scenario: Failure before intent commit

- WHEN durable intent storage fails before Git reset
- THEN the reset MUST not execute and undo/redo provenance MUST remain intact

#### Scenario: Crash or failure after reset and before event commit

- WHEN Git may have reset but the event outcome was not committed
- THEN recovery MUST yield either one exact reconciled event or typed
  unavailable history, never an empty-history normal plan

#### Scenario: Remote mutation lacks owned generation verification

- WHEN an SSH or provider reset cannot hold and verify its authority and
  generation across observation, reset, and recovery
- THEN the mutation MUST fail closed before changing Git

### Requirement: Unavailable provenance is typed and visible

Database read, corruption, migration, unresolved-intent, and generation
verification failures MUST produce a typed unavailable or stale history result.
The planner and UI MUST NOT substitute an empty event set or offer a
destructive reset from uncertain provenance. Failure to durably record a
completed reset MUST be visible to the user.

#### Scenario: Event ledger cannot be read

- WHEN the ledger query fails or stored rows are corrupt
- THEN planning MUST return unavailable history without constructing a plan
  from an empty event set

#### Scenario: Migration cannot safely classify legacy marks

- WHEN legacy SHA marks lack immutable authority or exact event identity
- THEN they MUST NOT classify reflog events and history MUST report that
  provenance as unavailable until a fresh exact event is recorded

#### Scenario: Upgraded worktree establishes a safe history boundary

- GIVEN an upgraded worktree with legacy SHA marks and no exact event records
- WHEN the event ledger migration and recovery complete
- THEN legacy actions MUST remain unavailable and MUST NOT be promoted to
  exact events
- AND the system MUST persist a verified current reflog boundary as the start
  of exact-event planning
- AND actions before that boundary MUST remain unavailable while a fresh
  exact event after it can be planned without requiring a legacy mark

### Requirement: Event storage follows live reflog chronology

Event storage MUST remain bounded without deduplicating repeated operations or
discarding live chronology. A Thegn event MAY be pruned only after the system
proves its exact reflog event has expired or rotated out and no pending
recovery depends on it. External/manual reset events MUST remain user actions,
including when their target OID equals a Thegn target.

#### Scenario: Reflog event expires

- GIVEN an event whose exact reflog record has expired and no pending intent
  references it
- WHEN reconciliation runs
- THEN the event MAY be pruned without changing classification of live events

#### Scenario: Reflog event is still live

- GIVEN a live exact event and a full bounded ledger
- WHEN reconciliation runs
- THEN it MUST retain that event and its chronology rather than prune by row
  count or duplicate target SHA
