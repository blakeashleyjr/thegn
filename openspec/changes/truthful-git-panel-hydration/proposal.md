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
- Bridged upstream counts use the successful porcelain-v2 status observation;
  malformed output and command failures remain unavailable. Submodule
  detection treats only a successfully observed absent `.gitmodules` as empty.
- Shared branch and panel header caches adopt only successful observations;
  failed reads retain last-known values and show a dim stale or unavailable
  marker.
- Last-known panel caches are bounded by worktree count and per-worktree row
  count, use per-entry eviction under rotation, and are evicted synchronously
  when a worktree closes. Registry pruning remains the fallback for external
  removals.

## Impact

- **Service:** Git read result semantics for merge state and upstream counts.
- **Host:** hydration cache handling and panel status markers.
- **No configuration or database change.**
