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

### Requirement: Media providers reject invalid optional values

The MPRIS backends SHALL ignore empty player-priority entries. Artwork URLs
containing control characters and opaque track IDs that are invalid before
whitespace normalization SHALL be omitted. The mpv backend SHALL treat
out-of-range durations and playlist positions as missing; an invalid playlist
position SHALL disable both next and previous controls without overflow.

#### Scenario: Empty MPRIS player priority entry

- **WHEN** either MPRIS backend receives an empty player-priority entry
- **THEN** it does not select or pass an empty player name as a priority

#### Scenario: Out-of-range mpv duration or position

- **WHEN** mpv reports a duration outside the representable range or a
  playlist position outside the reported playlist count
- **THEN** the duration or position is treated as missing and invalid position
  data disables both transport controls

#### Scenario: Artwork URL or track ID has edge control whitespace

- **WHEN** the playerctl metadata record contains a leading tab in the artwork
  URL or a trailing tab in the track ID
- **THEN** the artwork URL or track ID is omitted rather than accepted after
  trimming
