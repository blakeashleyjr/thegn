## ADDED Requirements

### Requirement: Branch-menu local-branch operands are fully qualified

The branch menu's merge of a selected local branch SHALL pass it to git as
`refs/heads/<branch>`, so a tag or other ref sharing the short name cannot be
selected by git's ref disambiguation order. A caller creating a branch from a
known local branch SHALL use `BranchOps::create_branch_from_local_branch`, which
qualifies the base while `BranchOps::create_branch` continues to accept general
revision expressions.

#### Scenario: Branch and tag share a name

- **WHEN** branch `v1` and tag `v1` both exist and the user merges branch `v1`
- **THEN** the branch tip is merged, not the tagged commit

#### Scenario: Branch creation from a local branch with a same-named tag

- **WHEN** branch `main` and tag `main` point at different commits and a caller
  creates a branch from local branch `main`
- **THEN** the new branch starts at `refs/heads/main` even when ambiguity
  warnings are disabled

### Requirement: Unix owned filter processes are killed as a process group

On Unix, an owned long-running filter-process child SHALL run in its own process
group, and a handshake or request timeout, or a shutdown that escalates to a
kill, SHALL signal the whole group while the leader is still unreaped. A request
whose pathname cannot fit one pkt-line SHALL be refused as an invalid path
before any request bytes are written, leaving the filter usable.

#### Scenario: Shell-wrapped filter stalls

- **WHEN** a filter driver runs under `sh -c` with a non-exec'd descendant and a
  request times out
- **THEN** the descendant is killed with the shell, releasing the pipes

#### Scenario: Over-long pathname

- **WHEN** a request's `pathname=<p>\n` line exceeds the pkt-line data limit
- **THEN** the request fails with an invalid-path error and nothing is written
