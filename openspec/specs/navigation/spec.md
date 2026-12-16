# Navigation

## Purpose

thegn is navigated entirely from the keyboard across a small set of focusable
chrome zones (sidebar, center panes, right panel, bottom drawer). Focus moves
predictably between zones and panes, and the user can lock focus to the center so
movement keys reach the running program instead of the chrome.

## Requirements

### Requirement: Focus moves between focusable chrome zones

Focus SHALL be movable between the focusable zones — sidebar, center panes, right panel, and bottom drawer — and the currently focused zone MUST be visually indicated.

#### Scenario: Move focus across zones

- **WHEN** the user issues a directional focus-move from the sidebar toward the
  center
- **THEN** focus moves to the center panes and the focused zone is visually
  indicated

#### Scenario: Focus the sidebar directly

- **WHEN** the user invokes the sidebar focus action
- **THEN** the sidebar becomes the focused zone for keyboard navigation

### Requirement: Focus lock pins input to the center panes

A focus-lock action SHALL pin keyboard focus to the center panes so that movement keys are delivered to the running program rather than cycling chrome zones, and toggling it off MUST restore zone navigation.

#### Scenario: Locked focus reaches the pane

- **WHEN** focus lock is enabled and the user presses a movement key
- **THEN** the key is delivered to the focused center pane, not consumed as a
  zone switch

#### Scenario: Unlock restores zone navigation

- **WHEN** focus lock is toggled off
- **THEN** directional movement again cycles between chrome zones

### Requirement: Alt cycles tabs and worktrees

