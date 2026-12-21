# Confirmed gone worktree forgetting

## Change

Harden the sidebar's folder-gone actions so they retain rows whenever filesystem or Git state is inconclusive. Treat an existing directory without a `.git` checkout marker as a gone remnant even when Git still lists it. Delete only the unchanged registry row, preserve vanished-tab rows for the badge, align `wt list` with sidebar projection, and report completion or failure.

## Impact

The central compile and test gate remains pending.
