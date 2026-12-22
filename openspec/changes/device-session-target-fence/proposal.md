# Fence device session-targeted verbs

## Why

M-POL-6 / THE-3146 closes a target-selection gap left by the device verb
allowlist: a device could name an arbitrary session id for snapshot, wait or
input. The target must be resolved and checked against the device's registered
worktrees before the session operation runs.

## What changes

- Device callers' `sessions.snapshot`, `sessions.wait` and `sessions.input`
  requests are fenced to sessions in the device policy's worktrees.
- Input is limited to agent panes. Snapshot and wait remain available for
  other panes in an allowed worktree.
- Unknown sessions and sessions outside the allowlist return the same 403
  response, hiding whether the requested session exists.
- Device waits require `timeout_ms`, clamped to 30 seconds. Regex-based
  `output_matches` waits remain refused.
- Device target refusals are audited with outcome `device_policy` and the
  requested session id as the target.

## Non-goals

- Fencing event streams, attach, or any other session verbs.
- Changing behavior or lookup cost for non-device callers.
- Changing the wire schema.
