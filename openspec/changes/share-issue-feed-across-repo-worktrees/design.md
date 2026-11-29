# Design

Resolve the active worktree's root checkout once for issue refresh admission
and cache operations. Use that root as the refresh-coalescer key, TTL lookup
key, and issue-cache read/write key. Keep the selected worktree path for
provider routing, linked-issue metadata, and notifications that target a
worktree. Hydration reads the shared cache by repo root while loading links for
the selected worktree.

The CI runs feed remains worktree-keyed and needs its own `(repo root, branch)`
cache slice; that behavior is outside this change.
