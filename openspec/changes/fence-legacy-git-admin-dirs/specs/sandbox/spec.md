# Sandbox

## ADDED Requirements

### Requirement: Legacy git binds fence other worktrees and submodules

When the sandbox binds the git common dir read-write (remote placements and the
`mode = "full"` structural fallback), it SHALL bind `<common>/worktrees` and
`<common>/modules` read-only and re-open only the current worktree's admin dir
read-write, with that admin dir's control files still pinned read-only. Locally,
a missing fence directory SHALL be created before it is bound. A remote probe
SHALL use an explicit POSIX shell, a deadline and a bounded output capture. If
a remote fence remains absent, the sandbox SHALL omit that fence bind and make
the common and current admin dirs read-only. If a fence is unsafe or cannot be
verified, it SHALL omit that fence bind and make the common, current admin and
worktree mounts read-only so no writable mount can expose the unverified
source. A local unsafe fence SHALL make those mounts read-only when its source
may alias the worktree.

#### Scenario: A sibling worktree's commondir is read-only

- **WHEN** a remote or `mode = "full"` fallback sandbox writes
  `<common>/worktrees/<sibling>/commondir`
- **THEN** the write fails, while the current worktree's `HEAD` and `index`
  stay writable

#### Scenario: A submodule's config and hooks are read-only

- **WHEN** such a sandbox writes `<common>/modules/<sub>/config` or
  `<common>/modules/<sub>/hooks/post-checkout`
- **THEN** the write fails

#### Scenario: A missing remote fence preserves the read-only boundary

- **WHEN** the remote cannot create a missing `<common>/modules` directory
- **THEN** the fence bind is omitted and writes through the common and current
  admin directories fail

#### Scenario: An unverified remote fence cannot alias a writable worktree

- **WHEN** a remote fence probe times out or reports an unsafe source
- **THEN** the fence bind is omitted and the worktree, common and current admin
  mounts are read-only

This requirement protects the shared `<common>/worktrees` and
`<common>/modules` trees. The current linked worktree's own
`<admin>/modules/` remains writable.
