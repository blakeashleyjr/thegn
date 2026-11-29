# Hide the host cursor while painting pane frames

## Why

The compositor emits several cursor moves while painting a diff. The host
terminal displays those intermediate positions unless the cursor is hidden
before the frame bytes are written. The pane emulator also needs to preserve
the inner application's DEC cursor visibility so the final host cursor matches
the pane.

## Scope

Hide the host cursor at the start of each emitted frame, restore it only after
the frame's final cursor position, and resolve the focused pane caret from the
visibility captured with its composed grid. Keep input-field cursor claims and
the snapshot-position behavior intact.
