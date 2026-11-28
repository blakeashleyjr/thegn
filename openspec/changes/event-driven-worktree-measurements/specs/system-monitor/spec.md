## ADDED Requirements

### Requirement: Worktree measurements sleep while unchanged

The LOC measurement lane SHALL count a worktree once on first sight and again
only when its Git state changes or the worktree is first sighted in a new
process. The disk-size lane SHALL walk a worktree after a filesystem-change
signal or after at least ten minutes of quiet backoff. After its initial sweep,
the disk lane MUST NOT perform a size walk within one minute while the watched
filesystem has not changed. Neither lane SHALL schedule fixed short-interval
work while idle.

#### Scenario: An unchanged registry stays idle

- **WHEN** the initial measurement sweep is complete and no change signal has
  arrived
- **THEN** LOC schedules no recount and disk performs no size walk before its
  quiet backoff expires

#### Scenario: A filesystem change resumes measurement

- **WHEN** the watcher signals a change in the active worktree
- **THEN** LOC may recount that worktree after its existing debounce and disk
  may re-walk its size without waiting for the quiet backoff
