# THE-2592 lane handoff

## Status

Blocked: the native GUI cannot connect to a shared layout owner because the
daemon-owned session protocol is not implemented in this worktree. The GUI
still creates a local `SessionHost`, and the daemon exposes no session-model
snapshot, layout mutation, or revisioned layout subscription API.

## Evidence and remaining work

- `control_wire::EventFrame` has no session-model or layout-delta frame.
- `ControlApi`, HTTP routes, capability catalog, and `thegn_client` have no
  session-model, apply-layout, or layout-subscription operations.
- The service does not own a `SessionModel` or broadcast authoritative layout
  revisions. These prerequisites are explicitly unchecked in phases 2 and 3
  of `tasks.md`.
- Consequently this lane did not change GUI split/focus routing, revision
  handling, reconnect snapshot recovery, or observer mutation authorization.
- No Rust tests or Mac smoke fixture coverage were added. The required
  GUI-to-TUI, TUI-to-GUI, disconnect, reconnect, and observer checks remain
  outstanding until the protocol and daemon owner exist.

## Validation

No build or test command was run, per lane instructions. The specified
repository lint ratchet command ran and reported numerous stale entries in
unrelated shrink-only ratchets; see `.lane/report.md`.

THE-2551 owns render scheduling and quiet-attached repaint behavior. This
layout synchronization lane must not claim or absorb that scheduling work.
