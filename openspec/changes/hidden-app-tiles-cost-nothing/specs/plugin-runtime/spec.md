### Requirement: Hidden plugin app tiles add no host-loop work

The host MUST NOT pump a plugin app tile while it is hidden. A hidden plugin
app's pending request deadlines MUST NOT contribute a timed poll deadline.
Showing the tile resumes pumping and restores outstanding request deadlines.

#### Scenario: Hidden plugin app has an outstanding request

- **WHEN** a plugin app is hidden while a request acknowledgment is pending
- **THEN** the request timeout adds no host poll wake
- **AND** showing the app restores its timeout deadline
