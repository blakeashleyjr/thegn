# Stop work owned by thegn

## Requirements

### Requirement: Plan only from recorded process ownership

The stop planner SHALL include a process only when its pid, start time, process
group, and target worktree match a durable ownership record. Project targets
include records whose worktree is the project root or a descendant of it.
Process cwd and argv SHALL NOT establish ownership.

#### Scenario: Unrecorded process is excluded

- **WHEN** a process snapshot contains a process without a matching ownership
  record
- **THEN** the stop plan contains no entry for that process

#### Scenario: Recycled pid is refused

- **WHEN** a recorded pid exists in the process table with a different start
  time
- **THEN** the plan records a start-time mismatch refusal and contains no stop
  entry for that record

#### Scenario: Caller group or ancestor is refused

- **WHEN** a record identifies the caller's process group or an ancestor pid
- **THEN** the plan records a caller-or-ancestor refusal and contains no stop
  entry for that record
