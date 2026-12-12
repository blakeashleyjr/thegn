# Merge Queue

## ADDED Requirements

### Requirement: Merge gate workspace inputs

Before running a candidate gate, thegn SHALL remove untracked and ignored paths
from a reused gate worktree. After setup and after the gate command, thegn SHALL
verify that the index and tracked files still match the candidate commit and
that no untracked or ignored paths remain. Any mismatch SHALL produce an
infrastructure error and SHALL NOT accept a green verdict.

#### Scenario: Setup leaves a workspace input

- **WHEN** `gate_setup_command` creates or changes a tracked, untracked, or
  ignored path in the source worktree
- **THEN** the gate returns an infrastructure error without running
  `gate_command`

#### Scenario: Gate leaves a workspace input

- **WHEN** `gate_command` exits successfully but changes tracked files or
  leaves untracked or ignored paths in the source worktree
- **THEN** the gate returns an infrastructure error and does not accept the
  green result

#### Scenario: Reused checkout contains ignored state

- **WHEN** an earlier candidate leaves ignored or untracked files in a reused
  gate worktree
- **THEN** those files are removed before the next candidate is materialized
