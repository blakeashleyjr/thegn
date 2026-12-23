## Added requirements

### Requirement: Remote bridge ownership is generation-bound

An authenticated bridge SHALL acquire an owner only for an exact Git-registered
worktree. Acquisition SHALL carry a connection-scoped capability, canonical
worktree path, and the captured `WorktreeGeneration`, and SHALL use the bounded
cross-process mutation lock selected by the Git common directory captured in
the first verified identity, followed by a second identity check after locking.
Acquisition SHALL NOT resolve `.git` or `commondir` from the mutable worktree
path again to choose that lock. A temporary redirection of the worktree's
`.git` gitfile to another repository during lock acquisition SHALL leave the
owner contending on the originally captured common directory.

Verification SHALL reject missing or released capabilities, sibling paths,
stale/replaced generations, and a missing, replaced, symlink-substituted, or
otherwise unverifiable held lock before Git mutation is dispatched. Verification
SHALL compare the identity captured from the acquired lock handle against the
current lock path without following symlinks. Release and bridge disconnect SHALL
drop the lock.

Bridge disconnect SHALL NOT wait for an owner acquisition that is still
inspecting Git or waiting for a contended mutation lock. The acquisition SHALL
observe the disconnect, stop waiting, and install no owner; a lock it obtains
concurrently with the disconnect SHALL be dropped rather than installed.

The serialized capability SHALL be a 64-character hexadecimal token.
Deserialization SHALL apply the same validation as token construction and
normalize accepted tokens to lowercase before they are used as owner keys.

#### Scenario: Registered bridge owner

- **WHEN** an authenticated bridge names its exact registered worktree
- **THEN** it returns the canonical path and exact generation under a
  connection-scoped capability

#### Scenario: Stale or cross-worktree owner

- **WHEN** the record is missing, replaced, stale, contended, or names a
  sibling worktree
- **THEN** admission refuses before invoking a Git mutation

#### Scenario: Lock file removed or replaced while owned

- **WHEN** the common-directory `thegn-git.lock` disappears, is recreated at the
  same path, or is substituted with a symlink after the owner acquired it,
  including a symlink resolving to the held inode
- **THEN** verification refuses admission even though the worktree registration
  and generation are unchanged

#### Scenario: Crash release

- **WHEN** the bridge connection ends while holding an owner
- **THEN** its owner record and advisory lock are released for a later bridge
  connection

#### Scenario: Disconnect during a contended acquire

- **WHEN** the bridge connection ends while an owner acquisition is waiting for
  a busy repository's mutation lock
- **THEN** connection teardown proceeds without waiting out the lock budget,
  and the abandoned acquisition ends without installing an owner

#### Scenario: Capability tokens are validated when received

- **WHEN** a bridge request deserializes a capability token
- **THEN** only 64-character hexadecimal tokens are accepted, and accepted
  tokens are normalized to lowercase before lookup

### Requirement: No generic remote mutation widening

Remote Git writes SHALL remain refused without a parent transaction that proves
the registered owner and generation. Adding owner RPCs SHALL NOT extend the
generic bridge command surface or connect to a real provider.
