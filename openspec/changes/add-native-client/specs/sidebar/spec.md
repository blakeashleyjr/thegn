# Sidebar

## MODIFIED Requirements

### Requirement: Persisted sidebar view state is tombstone-free and pruned

The sidebar's persisted view state SHALL live in the client-preferences
document (`client-prefs.json` in the profile's state directory; the `sidebar`
group of the document defined by the native-client capability), never in the
workspace state database. It is state of the seat, not of a workspace, so a
second client attached to the same workspace keeps its own. Boolean keys
(`collapse:*`, `pin:*`, `more_open:*`) MUST be stored by presence and removed

- never tombstoned with a `"0"` value - when they return to their default
  state. A document that is missing or predates the store MUST import the legacy
  `ui_state` scope `sidebar` once and mark the `sidebar` group migrated; the
  import sweeps legacy tombstone rows and rewrites legacy sort-mode spellings
  (`activity`) to the canonical value, and the legacy rows are never read or
  written again. Removing a workspace, worktree, or folder MUST prune its
  `collapse:`/`pin:` keys by whole path segment (`myrepo/fix` never takes
  `myrepo/fixup`, and `folder:1` never takes `folder:10`) so the document never
  accumulates orphans. Writes MUST be coalesced and performed off the event loop.

#### Scenario: Unpinning deletes the key

- **WHEN** the user unpins a row
- **THEN** its entry is removed from the document's pin list rather than kept
  with a false value

#### Scenario: Removing a workspace prunes its view keys

- **WHEN** a workspace is removed
- **THEN** every `collapse:`/`pin:` key under its slug (including folder and
  worktree variants) is deleted from the document

#### Scenario: An existing install keeps its sidebar

- **WHEN** a profile that stored its sidebar view state in `ui_state` starts
  with no `sidebar` group marked migrated
- **THEN** the pins, collapse marks, sort mode and width are imported once and
  the next start reads only the document

#### Scenario: The sidebar does not touch the database

- **WHEN** the user collapses, pins, sorts or resizes the sidebar
- **THEN** no workspace-state write occurs and the change is persisted by the
  preferences writer within its debounce window
