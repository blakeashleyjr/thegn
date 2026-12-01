## Requirements

### Requirement: Read a committed image baseline safely

The host SHALL resolve the active worktree's `HEAD` to one commit and resolve
the requested normalized relative image path to a regular blob in that commit.
It SHALL return the commit id, blob id, and blob bytes together so callers can
label and retain an immutable baseline.

The lookup SHALL use literal path matching, SHALL NOT follow replacement
objects or trigger lazy fetches, and SHALL NOT modify the checkout or index.
The Git operation SHALL run through the bounded process runner with a deadline
and a maximum captured size of 32 MiB. Paths outside the image preview route
and paths that escape the worktree SHALL be rejected. A path absent from the
commit SHALL be reported as absent, allowing the caller to identify an added
image.

#### Scenario: Read a tracked image

- **WHEN** an image path exists in the active worktree's current `HEAD`
- **THEN** the reader returns that commit id, its exact blob id, and bounded
  bytes from that blob
- **AND** working-tree edits do not change the returned baseline

#### Scenario: Read an added or renamed image path

- **WHEN** an image path is absent from the active worktree's current `HEAD`
- **THEN** the reader reports no baseline for that path

#### Scenario: Same path in separate worktrees

- **WHEN** two authorized worktrees contain the same image path at different
  `HEAD` commits
- **THEN** each lookup returns the blob from the `HEAD` of the supplied
  worktree

#### Scenario: Reject unsafe or oversized input

- **WHEN** the requested path is not a normalized relative image path, Git
  cannot resolve the repository, or the blob exceeds 32 MiB
- **THEN** the reader returns an error without returning partial image bytes
