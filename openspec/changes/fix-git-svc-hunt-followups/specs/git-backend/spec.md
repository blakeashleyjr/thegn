## ADDED Requirements

### Requirement: Local-branch git operands are fully qualified

A git mutation whose operand is known to be a local branch SHALL pass it to git
as `refs/heads/<branch>`, so a tag or other ref sharing the short name cannot
be selected by git's ref disambiguation order.

#### Scenario: Branch and tag share a name

- **WHEN** branch `v1` and tag `v1` both exist and the user merges branch `v1`
- **THEN** the branch tip is merged, not the tagged commit

### Requirement: Owned filter processes are killed as a process group

An owned long-running filter-process child SHALL run in its own process group,
and a handshake or request timeout, or a shutdown that escalates to a kill,
SHALL signal the whole group while the leader is still unreaped. A request
whose pathname cannot fit one pkt-line SHALL be refused as an invalid path
before any request bytes are written, leaving the filter usable.

#### Scenario: Shell-wrapped filter stalls

- **WHEN** a filter driver runs under `sh -c` with a non-exec'd descendant and a
  request times out
- **THEN** the descendant is killed with the shell, releasing the pipes

#### Scenario: Over-long pathname

- **WHEN** a request's `pathname=<p>\n` line exceeds the pkt-line data limit
- **THEN** the request fails with an invalid-path error and nothing is written
