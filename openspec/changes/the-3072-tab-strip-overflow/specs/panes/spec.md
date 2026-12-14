# panes

## MODIFIED Requirements

### Requirement: The tab strip lays out long titles within its available cells

The center tab strip SHALL use sanitized terminal display-cell widths and whole grapheme clusters for tab titles. When all titles fit, it SHALL preserve them unchanged. When they do not, it SHALL abbreviate longer titles with a middle ellipsis while keeping titles distinguishable, and SHALL keep the active tab visible. If even minimum-width titles do not fit, it SHALL show a contiguous window containing the active tab and report hidden tabs with clickable overflow controls. Clicking an overflow control SHALL select an adjacent hidden tab. Vertical wheel input over the tab-chip area SHALL move to an adjacent tab while keeping it visible. Hovering an abbreviated chip SHALL show its full title in the status line and leaving the strip SHALL restore the prior status. Overflow controls SHALL not overlap the pin or environment chips.

#### Scenario: Overflow controls select hidden tabs

- **WHEN** a tab window hides tabs and the user clicks an overflow control
- **THEN** the adjacent hidden tab is selected and becomes visible
- **AND** the control's painted cells and hit span come from the same element build

#### Scenario: Wheel input scrolls the visible tab window

- **WHEN** the user wheels over the tab-chip area
- **THEN** the active tab moves in that direction and remains visible

#### Scenario: An abbreviated tab reveals its full title

- **WHEN** the pointer enters or moves over an abbreviated tab chip
- **THEN** the status line shows that tab's full title
- **AND** leaving the tab strip restores the status that preceded the hover

#### Scenario: Opening, resuming or forking an agent adds its tab to the strip

- **WHEN** an agent is opened, resumed or forked into a tab
- **THEN** its tab appears in the active worktree's tab strip
- **AND** the active tab remains visible and focused

#### Scenario: Tab changes repaint the strip

- **WHEN** a tab is added or its title changes
- **THEN** the next rendered frame shows the updated tab strip
