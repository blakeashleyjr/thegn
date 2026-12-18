# Command palette

## ADDED Requirements

### Requirement: The command palette exposes actions for the selected agent run

When a live or selected agent run is available, the command palette SHALL
offer stop, steer and fork actions for that run. A notification may expose
the same actions only when it carries a run identity that still resolves to
the same live/recorded run. Actions SHALL be bound to that run identity and
MUST NOT silently retarget if focus changes while the action is pending.
Unsupported steering SHALL explain its limitation; run/process and worktree
operations SHALL execute off the event loop.

#### Scenario: Palette actions target the selected run

- **WHEN** the user invokes a run action from the palette
- **THEN** it operates on the run identity selected when the action began

#### Scenario: Notification refers to a stale run

- **WHEN** a run notification is opened after its run identity no longer
  resolves
- **THEN** stop, steer and fork are not offered for another run

#### Scenario: Fork action does not block the event loop

- **WHEN** the user forks a run
- **THEN** snapshot and worktree operations run off-loop and the host receives
  the result through its worker/channel wake path
