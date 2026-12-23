# Recover the GUI renderer after GPU device loss

## Why

wgpu reports uncaptured errors through a default panic handler, and a lost
device leaves the GUI retrying presents until its window stalls. Neither path
gives the user a useful recovery or diagnostic signal.

## What Changes

- Record uncaptured wgpu errors and device-loss callbacks in shared GPU health
  state without panicking.
- Recreate desktop GPU resources on the existing window after device loss;
  report a fatal reload instruction in the browser.
- Show a one-time notice when repeated present failures stall drawing.

## Scope

- `gui/thegn-gfx/src/gpu.rs`
- `gui/thegn-gui/src/loop_core.rs`
- `gui/thegn-gui/src/shell.rs`
- `gui/README.md`
