## ADDED Requirements

### Requirement: MediaRemote reports only evidenced per-track transport capabilities

The Darwin MediaRemote backend SHALL report `can_go_next` and
`can_go_previous` as false for the current `get` contract, which provides
now-playing metadata but no per-track capability evidence. A track's presence
alone MUST NOT make either skip action appear in the media UI. Existing
adapter command verbs remain callable through the backend contract.

#### Scenario: Helper returns track metadata without capability evidence

- **WHEN** the MediaRemote helper returns a track without explicit next or
  previous capability fields
- **THEN** the snapshot reports both capabilities as false and the UI does not
  present either skip action

#### Scenario: Unrepresentable timing values preserve the track snapshot

- **WHEN** the AppleScript or MediaRemote backend returns track metadata with a
  length or position that cannot be represented as a `Duration`
- **THEN** the snapshot retains the track and leaves only the affected timing
  field unknown
