# Reversibly suspend idle worktrees

## Summary

Suspend an opened worktree after its configured idle deadline while preserving
its live shell for selection-driven resume. The deadline defaults to five
minutes and can be disabled with zero.

## Scope

Track input, pane output, and visibility in the host loop. Keep visible or busy
worktrees ineligible, and also exclude agent sessions, unread output,
attention, and pending launches. Fold eligible deadlines into the shared poll
timeout and use the reversible suspend path.

The existing provider hibernator snapshots and destroys compute; it does not
preserve the live shell and is not this feature's suspend path.
