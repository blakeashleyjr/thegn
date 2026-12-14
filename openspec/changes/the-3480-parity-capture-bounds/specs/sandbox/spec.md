# sandbox delta

## ADDED Requirements

### Requirement: Local parity capture is memory-bounded and handles an unborn HEAD

Local parity capture SHALL hash untracked files by streaming them, without
holding a whole file in host memory. Each upload artifact (commit bundle,
tracked patch, untracked tar) SHALL be at most 512 MiB; a larger artifact SHALL
be refused before it is read into memory, with a reason that names the
artifact and the cap. When the worktree's branch has no commits, capture SHALL
carry no commit bundle, SHALL diff tracked files against the empty tree, and
SHALL carry untracked files in the tar. The provisioning warning for a failed
parity step SHALL include the error's full cause chain.

#### Scenario: Oversized untracked tar

- **WHEN** the untracked files of a worktree archive to more than the cap
- **THEN** parity capture fails naming the tar artifact and the upload cap, and
  nothing is uploaded

#### Scenario: Worktree with no commits

- **WHEN** a worktree has staged and untracked files but no commits
- **THEN** parity capture succeeds with the staged files in the patch and the
  untracked files in the tar
