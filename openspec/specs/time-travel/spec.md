# time-travel Specification

## Purpose

Per-pane time-travel recording with an Alt+r scrub and search overlay, vim registers, and replay-subsumed screen swapping.

## Requirements

### Requirement: Replay is enabled by default on stable

The default and starter configurations SHALL enable bounded per-pane replay
history, and the stable-channel clamp MUST preserve that setting. The default
`Alt+r` action SHALL open replay for a pane with recorded output.

#### Scenario: Fresh stable install opens replay

- **WHEN** a fresh install loads its starter config, starts on stable, and a
  pane has emitted output
- **THEN** replay is enabled and `Alt+r` opens the overlay at the pane's live
  tail

#### Scenario: Stable clamp keeps replay while removing dev-only options

- **WHEN** the stable clamp processes a config with replay enabled and a
  dev-only option enabled
- **THEN** replay stays enabled and the dev-only option is neutralised

### Requirement: Bounded per-pane recording that is free when disabled

When `[replay] enabled` is true, thegn SHALL record each pane's byte stream as timestamped events with periodic keyframe markers, bounded by both a byte and a duration budget (evicting oldest events and orphaned keyframes); when disabled it MUST impose zero cost (no allocation, a single null check in `feed`).

#### Scenario: Disabled is free

- **WHEN** replay is disabled
- **THEN** no recording is allocated and `feed` does only a null check

#### Scenario: Budget eviction

- **WHEN** a pane's recording exceeds its byte or duration budget
- **THEN** oldest events are dropped, and any keyframe whose byte range no longer
  exists is dropped with them

The age budget SHALL also apply when a pane becomes idle. Opening replay after
the newest retained event has aged beyond the configured duration MUST report
that history has expired. A zero duration continues to disable age eviction.

#### Scenario: Idle history expires before replay opens

- **WHEN** a pane produces no output for longer than its configured replay age
  budget and the user opens replay
- **THEN** replay reports expired history and does not present the old tail as
  current

### Requirement: Replay snapshots are bounded and profile-local

Replay snapshots SHALL use a versioned representation with wall-clock capture
and recording-epoch timestamps and relative event times, and SHALL preserve
resize events and the history-truncated indicator. The replay store SHALL
accept only validated single-component session and pane keys using a
case-collision-free lowercase ASCII alphabet, read only bounded owner-owned
regular files, and publish snapshots with atomic owner-only writes beneath the
active profile's state directory. A snapshot that exceeds the active
replay budget, has an unsupported version, malformed data, or unsafe geometry
SHALL be rejected.

#### Scenario: Replay snapshot round trip

- **WHEN** a retained recording is saved and loaded beneath one profile's replay
  root
- **THEN** output, resize events, relative timestamps, and the truncation
  indicator are preserved

#### Scenario: Replay data stays within profile roots

- **WHEN** two profile replay roots store the same session and pane keys
- **THEN** each store reads only the snapshot beneath its own root

### Requirement: Seek discloses history loss

When no history has been evicted or truncated, seeking to a time T SHALL
reconstruct the pane's grid by spinning up a fresh emulator and re-feeding the
recorded bytes up to T (forward playback may feed incrementally from the current
position), with no changes to the `PaneEmulator` trait. Once history has been
evicted or truncated, replay, time-search, and export MUST disclose that the
retained history is partial; they MUST NOT claim exact reconstruction.

#### Scenario: Seek with complete history

- **WHEN** the user seeks to time T and no history has been evicted or truncated
- **THEN** the reconstructed grid matches what the live emulator showed at T

#### Scenario: Seek after eviction discloses partial history

- **WHEN** the user seeks or searches after history has been evicted or truncated
- **THEN** the replay overlay and search result disclose partial history

### Requirement: Replay playback adds no idle wakeups

The replay overlay SHALL paint from a scratch emulator (never the live pane), and the playback clock MUST pulse the waker only while playing and park (zero CPU) on pause/exit, so a paused or closed replay adds zero wakeups.

#### Scenario: Paused replay is idle

- **WHEN** replay is paused or closed
- **THEN** the playback clock is parked and the loop receives no replay wakeups

### Requirement: Search across time finds any on-screen string

Time-search SHALL reconstruct frames over the recording and test grid text read cell-by-cell (styling-agnostic, not `row_text`, which returns nothing for a styled row) so it can find strings that only ever appeared inside full-screen apps. It is bounded by the recording budget and triggered by an explicit user action (the `/` prompt).

#### Scenario: Find text from an alt-screen app

- **WHEN** the user searches for a string that appeared only inside a full-screen
  app (never in scrollback)
- **THEN** time-search locates the frame where it appeared

#### Scenario: Reject an oversized pane geometry

- **WHEN** retained resize history requests a grid above the replay search cell
  ceiling
- **THEN** search reports incomplete without allocating that grid

Replay reconstruction and forward playback SHALL use the same bounded grid
accounting as search, including the columns allocated for scrollback. If the
retained baseline or a recorded pane geometry exceeds the bound, replay MUST
disclose partial or unavailable output without allocating that geometry.

#### Scenario: Reject oversized retained replay geometry

- **WHEN** the retained baseline or a later recorded pane geometry exceeds the
  replay allocation bound
- **THEN** replay reports partial or unavailable history and does not allocate
  the requested scratch grid

### Requirement: Persisted named registers

