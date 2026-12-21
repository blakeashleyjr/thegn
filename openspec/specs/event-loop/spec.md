# Event Loop

## Purpose

thegn is a single process, single session compositor whose central event loop
must consume ~0% CPU when idle while still reacting immediately to PTY output,
input, filesystem changes, and background hydration. This is achieved by blocking
on terminal input with no timeout and waking the loop explicitly from off-thread
producers.

## Requirements

### Requirement: Block with no polling timeout

The event loop SHALL block on termwiz `poll_input(None)` with no tick and no timeout, and MUST NOT introduce a polling interval to detect background work.

#### Scenario: Idle process consumes no CPU

- **WHEN** there is no input, no PTY output, and no pending background work
- **THEN** the loop remains blocked and the process consumes ~0% CPU

### Requirement: Off-thread producers wake via the TerminalWaker

Every off-thread producer (PTY reader threads, model hydration, config/diff fs-watchers, the refresh ticker) SHALL deliver its result on a tokio mpsc channel AND pulse the TerminalWaker, and the loop MUST drain its channels on wake and re-render only when state is dirty.

#### Scenario: Background result wakes the loop

- **WHEN** a background task (e.g. model hydration) finishes and sends on its
  channel
- **THEN** it pulses the `TerminalWaker`, the loop unblocks, drains the channel,
  marks the relevant damage, and renders only the resulting change

#### Scenario: Waker pulse without dirty state

- **WHEN** the loop wakes but no damage channel is dirty after draining
- **THEN** the render decision is `Skip` and no frame is flushed

### Requirement: PTY output wakes are coalesced and hidden output avoids frame damage

PTY output producers SHALL coalesce wake requests across a frame window while
preserving prompt delivery when the loop is idle. The drain MUST service output
that arrives during a drain or at the end of a burst, even when that output did
not cause a separate producer pulse. Output from panes outside the displayed
layout SHALL update terminal state and searchable history without adding pane
damage to the displayed frame; collapsed stack members count as hidden. Preview
output SHALL mark chrome damage only when it changes the preview displayed for
the active group.

#### Scenario: Hidden pane produces a flood

- **WHEN** a pane in an inactive tab or a collapsed stack member produces PTY
  output
- **THEN** its terminal state and history advance while the visible frame skips
  compose and flush for that output

#### Scenario: PTY output arrives during a drain

- **WHEN** a bounded drain is processing output and another PTY read arrives
- **THEN** the remaining output receives service in a later drain without
  requiring one wake per read

### Requirement: Optional startup work follows the first successful terminal write

Startup work needed only after launch SHALL not gate the first composed frame.
The startup milestone and work deferred to it SHALL be triggered only after the
terminal writer confirms a successful frame write. Help registry generation
and optional host-cache binding SHALL proceed off the first-frame path; pane
daemon routing checks SHALL be installed before pane launch. Group Git identity
capture SHALL start only after that write and SHALL run outside the event loop.

#### Scenario: The terminal writer is still pending

- **WHEN** startup I/O and the first terminal write are pending
- **THEN** the compositor can queue its first frame without waiting for help,
  daemon probing, host-cache binding, or tracker results
- **AND** deferred startup work does not start until a frame write succeeds

#### Scenario: Group identity capture does not delay startup

- **WHEN** startup restores groups whose drawer Git identities are not cached
- **THEN** the first terminal frame is written without waiting for their Git
  probes
- **AND** the probes run in a blocking worker after that write succeeds

#### Scenario: Help opens before its registry is ready

- **WHEN** the user opens Help while the registry is still being generated
- **THEN** Help shows its loading state and uses the asynchronously published
  registry once it is ready

### Requirement: No blocking I/O on the loop

Blocking I/O — git, DB, or subprocess calls — SHALL NOT run on the event loop, and the launch path before the first frame MUST NOT run synchronous subprocess calls either: they run off-thread and hand results back over a channel.

#### Scenario: Expensive setup runs off-thread

- **WHEN** an expensive operation is needed (e.g. recursive inotify registration
  on a large worktree, ~1s on Linux; the same watcher's `git rev-parse` calls on
  macOS, where FSEvents registration is O(1))
- **THEN** it is performed on a background thread and the result is delivered to
  the loop over a channel, never blocking the loop

#### Scenario: Startup discovery waits for a successful first write and heal

- **WHEN** thegn launches and the first composed frame has not yet been
  successfully written
- **THEN** startup Git healing, registered-worktree discovery, and the merge,
  rename, orphan-container, preview, and crash-report scans have not started
- **WHEN** the frame writer confirms the first successful write
- **THEN** the startup Git heal starts on a `Background`-QoS thread, and initial
  model hydration waits off-loop for that heal before reading Git
- **AND** a heal that changed repository state sends one `RefreshKind::Model`
  and pulses the `TerminalWaker` so the UI refreshes repaired state

#### Scenario: Fast provider failure reports health before respawn halt evaluation

- **WHEN** a provider-backed pane exits quickly with a failure, including in an
  inactive tab
- **THEN** provider resolution and health reporting run on a blocking worker as
  soon as the exit is observed
- **AND** a matching respawn waits for that report before evaluating its halt
  condition
- **AND** a late report cannot replace a newer provider recovery report

#### Scenario: Onboarding writes do not block input handling

- **WHEN** a wizard key produces config, keychain, or agent-settings writes
- **THEN** the write batch runs on a blocking worker and reports success or
  failure through the refresh channel and TerminalWaker

### Requirement: Diff watcher delivery preserves kicks and registration order

The diff watcher SHALL retain throttled HEAD and remote-ref refresh requests
and deliver them when their class windows reopen, even if no further filesystem
event arrives. A watcher withdrawn before its initial publication SHALL remain
available for refresh-only operation while a replacement is built. Watcher
adoption SHALL be ordered by registration so a late result from an older
registration cannot replace a newer watcher. A coverage claim SHALL be
published only when the accounted watch plan covers the Git state paths
required for change detection.

#### Scenario: Throttled Git state changes are followed by silence

- **WHEN** HEAD or remote refs change again inside that class's throttle window
  and no more filesystem events arrive
- **THEN** the corresponding PR, CI, and PR queue requests remain pending and
  are delivered when their throttle windows reopen

#### Scenario: A newer watcher arrives before a withdrawn initial result

- **WHEN** a newer watcher is submitted after the initial registration was
  withdrawn, and the initial refresh-only result arrives later
- **THEN** the loop keeps the newer watcher and its coverage claim

#### Scenario: The watch plan omits Git state paths

- **WHEN** ignore rules prune required Git paths from the worktree watch plan
- **THEN** the watcher does not publish a coverage claim that would skip
  periodic Git reads

### Requirement: The poll-timeout decision is pure and gated

The loop's `poll_input` timeout SHALL be computed by a pure function `idle_poll::poll_timeout(defer, dirty, pending_input, budget_exhausted)` with unit tests pinning `None` for an idle loop and the short batching timeout only while work is in hand, and `just lint` SHALL assert the loop has exactly one `poll_input` call site that consumes it (besides the sanctioned zero-timeout drains).

#### Scenario: Idle never polls

- **WHEN** `poll_timeout` is called with no deferred work, not dirty, no pending input and budget not exhausted
- **THEN** it returns `None`

#### Scenario: A second timed poll is added

- **WHEN** a new `poll_input(Some(Duration::from_millis(…)))` appears outside the gated site
- **THEN** `just lint` fails
