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
