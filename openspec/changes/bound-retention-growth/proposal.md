# Bound storage and replay retention growth

## Summary

Complete finite size and age retention across replay, state database tables,
long-running logs, sandbox caches, and emulator cell state. Keep maintenance work
off the event loop and disclose replay history that is unavailable after
retention or allocation limits.

## Scope

- Bound replay search and overlay allocations, including scrollback columns,
  and expire idle replay history.
- Bound container event and CI log table rows and age across active and inactive
  worktrees.
- Enforce size and age retention while log writers remain active and bound
  aggregate private sandbox cache storage without deleting active mounts.
- Bound per-cell combining-character state on live pane feeds.
- Publish fallback diagnostics atomically and read only bounded regular files
  without following links.
- Add focused regressions and a ten-pane retention soak with plateau and
  oldest-first eviction assertions.

## Status

Implementation and runtime evidence remain incomplete. The lane stays partial
until focused regressions and the soak pass on the project runner.
