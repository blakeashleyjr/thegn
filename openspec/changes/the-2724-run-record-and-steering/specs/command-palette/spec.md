# Command palette

## ADDED Requirements

### Requirement: The command palette exposes actions for the selected agent run

For a run that still owns its live session, the command palette SHALL offer
stop and steer; it SHALL offer fork when the source worktree still exists at
the run's captured worktree generation and its state is capturable. A
completed run may remain eligible for fork under that condition, but SHALL
NOT be eligible for stop or steer. A notification with a linked run identity
SHALL expose the actions eligible for that run only while it still resolves
and meets the same eligibility checks. Actions SHALL be bound to that run
identity and MUST NOT silently retarget if focus changes while the action is
pending. Before any side effect, the worker SHALL revalidate run/session
ownership, worktree identity and generation; steer SHALL revalidate after text
entry and immediately before sending. Unsupported steering SHALL explain its
limitation; run/process and worktree operations SHALL execute off the event
loop.

#### Scenario: Palette actions target the selected run

- **WHEN** the user invokes a run action from the palette
- **THEN** it operates on the run identity selected when the action began

#### Scenario: Notification refers to a stale run

- **WHEN** a run notification is opened after its run identity no longer
  resolves
- **THEN** stop, steer and fork are not offered for another run

#### Scenario: Resolved notification refers to an exited run

- **WHEN** a notification resolves to a recorded run whose process has exited
- **THEN** stop and steer are unavailable, and fork is offered only if the
  original worktree still exists at the captured generation and can be
  captured

#### Scenario: Run exits or session is replaced while an action is pending

- **WHEN** a stop or steer action is selected and the run exits or loses live
  session ownership before its worker performs the side effect
- **THEN** the worker refuses the operation and reports that the run is no
  longer live, without targeting the replacement session

#### Scenario: Steer target changes during text entry

- **WHEN** the user enters steer text and the run exits or loses session
  ownership before submission
- **THEN** the worker revalidates ownership, sends no message, and reports the
  stale action

#### Scenario: Fork source generation changes while an action is pending

- **WHEN** a fork action is selected and its source worktree is replaced or
  changes generation before capture begins
- **THEN** the worker refuses the fork without using the replacement worktree

#### Scenario: Fork action does not block the event loop

- **WHEN** the user forks a run
- **THEN** snapshot and worktree operations run off-loop and the host receives
  the result through its worker/channel wake path
