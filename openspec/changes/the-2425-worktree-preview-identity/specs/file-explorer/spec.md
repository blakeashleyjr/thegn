## ADDED Requirements

### Requirement: Browser preview follows the selected Files document

The Files section MAY open the selected regular file in a browser preview, and
the palette MAY offer the same action only while Files has such a selection.
Browser preview SHALL retain the selected worktree and file identity defined
by `browser-preview`; switching worktrees revokes the browser file session.
The existing terminal preview remains available when browser-file-preview
capability is disabled or the selected provider lacks bounded reads.

#### Scenario: Open from Files or the palette

- **WHEN** the user opens the selected regular file from Files or the palette
- **THEN** the browser preview refers to that file in the selected worktree

#### Scenario: Provider or browser capability is unavailable

- **WHEN** the selected provider lacks bounded reads or browser-file-preview
  capability is disabled
- **THEN** the terminal Files preview remains available and the browser action
  is unavailable
