## ADDED Requirements

### Requirement: Close-time projection teardown failures are reported

Close-time projection teardown failures SHALL be logged with the affected
worktree context so teardown failures remain visible to the operator.

#### Scenario: Close-time projection unmount fails

- **WHEN** a projected worktree closes and its unmount fails
- **THEN** the failure is logged with the worktree path and teardown context

### Requirement: Platform kill helpers preserve caller deadlines

Platform-specific process-tree kill helpers SHALL NOT make deadline callers
wait indefinitely. Outstanding helper children SHALL be handed to a background
reaper.

#### Scenario: Platform kill helper is slow

- **WHEN** timeout or cancellation starts a platform process-tree kill helper
  that does not exit promptly
- **THEN** the run caller does not wait for that helper indefinitely and the
  helper child is handed to a background reaper
