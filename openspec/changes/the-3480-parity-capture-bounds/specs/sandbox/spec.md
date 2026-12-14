# sandbox delta

## ADDED Requirements

### Requirement: Local parity capture is memory-bounded and handles an unborn HEAD

Local parity capture SHALL hash untracked files by streaming them, without
holding a whole file in host memory. Fingerprinting and capture SHALL spool
tracked diffs to disk and check their size before loading an accepted patch
into memory. Each upload artifact (commit bundle, tracked patch, untracked tar)
SHALL be at most 256 MiB to fit the provider file-write limit; a larger artifact
SHALL be refused before it is read into memory, with a reason that names the
artifact and the cap. When the worktree's branch has no commits, capture SHALL
carry no commit bundle, SHALL diff tracked files against the empty tree, and
SHALL carry untracked files in the tar. Replay of an unborn worktree requires a
repository transport that creates a checkout (an origin clone or bundle seed);
an originless worktree without a checkout SHALL not claim to have replayed
parity. The provisioning warning for a failed parity step SHALL include the
error's full cause chain.

#### Scenario: Oversized untracked tar

- **WHEN** the untracked files of a worktree archive to more than the cap
- **THEN** parity capture fails naming the tar artifact and the upload cap, and
  nothing is uploaded

#### Scenario: Worktree with no commits and a repository transport

- **WHEN** a worktree has staged and untracked files but no commits
- **THEN** parity capture succeeds with the staged files in the patch and the
  untracked files in the tar

#### Scenario: Oversized tracked patch

- **WHEN** the tracked patch exceeds the upload cap
- **THEN** capture refuses it after spooling to disk and before reading it into
  host memory
