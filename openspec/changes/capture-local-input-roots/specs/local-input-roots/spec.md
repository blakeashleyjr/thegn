## ADDED Requirements

### Requirement: Capture a verified Git worktree input root

The local content capture API MUST build a canonical root from the current Git
worktree contents, including tracked edits, tracked deletions, executable bits,
eligible untracked paths, and safe relative symlinks. Git exclude rules and
explicit capture exclusions MUST omit untracked inputs. Protected Git metadata,
credential files, and symlinks that escape the root or resolve into excluded
inputs MUST never be included.

Symlink validation MUST resolve intermediate links and reject targets that
escape the root, enter a protected or explicitly excluded path, or depend on a
symlink omitted from the capture. It MUST reject dangling targets and any path
that traverses a regular file as an intermediate component; each component is
validated according to its actual filesystem role. The capture MUST verify
object digests before returning the root. It MUST compare the path inventory
and input metadata across capture and report an error when it detects a
concurrent edit, so the caller can retry instead of using a mixed snapshot.

#### Scenario: Capture a developer's dirty worktree

- **WHEN** capture runs with tracked edits, deletions, executable files,
  eligible untracked files, and safe relative symlinks
- **THEN** the returned canonical root includes their current content and mode
  while omitting deleted and protected inputs

#### Scenario: An input changes during capture

- **WHEN** capture detects a changed path inventory or input metadata
- **THEN** it returns an error and publishes no root

#### Scenario: A link resolves through another link into an excluded path

- **WHEN** a workspace symlink reaches a protected or explicitly excluded
  input through an intermediate symlink
- **THEN** capture rejects the input root

#### Scenario: A link target is dangling or traverses a file

- **WHEN** a workspace symlink names a missing target or places a regular file
  before another path component
- **THEN** capture rejects the input root

### Requirement: Acknowledge durable object writes only after directory sync

The filesystem object store MUST sync object contents before publication and
sync the store directory before acknowledging a new object. Initialization
MUST sync the store directory and its parent before returning successfully. If
a prior write published an object but failed its directory sync, a retry MUST
verify the existing object and complete the directory sync before returning
success.

#### Scenario: Retry an object whose publication was not acknowledged

- **WHEN** publication succeeds but syncing the store directory fails
- **THEN** the write returns an error, and a retry returns success only after
  verifying the object and syncing the directory

#### Scenario: Retry interrupted store initialization

- **WHEN** initialization creates the store directory but fails to sync its
  parent
- **THEN** a subsequent initialization syncs the store and parent before
  returning successfully
