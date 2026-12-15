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
