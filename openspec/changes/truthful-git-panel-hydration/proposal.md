# Keep Git panel hydration truthful when reads fail

Linear: THE-375

## Why

Git panel hydration must distinguish a successful empty observation from a
failed read. Treating a failed probe as an empty result can clear an in-progress
flow or replace useful cached state with fabricated zeros and empty lists.

## What Changes

- Required merge-state probes report read failures, and external-flow sync
  leaves existing flow state alone while the probe is unknown.
- Stash, upstream, and bisect reads distinguish unavailable data from genuine
  absence or an empty result.
- Submodule detection treats only a successfully observed absent `.gitmodules`
  as empty.
- Shared branch and panel header caches adopt only successful observations;
  failed reads retain last-known values and show a dim stale or unavailable
  marker.
- Last-known panel caches are bounded by worktree count and per-worktree row
  count, use per-entry eviction under rotation, and are evicted synchronously
  when a worktree closes. Registry pruning remains the fallback for external
  removals.
- The row bound applies only to retained last-known copies: a successful read
  larger than the limit is returned complete, and its conflict count is
  computed from the complete read.
- Reusable panel snapshots must be complete or are treated as a miss; a
  bounded fallback is never served as current.
- After a failed status read the panel keeps the full last-known conflict
  count apart from the bounded rows, shows status as unavailable, and never
  fabricates conflict progress.

## Impact

- **Service:** Git read result semantics for merge state and upstream counts.
- **Host:** hydration cache handling and panel status markers.
- **No configuration or database change.**
