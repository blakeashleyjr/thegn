# MPRIS truthful state and capabilities

Linear: THE-494

## Why

MPRIS controls must act on state the selected player actually reported, and
capability snapshots must not claim optional interfaces or controls that are
absent. Queue reads also need to distinguish unsupported TrackList from an
empty queue and from a failed response.

## What Changes

- Failed or malformed state reads do not invent values for relative volume or
  fullscreen toggles.
- Player selection excludes candidates whose properties cannot be read.
- Capability snapshots derive supported controls and optional interfaces from
  the selected player's reported properties and interface availability.
- Queue reads return Unsupported for a missing TrackList, an empty page for a
  present TrackList with no tracks, and an error for rejected or malformed
  replies.

## Non-goals

- Changing the MediaBackend `players` or `watch` result shape.
- Adding a real D-Bus dependency to unit tests.
