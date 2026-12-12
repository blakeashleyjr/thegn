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

#### Scenario: Tear down an SSH environment

- **WHEN** `env down` pulls back and removes an SSH worktree
- **THEN** it attempts to reap that worktree's dtach/mosh masters and sockets before removing its remote directory
