## ADDED Requirements

### Requirement: Local snapshot roots are stable across process working directories

The local hibernation snapshot store SHALL resolve a relative
`[lifecycle.snapshot] dir` against the absolute `$XDG_STATE_HOME/thegn`
directory. When `XDG_STATE_HOME` is missing, empty, or relative, the store
SHALL use the absolute `$HOME/.local/state/thegn` fallback. An absolute `dir`
SHALL remain unchanged. If neither state home nor home fallback is absolute,
constructing a store for a relative or empty `dir` SHALL return a clear error.

#### Scenario: Relative directory with a valid state home

- **WHEN** the configured local snapshot directory is relative
- **AND** `$XDG_STATE_HOME` is absolute
- **THEN** the store resolves it below `$XDG_STATE_HOME/thegn`, regardless of
  the process working directory

#### Scenario: Relative directory with a malformed state home

- **WHEN** the configured local snapshot directory is relative
- **AND** `$XDG_STATE_HOME` is relative or empty
- **THEN** the store resolves it below the absolute `$HOME/.local/state/thegn`
  fallback

#### Scenario: No absolute state-home fallback exists

- **WHEN** the configured local snapshot directory is relative
- **AND** neither `$XDG_STATE_HOME` nor the home directory fallback is absolute
- **THEN** store construction returns an error explaining that an absolute
  state directory is required

### Requirement: Snapshot listing skips stray entries and refuses symlinks

Listing local snapshots SHALL classify each entry without following symlinks
before interpreting its name. It SHALL warn and skip non-directory entries,
including entries whose names are not valid UTF-8 or valid snapshot IDs. It
SHALL refuse symlink entries and validate names of directories before reading
their manifests.

#### Scenario: Stray file has an invalid snapshot name

- **WHEN** a snapshot prefix contains a regular file with a non-UTF-8 name or
  a name that is not a valid snapshot ID
- **THEN** listing warns and skips the file and continues listing valid
  snapshots

#### Scenario: Snapshot prefix contains a symlink

- **WHEN** a snapshot prefix contains a symlink entry
- **THEN** listing refuses the entry without following it
