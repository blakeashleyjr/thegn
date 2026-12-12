# Git Backend

## Purpose

thegn reads and writes git state through a service seam that prefers fast,
native (gix) reads but always degrades to the git CLI for writes and for any
operation the native path does not cover. git remains the source of truth for
worktrees.

## Requirements

### Requirement: Byte-exact persistent bridge stdout

The persistent bridge SHALL preserve captured stdout bytes in its response
alongside any display-text view. Git metadata readers SHALL consume the
byte-exact stream and reject absent, malformed, oversized, or truncated byte
payloads before parsing; they MUST NOT parse lossy replacement text.

#### Scenario: Git metadata contains non-UTF-8 bytes

- **WHEN** bridged Git returns stdout containing bytes that are not valid UTF-8
- **THEN** the bridge response preserves those bytes exactly and the Git text
  parser returns an explicit decode error rather than accepting replacement
  characters

#### Scenario: Bridge response lacks the byte protocol

- **WHEN** a Git metadata read receives an old or malformed bridge response
- **THEN** the read fails as unavailable and does not parse the display-text
  field as metadata

### Requirement: GitBackend trait with native-first reads

Git operations SHALL go through the `GitBackend` trait; the read engine SHALL be selected by `[git] backend` (`auto` = the gix-native provider with CLI fallback, `gix`, or `cli`), obtained by host code from one shared handle rather than constructed per call site; reads MUST prefer the gix-native provider for speed and MUST fall back to the git CLI when the native path is missing or errors. The sidebar glyph reads (dirty, ahead/behind, branch, numstat diffs) SHALL be a `GitBackend` method so the selection governs the hot path too, with the native engine batching them over a bridged connection. Both engines SHALL implement `Probe` and appear in `thegn doctor`.

#### Scenario: Native read succeeds

- **WHEN** a supported read (e.g. ahead/behind, status) is requested and the gix
  provider can serve it
- **THEN** the native provider answers without spawning the git CLI

#### Scenario: Native gap falls back to CLI

- **WHEN** a requested operation is not implemented natively or the native call
  fails
- **THEN** the backend transparently falls back to the git CLI subprocess

#### Scenario: CLI engine selected

- **WHEN** `[git] backend = "cli"` is configured
- **THEN** every read, including the glyph scan, runs through the git CLI and doctor reports `git: cli`

#### Scenario: Host constructs the engine directly

- **WHEN** host code calls `GixGit::new()` instead of `git_handle::get()`
- **THEN** `just lint` fails

### Requirement: Writes go through the CLI

Mutating git operations SHALL be performed via the git CLI to match git's exact write semantics.

#### Scenario: Write operation

- **WHEN** a write operation (e.g. commit, branch creation) is invoked
- **THEN** it is executed through the git CLI

### Requirement: Tracked-file hydration parses NUL-framed paths strictly

Tracked-file hydration SHALL request `git ls-files -z --deduplicate` and accept
only a complete, bounded sequence of unique, nonempty NUL-terminated paths.
Deduplication handles multiple index stages for one conflicted pathname. It
SHALL reject malformed records and paths that the UTF-8 panel surface cannot
carry losslessly; it MUST NOT replace invalid bytes or treat malformed output
as a partial file list.

#### Scenario: Tracked paths contain line delimiters

- **WHEN** `git ls-files -z` reports a tracked path containing a newline
- **THEN** hydration retains it as one path record

#### Scenario: The panel cannot represent a native path

- **WHEN** a tracked path is not valid UTF-8 or the record stream is malformed
- **THEN** hydration reports the file list unavailable with an explicit error
  instead of substituting bytes or returning a partial list

### Requirement: git is the source of truth for worktrees

The set of worktrees SHALL be derived from git, and the SQLite DB MUST act only as a cache/resurrection layer that never overrides what git reports.

#### Scenario: DB disagrees with git

- **WHEN** the DB's cached worktree list differs from git's actual worktrees
- **THEN** git's view wins and the cache is reconciled to match

### Requirement: All git invocations run with a scrubbed git environment

Every git invocation SHALL go through the `util::git_cmd`/`GitLoc` builders that `env_remove` the `GIT_ENV_VARS` (e.g. `GIT_DIR`/`GIT_WORK_TREE`) on each call, and raw `Command::new("git")` MUST NOT be used outside that single builder (enforced by `just lint`).

#### Scenario: Inherited GIT_DIR does not leak

- **WHEN** a git command runs in a process whose environment carries
  `GIT_DIR`/`GIT_WORK_TREE`
- **THEN** the builder strips them so the command operates on its `-C <dir>`
  target rather than the inherited shared `.git`

#### Scenario: Raw git is rejected

- **WHEN** code invokes git outside the `git_cmd`/`GitLoc` builder
- **THEN** `just lint` fails on the grep guardrail

### Requirement: Self-heal shared .git/config pollution

thegn SHALL surgically strip a stray `core.worktree` from a main checkout's shared `.git/config` at startup and again on each worktree switch, so a poisoned shared config never retargets repo-wide git operations at the wrong worktree.

#### Scenario: Stray core.worktree at startup

- **WHEN** a main checkout's `.git/config` contains an invalid `core.worktree`
- **THEN** thegn removes it (text edit) across cwd, session worktrees, and the
  `--git-common-dir` parent before serving git reads

#### Scenario: Mid-session pollution heals

- **WHEN** another process writes a stray `core.worktree` while thegn runs
- **THEN** the next worktree switch heals it off-thread

