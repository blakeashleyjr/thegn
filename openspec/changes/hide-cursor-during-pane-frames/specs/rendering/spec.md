## ADDED Requirements

### Requirement: Pane frames hide intermediate host cursor positions

The host renderer SHALL hide the hardware cursor before emitting any cell or
cursor movement for a frame, and SHALL restore the resolved cursor visibility
only after the final cursor position has been emitted. The focused pane's
hardware cursor SHALL be visible only when its inner application has cursor
visibility enabled in the same grid snapshot used for composition. Explicit
input-field cursor claims continue to take precedence.

#### Scenario: TUI redraw has no visible intermediate cursor

- **WHEN** a pane hides its cursor, performs multiple cursor moves and writes,
  then shows it at its final position
- **THEN** the emitted host frame hides the cursor before painting, keeps it
  hidden through intermediate positions, and shows it at the final position

#### Scenario: Inner application hides its cursor

- **WHEN** a pane's composed grid snapshot records the inner cursor hidden
- **THEN** the focused pane does not make the host hardware cursor visible
