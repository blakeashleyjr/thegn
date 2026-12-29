## ADDED Requirements

### Requirement: Idle worktrees suspend reversibly

An opened worktree SHALL become eligible for automatic suspension after
`worktree.auto_suspend_secs` seconds without input, pane output, or visibility.
The setting SHALL default to `300`; a value of `0` SHALL disable automatic
suspension. A worktree that is visible, has foreground work or an agent
session, has unread output or attention, or has a pending launch MUST NOT be
suspended. Suspension SHALL preserve the live shell state through the
reversible worktree suspend path, and selecting a suspended worktree SHALL
resume that state.

#### Scenario: Default idle deadline suspends an eligible worktree

- **WHEN** an opened worktree has had no input or pane output for 300 seconds,
  is not visible, and has no exclusion condition
- **THEN** its live shell is suspended reversibly

#### Scenario: Activity resets the idle deadline

- **WHEN** input, pane output, or visibility occurs in an opened worktree
- **THEN** its idle deadline restarts from that activity

#### Scenario: Busy or attended worktrees remain active

- **WHEN** an opened worktree has foreground work, an agent session, unread
  output, attention, a pending launch, or is visible
- **THEN** automatic suspension is deferred

#### Scenario: Selecting a suspended worktree resumes its shell

- **WHEN** the user selects a worktree suspended by the idle policy
- **THEN** the preserved live shell state resumes
