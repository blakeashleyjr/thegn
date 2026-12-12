# Undo and redo provenance

## Requirements

### Requirement: Worktree-isolated provenance

The system MUST key undo and redo reset marks by the host-side worktree cache
identity. A `GitLoc::path()` value MUST NOT be used as the identity because
remote worktrees may share an in-sandbox path.

#### Scenario: Remote worktrees share a sandbox path

- GIVEN two remote worktrees both use `/workspace` inside their sandbox
- WHEN the system stores an undo mark for one host worktree
- THEN the other host worktree MUST NOT read that mark

### Requirement: Exact object ID matching

The planner MUST classify a reset as an application-owned mark only when its
full object ID equals a stored full object ID. Abbreviated legacy marks MUST
NOT match a full reflog target.

#### Scenario: Object IDs share a prefix

- GIVEN two different full object IDs with a common prefix
- WHEN one is stored as a mark and the other appears in a reset
- THEN the reset MUST remain a user action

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

### Requirement: Fail closed when provenance is unavailable

The system MUST refuse undo and redo planning when mark storage cannot be read,
and MUST surface a visible status when it cannot record a mark after an
operation.

#### Scenario: Mark database read fails

- WHEN the undo planner cannot read the mark set
- THEN it MUST return an unavailable-history error without planning from an
  empty mark set

### Requirement: Migrate legacy worktree marks

The schema migration MUST preserve marks whose old key is still a registered
host worktree key and MUST discard ambiguous legacy keys that cannot be
reassigned safely. Dropped rows MUST be reported in a log line.

#### Scenario: Legacy local mark remains registered

- GIVEN a mark whose key equals a registered host worktree key
- WHEN the migration runs
- THEN the mark MUST remain under that key
