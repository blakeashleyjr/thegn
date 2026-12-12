## ADDED Requirements

### Requirement: Overlay search follows rendered terminal text

The terminal history overlay SHALL search the text rendered by each pane's
emulator, including its retained primary-screen scrollback and live screen,
rather than the raw byte-fed transcript. When scrollback text is unavailable,
the overlay SHALL search the emulator's visible grid. A cursor movement or
overwrite SHALL replace the prior displayed text in search results, and worker
snapshots SHALL detect an in-place rendered-line change.

#### Scenario: Cursor-left overwrite replaces prior text in search

- **WHEN** a pane receives `ssh`, moves its cursor left three columns, writes
  `git`, and ends the line
- **THEN** terminal search finds `git` and does not find the overwritten `ssh`

#### Scenario: Full-screen pane search uses its visible grid

- **WHEN** scrollback text is unavailable for a pane
- **THEN** terminal search uses the pane's rendered visible grid as its source
