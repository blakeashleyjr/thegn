## MODIFIED Requirements

### Requirement: Alt cycles tabs and worktrees

Alt+Left/Right SHALL cycle tabs within the active worktree and Alt+Up/Down
SHALL move between worktrees, with each worktree restoring its own active tab.
When multiple top-level app tabs are available, Alt+Shift+] and Alt+Shift+[
SHALL cycle forward and backward through those tabs. Terminals that report the
shifted key as `}` / `{` with Alt SHALL be accepted. Alt+] and Alt+[ SHALL reach
keymap dispatch for pane split rotation.

#### Scenario: Cycle tabs in the active worktree

- **WHEN** the user presses Alt+Right
- **THEN** the next tab within the active worktree is shown

#### Scenario: Move between worktrees

- **WHEN** the user presses Alt+Down
- **THEN** the next worktree is activated, restoring that worktree's own active
  tab

#### Scenario: Cycle top-level app tabs backward

- **WHEN** the user presses Alt+Shift+[ (or Alt+{)
- **THEN** the previous top-level app tab is shown
