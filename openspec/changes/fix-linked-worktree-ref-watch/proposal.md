# Restore linked-worktree ref watch coverage

Linear: THE-2531

## Why

A linked worktree can have a private gitdir whose `refs/` directory does not
exist yet, while the common gitdir still has the shared refs. Treating the
missing private directory like a failed shared-ref watch withholds the
generation claim during normal registration on some Git/platform combinations.

## Scope

Keep the private gitdir parent watch active when its `refs/` directory is
absent, withdraw coverage when that directory appears, and re-register it
recursively before publishing a replacement claim. Shared refs and all real
watch errors remain fail-closed. Reconcile a private refs directory that
appears during registration before publishing the initial claim.

## Non-goals

This does not weaken coverage for an unreadable or non-directory path, change
the linked-worktree fixture to hide a real failure, or alter ledger ownership.

## Impact

The normal linked-worktree generation claim becomes available when only the
private gitdir's optional `refs/` directory is absent. Shared refs, watcher
errors, and registrations that exceed the watch cap remain fail-closed.
