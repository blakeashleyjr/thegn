# Git Backend

## Purpose

thegn reads and writes git state through a service seam that prefers fast,
native (gix) reads but always degrades to the git CLI for writes and for any
operation the native path does not cover. git remains the source of truth for
worktrees.

## Requirements

### Requirement: Cancellable bridge reads acknowledge remote cleanup

The bridge SHALL provide an opt-in cancellable read request scoped to its RPC
request ID. The remote agent SHALL own and terminate the command's complete
process tree on cancellation, timeout, output exhaustion, and connection loss,
including descendants that leave the initial process group. It SHALL send the
final typed outcome only after bounded leader reaping, descendant cleanup, and
output relay settlement. A platform that cannot prove that cleanup SHALL report
the operation unavailable.
A client whose transport closes before that response MUST report an error,
never successful cleanup. Older agents SHALL report this operation unavailable
while continuing to serve existing bridge methods.

#### Scenario: Cancel a queued or running read

- **WHEN** a caller cancels one cancellable read
- **THEN** only that request is canceled and its final response follows remote
  process cleanup

#### Scenario: Read ends by timeout or output exhaustion

- **WHEN** a cancellable read reaches its deadline or capture limit
- **THEN** it returns a typed timeout or truncation outcome after remote cleanup

#### Scenario: The transport is lost during cleanup

- **WHEN** the connection closes before cleanup acknowledgement arrives
- **THEN** the caller receives a transport error and no successful outcome

#### Scenario: A descendant leaves the initial process group

- **WHEN** a cancellable read starts a descendant that changes process group
- **THEN** the remote agent terminates and reaps the descendant before its final
  outcome, or reports the operation unavailable

### Requirement: Bounded Git reads use shared capture budgets

Git identity probes SHALL cap stdout at 16 KiB and finish within 2 seconds.
Git worktree listings SHALL cap stdout at 64 MiB and finish within 60 seconds.
Other bounded Git reads SHALL cap stdout at 64 MiB and use the shared 60-second
read deadline. These budgets SHALL be defined in the core Git execution policy
and used by the counted, process-supervised Git execution path. Git reads that
use a service-specific runner SHALL retain the same shared stdout cap and
default read deadline. Host-automatic fenced invocations SHALL apply exactly
one `core.fsmonitor=false` override and suppress hooks where the operation
requires it. Git executable resolution SHALL be cached, with a fresh lookup and
one retry when the cached absolute executable disappears before spawn.
Filesystem metadata limits for `.git` and `commondir` files SHALL remain
independent from subprocess stdout limits; bounded write and destructive
operation budgets MAY remain narrower where their behavior requires it.

#### Scenario: Repository identity probe exceeds its budget

- **WHEN** an identity probe produces more than 16 KiB or runs longer than 2 seconds
- **THEN** the probe fails without returning partial output

#### Scenario: Large worktree list remains readable

- **WHEN** a worktree listing exceeds the identity cap but stays within 64 MiB
- **THEN** the listing completes under the shared 60-second read deadline

### Requirement: Staged stash support follows the detected Git version

thegn SHALL determine whether `git stash push --staged` is supported from the
Git major and minor version, ignoring vendor suffixes in version output.

#### Scenario: Vendor-suffixed version enables staged stash

- **WHEN** Git reports a supported version with a vendor suffix, such as
  `git version 2.50 (Vendor 1.2.3)`
- **THEN** the detected version is `(2, 50, 0)` and staged stash support is
  enabled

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

### Requirement: Bounded persistent bridge work and subscriptions

