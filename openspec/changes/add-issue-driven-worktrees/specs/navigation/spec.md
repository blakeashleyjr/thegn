# Navigation

## ADDED Requirements

### Requirement: An issue can be turned into a worktree tab in one action

thegn SHALL provide a start action (the `s` key) on a selected issue, in both
the Issues and Mine sections of the work surface, that creates a worktree for
it — deriving its branch from the issue via a configurable session-name
template (tokens `{identifier}`/`{slug}`/`{provider}`), creating the worktree
off the event loop, and adding and focusing its tab — and records the
issue↔worktree binding in the existing link store so the panel marks it linked
and the binding survives a restart. The existing `b` (branch-from-issue) and
`D` (agent dispatch) actions MUST remain unchanged. This worktree-creation path
MUST NOT depend on the AI layer.

#### Scenario: Starting an issue creates and opens its worktree tab

- **WHEN** the user presses `s` on a selected issue with
  `auto_create_worktree` enabled
- **THEN** a worktree is created off-loop with a branch derived from the issue and
  its tab is added and focused

#### Scenario: The issue↔worktree binding is recorded

- **WHEN** an issue's worktree is created
- **THEN** the issue is recorded as linked to that worktree and shown as linked in
  the work panel, persisting across restart

#### Scenario: Starting an already-linked issue focuses its worktree

- **WHEN** the user presses `s` on an issue whose linked worktree is open or
  registered
- **THEN** that worktree is focused and no new worktree is created

#### Scenario: Start without auto-create only focuses

- **WHEN** `auto_create_worktree` is disabled and the issue has no linked
  worktree
- **THEN** no worktree is created and the status line explains why

#### Scenario: Started branch names are sanitized and collision-safe

- **WHEN** the template expands to characters outside `[a-z0-9-]`, or to a
  branch that already exists
- **THEN** the branch is sanitized to `[a-z0-9-]` (at most 48 characters
  before the prefix) and suffixed `-1`, `-2`, … until it is free

#### Scenario: Worktree creation works with no agent

- **WHEN** no agent is configured
- **THEN** the start action still creates and opens the worktree tab

### Requirement: An agent can optionally be launched seeded with the issue's context

thegn SHALL, when `auto_launch_agent` is enabled and an agent is configured,
launch an agent as a visible pane in the new worktree seeded with the issue's
title, body, and URL as initial context; when the option is off or no agent is
configured, no agent is launched and the worktree-creation action still completes.

#### Scenario: Agent launches with issue context

- **WHEN** an issue's worktree is created with `auto_launch_agent` enabled and an
  agent configured
- **THEN** an agent is launched as a visible pane with the issue's title, body, and
  URL as initial context

#### Scenario: No agent launch when disabled

- **WHEN** `auto_launch_agent` is disabled
- **THEN** the worktree is created and opened with no agent launched
