# media Specification

## Purpose

The media backend combines multiple player sources into one now-playing view
while keeping selection, capabilities, and controls tied to a source that has
returned a valid snapshot. Backend failures remain visible to callers, and
helper failures include enough context to diagnose the failed command.

## Requirements

### Requirement: Aggregate media selection and control state stay valid

An aggregate media backend SHALL ignore empty `players_priority` entries when
choosing a source. When every source snapshot fails, it SHALL clear the active
child while preserving and returning the selected snapshot error. A failed
`osascript` or MediaRemote adapter invocation SHALL report trimmed stderr, or
the helper's exit status when stderr is empty.

#### Scenario: Empty player priority does not pin the first source

- **WHEN** the priority list contains an empty entry, no nonempty priority entry
  matches, no active sticky choice is available, and one source is stopped while
  another is playing
- **THEN** selection follows the playing state instead of matching the empty
  entry against the first source name

#### Scenario: All failed sources clear the aggregate control target

- **WHEN** every source snapshot fails after a prior snapshot selected a child
- **THEN** the aggregate returns a source error, clears its active child, and
  makes controls unavailable until a later valid snapshot

#### Scenario: macOS helper failure has a useful message

- **WHEN** `osascript` or the MediaRemote adapter exits unsuccessfully with
  empty stderr
- **THEN** the backend error includes the helper's exit status

# Media Specification

## Purpose

Define media-source selection and backend behavior for MPRIS and mpv.

## Requirements

### Requirement: Aggregate media selection ignores empty priorities

Aggregate media selection SHALL skip empty configured player-priority entries.
An empty entry MUST NOT match every source or pin selection to the first source.

#### Scenario: Empty priority entry and active secondary source

- **WHEN** the first source is stopped, a later source is playing, and priority
  contains an empty entry
- **THEN** selection chooses the playing source

### Requirement: MPRIS playlist reads stay pinned to the selected owner

An MPRIS playlist page request and its associated playlist-count read SHALL
target the selected player's unique D-Bus owner for the duration of the call.

#### Scenario: Player name changes owner during playlist read

- **WHEN** the selected well-known MPRIS name changes owner during a playlist
  request
- **THEN** the request and count read continue to address the owner selected
  at the start of the call

### Requirement: mpv loop updates report partial application

The mpv backend SHALL report an explicit partial-application error when the
second property write in a loop-mode update fails after the first write
succeeds.

#### Scenario: Second loop property write fails

- **WHEN** mpv accepts the `loop-file` write but rejects the `loop-playlist`
  write
- **THEN** the operation returns an error identifying that the loop mode was
  partially applied

### Requirement: Queue row labels skip invisible-only fields

Queue row labels MUST treat an artist or title containing no visible content
after display filtering as absent, falling back to the remaining field or the
row id without a dangling separator.

#### Scenario: Invisible-only queue fields fall back without a dangling separator

- **WHEN** a queue row has an artist or title containing only invisible
  formatting characters
- **THEN** its label uses the other field, or the row id when both are empty,
  with no leading or trailing separator

### Requirement: MPD loop mode reflects repeat and single flags

MPD `single` mode MUST report repeat-one (`LoopMode::Track`) only when
`repeat` is also enabled. `single` without `repeat` stops after one song and
MUST report `LoopMode::None`.

#### Scenario: Single flag without repeat is not repeat-one

- **WHEN** an MPD status reports `repeat: 0` and `single: 1`
- **THEN** the decoded loop mode is `None`, not `Track`

### Requirement: MPD authentication failures do not echo the password

When the MPD `password` command fails with a server ACK, the backend MUST
replace it with a fixed authentication-failed error that does not include the
password or any server-supplied ACK text. Non-ACK authentication failures keep
their existing error classification.

#### Scenario: Authentication ACK does not echo the password

- **WHEN** the server rejects the configured password with an ACK containing
  that password
- **THEN** the connection fails with an error that says authentication failed
  and does not contain the password
