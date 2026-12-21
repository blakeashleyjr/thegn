## ADDED Requirements

### Requirement: Worktree measurements sleep while unchanged

The LOC measurement lane SHALL count a worktree once on first sight and again
only when its Git state changes or the worktree is first sighted in a new
process. Filesystem watcher bursts SHALL be coalesced before measurement work
is submitted, and ignored paths SHALL NOT invalidate Git coverage. The disk-size
lane SHALL retain a pending relevant change until it can be processed, respect
the active worktree's two-minute full-walk floor, and use incremental or
on-demand build-output accounting so Cargo activity does not trigger repeated
full-tree walks. Timer rounds SHALL preserve accurate totals and fresh inputs
for reclaim while falling back to bounded polling when watch coverage cannot be
established. Neither lane SHALL schedule fixed short-interval work while idle.
If the LOC lane refuses a watch or lifecycle kick because its bounded queue is
full, it SHALL retain that trigger for a later attempt. A round already in
flight SHALL NOT close a gate that a later kick reopened. A registry read
failure SHALL remain an error so orphan sweeps do not treat an unknown registry
as empty.

#### Scenario: An unchanged registry stays idle

- **WHEN** the initial measurement sweep is complete and no change signal has
  arrived
- **THEN** LOC schedules no recount and disk performs no size walk before its
  quiet backoff expires; ignored build-output events do not invalidate Git
  coverage

#### Scenario: A filesystem change resumes measurement

- **WHEN** the watcher signals a change in the active worktree
- **THEN** LOC may recount that worktree after its existing debounce and disk
  retains the change until the active walk floor permits a measurement; build
  output does not cause repeated full-tree walks

#### Scenario: A saturated LOC lane retries the watch

- **WHEN** the LOC lane refuses a watcher-triggered round because its queue is
  full
- **THEN** the LOC change remains pending and a later scanner trigger may
  process it

#### Scenario: A kick arrives during a measurement round

- **WHEN** a round is running as a lifecycle kick reopens its lane gate
- **THEN** the older round SHALL leave the gate open for the next pump