Alt+Left/Right SHALL cycle tabs within the active worktree and Alt+Up/Down
SHALL move between worktrees, with each worktree restoring its own active tab.
When multiple top-level app tabs are available, Alt+Shift+] and Alt+Shift+[
SHALL cycle forward and backward through those tabs. Terminals that report the
shifted key as `}` / `{` with Alt SHALL be accepted. Alt+] and Alt+[ SHALL reach
keymap dispatch for pane split rotation. An Alt bracket or brace chord received
within 200 ms of any mouse report SHALL be discarded as possible split SGR
mouse residue; this SHALL include motion and button reports as well as wheel
reports. Alt+digit tab selection SHALL remain unguarded.

An incomplete split SGR mouse body SHALL expire on the same short residue
deadline as its introducer. After expiry, subsequent keys MUST be dispatched as
ordinary input, even when a key was already ready as the deadline elapsed.
Coordinate fields SHALL accept zero-padded decimal values of any length that
the terminal parser accepts.

#### Scenario: Cycle tabs in the active worktree

- **WHEN** the user presses Alt+Right
- **THEN** the next tab within the active worktree is shown

### Requirement: The worktree tab strip reflects the current tab list

The center tab strip SHALL show every worktree tab when the available width
permits, number tabs from their display order, and visibly highlight the active
tab. When the full list does not fit, it SHALL keep the active tab visible and
show an overflow count for hidden tabs. Tabs opened, resumed, or forked by an
agent SHALL appear in the strip. A tab addition or rename SHALL be visible on
the next rendered frame.

#### Scenario: The active tab remains visible in a narrow strip

- **WHEN** the worktree has more tabs than fit in the center tab strip
- **THEN** the active tab remains visible and the strip announces hidden tabs

#### Scenario: A newly added or renamed tab repaints

- **WHEN** a tab is added or renamed
- **THEN** the next rendered frame shows the updated tab list

#### Scenario: Move between worktrees

- **WHEN** the user presses Alt+Down
- **THEN** the next worktree is activated, restoring that worktree's own active
  tab

#### Scenario: Cycle top-level app tabs backward

- **WHEN** the user presses Alt+Shift+[ (or Alt+{)
- **THEN** the previous top-level app tab is shown

#### Scenario: A mouse drag cannot become a tab or split chord

- **WHEN** an Alt bracket or brace chord arrives within 200 ms of a mouse
  motion, button, or wheel report
- **THEN** the chord is discarded without switching tabs or rotating a split

#### Scenario: An expired split mouse body releases ordinary typing

- **WHEN** an SGR mouse body is incomplete past its residue deadline and the
  next key is already ready for dispatch
- **THEN** the incomplete body is discarded and the ready key is dispatched as
  ordinary input

### Requirement: Workspaces and worktrees are openable via a frecency-ranked palette mode

thegn SHALL provide a palette mode that lists workspaces and their worktrees
ranked by a frecency score (a pure function of open count and recency, so a
frequently and recently used entry outranks a stale one), filtered by the
existing fuzzy matcher, and selecting an entry MUST switch to that worktree's tab
(the existing one-session tab switch) and update its frecency record. An empty
frecency history MUST fall back to recency order without error.

#### Scenario: Frequently used worktree ranks first

- **WHEN** two worktrees have equal open counts but one was opened more recently
- **THEN** the more recently opened worktree ranks higher in the palette

#### Scenario: Selecting an entry switches tabs and records the open

- **WHEN** the user selects a worktree from the frecency palette
- **THEN** thegn switches to that worktree's tab and bumps its frecency record

### Requirement: A pane's cwd can be resolved to its worktree tab (connect to root)

thegn SHALL provide a "connect to root" action that resolves the focused
pane's current working directory to the owning worktree root via git and switches
to that worktree's tab; when the cwd is inside a registered workspace it MUST
focus the matching tab, and when it is outside any registered workspace it MUST
offer to add it rather than failing silently.

#### Scenario: Nested cwd jumps to its worktree tab

- **WHEN** the focused pane's cwd is a nested subdirectory of a registered
  worktree and the user invokes connect-to-root
- **THEN** thegn switches focus to that worktree's tab

#### Scenario: Symlinked workspace paths still jump to the open worktree

- **WHEN** the focused pane's cwd reaches a registered worktree through a
  symlinked path prefix and the user invokes connect-to-root
- **THEN** thegn switches to the matching open worktree tab

#### Scenario: Cwd outside any workspace offers to add it

- **WHEN** the focused pane's cwd is not under any registered workspace and the
  user invokes connect-to-root
- **THEN** thegn offers to add it as a workspace instead of doing nothing

### Requirement: A repository can be cloned and opened in one action

thegn SHALL provide a clone-and-open action that clones a repository URL off
the event loop, registers it as a workspace, and opens its first worktree tab,
raising a clear error on clone failure without blocking the loop.

#### Scenario: Clone and open lands in a worktree tab

- **WHEN** the user runs clone-and-open with a valid repository URL
- **THEN** the repository is cloned off-loop, registered as a workspace, and its
  first worktree tab is opened

### Requirement: tmuxinator/sesh layouts can be imported as a layout source

thegn SHALL parse a tmuxinator or sesh project file into a neutral layout
description (name, root, and windows with cwd and command) offered as a
worktree/layout source, and a malformed project file MUST produce an error rather
than a panic. Automatic discovery MUST skip non-regular files and files larger
than 1 MiB. The import is read-only and MUST NOT modify the source file.

#### Scenario: A tmuxinator project imports as a layout

- **WHEN** the user imports a valid tmuxinator project file
- **THEN** its windows (name, cwd, command) are available as a layout source for a
  worktree

#### Scenario: An imported window keeps its working directory

- **WHEN** an imported window declares a cwd other than the project root, for
  example `root: ~/code/widget/api` in a project rooted at `~/code/widget`
- **THEN** the template pane enters that directory before running the window's
  command: a cwd under the project root is rebased by path components, and a
  relative cwd is resolved from the pane's worktree directory. Both use an
  explicit `./` path so `CDPATH` cannot redirect them. The complete startup
  command list runs only when the directory change succeeds. Literal path
  whitespace is preserved; cwd values with terminal control characters are
  refused because template commands are sent through the PTY. A sesh path is
  the imported project root, so a sesh template uses the selected worktree as
  its cwd. Cwds outside the project root are used as written.

#### Scenario: A malformed project file is rejected

- **WHEN** the user imports a malformed project file
- **THEN** the import fails with an error and no layout is offered
