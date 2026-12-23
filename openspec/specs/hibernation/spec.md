# Hibernation

## Requirements

### Requirement: Live-pane suspension records are isolated from provider snapshots

The hibernation store SHALL persist a live-pane record separately from a
provider snapshot record, including the exact session ID, daemon ID, and
suspension generation. Pane intent and completion SHALL be conditional on that
identity, and provider snapshot reads and sweeps SHALL ignore pane records.
Existing provider snapshot rows SHALL remain readable after migration.
Provider cleanup SHALL delete only snapshot records, even when the same path
has since been claimed by a pane suspension intent. Offline workspace forget
SHALL count and delete both record kinds using the existing repository and
worktree ownership rules. The v139 migration SHALL propagate schema changes
that fail, verify all required columns before stamping the schema version, and
reject an incomplete v139 schema on fast open.

#### Scenario: Migrating a provider snapshot row

- **WHEN** a database with an existing provider snapshot row is upgraded
- **THEN** the row remains readable as a provider snapshot
- **AND** it remains visible to provider snapshot sweeps

#### Scenario: Reading and completing a pane suspension intent

- **WHEN** a pane suspension intent is stored for a session, daemon, and generation
- **THEN** the exact identity is returned as a pane record
- **AND** provider snapshot lookup and sweep do not return it
- **AND** completion succeeds only for the same session, daemon, and generation

#### Scenario: Delayed provider cleanup does not remove pane identity

- **WHEN** provider snapshot cleanup runs for a path now occupied by a pane
  suspension record
- **THEN** the pane session, daemon, and generation remain stored

#### Scenario: Forgetting a workspace accounts for pane records

- **WHEN** an offline workspace forget is counted or applied
- **THEN** owned snapshot and pane records are both included and removed
- **AND** records owned by a sibling workspace remain intact

#### Scenario: Opening an incomplete v139 database

- **WHEN** a database stamped v139 is missing a required hibernation column
- **THEN** opening it fails before snapshot reads can treat it as valid

### Requirement: Live local PTY sessions suspend and resume in place

The host SHALL suspend and resume a daemon-owned local PTY only while its
session ID and child PID still identify the same live process owner. Suspension
SHALL retain the PTY, reader, and actor state, and SHALL NOT launch a replacement
shell. The host SHALL return a typed refusal when the identity is stale, the
process has exited, or the transport cannot prove a resumable process group.

#### Scenario: Resuming the exact local shell

- **WHEN** a live daemon-owned PTY process group is suspended and resumed with
  its original session ID and PID
- **THEN** the same PTY and shell continue with their existing terminal state

#### Scenario: Refusing an unsupported or stale local session

- **WHEN** suspension or resumption is requested for a transport without a
  proven process-group capability, a replaced PID, or an exited process
- **THEN** the operation returns a typed refusal and does not target another
  process

### Requirement: Failed hibernation recovery is isolated per worktree

The host SHALL warn and apply the per-worktree failure backoff when a stale
`destroying` row cannot be completed because its environment, provider,
credentials, credential revocation, or provider destroy is unavailable. A row in
backoff SHALL NOT prevent recovery of another eligible row or selection of a
new hibernation candidate.

#### Scenario: A failed recovery does not block other worktrees

- **WHEN** one stale `destroying` row is in failure backoff and another
  worktree is eligible for hibernation
- **THEN** the host continues to select the eligible worktree
- **AND** the backed-off row is not retried until its backoff expires

#### Scenario: Recovery runs without a hibernation-enabled environment

- **WHEN** an old `destroying` row remains after its environment is removed or
  hibernation is disabled for every configured environment
- **THEN** the host still attempts recovery and reports unavailable environment
  or provider state
- **AND** a failed row enters per-worktree backoff
- **AND** the host skips new candidate selection only when no enabled
  environment can hibernate a worktree

### Requirement: Sidebar hibernation cache survives transient database errors

When refreshing the sidebar's hibernation set, the host SHALL log a database
read failure at debug level and return the cached set unchanged.

#### Scenario: A locked database does not clear hibernation badges

- **WHEN** a hibernation cache refresh cannot read the state database
- **THEN** the previous set of hibernated worktrees remains available to the
  sidebar

### Requirement: Hibernation captures preserve sandbox worktree state

A hibernation capture SHALL record the worktree's commit when `HEAD` resolves,
the symbolic branch name when attached, and tracked changes relative to that
commit. For an unborn branch, capture SHALL use the empty tree as the tracked
change base, report `TG-HEAD none`, and report the symbolic branch name. A
failed tracked-change patch capture SHALL fail the capture rather than publish
a manifest that omits tracked changes.

The capture trailer SHALL list only non-empty artifacts and include each
artifact's byte count and SHA-256 digest. A branch that cannot be resolved to a
symbolic name SHALL be reported as `HEAD`.

#### Scenario: Capturing an unborn branch

- **WHEN** a worktree has no commits and contains staged or unstaged tracked
  changes
- **THEN** its capture reports `TG-HEAD none`, reports its symbolic branch name,
  and includes those changes in the patch based on the empty tree

#### Scenario: Capturing a tracked patch fails

- **WHEN** Git cannot produce the tracked-change patch
- **THEN** hibernation capture fails before publishing an artifact manifest

#### Scenario: Reporting captured artifacts

- **WHEN** a capture artifact is non-empty
- **THEN** the trailer reports its name, byte count, and SHA-256 digest

### Requirement: Local snapshot reads tolerate only in-flight publication aliases

The local snapshot store SHALL reject snapshot files that are not owner-owned,
private regular files, and SHALL reject files with unrelated hard links. A
published local snapshot file SHALL remain readable while its only extra link
is the exact staging alias for that file: a sibling named `.tmp-<name>-<32
lowercase hexadecimal digits>` with the same device, inode, and link count of
two, created by the local publisher between hard-linking its staging file and
unlinking that staging name. Listing a snapshot prefix SHALL skip stray
non-directory entries and directories whose names are not valid snapshot IDs
with a warning, while continuing to refuse symlinked entries.

#### Scenario: Reading a snapshot with an interrupted local publication

- **WHEN** a published local snapshot file and its manifest each have an exact
  staging alias sibling left by a publisher interrupted between link and unlink
- **THEN** reads of the manifest and artifact succeed and the snapshot remains
  listed for its key

#### Scenario: Refusing an unrelated hard link

- **WHEN** a snapshot file has a second link outside the snapshot directory, a
  malformed or overlapping staging name, or more than one staging link
- **THEN** reading the snapshot file fails with a multiple-link error

#### Scenario: Skipping invalid snapshot directory names

- **WHEN** a snapshot prefix contains a directory whose name is not UTF-8 or
  is not a valid snapshot ID component
- **THEN** listing skips that directory with a warning and still returns valid
  snapshots
- **AND** a symlinked entry in the prefix still fails listing
