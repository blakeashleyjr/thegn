# Fence interactive attach for paired devices

## Problem

A phone needs a live terminal view to steer an agent, but `sessions.attach`
can type into a session and resize it for every other client. The Lead is
refused attach outright (`lead_confine`); a device needs a fenced version
that applies the same worktree and agent-pane limits as `sessions.input`.

## Scope in this slice (THE-3189)

- A device policy may list `sessions.attach`. The default phone policy does
  not. `DevicePolicy::with_attach` adds it.
- Before the WebSocket upgrade, a device attach is refused with 403 unless
  the session's worktree is one of the device's worktrees. An interactive
  attach also needs an agent pane unless the policy allows input to every
  pane. An observer attach follows the `sessions.snapshot` rule.
- On the stream, every upstream frame counts against a per-attach token
  bucket (burst 64, 32 frames per second). Input bytes are held to the
  policy's `max_input_bytes`. A frame that breaks either limit closes the
  stream with a policy close frame.
- A device attach resizes the pane only while it is the only attached
  client. Joining a shared pane keeps the pane's current size. A refused
  resize gets a `no_scope` error frame and the stream stays open.
- `SessionFacts` gains `attached_clients`, `rows` and `cols`.
- Revocation closes a device attach like any other pairing stream.

## Not in this slice

- The `thegn pair phone --attach` flag. `thegn pair phone` does not exist yet;
  its `--attach` flag should call `DevicePolicy::with_attach`.
