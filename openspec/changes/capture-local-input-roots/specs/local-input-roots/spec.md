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
validated according to its actual filesystem role. A symlink target ending in a
directory separator or a final `.` component MUST resolve to a directory, and
every intermediate directory traversed by a target MUST be represented in the
captured tree.
Capture MUST reject any workspace path whose parent component is a symlink
rather than reading payloads through it. The capture MUST verify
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

#### Scenario: A tracked directory becomes a file

- **WHEN** a tracked path's parent directory has been replaced by a file
- **THEN** capture records the tracked path as deleted and includes the file

#### Scenario: A tracked input's parent is replaced by a symlink

- **WHEN** a tracked input's parent directory has been replaced by a symlink
- **THEN** capture rejects the input root without capturing the outside payload

#### Scenario: A link target requires a directory or an omitted intermediate

- **WHEN** a symlink target ends in a directory separator or a final `.`
  component and resolves to a file, or passes through a directory omitted from
  the captured tree
- **THEN** capture rejects the input root
