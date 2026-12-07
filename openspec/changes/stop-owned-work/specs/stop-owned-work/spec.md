# Stop work owned by thegn

## ADDED Requirements

### Requirement: Plan only from recorded ownership

The stop planner SHALL include a process only when its process identity and
process group match a durable ownership record. Worktree targets SHALL match
that exact worktree. Project targets SHALL use registered project-to-worktree
membership, including linked worktrees outside the repository directory.
Process cwd and argv SHALL NOT establish ownership. Legacy records without a
verifiable identity SHALL be reported as refused and SHALL NOT be signalled.

#### Scenario: Unrecorded process is excluded

- **WHEN** a process snapshot contains a process without a matching ownership
  record
- **THEN** the stop plan contains no entry for that process

#### Scenario: Recycled or unverifiable identity is refused

- **WHEN** a recorded pid is absent, has a different start time, or its
  identity cannot be verified
- **THEN** the plan reports the owner and reason without a signalable entry

#### Scenario: Project uses registered worktree membership

- **WHEN** a project's linked worktree is outside its repository directory
- **THEN** that registered worktree is included
- **AND** a nested checkout registered to another project is excluded

### Requirement: Protect the caller and protected group members

The stop planner SHALL refuse a process group if any visible member is the
caller, an ancestor of the caller, or PID 1. The caller's own process group
and process group zero SHALL never be signalled.

#### Scenario: A protected sibling prevents a group stop

- **WHEN** only another process in a candidate group has an ownership record
- **AND** a different group member is the caller or an ancestor
- **THEN** the entire group is refused

### Requirement: Revalidate process and scope ownership before stopping

The stop command SHALL revalidate process identity immediately before TERM and
again before KILL. Process identities SHALL be bound to a boot identifier or
expire across reboots. If a recorded leader has exited, the command MAY stop
its still-live recorded scope only while that scope's ownership remains
verifiable; otherwise it SHALL report a survivor or refusal.

### Requirement: Stop owned work with bounded supervision

The stop command SHALL show an owner-labelled plan for agents, panes, jobs,
remote jobs, and sandboxes. Dry-run SHALL not signal or cancel anything.
Apply SHALL send TERM to authorized groups, wait a bounded grace period
(default five seconds, minimum one second, maximum sixty seconds), then send
KILL to verified survivors. An existing owned systemd scope SHALL be stopped
through the user's systemd manager. The summary SHALL distinguish stopped,
already-gone, refused, and surviving work with reasons, and SHALL return
nonzero when any work survives or cannot be stopped.

#### Scenario: TERM-ignoring child is killed after grace

- **WHEN** an owned child ignores TERM
- **THEN** the command sends KILL after the configured grace period
- **AND** reports any survivor with a nonzero exit status

#### Scenario: Dry-run leaves processes alive

- **WHEN** the command is invoked with `--dry-run`
- **THEN** it prints the plan and sends no signal

### Requirement: Stop lanes and provider-owned work through their owners

The `--lanes` selector SHALL use lane ownership records. Remote jobs and
sandboxes SHALL be cancelled through their provider APIs with bounded waits;
an unreachable provider SHALL be reported without hanging the command.

### Requirement: Untracked process discovery needs separate authorization

`--include-untracked` SHALL list advisory process discoveries separately from
recorded ownership. It SHALL never signal them unless the user supplies both
`--include-untracked` and `--yes-untracked`; `--yes` alone SHALL not authorize
untracked process termination. Unsupported platforms SHALL report that the
advisory scan is unavailable.

### Requirement: Keep stop control lead-confined

The control API SHALL expose `stop.plan` and lead-confined `stop.apply`.
Worker MCP surfaces SHALL not expose apply authority.

### Requirement: Never use process names for ownership or signalling

The stop path SHALL NOT use process-name lookup, argv-pattern matching,
`pkill`, or `pgrep` to select or signal processes.
