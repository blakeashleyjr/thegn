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

#### Scenario: Player has no TrackList

- **WHEN** TrackList or `Tracks` is unavailable
- **THEN** queue returns Unsupported

#### Scenario: Player has an empty TrackList

- **WHEN** TrackList exists and `Tracks` is an empty array
- **THEN** queue returns an empty page

#### Scenario: Queue request fails or is malformed

- **WHEN** D-Bus rejects the queue request or returns malformed data
- **THEN** queue returns an error instead of an empty page
