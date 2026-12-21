## ADDED Requirements

### Requirement: Windows SMTC controls preserve truthful outcomes

The Windows SMTC backend SHALL return a non-success result when a `Try*Async`
operation completes with `false`. Operations that SMTC does not implement,
including volume stepping and playlist enumeration or activation, SHALL return
`Unsupported`. Relative seek SHALL require a successfully read, non-negative
current position that does not exceed a known non-negative end position. It
MUST clamp backward underflow to zero and reject tick-range or forward-addition
overflow without writing a seek request.
Before mutation, each operation SHALL re-read its enabling control from the
same current session object it will mutate. Missing controls and an unknown
play/pause state SHALL return `Unsupported` without issuing `Try*`. A failed
WinRT read SHALL remain an observable backend error.

SMTC snapshots SHALL preserve a reported position of zero as the start of the
track and SHALL discard a position greater than a successfully decoded end.
They SHALL decode explicit WinRT playback types as Unknown=Unknown, Music=Audio,
Video=Video, and Image=Unknown, regardless of source-name hints. Missing or
unrecognized playback types may use the existing source-name heuristic.

#### Scenario: The player rejects a transport or setting operation

- **WHEN** an SMTC `Try*Async` operation resolves to `false`
- **THEN** the media operation returns an error rather than success

#### Scenario: The current session disables an action

- **WHEN** the current session is missing the relevant enabled control, or its
  play/pause state cannot be determined
- **THEN** the operation returns `Unsupported` without issuing a mutation

#### Scenario: Relative seek has unknown or malformed timeline state

- **WHEN** timeline or position reads fail, position is negative, or a known
  end precedes position
- **THEN** relative seek returns an error and does not write a position

#### Scenario: Relative seek crosses a numeric boundary

- **WHEN** backward seek exceeds the current position
- **THEN** the target clamps to zero
- **WHEN** forward addition or duration conversion exceeds WinRT's signed
  100-nanosecond tick range
- **THEN** seek returns an error and does not write a position

#### Scenario: SMTC snapshot reports the track start

- **WHEN** SMTC reports a zero position and a zero or missing end
- **THEN** the snapshot retains position zero and treats zero length as unknown

#### Scenario: SMTC playback type identifies an image

- **WHEN** the WinRT playback type is Image and the source name resembles a
  video player
- **THEN** the snapshot reports Unknown media kind rather than Video

#### Scenario: SMTC playback type explicitly identifies an unknown kind

- **WHEN** the WinRT playback type is Unknown and the source name resembles a
  video player
- **THEN** the snapshot reports Unknown media kind rather than Video

#### Scenario: SMTC playback type is absent or unrecognized

- **WHEN** the WinRT playback type is absent or has an unrecognized value
- **THEN** the snapshot may use the existing source-name heuristic

### Requirement: SMTC snapshots and subscriptions report observed support

SMTC session capabilities SHALL derive from the current session's playback
control flags, with missing or unreadable flags disabled. Manager, session, and
event registration failures SHALL remain distinguishable from no session and
from an absent optional control. The backend MUST NOT advertise signals unless
its required manager and current-session subscriptions are live.

#### Scenario: A session control flag is missing or unreadable

- **WHEN** a playback control or its flag cannot be read
- **THEN** the corresponding snapshot capability is disabled

#### Scenario: A manager or subscription cannot be opened

- **WHEN** SMTC manager access or required event registration fails
- **THEN** snapshot or watcher creation returns an error rather than an empty
  player result or successful watcher
