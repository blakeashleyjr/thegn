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
