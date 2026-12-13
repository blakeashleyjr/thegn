# control-plane Specification

## ADDED Requirements

### Requirement: A wait resolves its session once

`sessions.wait` SHALL resolve the target session exactly once, after subscribing to the event feed,
and every wait condition SHALL work off that one answer. A session that was live at that lookup and
ends before the condition is met SHALL answer `exited` with its exit code, never not-found or a
conflict.

#### Scenario: A session exits before the wait condition resolves

- **WHEN** a session is live when a wait looks it up and exits before the requested condition resolves
- **THEN** the wait answers `exited` with the session's exit code for every condition

### Requirement: merge.list reads only registered repositories

`merge.list` SHALL resolve the repository whose queue it reads from the worktree registry (a
registered workspace root or a registered worktree's repository root) and SHALL NOT run git on the
caller-supplied path. A path that is not registered SHALL read as an empty queue.

#### Scenario: An unregistered repository has no thegn queue

- **WHEN** a read-scoped caller lists the merge queue of a git repository that thegn has not
  registered, even one with queued rows
- **THEN** the reply is an empty queue and no git command runs against the path

### Requirement: Shared-layout authority does not outlive its session

The daemon SHALL drop a session's shared-layout snapshot and every owner admission for it once the
session has left the live session table, no later than the next shared-layout call, including the
admission of a client that disconnected without releasing it.

#### Scenario: A session ends without its clients releasing

- **WHEN** a session with admitted layout clients ends and another layout call arrives
- **THEN** the ended session's snapshot and owner rows are gone and live sessions keep theirs

### Requirement: worktrees.create always registers what it creates

`worktrees.create` SHALL treat the registry write as part of the create. If registering the new
worktree fails, the daemon SHALL roll the worktree back and report the failure, naming the path; it
SHALL NOT report success, or fail a later step, for a worktree that exists on disk but not in the
registry. If rollback also fails, the caller-visible error SHALL say rollback failed and identify
the path that may still contain the checkout, without exposing raw database diagnostics.

#### Scenario: The registry write fails

- **WHEN** the worktree is added on disk but its registry row cannot be written
- **THEN** the create fails with an error naming the registration and the worktree is removed

#### Scenario: Registration fails and rollback leaves the checkout

- **WHEN** the worktree registry write fails and rollback cannot remove the checkout
- **THEN** the create fails with a safe recovery summary naming the path that may remain