thegn SHALL provide vim-style named registers (`"a`–`"z`, `"0`–`"9`, the default `"`, and the system-clipboard `"+`) stored in the state DB across restarts, except the volatile `"+` register which reads/writes the live OS clipboard and is never persisted. A copy SHALL populate the default register, and `PasteRegister` SHALL write a chosen register's value into the focused pane (honoring bracketed paste).

#### Scenario: Default register survives a restart

- **WHEN** the user copies text, then restarts thegn
- **THEN** pasting the default register (`PasteRegister` `"`) yields the copied text

#### Scenario: Clipboard register is not persisted

- **WHEN** registers are persisted to the DB
- **THEN** the `"+` register is excluded (it maps to the live system clipboard)

### Requirement: A pane's recording exports as an asciicast

thegn SHALL export the focused pane's retained time-travel recording as an
asciicast v2 file (header with the pane's geometry at the earliest retained
event, output events with times rebased to zero), triggered from the replay
overlay and a palette action, written under the per-profile recordings
 directory — or under `[recording] dir` when it is nonblank and trimmed. A
 leading `~` or `~/` SHALL expand against a real absolute home in native path
bytes, with the remainder kept beneath that home even when separators repeat.
When no usable home is available the export SHALL fall back to the per-profile
directory. Files SHALL have owner-only permissions on Unix. The export MUST be
bounded by the existing replay budget and MUST be honest about it: the
destination path and the covered timespan are reported to the user. When replay
is disabled or the ring is empty the action MUST fail with a clear message
rather than writing an empty file.

#### Scenario: Export from the replay overlay

- **WHEN** the user opens replay on a pane with retained history and invokes
  export
- **THEN** a `.cast` file is written under the recordings directory and a
  toast reports its path and the timespan it covers

#### Scenario: Failed export leaves no partial recording

- **WHEN** writing or flushing the exported recording fails
- **THEN** the action reports failure and removes the partial `.cast` file
  from the directory where it was created

#### Scenario: Replay disabled

- **WHEN** `[replay] enabled` is false and the user invokes the export action
- **THEN** no file is written and the message names the `[replay]` setting

#### Scenario: Replay enabled but the pane has no live recording

- **WHEN** `[replay] enabled` is true and the user invokes the export action on a
  pane with no live pane (for example a crashed sole pane awaiting respawn)
- **THEN** no file is written and the message says there is no live pane to
  export rather than claiming replay is disabled

#### Scenario: The export replays faithfully with complete history

- **WHEN** an exported cast with no evicted or truncated history is fed to an
  asciicast v2 player at the recorded geometry
- **THEN** it reproduces the pane's retained visual history

#### Scenario: Partial history is disclosed in an export

- **WHEN** the recording has evicted or truncated earlier history
- **THEN** the export includes a partial-history marker and the success toast
  says "partial"

### Requirement: Corner pins do not retain per-pane replay recordings

Replay and cast export SHALL use the focused center pane only. A corner pin MUST
not retain per-pane replay bytes, and the separate whole-session recorder MUST
remain unaffected.

#### Scenario: Replay and export with a corner pin

- **WHEN** a corner pin is active while replay or cast export is invoked
- **THEN** the action uses the focused center pane, and the corner pin has no
  per-pane replay history to open or export

#### Scenario: Whole-session recording with a corner pin

- **WHEN** whole-session recording is enabled while a corner pin is active
- **THEN** whole-session recording continues independently of per-pane replay

### Requirement: The whole-session recorder reports start, finalization, and failure

The native `toggle-recorder` action SHALL report when a whole-session
asciicast recording starts and when it has been flushed and finalized. A
recording write or finalization failure SHALL stop the recorder and be shown
to the user in a transient status message. Each start SHALL create a fresh
recording file. The recording directory, file and every frame write SHALL be
handled on a writer thread; the host event loop only queues frames on a bounded
queue without blocking, and a writer that falls a full queue behind SHALL stop
the recording and say so. Recordings go under `$XDG_STATE_HOME/thegn/recordings`,
where an empty or relative `XDG_STATE_HOME` is ignored in favour of
`~/.local/state`. On Unix, the whole-session cast file SHALL be created with
owner-only permissions.

#### Scenario: Start and stop produce a playable recording

- **WHEN** the user invokes `toggle-recorder` to start, records output, then
  invokes it again
- **THEN** the UI reports that recording started, flushes the cast, and
  reports the finalized path

#### Scenario: A recording can be repeated

- **WHEN** the user completes a recording and invokes `toggle-recorder` twice
  again
- **THEN** the second recording has a distinct path and is independently
  playable

#### Scenario: Recording failure is visible

- **WHEN** writing or finalizing a cast fails
- **THEN** the recorder stops and the UI reports the failure

#### Scenario: A slow disk never stalls rendering

- **WHEN** the recordings directory is on a slow or networked disk
- **THEN** the event loop never creates, opens or writes the cast itself, and
  a writer that cannot keep up stops the recording with a visible message

#### Scenario: A relative state home is ignored

- **WHEN** `XDG_STATE_HOME` is empty or relative
- **THEN** the recording is written under `~/.local/state/thegn/recordings`,
  never under the current directory

#### Scenario: Windows uses the local application state directory

- **WHEN** the recording runs on Windows and `LOCALAPPDATA` is unset
- **THEN** the recording is written under `%USERPROFILE%\AppData\Local\thegn\recordings`
