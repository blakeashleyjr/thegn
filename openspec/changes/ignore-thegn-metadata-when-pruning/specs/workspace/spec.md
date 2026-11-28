## ADDED Requirements

### Requirement: Worktree pruning ignores its own untracked metadata

`thegn wt prune --merged` SHALL ignore untracked files under the worktree-root
`.thegn/` directory when checking cleanliness. Any other untracked path or
modified/staged file SHALL keep the worktree, and the refusal SHALL identify a
dirty path.

#### Scenario: Only Thegn metadata is untracked

- **WHEN** a merged worktree has only untracked paths under `.thegn/`
- **THEN** it is eligible for pruning without `--force`

#### Scenario: Other untracked content remains protected

- **WHEN** a merged worktree has any untracked path outside `.thegn/`
- **THEN** pruning keeps the worktree and identifies that path in the refusal

#### Scenario: Tracked changes under metadata remain protected

- **WHEN** a merged worktree has modified or staged content, including under
  `.thegn/`
- **THEN** pruning keeps the worktree and identifies a dirty path
