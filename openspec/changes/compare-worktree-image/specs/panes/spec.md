## Requirements

### Requirement: Pane keyboard aliases respect extended-key opt-in

When forwarding Ctrl+/ or Ctrl+2 through Ctrl+8, the host SHALL send the
traditional xterm control byte to panes that have not opted into extended
keyboard keys. For panes that have opted in, the host SHALL preserve the
character and modifier in CSI-u so the chord remains distinguishable from
another chord with the same control byte. Shift+Enter SHALL use CSI-u only for
panes that opted in and SHALL retain the legacy carriage-return fallback for
other panes.

#### Scenario: Legacy and extended pane keyboard forwarding

- **WHEN** Ctrl+/, Ctrl+2, Ctrl+3, Ctrl+4, Ctrl+5, Ctrl+6, Ctrl+7 or Ctrl+8
  reaches a pane
- **THEN** a legacy pane receives the xterm control byte and an extended-key
  pane receives the corresponding CSI-u key and modifier

#### Scenario: Shift+Enter reaches a legacy pane

- **WHEN** Shift+Enter reaches a pane without extended-key opt-in
- **THEN** the pane receives the legacy carriage-return byte
