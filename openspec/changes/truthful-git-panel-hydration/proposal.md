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
- Shared branch and panel header caches adopt only successful observations;
  failed reads retain last-known values and show a dim stale or unavailable
  marker.

## Impact

- **Service:** Git read result semantics for merge state and upstream counts.
- **Host:** hydration cache handling and panel status markers.
- **No configuration or database change.**
