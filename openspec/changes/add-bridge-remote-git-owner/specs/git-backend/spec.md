## Added requirements

### Requirement: Remote bridge ownership is generation-bound

An authenticated bridge SHALL acquire an owner only for an exact Git-registered
worktree. Acquisition SHALL carry a connection-scoped capability, canonical
worktree path, and the captured `WorktreeGeneration`, and SHALL use the bounded
cross-process mutation lock after an identity check and a second identity check
after locking.

Verification SHALL reject missing or released capabilities, sibling paths,
stale/replaced generations, and an unavailable lock before Git mutation is
dispatched. Release and bridge disconnect SHALL drop the lock.

#### Scenario: Registered bridge owner

- **WHEN** an authenticated bridge names its exact registered worktree
- **THEN** it returns the canonical path and exact generation under a
  connection-scoped capability

#### Scenario: Stale or cross-worktree owner

- **WHEN** the record is missing, replaced, stale, contended, or names a
  sibling worktree
- **THEN** admission refuses before invoking a Git mutation

#### Scenario: Crash release

- **WHEN** the bridge connection ends while holding an owner
- **THEN** its owner record and advisory lock are released for a later bridge
  connection

### Requirement: No generic remote mutation widening

Remote Git writes SHALL remain refused without a parent transaction that proves
the registered owner and generation. Adding owner RPCs SHALL NOT extend the
generic bridge command surface or connect to a real provider.