The persistent bridge SHALL bound agent-side work to what a client still
waits for and SHALL release per-connection resources a client gives up.
`exec.batch` SHALL run under one total deadline (the client's stated wait,
capped, defaulting to the client's read timeout); past it the agent MUST NOT
start further commands, MUST kill a running one, and SHALL answer with a
deadline error. Dropping an `fs.watch` subscription SHALL free its agent
watcher slot via `fs.unwatch` when the subscription is dropped, without waiting
for another `fs.watch` call. A streaming process sends its `Exit` event when
terminal capacity is available; if the receiver backlog is full, the channel
disconnects after queued output as an explicit terminal overflow.

#### Scenario: Client gives up on a slow batch

- **WHEN** an `exec.batch` runs past its total deadline
- **THEN** no further command in the batch starts, the running command is
  killed, and the response is a deadline error

#### Scenario: Re-watching after dropping watches

- **WHEN** a client repeatedly watches and drops more subscriptions than the
  per-connection watcher cap
- **THEN** every new watch succeeds and the agent holds only live watchers

#### Scenario: Dropping a watch on an open connection

- **WHEN** a client drops an `fs.watch` subscription and keeps the bridge open
- **THEN** the agent receives `fs.unwatch` without requiring a later watch call

#### Scenario: Terminal event meets a full process backlog

- **WHEN** a process exits while its receiver backlog is full and unread
- **THEN** the receiver disconnects after queued output as terminal overflow,
  without leaving a thread waiting for that receiver

#### Scenario: Process exits with available terminal capacity

- **WHEN** a streaming process exits while its subscriber can accept a terminal event
- **THEN** the subscriber receives queued output followed by `Exit`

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

#### Scenario: HEAD reattaches at the same commit

- **WHEN** ahead/behind metadata is read with HEAD detached and then checked
  out on a branch pointing to the same commit
- **THEN** the attached read computes and returns the branch's ahead/behind
  counts instead of reusing the detached result

#### Scenario: Host constructs the engine directly

- **WHEN** host code calls `GixGit::new()` instead of `git_handle::get()`
- **THEN** `just lint` fails

### Requirement: Writes go through the CLI

Mutating git operations SHALL be performed via the git CLI to match git's exact write semantics.

#### Scenario: Write operation

- **WHEN** a write operation (e.g. commit, branch creation) is invoked
- **THEN** it is executed through the git CLI

### Requirement: Rebase operations validate revisions and staged state

Rebase operands SHALL be validated as revision operands before invoking Git.
Reword SHALL resolve its target to a commit and compare the full resolved
object id with HEAD to decide whether to amend in place. Staged-state probes
SHALL treat Git exit status 0 as clean, 1 as staged, and every other status as
an error.

#### Scenario: Rebase operand begins with an option marker

- **WHEN** a rebase target, marked base, or branch begins with `-`
- **THEN** the service rejects the operand before invoking Git

#### Scenario: Reword uses a symbolic name for HEAD

- **WHEN** the reword target resolves to the current HEAD commit, including
  through a symbolic or abbreviated revision
- **THEN** the service amends that commit in place

#### Scenario: Git cannot inspect the staged state

- **WHEN** the staged-state probe exits with a status other than 0 or 1
- **THEN** amend and reword return an error instead of treating the index as clean

### Requirement: Repository-derived bases and single-file paths stay literal

Git reads SHALL validate repository-derived revision bases, including the
default branch resolved from `origin/HEAD`, as revision operands before
invoking Git; an option-shaped or otherwise invalid base SHALL be treated as
unresolvable rather than passed to Git. Single-file stage, unstage, and diff
operations SHALL pass the path literally with `GIT_LITERAL_PATHSPECS=1` so a
repository filename is never interpreted as a pathspec program, including on
remote and provider locations.

#### Scenario: Default-branch target begins with an option marker

- **WHEN** `refs/remotes/origin/HEAD` resolves to a branch name beginning with `-`
- **THEN** the default-branch base is treated as unresolvable and no Git command receives that option-shaped value

#### Scenario: A file name contains pathspec syntax

- **WHEN** a repository file name contains `*` and the user stages, unstages, or diffs that single path
- **THEN** Git matches only that literal file, including when the path crosses a remote or provider transport

### Requirement: Unstaged stash reports whether its push saved changes

The unstaged-only stash operation SHALL determine whether its own `git stash
push` saved changes from that command's result, not from the shared
`refs/stash` value. It SHALL restore the original index even when the push
saves nothing or fails.

#### Scenario: No unstaged changes remain when the push runs

- **WHEN** `git stash push -u` reports that there are no local changes to save
- **THEN** the operation reports that nothing was saved and still restores the index

#### Scenario: A successful push does not change the stash object id

- **WHEN** Git successfully saves changes but reuses the existing stash object id
- **THEN** the operation reports success based on the push result

### Requirement: Branches panel lists typed refs

The Branches panel SHALL list local branches, remote-tracking refs, and tags.
Every row SHALL retain its canonical full refname through filtering and
selection, and SHALL display a type label so refs with overlapping short names
remain distinguishable. Local branch write actions SHALL be unavailable for
remote-tracking and tag rows.

#### Scenario: Refs share a short name

- **WHEN** a local branch, remote-tracking ref, and tag have the same short
  name
- **THEN** the panel renders three rows with distinct type labels and full ref
  identities

#### Scenario: A non-local ref is selected

- **WHEN** a remote-tracking ref or tag is selected
- **THEN** local branch write actions such as checkout, delete, push, and
  fast-forward are not dispatched

#### Scenario: Branch and tag names collide

- **WHEN** a local branch and tag share a name during push, or a remote tag
  name can be mistaken for a deleted branch ref
- **THEN** the operation selects the intended namespace exactly or refuses
  before mutation, and never updates or deletes the other ref

#### Scenario: Configured push destination is present

- **WHEN** a branch is pushed with `remote.<name>.push` configured
- **THEN** Git's configured destination mapping is preserved and the reported
  upstream names that mapped destination

### Requirement: Branch operations resolve operands exactly

Branch checkout, named branch push, and remote branch deletion SHALL validate
the exact ref they act on before mutation. Checkout SHALL separate the branch
revision from pathspecs so a stale name cannot restore a same-named tracked
path. A named branch push SHALL require an exact local source ref and SHALL
check every configured push URL, including multiple push URLs, for an advertised
remote ref whose name is a suffix alias of the intended destination; on an
observed ambiguity it SHALL refuse before any push destination is updated. The
preflight does not cover an alias hidden from `ls-remote` by remote
configuration such as `uploadpack.hideRefs`, or one introduced after the check.

#### Scenario: Checkout names a stale branch that is also a tracked path

- **WHEN** checkout names a branch that no longer exists and a tracked path has
  the same name
- **THEN** the checkout fails without restoring or modifying the path

#### Scenario: Named branch push destination has a suffix alias

- **WHEN** any configured push URL advertises a ref such as
  `refs/tags/refs/heads/<branch>` that can match the intended branch
  destination
- **THEN** the push is refused before any push destination is updated and the
  aliased ref retains its original tip

#### Scenario: Named branch push source is missing but a prefixed tag survives

- **WHEN** a named branch push's local `refs/heads/<branch>` is missing while a
  tag such as `refs/tags/refs/heads/<branch>` remains
- **THEN** the push is refused without creating or updating the remote branch

#### Scenario: Remote name matches a Git subcommand

- **WHEN** the remote operand of a branch push is named `diff` or `status`
- **THEN** the preflight treats it as a remote name rather than a Git
  subcommand and the push proceeds normally

### Requirement: CLI branch metadata ignores an option-shaped base

CLI branch metadata SHALL validate the optional base as a revision operand
before passing it to Git. A base rejected by that validation SHALL be treated
as absent: the metadata still returns the last commit, while ahead/behind
counts are omitted and no option-shaped value reaches Git.

#### Scenario: Option-shaped base is rejected

- **WHEN** the base is an option-shaped value such as `--output=pwned`
- **THEN** no file is created, ahead/behind counts are absent, and commit
  metadata is still returned

### Requirement: Git panel offers a keep-index stash

The Git panel SHALL offer a named keep-index stash choice that invokes
`git stash push --keep-index`. The operation SHALL capture staged and
unstaged changes in the stash while leaving the staged changes applied in the
index and worktree. The staged-only and unstaged-only choices SHALL retain
their separate semantics.

#### Scenario: Keep-index stash with staged and unstaged changes

- **WHEN** the user chooses keep-index in a worktree with staged and unstaged
  changes
- **THEN** both changes are captured in the stash and the staged change
  remains applied in the index and worktree

#### Scenario: Keep-index stash cannot start

- **WHEN** the keep-index stash cannot acquire the repository mutation lock
- **THEN** it fails without changing the stash, index, or worktree

### Requirement: Non-current fast-forward resolves one configured upstream

A fast-forward of a non-current local branch SHALL use its configured
`branch.<name>.remote` and its single `branch.<name>.merge` value when both
are present. The merge value SHALL name a `refs/heads/` branch. Missing both
upstream keys SHALL retain the `origin/<local-branch>` fallback. Partial,
multi-valued, unreadable, or unsupported upstream configuration SHALL fail
before changing refs; configured sources MUST NOT be replaced by the fallback.
Fast-forward of the current branch SHALL use `merge --ff-only @{u}` without
probing upstream configuration separately.

#### Scenario: Upstream branch has a different name

- **WHEN** local `feat` tracks `upstream/feature-x` and a non-current
  fast-forward is requested
- **THEN** the operation fetches `feature-x` from `upstream` and updates
  `feat` only when the update is fast-forwardable

#### Scenario: Configured upstream cannot be resolved

- **WHEN** upstream configuration is unreadable, incomplete, ambiguous, or
  names an unsupported source
- **THEN** the operation reports an error before changing any ref, even when
  `origin/<local-branch>` is available

### Requirement: Tracked-file hydration parses NUL-framed paths strictly

Tracked-file hydration SHALL request `git ls-files -z --deduplicate` and accept
only a complete, bounded sequence of unique, nonempty NUL-terminated paths.
Deduplication handles multiple index stages for one conflicted pathname. It
SHALL reject malformed records and paths that the UTF-8 panel surface cannot
carry losslessly; it MUST NOT replace invalid bytes or treat malformed output
as a partial file list. The host SHALL stream this output through the byte cap
and terminate and reap the command if it exceeds that cap; it MUST NOT buffer an
unbounded subprocess response before checking the limit.

#### Scenario: Tracked paths contain line delimiters

- **WHEN** `git ls-files -z` reports a tracked path containing a newline
- **THEN** hydration retains it as one path record

#### Scenario: Tracked path output exceeds the byte limit

- **WHEN** `git ls-files` emits more than the configured output cap
- **THEN** hydration stops reading, terminates and reaps the command, and
  reports the file list unavailable

#### Scenario: The panel cannot represent a native path

- **WHEN** a tracked path is not valid UTF-8 or the record stream is malformed
- **THEN** hydration reports the file list unavailable with an explicit error
  instead of substituting bytes or returning a partial list

### Requirement: git is the source of truth for worktrees

The set of worktrees SHALL be derived from git, and the SQLite DB MUST act only as a cache/resurrection layer that never overrides what git reports.

Worktree listings SHALL use `git worktree list --porcelain -z` and parse its
NUL-framed fields on local, remote, provider, and bridge transports. A transport
that cannot deliver the bounded byte stream intact SHALL return an explicit
error instead of parsing delimiter-bearing path text.

#### Scenario: Worktree paths contain line delimiters

- **WHEN** Git lists a registered worktree whose path contains a newline
- **THEN** the listing retains the complete path as one worktree record

#### Scenario: A transport cannot carry the byte stream intact

- **WHEN** a bridge response is missing byte-exact stdout or truncates the
  listing
- **THEN** worktree discovery fails without returning a partial listing

#### Scenario: DB disagrees with git

- **WHEN** the DB's cached worktree list differs from git's actual worktrees
- **THEN** git's view wins and the cache is reconciled to match

#### Scenario: Sidebar reuses dormant worktree observations

- **WHEN** hydration refreshes a workspace with no live agent and no active
  checkout
- **THEN** it reuses the last Git observation without launching Git, while
  fresh observations are admitted for the active workspace and live agents
- **AND** a dormant missing-checkout membership observation is reconciled when
  its registry membership changes or its short-lived probe cache expires
- **AND** inconclusive Git reads remain inconclusive and do not become cached
  evidence that the worktree is present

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
Worktree creation SHALL hold the repository mutation lock only while checking shared repository state and registering the new worktree and branch. It SHALL defer checkout materialization until after releasing the lock so concurrent creates can proceed while Git populates independent worktree directories.
Within one thegn process, concurrent repository mutations SHALL enter the lock in FIFO order. A queued caller's lock wait budget SHALL scale with its queue position so a burst can drain without every caller racing the same fixed deadline. The cross-process advisory lock remains authoritative for serialization with other thegn processes.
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

#### Scenario: Worktree checkout does not block another repository mutation

- **WHEN** Git is still materializing files for a newly registered worktree
- **THEN** another worktree create can acquire the repository mutation lock
  and register its own branch and worktree

#### Scenario: Concurrent worktree creates queue fairly

- **WHEN** multiple creates for one repository contend in the same thegn process
- **THEN** they enter the mutation lock in arrival order and each receives a
  wait budget scaled to its queue position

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

### Requirement: A todo-driven rewrite refuses while a sequencer is active

A todo-driven history rewrite (interactive rebase plan, retag, move, edit stop,
old-commit reword or author update) SHALL refuse before starting the new rebase
when interactive rebase, apply-backend rebase, or `git am` state is present. It
SHALL NOT classify the existing sequencer's pause or conflict as its own
outcome, and SHALL NOT amend, continue, or abort that sequencer. An older-commit
reword may park staged changes in its `thegn reword` stash before that refusal,
leaving the index clean and the stash parked with the recovery guidance
required above.

#### Scenario: Reword of an older commit during a paused rebase

- **WHEN** an older commit is reworded while another rebase is paused at an
  edit stop
- **THEN** the reword fails, the commit that rebase stopped at keeps its
  message, and that rebase stays paused with its todo unchanged

#### Scenario: Reword with staged changes during a paused rebase

- **WHEN** an older commit with staged changes is reworded while another rebase
  is paused at an edit stop
- **THEN** the reword fails, the other rebase keeps its HEAD and todo, the
  staged changes remain parked in the `thegn reword` stash, and the index is
  left clean with recovery guidance

### Requirement: Author timestamps reach Git as raw epoch values

An author-date update SHALL pass its normalized timestamp to Git in the
unambiguous raw `@<seconds> <zone>` form, preserving the normalized whole-second
timestamp and UTC offset. Fractional seconds in RFC3339 input SHALL remain
accepted and are truncated to the whole second; the input's offset is
preserved.

#### Scenario: Timestamp with fewer than nine digits

- **WHEN** the author date is set to `1971-01-01T00:00:00Z`
- **THEN** the commit's author time is `31536000 +0000`, not the current time

#### Scenario: Fractional seconds are normalized to the whole second

- **WHEN** the author date is set to `1971-01-01T00:00:00.5Z`
- **THEN** the commit's author time is `31536000 +0000`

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
derive registered/initialized top-level gitlink state, recorded pointer
changes, and direction/summary facts from bounded local Git operations. It
SHALL NOT inspect nested submodule worktrees for dirty or untracked state. The
read MUST be skipped when metadata is absent and MUST NOT fetch missing
submodule commits.

Host Git reads of a sandbox-writable worktree SHALL disable automatic
submodule recursion and ignore submodule worktree dirtiness for status and diff
collection, while preserving staged gitlink pointer changes. Submodule state
scans SHALL use superproject gitlinks and registration metadata without
launching nested Git. Because nested worktree cleanliness and checked-out
revisions are not inspected, the service SHALL report that state conservatively
as dirty or unknown; callers that authorize teardown or attest cleanliness
SHALL refuse to treat uninspected gitlinks as clean.

#### Scenario: Sandboxed submodule filters do not run on the host

- **WHEN** a sandbox plants a submodule with a configured clean filter and the
  host refreshes status or submodule state
- **THEN** neither read executes the nested clean filter

#### Scenario: Recorded pointer changes survive the worktree-state fence

- **WHEN** a registered gitlink's index pointer differs from the superproject
  commit
- **THEN** the service reports the pointer change even though nested worktree
  dirtiness is not inspected

#### Scenario: Uninspected submodule state cannot authorize cleanup

- **WHEN** a worktree contains a registered gitlink whose nested state was not
  inspected in the sandbox
- **THEN** cleanup and cleanliness attestations treat the worktree as dirty or
  unknown

#### Scenario: Metadata-free repositories pay no submodule read

- **WHEN** a repository has no `.gitmodules`
- **THEN** submodule state is empty without running recursive submodule reads

#### Scenario: Missing history degrades

- **WHEN** a pointer target is not available locally
- **THEN** the adapter returns the pointer change with an unknown/bare-SHA
  summary and performs no network fetch

### Requirement: Panel Git reads are cancellable and cleanup-confirmed

The service panel hunk, submodule preview, and submodule scan reads SHALL use
bounded execution under the repository's exact execution authority and workdir,
and SHALL carry the caller's shared cancellation flag. Each command SHALL check
cancellation before dispatch, and a successful operation SHALL check it again
before returning. The service SHALL preserve unavailable, truncated, timed-out,
cancelled, invalid-output, Git failure, and supervision failure outcomes; it
MUST NOT turn an unexpected command, filesystem, or transport failure into
empty success. An ordinary result SHALL be returned only after the process
leader is reaped and the authority confirms cleanup of the complete process
tree. A failed or lost cleanup acknowledgement SHALL remain a supervision
failure and SHALL NOT release the host's job capacity. Authorities without a
verified whole-tree process-containment contract SHALL return unavailable before
dispatch. Provider execution SHALL apply the same `core.fsmonitor=false`
safeguard and caller deadline/capture limits as local execution, within the
bridge's hard ceilings. A submodule scan SHALL preserve each successfully read
field alongside a typed failure for the other field, and SHALL be considered
complete only when both fields are authoritative. It SHALL establish that
`.gitmodules` is absent from repository metadata before treating a failed
content read as absence. Preview object probes SHALL disable promisor lazy
fetching and signature display.

#### Scenario: Unsupported authority is refused before dispatch

- **WHEN** a panel read targets an authority without confirmed process
  containment
- **THEN** it returns unavailable without starting a command

#### Scenario: Provider execution requires whole-tree containment

- **WHEN** a registered provider bridge can only confirm cleanup of the initial
  process group
- **THEN** panel reads return unavailable without dispatching Git

#### Scenario: Scan fields degrade independently

- **WHEN** pointer diffs succeed but `.gitmodules` or index state reading fails
- **THEN** the pointer diffs remain visible, the state failure stays typed, and
  the scan is not marked complete

#### Scenario: Cancellation between scan commands stops the scan

- **WHEN** the shared cancel flag is set after a scan command completes
- **THEN** the scan returns cancelled without starting its next command

#### Scenario: Cleanup is complete before a panel result

- **WHEN** a panel command exits while a descendant remains in its process
  group
- **THEN** the service waits for group cleanup and reports a supervision
  failure if cleanup cannot be confirmed

#### Scenario: Missing preview objects do not trigger lazy fetching

- **WHEN** a preview pointer is missing from the local object database
- **THEN** the service returns the unknown/bare-pointer summary without
  attempting a network fetch

### Requirement: Gitlinks are atomic patch entries

Mode `160000` header metadata and `Subproject commit` records SHALL classify a
change as a submodule. Explicit non-gitlink mode metadata (`index` mode, `new
file mode`, `deleted file mode`, `old mode`, `new mode`) SHALL take precedence
over the `Subproject commit` body heuristic, so a regular file whose text
contains pointer-like lines is not classified as a submodule; the
all-pointer-line heuristic SHALL apply only when a diff carries no explicit
mode metadata. A partial gitlink line selection MUST be rejected; a whole-entry
selection SHALL use atomic stage/restore semantics rather than a partial text
patch.

#### Scenario: A regular file mentioning a pointer line stays stageable

- **WHEN** a patch declares mode `100644` and its hunk replaces a line starting
  with `Subproject commit`
- **THEN** it is classified as a regular file and line-stageable

#### Scenario: Half a pointer cannot be staged

- **WHEN** a caller selects only one line of a submodule pointer change
- **THEN** selection validation rejects it before invoking Git

### Requirement: Commit detail reads suppress signature verification

The commit detail read SHALL pass `--no-show-signature`, even when the
repository enables `log.showSignature`, so opening a commit detail does not
execute the configured `gpg.program` or display verifier text.

#### Scenario: Opening a signed commit detail does not invoke the signer

- **WHEN** a repository has `log.showSignature=true` and a commit with a
  signature is opened in the detail view
- **THEN** the detail read returns commit metadata without invoking the
  repository's configured signer or including verifier output

### Requirement: Custom-patch rewrites never drop the selected lines

Removing, splitting or moving a custom patch around an `edit` rebase stop
SHALL keep the selected lines somewhere recoverable. A patch that covers the
commit's whole diff SHALL drop the commit on remove and leave the commit
unchanged on split, rather than failing an empty amend. A whole root commit
SHALL be dropped when removed, including when it is the repository's only
commit; splitting a whole root commit SHALL leave it unchanged. A whole-commit
probe SHALL compare the complete index tree, including gitlinks, with the
parent tree (or the empty tree for a root commit). When moving a patch to the
index stops on a later conflict, the patch SHALL be parked inside the rebase's
sequencer state and re-applied to the index when thegn's continue or skip
completes the rebase; an abort discards it with the sequencer state, leaving
the original commit intact. The stopped-operation message SHALL say that a
patch has not yet moved to the index and direct users continuing Git outside
thegn to recover it with `z`.

#### Scenario: Move to index survives a replay conflict

- **WHEN** moving a patch to the index stops because a later commit conflicts
- **AND** the user resolves the conflict and continues in thegn
- **THEN** the rebase completes and the selected lines are staged in the index

#### Scenario: Whole-commit removal drops the commit

- **WHEN** every changed line of a commit is selected and removed
- **THEN** the commit is dropped and later commits replay on its parent

#### Scenario: Whole-root removal drops the root

- **WHEN** every changed line in a root commit is selected and removed
- **THEN** the root commit is dropped, including when it is the only commit

#### Scenario: Mixed text and gitlink commit is not mistaken for whole text

- **WHEN** selected text is removed from a commit that also updates a gitlink
- **THEN** the gitlink remains in the rewritten commit and no change remains staged

### Requirement: Staging diffs support search

The staging view SHALL support case-insensitive search within the focused
staged or unstaged document. Search SHALL highlight matching cursorable lines;
`n` and `N` SHALL move forward and backward through matches with wraparound.
Search input and Escape SHALL not stage, discard, or leave the staging view;
when search is active, Escape SHALL close search first. Subsequent Escape
presses SHALL clear an active list filter, then a line range, before a later
Escape leaves staging.

#### Scenario: Search the focused staging pane

- **WHEN** a user searches a staged or unstaged diff and navigates matches
- **THEN** matching lines are highlighted and the cursor moves between them
  without applying a staging or discard operation

#### Scenario: Escape closes search before staging

- **WHEN** search is active in the staging view
- **THEN** Escape closes search while keeping staging open, and later Escape
  presses clear the list filter and line range before leaving staging
