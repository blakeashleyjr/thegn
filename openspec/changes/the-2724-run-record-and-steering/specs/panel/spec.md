# Panel

## ADDED Requirements

### Requirement: The focused-worktree panel shows its agent run timeline

The right panel SHALL show recent and active agent runs for the focused
worktree, including duration, lifecycle state and latest known step. Selecting
a run SHALL show its bounded timeline and available transcript/evidence
details. Unknown, unsupported, unavailable and truncated information SHALL be
identified accurately. Run reads and artifact loading SHALL run off the event
loop, and results for a no-longer-focused worktree or run SHALL be discarded.
Lifecycle updates SHALL refresh the view through the existing worker/channel
and wake path.

#### Scenario: View recent runs for the focused worktree

- **WHEN** the user opens the panel's Runs section
- **THEN** recent and active runs belonging to the focused worktree are shown
  with duration, state and latest known step

#### Scenario: Focus changes while run details load

- **WHEN** another worktree is focused before a run-detail read completes
- **THEN** the stale response is discarded and the new worktree's run data is
  shown

#### Scenario: A run has incomplete evidence

- **WHEN** the selected run lacks transcript, command, test or cost data
- **THEN** the detail view labels the missing evidence instead of presenting it
  as empty successful output
