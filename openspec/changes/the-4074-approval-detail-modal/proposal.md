# Decide approvals from a detail modal

Linear: THE-4074

## Why

Approvals were decided from a one-line status prompt with a 3 second repeat
window. It showed no commit, diffstat, worktree or stage, and it let the user
approve a request that no stored record vouched for.

## What changes

- Enter, `y` and `n` on an approval row open one detail modal with explicit
  approve, reject and cancel choices, cancel selected, and no timer.
- An unverified request can only be rejected from the panel; `y` on it is
  refused with the reason.
- The pick is re-checked against the current inbox before it is sent.