### Requirement: Serialize concurrent git mutations with a cross-process lock

Mutating git operations SHALL take an advisory `flock` on `<git-common>/thegn-git.lock` so concurrent thegn/agent processes on the same repo serialize their writes, while reads remain lock-free. A required mutation SHALL fail closed when lock acquisition or repository identity validation fails. A logical multi-step operation SHALL hold one bounded mutation transaction across its observations, planning, commands, recovery, and cleanup; nested helpers on the same thread and repository SHALL reuse that transaction.
The push, fetch-all, remote branch delete and tag push operations SHALL run
outside the lock. A non-current local fast-forward SHALL take the lock only
for the local ref update. Pull SHALL remain a single locked operation.

Integration candidate selection may happen before confirmation, but after a
selected fold starts, one common-directory transaction SHALL span pre-fold
observations, candidate snapshotting, gate worktree preparation and execution,
source and target validation, compare-and-swap publication, checkout resync,
and queue projection. Git ref compare-and-swap remains necessary because
ordinary Git processes do not honor the thegn advisory lock.

#### Scenario: Two writers serialize

- **WHEN** two processes attempt git mutations on the same repo at once
- **THEN** they acquire the lock in turn rather than clobbering the shared
  index/refs

#### Scenario: Selected integration fold holds one transaction

- **WHEN** a CLI or in-app selected fold begins after confirmation
- **THEN** lock acquisition and repository identity validation must succeed
  before pre-fold observations, and the same common-directory transaction is
  held through gate preparation/execution/cleanup, ref publication, checkout
  resync, and queue projection
- **AND** a lock or identity failure refuses the fold before it mutates Git

#### Scenario: Reads are not blocked

- **WHEN** a git read runs concurrently with a mutation
- **THEN** the read proceeds without taking the lock

### Requirement: Rebase outcomes require readable interactive sequencer state

Interactive rebase outcome classification SHALL fail closed when a required
sequencer marker is unreadable or when apply-backend rebase or `git am` state
is present. An absent interactive marker SHALL NOT imply `Done` while another
sequencer owns repository state. thegn SHALL give recovery guidance without
automatically continuing or aborting uncertain state.

#### Scenario: Unrelated sequencer state follows a successful command

- **WHEN** interactive rebase classification sees a successful Git result
  while an apply-backend or `git am` marker is present
- **THEN** it reports an error with manual recovery guidance instead of
  reporting `Done`

### Requirement: Git history rewrites preserve unrelated sequencer and ref state

Old-commit amend SHALL refuse before creating a fixup commit when merge,
cherry-pick, or revert markers own the index. If the amend rebase fails to
start, the fixup SHALL be removed only with a compare-and-swap against the
captured branch tip and verified fixup commit; concurrent ref updates SHALL
survive. Reword SHALL leave its staged stash parked when either rebase backend
is still active, with recovery instructions.

#### Scenario: A merge owns the index during amend

- **WHEN** old-commit amend is requested with an in-progress merge
- **THEN** HEAD, staged merge changes, and `MERGE_HEAD` remain unchanged

#### Scenario: Another writer advances the branch before amend rollback

- **WHEN** the amend rebase fails to start after another writer advances the
  branch
- **THEN** rollback leaves the writer's branch tip intact

#### Scenario: Reword encounters an apply-backend rebase

- **WHEN** reword cannot start because an apply-backend rebase is active
- **THEN** the staged changes remain in the stash with manual recovery guidance

### Requirement: Git probes distinguish marker absence from probe failure

Unstaged-only stash SHALL inspect the exact per-worktree operation marker paths,
not resolve marker names as arbitrary Git revisions. It SHALL refuse when a
marker exists or cannot be read, and SHALL distinguish an unborn HEAD from an
unreadable or failed HEAD probe.

#### Scenario: A ref has the same name as an absent marker

- **WHEN** an ordinary ref named `MERGE_HEAD` exists without a merge marker
- **THEN** unstaged-only stash proceeds

#### Scenario: An operation marker cannot be probed

- **WHEN** a marker path is unreadable or is not a regular marker file
- **THEN** unstaged-only stash refuses before changing HEAD or the index

#### Scenario: A slow push does not block local mutations

- **WHEN** a push is in progress while another local git mutation runs
- **THEN** the mutation can acquire the lock and proceed during the network
  transfer

### Requirement: Submodule state is a bounded provider read

When strict `.gitmodules` metadata is present, the service Git adapter SHALL
derive registered/initialized/dirty/conflicted gitlink state, recorded pointer
changes, and direction/summary facts from bounded local Git operations. The
read MUST be skipped when metadata is absent and MUST NOT fetch missing
submodule commits.

#### Scenario: Metadata-free repositories pay no submodule read

- **WHEN** a repository has no `.gitmodules`
- **THEN** submodule state is empty without running recursive submodule reads

#### Scenario: Missing history degrades

- **WHEN** a pointer target is not available locally
- **THEN** the adapter returns the pointer change with an unknown/bare-SHA
  summary and performs no network fetch

### Requirement: Gitlinks are atomic patch entries

Mode `160000` and `Subproject commit` records SHALL classify a change as a
submodule. A partial gitlink line selection MUST be rejected; a whole-entry
selection SHALL use atomic stage/restore semantics rather than a partial text
patch.

#### Scenario: Half a pointer cannot be staged

- **WHEN** a caller selects only one line of a submodule pointer change
- **THEN** selection validation rejects it before invoking Git
