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
