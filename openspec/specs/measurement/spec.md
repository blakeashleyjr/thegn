# Measurement

## Purpose

The host measures local worktree source and disk usage asynchronously for the
status bar. A missing measurement means unavailable or not yet measured, rather
than a fabricated zero.

## Requirements

### Requirement: LOC counts only source owned by the worktree

The LOC scan SHALL exclude every validated, normalized submodule path and its
descendants by matching repository-relative native path components beneath the
scanned root. A boundary SHALL match only its exact worktree-relative path;
same-named directories elsewhere in the tree MUST remain countable. Matching
MUST preserve native path semantics, including Windows separators and Unix
roots containing non-UTF-8 components.

#### Scenario: A root-level submodule does not hide unrelated source

- **WHEN** `lib` is a submodule and source exists at `src/lib/`
- **THEN** the LOC scan excludes `lib/` and counts `src/lib/`

#### Scenario: A repeated root suffix is unrelated

- **WHEN** the scanned root is `/tmp/wt`, `lib` is a submodule, and source
  exists at `/tmp/wt/mirror/tmp/wt/lib/`
- **THEN** only `/tmp/wt/lib/` is excluded

#### Scenario: Native paths preserve the submodule boundary

- **WHEN** a Windows worktree contains a submodule declared with `.gitmodules`
  path separators and a Unix worktree root contains non-UTF-8 bytes
- **THEN** the exact submodule directory and its descendants remain excluded
  while other source remains measurable

### Requirement: Measurement scheduling does not starve lifecycle rounds

A queued LOC watch whose worktree was counted inside its debounce window SHALL
stay queued for that same worktree and MUST NOT be consumed by, or replace, an
outstanding lifecycle kick or a due periodic pump. The submission that finds
the watch debounced SHALL fall through to the kick or pump, and the watch
SHALL become eligible on a later submission once its window has passed.

#### Scenario: A debounced watch does not hide a kick

- **WHEN** a watch for worktree `a` is queued inside its debounce window and a
  lifecycle kick is outstanding
- **THEN** the next submission runs the kick, and the watch for `a` remains
  queued

### Requirement: A dead measurement worker is replaced

When a measurement lane's worker thread has exited, the lane SHALL drop the dead
handle, report the submission as unavailable so the caller restores its refused
trigger, and start a fresh worker on the next submission.

#### Scenario: Worker exit does not wedge the lane

- **WHEN** a lane's worker has exited and a job is submitted
- **THEN** that submission is unavailable, and the following submission starts
  a new worker and is admitted

### Requirement: Scan lanes bound rows examined per round without overriding the walk budget

thegn SHALL size each scan lane's per-round examine cap from the registry
size, capped at 512 rows, and SHALL raise that cap to the configured walk
budget (`max_scan_per_round`) when the budget is larger, so the budget keeps
meaning "walks per round". The effective TTL SHALL be stretched only when the
effective cap cannot cover the registry within half a TTL window. A walk
budget of `0` means unlimited and SHALL leave the cap unlimited and the TTL
unchanged.

#### Scenario: A default budget keeps the 512-row bound

- **WHEN** a lane with a walk budget of 4 tracks 1,000 rows
- **THEN** it examines at most 512 rows a round and stretches its effective
  TTL to cover the registry

#### Scenario: A large walk budget raises the cap

- **WHEN** a lane's walk budget is 1,000 and it tracks 1,000 rows
- **THEN** it examines up to 1,000 rows a round and does not stretch the TTL
