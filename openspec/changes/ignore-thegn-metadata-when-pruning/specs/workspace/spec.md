## ADDED Requirements

### Requirement: Worktree pruning ignores its own untracked metadata

`thegn wt prune --merged` SHALL ignore untracked files under the worktree-root
`.thegn/` directory when checking cleanliness. Any other untracked path or
modified/staged file SHALL keep the worktree, and the refusal SHALL identify a
dirty path.

Prune SHALL read bounded `git status --porcelain=v1 -z --untracked-files=all`
output without trimming path whitespace. Local status reads SHALL disable
recursive submodule inspection and worktree rename detection, and SHALL disable
Git hooks and fsmonitor. Staged rename reporting SHALL be derived from the
index without applying worktree conversion filters. Rename and copy records
SHALL identify the destination path and consume their separate source path.
Unterminated or malformed status output SHALL prevent planning or removal,
including WIP staging.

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

#### Scenario: Whitespace and rename paths are reported exactly

- **WHEN** a merged worktree has a dirty path with leading or trailing spaces,
  or a staged rename or copy
- **THEN** pruning keeps the worktree and reports the original whitespace or
  the rename/copy destination path

#### Scenario: Status cannot be parsed safely

- **WHEN** Git status cannot be read or a rename/copy source record is missing
- **THEN** pruning refuses to remove the worktree
