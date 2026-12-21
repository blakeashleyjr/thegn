## ADDED Requirements

### Requirement: Overlay search follows rendered terminal text

The terminal history overlay SHALL search the text rendered by each pane's
emulator, including its retained primary-screen scrollback and live screen,
rather than the raw byte-fed transcript. Search SHALL collect wrapped rows from
one primary-screen snapshot so a concurrent feed cannot split history from the
visible grid. When scrollback text is unavailable, the overlay SHALL search the
emulator's visible grid. A cursor movement or overwrite SHALL replace the prior
displayed text in search results, and worker snapshots SHALL detect an in-place
rendered-line change. A jump SHALL resolve the same logical occurrence and
wrapped row span represented by the rendered search result, including a live
line ending at the cursor row.

#### Scenario: Cursor-left overwrite replaces prior text in search

- **WHEN** a pane receives `ssh`, moves its cursor left three columns, writes
  `git`, and ends the line
- **THEN** terminal search finds `git` and does not find the overwritten `ssh`

#### Scenario: Full-screen pane search uses its visible grid

- **WHEN** scrollback text is unavailable for a pane
- **THEN** terminal search uses the pane's rendered visible grid as its source

#### Scenario: Fresh primary-screen search joins and jumps to a wrapped line

- **WHEN** a fresh primary-screen pane renders two identical wrapped logical
  lines and the query occurs only across the wrap in the newer copy
- **THEN** terminal search finds the query in the rendered source
- **AND** selecting the result jumps to the newer copy and includes all of its
  physical rows
