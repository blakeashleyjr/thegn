## ADDED Requirements

### Requirement: Hidden plugin app tiles add no host-loop work

The host MUST NOT pump a plugin app tile's UI while it is hidden. Hidden app
view notifications MUST remain available for the next show without waking the
terminal loop. A hidden app's request acknowledgments MUST retire request
ledger entries on the response-driven wake, while UI updates wait until show.
Hidden plugin app request deadlines MUST NOT contribute a timed poll deadline.
Showing the tile resumes UI pumping and restores outstanding request
deadlines.

#### Scenario: Hidden plugin view updates do not wake the loop

- **WHEN** a resident plugin publishes an ordinary view update for a hidden app
- **THEN** the latest view is buffered without pulsing the terminal waker
- **AND** a focus-ticket, request response, lifecycle event, or other
  contribution from that session still receives its normal handling
- **AND** showing the app displays the latest view

#### Scenario: Hidden app requests retire acknowledgments

- **WHEN** a palette action sends a reliable request to a hidden plugin app
- **AND** the plugin successfully acknowledges repeated actions
- **THEN** each response retires its request ledger entry on the response wake
- **AND** UI work waits until the app is shown

#### Scenario: Hidden plugin app has an outstanding request

- **WHEN** a plugin app is hidden while a request acknowledgment is pending
- **THEN** the request timeout adds no host poll wake
- **AND** showing the app restores its timeout deadline
