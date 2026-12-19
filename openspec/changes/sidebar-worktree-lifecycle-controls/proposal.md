# Make worktree lifecycle controls discoverable

## Why

The sidebar already supports filing and removing selected worktrees, but the
palette does not advertise the CLI aliases and reopening a closed worktree is
still available only through the CLI. Users need these lifecycle operations
from the relevant repository or worktree context.

## What Changes

- Make folder and remove actions searchable by task name and CLI alias.
- Add a repo-scoped typed reopen action that can find registered closed
  worktrees and refresh the sidebar after success.
- Preserve exact repository and worktree identity, existing folder mutation,
  destructive confirmation, removal transaction, and failure reporting.

## Impact

- **Specs:** `sidebar` — lifecycle actions, identity, confirmation, and failure
  behavior.
- **Code:** host action catalog, sidebar GUI, and daemon worktree operations.
- **Proof:** isolated-repository keyboard, palette, pointer, cancellation, and
  cleanup-failure regression coverage.
