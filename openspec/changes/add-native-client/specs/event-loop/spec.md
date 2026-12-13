# Event Loop

## ADDED Requirements

### Requirement: The wake seam is frontend-neutral

Off-thread producers that a non-terminal frontend or the daemon also needs —
model hydration and the control-client relay — SHALL wake their consumer through
a `Waker` abstraction rather than naming the terminal's waker type. The TUI's
implementation MUST be the existing `TerminalWaker`, so the loop's wake
behaviour is unchanged. Every frontend's loop MUST use the same pure
poll-timeout decision, block with no timeout when idle, and present no frame
when the render decision is `Skip`.

#### Scenario: The TUI is unchanged by the seam

- **WHEN** hydration finishes in the TUI process
- **THEN** it pulses the `TerminalWaker` through the abstraction and the loop
  wakes, drains and renders exactly as before

#### Scenario: A graphical frontend idles

- **WHEN** a graphical client is attached and no pane output, view delta or
  input arrives
- **THEN** its event loop blocks with no timeout and presents no frame

#### Scenario: Pane output in a graphical frontend

- **WHEN** only pane output arrives at a graphical client
- **THEN** the render decision is `Panes`, the client updates that pane's
  drawing alone, and no chrome is rebuilt
