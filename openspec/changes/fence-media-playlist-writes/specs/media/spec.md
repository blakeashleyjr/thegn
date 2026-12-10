## ADDED Requirements

### Requirement: Playlist activation is fenced at provider mutation

The host SHALL validate playlist capability and the playlist's player and
generation lease against the current preflight snapshot. A stale generation
SHALL prevent the provider mutation, including when the provider performs
additional asynchronous preflight before writing.

#### Scenario: Player changes during mpv queue preflight

- **WHEN** the media generation changes while mpv is returning the playlist
  entry selected by the user
- **THEN** the host returns a stale outcome and sends no playlist-position
  mutation to mpv
