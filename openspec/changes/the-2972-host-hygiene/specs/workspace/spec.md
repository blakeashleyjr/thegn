## ADDED Requirements

### Requirement: Worktree pruning respects ownership and teardown admission

`thegn wt prune` SHALL keep worktrees that are Git-locked, dirty outside
untracked files in an explicitly ignored root `.thegn/` directory, held by a
queued or running lane, referenced by a merge-queue row, or whose branch tip is
not contained in a protected line. Tracked changes under `.thegn/` remain dirty.
Apply SHALL recheck checkout identity, branch tip, cleanliness, holds, Git lock
state, and comparison base tips under teardown admission before mutating the
checkout. Removal SHALL use Git without a forced retry.

#### Scenario: A locked linked worktree is kept

- **WHEN** prune considers a Git-locked linked worktree
- **THEN** planning and apply keep the worktree and its metadata intact

#### Scenario: A hold or user edit appears after planning

- **WHEN** a lane, merge-queue hold, or non-metadata edit appears after planning
- **THEN** apply rechecks under teardown admission and keeps the worktree

#### Scenario: Only explicitly ignored metadata is dirty

- **WHEN** `--ignore-thegn-metadata` is supplied and fresh status contains only
  untracked paths beneath the worktree's `.thegn/` directory
- **THEN** prune removes only that verified metadata and asks Git to remove the
  worktree without force

### Requirement: Multi-base pruning uses exact protected refs

`thegn wt prune --merged-into A,B` SHALL compare the exact candidate commit
with the resolved tips of both bases. Apply SHALL refuse if a selected base
moved since planning. Protected branch identities SHALL include normalized
selected branch refs and the repository's default and configured integration
branches independently of the comparison list. Optional branch deletion SHALL
retain a branch when its exact tip is outside every protected line or Git's
merged-only deletion fails.

#### Scenario: Candidate is contained in one selected base

- **WHEN** the candidate tip is an ancestor of either selected base tip
- **THEN** the candidate is eligible subject to the other prune safeguards

#### Scenario: A base moves before apply

- **WHEN** a selected comparison base changes after planning
- **THEN** apply keeps the worktree and reports that the base moved

#### Scenario: Branch deletion is refused after worktree removal

- **WHEN** Git refuses merged-only deletion after the worktree was removed
- **THEN** output reports the worktree as removed and the branch as retained
