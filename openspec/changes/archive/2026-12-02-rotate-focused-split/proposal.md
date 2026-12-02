# Rotate the focused pane's split

## Why

Users need a direct way to change a side-by-side pane arrangement into a
vertical stack while keeping the focused pane and its relative size.

## What Changes

- Add clockwise and counterclockwise rotations for the innermost split holding
  the focused pane.
- Bind them to Alt+] and Alt+[; move top-level app-tab cycling to
  Alt+Shift+] and Alt+Shift+[.
- Persist rotated layouts and ignore a bracket event that is recent mouse-wheel
  residue.

## Impact

- Specs: `panes` and `navigation`.
- Source: `crates/thegn-host/src/center.rs`, keymap registry, and run loop.
