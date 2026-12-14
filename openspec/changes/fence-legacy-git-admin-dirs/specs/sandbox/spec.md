# Sandbox

## ADDED Requirements

### Requirement: Legacy git binds fence other worktrees and submodules

When the sandbox binds the git common dir read-write (remote placements and the
`mode = "full"` structural fallback), it SHALL bind `<common>/worktrees` and
`<common>/modules` read-only and re-open only the current worktree's admin dir
read-write, with that admin dir's control files still pinned read-only. A
fence dir that is a symlink or not a directory SHALL make the shared git dir
and the current admin dir read-only for that launch; a missing one SHALL be
created before it is bound.

#### Scenario: A sibling worktree's commondir is read-only

- **WHEN** a remote or `mode = "full"` fallback sandbox writes
  `<common>/worktrees/<sibling>/commondir`
- **THEN** the write fails, while the current worktree's `HEAD` and `index`
  stay writable

#### Scenario: A submodule's config and hooks are read-only

- **WHEN** such a sandbox writes `<common>/modules/<sub>/config` or
  `<common>/modules/<sub>/hooks/post-checkout`
- **THEN** the write fails
