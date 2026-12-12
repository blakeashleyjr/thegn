# Isolate SSH projections by environment

## Why

Named environments can point at the same SSH host and remote directory while
representing different execution profiles. Sharing one local projection allows
one profile's sync or teardown to affect another profile's working copy.

## What Changes

- Include the selected environment name in the versioned SSH projection
  mountpoint digest and owner identity.
- Keep existing host/path legacy candidates available for conservative cleanup.

## Scope

This change isolates named environments. Worktree identity, per-launch
generations, cross-process lease lifecycle, and crash reconciliation remain
follow-up work because projection construction currently receives no worktree
identity.

## Impact

- **Roadmap**: sandbox projection ownership (THE-508).
- Affected specs: `sandbox`.
