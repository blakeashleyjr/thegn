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

### Requirement: S3 snapshot listing and uploads enforce the store contract

The S3-compatible snapshot store SHALL skip manifest-shaped objects inside the
requested snapshot prefix whose keys are not a direct `<id>/manifest.json`
child and warn as it skips them. It SHALL fail the list when LIST returns a
manifest key outside the requested snapshot prefix. When a listed manifest
disappears between LIST and GET (HTTP 404), listing SHALL skip it. Listing
SHALL continue to fail on any other manifest read error or invalid manifest.
Uploads SHALL reject snapshot ids or object names that are not single path
components, and SHALL reject objects over the snapshot object size limit,
before sending any request.

#### Scenario: S3 prefix contains a stray manifest-shaped key

- **WHEN** LIST under a snapshot prefix returns a nested or id-less manifest
  key inside that prefix
- **THEN** listing warns and skips it and continues listing valid snapshots

#### Scenario: S3 LIST returns a manifest key outside the prefix

- **WHEN** LIST returns a manifest key outside the requested snapshot prefix
- **THEN** listing returns an error rather than an empty or partial list

#### Scenario: S3 manifest is pruned between LIST and GET

- **WHEN** a listed manifest's GET returns HTTP 404
- **THEN** listing skips that snapshot and continues

#### Scenario: S3 manifest read fails for another reason

- **WHEN** a listed manifest's GET fails with a non-404 status or invalid JSON
- **THEN** listing returns an error

#### Scenario: S3 upload has a path-shaped component or exceeds the size limit

- **WHEN** an upload id or object name is empty, contains a separator or is a
  dot segment, or the payload exceeds the snapshot object size limit
- **THEN** the upload fails before any HTTP request is sent
