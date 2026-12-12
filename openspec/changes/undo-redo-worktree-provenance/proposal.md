# Isolate undo and redo provenance by host worktree identity

Linear: THE-388

## Problem

Undo and redo provenance was keyed by `GitLoc::path()`. Remote placements often
share an in-sandbox path such as `/workspace`, so one worktree's reset marks
could alter another worktree's undo plan. Prefix matching also let abbreviated
object IDs classify unrelated reflog resets, while a failed mark read could
silently become an empty mark set.

## Shipped behavior

- Persist marks under the host-side worktree cache key.
- During schema v120 migration, preserve legacy keys still present in the host
  worktree registry and drop ambiguous keys, with a warning when rows are
  dropped.
- Match full object IDs exactly. Abbreviated legacy marks do not match full
  reflog targets.
- Refuse undo or redo planning when mark storage cannot be read. Surface mark
  write failures in the completed operation's status.

## Remaining work

- Add per-reset event records with operation ID, direction, and reflog
  selector. This requires a separate schema and is outside THE-388's slice.

## Non-goals

- Reassigning legacy sandbox-path marks to a remote host worktree. The old key
  did not retain enough identity to do this safely.
