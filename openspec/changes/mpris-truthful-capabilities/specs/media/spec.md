## ADDED Requirements

### Requirement: MPRIS controls use reported state and capabilities

The native MPRIS backend SHALL refuse a relative-volume or fullscreen toggle
when the required current property is missing, malformed, or non-finite. It
MUST NOT write a value derived from an invented default. Player selection SHALL
exclude players whose properties cannot be read. Capability snapshots SHALL
reflect the selected player's reported control properties and the presence of
optional TrackList and Playlists interfaces.

#### Scenario: Relative volume state is unavailable

- **WHEN** `Volume` is missing, malformed, or non-finite
- **THEN** relative volume returns an unsupported or error result without a write

#### Scenario: Fullscreen state is unavailable

- **WHEN** `Fullscreen` cannot be read or decoded as a boolean
- **THEN** fullscreen toggle returns an error without a write

#### Scenario: Player properties are unreadable

- **WHEN** an MPRIS player's `Player` properties cannot be read
- **THEN** that player is excluded from priority and sticky selection

### Requirement: MPRIS queue results preserve failure meaning

The MPRIS queue operation SHALL return Unsupported when TrackList or its
`Tracks` property is absent, an empty page when the property contains no
tracks, and an error when D-Bus rejects a request or its payload is malformed.
It SHALL reject metadata whose row count or track IDs do not match the
requested TrackList paths in order, and SHALL fail when the current track
cannot be read instead of marking every queue entry as non-current. Queue item
IDs SHALL be bound to the unique bus owner and ordered TrackList generation
that produced them; activation SHALL reject an owner or queue generation change.
Player controls SHALL use the unique owner observed by the last successful
snapshot and reject a different selected owner; absolute position changes SHALL
also reject a track ID that no longer matches the selected player's current
track. Position and playlist IDs SHALL carry a bounded owner token from the
snapshot or listing that produced them. Queue item IDs SHALL carry the observed
TrackList signal revision and a bounded row index, rather than embedding an
unbounded object path. Queue reads SHALL reject a revision change while the
page is assembled, and activation SHALL recheck the revision immediately before
`GoTo`.

`GoTo` has no compare-and-set argument, so a TrackList mutation can still race
between the final revision check and the method call. This residual protocol
race is covered by the media fake-service acceptance matrix when that fixture
is available.

#### Scenario: Player has no TrackList

- **WHEN** TrackList or `Tracks` is unavailable
- **THEN** queue returns Unsupported

#### Scenario: Player has an empty TrackList

- **WHEN** TrackList exists and `Tracks` is an empty array
- **THEN** queue returns an empty page

#### Scenario: Queue request fails or is malformed

- **WHEN** D-Bus rejects the queue request or returns malformed data
- **THEN** queue returns an error instead of an empty page

#### Scenario: Queue metadata does not match the requested tracks

- **WHEN** `GetTracksMetadata` returns a different row count, missing track ID,
  or IDs in a different order than the requested TrackList paths
- **THEN** queue returns an error and exposes no fabricated or misidentified rows

#### Scenario: Current track cannot be read while loading the queue

- **WHEN** the current player's properties or track ID cannot be read
- **THEN** queue returns an error instead of treating every row as non-current

#### Scenario: A listed queue item becomes stale

- **WHEN** the selected owner or TrackList changes after a queue item is listed
- **THEN** activating the old item returns stale without navigating the player

#### Scenario: TrackList changes during queue assembly or before navigation

- **WHEN** a TrackList signal advances the observed revision while a page is
  assembled or after its item is listed
- **THEN** the page read or activation returns stale before `GoTo`
- **AND** the remaining check-to-call race is documented because `GoTo` has no
  compare-and-set argument
