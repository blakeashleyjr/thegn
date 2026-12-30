## ADDED Requirements

### Requirement: The repo map is available in Symbols

The Symbols section SHALL show the ranked, line-budgeted map for the exact
selected worktree when opened by the `map` palette action. Map loading and any
first-use index crawl MUST run off the compositor. The view SHALL show its line
budget and whether the index is partial or missing, support an optional
repo-relative file scope, and provide an explicit action that copies the
structured map result.

#### Scenario: Open the active worktree map

- **WHEN** the user selects the repo-map action from the command palette
- **THEN** Symbols shows the typed repo map for the selected worktree
- **AND** the action is discoverable by `map`, `thegn map`, and `semantic.map`

#### Scenario: A loaded map survives background refresh

- **WHEN** a panel hydration lands for the worktree whose map is loaded
- **THEN** the map stays visible without another palette action
- **AND** a map loaded for one worktree is never shown for a different one

#### Scenario: Scope the map to a file

- **WHEN** the user scopes the selected map row to its file
- **THEN** the same ranked map data is narrowed to that repo-relative file and
  the line budget is applied to the scoped result

#### Scenario: Copy the structured map

- **WHEN** the user explicitly selects copy in map view
- **THEN** the clipboard receives the JSON map envelope with worktree, index
  state, totals, and rows for the current scope
