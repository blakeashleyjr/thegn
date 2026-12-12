## ADDED Requirements

### Requirement: Shared Cargo target roots isolate worktree artifacts

When a configured shared target root is injected into an interactive pane, the
application SHALL assign a stable Cargo target subdirectory to that checkout so
local crate artifacts cannot be reused from another worktree. Compatible
compiler-cache entries may remain shared.

#### Scenario: The same checkout builds repeatedly

- **WHEN** an interactive pane builds the same checkout more than once
- **THEN** each build uses the same worktree-specific Cargo target subdirectory

#### Scenario: Builds switch between worktrees

- **WHEN** two worktrees use the same configured shared target root in sequence
- **THEN** each uses a different Cargo target subdirectory and its local crate
  dep-info names the active checkout
