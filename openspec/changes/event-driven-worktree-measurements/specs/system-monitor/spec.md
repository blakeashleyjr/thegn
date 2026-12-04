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
