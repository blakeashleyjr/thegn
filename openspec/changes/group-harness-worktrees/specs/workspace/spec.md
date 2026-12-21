## ADDED Requirements

### Requirement: Keep harness-owned worktrees distinct in the sidebar

The sidebar SHALL recognize Claude Code worktrees at an immediate
`.claude/worktrees/agent-*` child of their owning repository and worktrees
matching configured `path:` or `branch:` globs. `[sidebar] harness_worktrees`
SHALL accept `group`, `hide`, and `show`, defaulting to `group`. Group mode
SHALL place candidates under one initially collapsed `Agent worktrees (N)` row
per repository and show a dirty count. Clean, idle candidates with no commits
beyond their base MAY be hidden until the user enables show-all; dirty, running,
or ahead candidates SHALL remain visible.

#### Scenario: Built-in path recognition stays within the Claude directory

- **WHEN** a worktree is an immediate `agent-*` child of the owning repository's
  `.claude/worktrees` directory
- **THEN** it is recognized even when its branch does not match the built-in
  branch pattern

#### Scenario: Nested path is not a Claude worktree

- **WHEN** a matching-looking path has an additional directory below
  `.claude/worktrees/agent-*`
- **THEN** the path rule does not recognize it

#### Scenario: Group mode preserves work that needs attention

- **WHEN** a repository has dirty, running, or ahead harness worktrees
- **THEN** group mode renders one collapsed group with total and dirty counts,
  and keeps each worktree needing attention visible

### Requirement: Prune finished harness worktrees without deleting branches

`wt prune --harness` and its command-palette action SHALL use the same candidate
eligibility and removal logic. Cleanup SHALL recheck dirtiness and process
liveness immediately before removal, preserve branches, and report kept
worktrees with reasons. Dirty or running worktrees SHALL require explicit
`--force`; an unavailable process scan SHALL be treated as unknown and kept.

#### Scenario: Clean harness checkout is removed and branch remains

- **WHEN** cleanup applies to a clean, idle harness worktree
- **THEN** it removes the checkout while retaining its branch

#### Scenario: Dirty, running, unrelated, and unknown candidates are preserved

- **WHEN** cleanup considers a dirty or running harness worktree, a worktree
  that does not match harness rules, or one whose process state is unavailable
- **THEN** it keeps the checkout and reports the applicable reason
