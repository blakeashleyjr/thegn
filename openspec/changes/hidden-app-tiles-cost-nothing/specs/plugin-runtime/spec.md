## ADDED Requirements

### Requirement: Hidden plugin app tiles cost nothing

The host SHALL pump a plugin app tile only while its tab is visible. A hidden
plugin app tile's pending request deadlines SHALL NOT shorten the host poll
deadline. Showing the tile SHALL resume pumping and deadline tracking.

#### Scenario: Hidden plugin tile is parked

- **WHEN** a plugin app tile's tab is not the active tab
- **THEN** the host does not pump that tile
- **AND** its pending request deadlines do not wake the host loop

#### Scenario: Showing the tile resumes work

- **WHEN** the user switches to the plugin app tile's tab
- **THEN** the host pumps the tile and tracks its request deadlines again
