## ADDED Requirements

### Requirement: SSH worktree removal reaps interactive sessions

When an SSH placed worktree is removed or its environment is torn down, the
host MUST attempt to stop every `dtach` or `mosh-server` master associated with
that remote worktree and remove each associated `dtach` socket before removing
the remote worktree directory. Reaping MUST be idempotent and best-effort. A
host that is unreachable MUST produce a warning without preventing removal.

#### Scenario: Remove an SSH worktree with a live detached pane

- **WHEN** `wt rm` removes a worktree placed on an SSH host
- **THEN** it stops the remote dtach/mosh session masters for that worktree and
  removes their dtach sockets before the remote directory is removed

#### Scenario: SSH host is unreachable during removal

- **WHEN** the remote session reaper cannot reach the SSH host
- **THEN** removal continues after a warning

#### Scenario: Reap an already-removed session

- **WHEN** the remote session reaper runs after the worktree's session is gone
- **THEN** it succeeds without changing unrelated sessions

#### Scenario: Worktree paths contain backslashes or repeated whitespace

- **WHEN** `wt rm` reaps sessions for a remote worktree whose path contains a
  backslash, repeated spaces, or a tab
- **THEN** it matches the exact command arguments for that path and stops only
  the associated session masters

#### Scenario: Select the session master by its program name

- **WHEN** the worktree's process tree contains a `dtach` or `mosh-server`
  program and another process merely mentions that name in its arguments
- **THEN** the reaper stops the actual master and leaves the other process
  running

#### Scenario: Tear down an SSH environment

- **WHEN** `env down` pulls back and removes an SSH worktree
- **THEN** it attempts to reap that worktree's dtach/mosh masters and sockets before removing its remote directory
