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

### Requirement: Media source discovery is bounded

The host SHALL apply the media operation budget to both media client
construction and source listing. If either step does not complete within that
budget, source discovery SHALL deliver a timeout result to the panel instead
of leaving the request pending.

#### Scenario: Client construction does not answer during source discovery

- **WHEN** constructing the media client does not answer within the media
  operation budget
- **THEN** source discovery delivers a timeout result and wakes the panel

#### Scenario: Source listing completes within the budget

- **WHEN** client construction and listing players both complete within the
  media operation budget
- **THEN** source discovery delivers the listed players

### Requirement: Transient MPD credential failures can recover

The host SHALL retry MPD credential resolution after transient `Unavailable`
or `OutcomeUnknown` failures, even when the media configuration has not
changed. It SHALL continue to cache successful resolutions and definitive
`Missing` or `Denied` results for the same credential configuration.

#### Scenario: Credential backend recovers after a transient failure

- **WHEN** MPD credential resolution returns `Unavailable` or
  `OutcomeUnknown`, then succeeds for the same configuration on a later
  attempt
- **THEN** the later attempt resolves the credential and can construct the
  MPD client

#### Scenario: Definitive credential refusal remains cached

- **WHEN** MPD credential resolution returns `Denied` for a configuration
  and is requested again without a configuration change
- **THEN** the cached refusal is returned without resolving the credential
  again

### Requirement: HTTP artwork schemes are case-insensitive and admitted safely

The host SHALL accept HTTP and HTTPS artwork URLs regardless of the case of
their scheme spelling. Every such URL SHALL still pass the existing URL
admission checks, including rejection of credentials and disallowed
destinations, and SHALL remain subject to redirect and response size limits.
Other schemes SHALL be refused.

#### Scenario: Uppercase HTTP artwork scheme is fetched

- **WHEN** an otherwise admitted artwork URL uses an uppercase `HTTP` scheme
- **THEN** the host fetches and decodes the artwork

#### Scenario: Non-HTTP artwork scheme is refused

- **WHEN** an artwork URL uses a scheme such as `ftp`
- **THEN** the host refuses it before fetching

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
### Requirement: MPD endpoint and authentication diagnostics are redacted

MPD endpoint resolution SHALL reject unix socket paths containing control
characters. Authentication failures SHALL report a fixed failure diagnostic
that does not echo the peer's ACK text or the configured password. Dial
failure diagnostics SHALL display-filter embedded endpoint text without
changing the address actually used to connect.

#### Scenario: Unix socket path with control characters is rejected

- **WHEN** the configured MPD socket is a unix path containing a control
  character such as CR, LF, NUL, or ESC
- **THEN** endpoint resolution returns an invalid socket path error and never
  dials the path

#### Scenario: MPD authentication ACK cannot echo the password

- **WHEN** MPD rejects authentication with an ACK that includes the password
  or other peer-supplied text
- **THEN** the connection error reports only that MPD authentication failed
  and contains neither the password nor the ACK text

#### Scenario: Invisible endpoint characters do not reach dial diagnostics

- **WHEN** dialing an endpoint whose unix path or TCP host contains line
  separators or invisible format characters fails
- **THEN** the error normalizes or removes those characters from the endpoint
  text while the connection still addresses the configured endpoint

### Requirement: Queue labels use display-filtered fields

Queue row labels SHALL treat an artist or title containing no visible text
after display filtering as missing. When both fields are missing, the label
SHALL fall back to the item id instead of rendering a dangling separator or an
empty label.

#### Scenario: Invisible-only queue title keeps a clean artist label

- **WHEN** a queue row has a visible artist and a title made only of
  invisible format characters
- **THEN** the label contains the artist without a trailing separator

#### Scenario: Invisible-only queue fields fall back to the id

- **WHEN** a queue row's artist and title both contain no visible text
- **THEN** the label falls back to the display-filtered row id
