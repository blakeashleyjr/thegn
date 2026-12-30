# workspace Specification

## Purpose

Adding, discovering, and removing workspaces (git repos and plain directories): discovery-first creation, the fuzzy new-workspace picker, and orphan-aware non-destructive deletion.

## Requirements

### Requirement: Concurrent creation splashes belong to one generation

Each in-flight worktree creation SHALL own its own loading splash, provisional
path, and terminal cleanup. If an authoritative name collides with another
generation's optimistic placeholder, the authoritative creation SHALL receive
the name and path while the displaced generation retains its splash under a
unique provisional key until its own authoritative event or failure.

#### Scenario: The authoritative name arrives for the other creation first

- **WHEN** creation A owns optimistic `repo/x` and creation B reports
  authoritative `repo/x` before A settles
- **THEN** B's tab uses B's path and terminal event, while A's splash remains
  owned by A and can reconcile to its later deduped name

### Requirement: Validate worktree creation identities at every entry

The CLI, control API, and MCP SHALL use shared admission rules for externally
supplied worktree, branch, execution-environment, and agent names before
normalizing them, resolving configuration, probing repositories, or launching
processes. Names MUST reject empty or overlong input, parent traversal (`..`),
absolute paths, leading dashes, NUL, and newline/control characters. Git branch
names MAY contain hierarchy separators but MUST also satisfy Git ref-name
rules; backslashes MUST be rejected for every name, including hierarchical
branch names. Revision expressions use the shared Git operand checks while
retaining supported syntax such as `HEAD~2` and `HEAD..HEAD~2`.

Fields that represent actual paths, such as a repository or worktree path, MUST
retain their path-specific validation and MUST NOT be reinterpreted as names.
Supplied names are checked in their raw form before trimming, slugification,
prefixing, or other normalization; omitted optional names remain distinct from
malformed supplied values.

For hierarchical names, each slash-separated component MUST be non-empty and
MUST NOT be exactly `.`; normalization MUST NOT collapse empty or dot
components into a different path identity.

#### Scenario: Option-like branch is refused

- **WHEN** a CLI, control API, or MCP worktree-create request supplies a
  branch beginning with `-`
- **THEN** the request is rejected before that value reaches a Git or SSH
  process operand

#### Scenario: Unsafe environment or agent name is refused

- **WHEN** a control API request supplies an environment or agent name with
  traversal, path, control-character, or size hazards
- **THEN** the request is rejected before config resolution or process launch

#### Scenario: MCP admits the same names before forwarding

- **WHEN** an MCP worktree, session, or agent tool supplies a malformed branch,
  environment, or agent name
- **THEN** it is rejected before connecting to or forwarding to the control API

#### Scenario: Normalization does not repair malformed names

- **WHEN** a CLI, control API, or MCP request supplies a name that becomes
  acceptable only after trimming, slugification, or prefixing
- **THEN** the raw supplied value is rejected before normalization

#### Scenario: Dot and empty path components are refused

- **WHEN** a worktree, branch, environment, or agent name contains a `.`
  component or an empty component, such as `a/./b`, `a//b`, or `feature/`
- **THEN** the raw name is rejected before it is joined to a path or passed to
  a process

#### Scenario: Path fields remain paths

- **WHEN** a worktree or repository path is supplied to an API
- **THEN** it is handled by that field's path validation and is not checked as
  a worktree, branch, environment, or agent name

### Requirement: Create a workspace from a path or git URL

The native host SHALL let the user create a workspace by entering a local path or a git URL, cloning a URL into the workspaces directory and validating a path as an existing git repository before registering the workspace and switching to it, and MUST reject invalid input (empty, non-existent path, or failed clone) with a clear error rather than registering a broken workspace.

Manual path and URL classification SHALL run off the host event loop because
it probes the filesystem. A relative or empty configured projects directory
for URL clones SHALL resolve under the user's home directory.
After a URL clone succeeds, submodule initialization failure SHALL remain
non-fatal and SHALL be surfaced after the workspace creation request is queued.

#### Scenario: Create from an existing repo path

- **WHEN** the user enters a path to an existing git repository
- **THEN** the workspace is registered and the session switches to it

#### Scenario: Create from a git URL

- **WHEN** the user enters a git URL
- **THEN** the repository is cloned into the workspaces directory, registered, and switched to

#### Scenario: Manual input probes do not block the event loop

- **WHEN** the user submits a manual path or URL while its filesystem is slow
- **THEN** the host remains responsive while classifying it on a blocking worker

#### Scenario: Relative projects directory uses the home directory

- **WHEN** the configured projects directory is relative or empty
- **THEN** a URL clone destination is resolved under the user's home directory

#### Scenario: Submodule initialization failure remains visible

- **WHEN** a URL clone succeeds but submodule initialization fails
- **THEN** workspace creation continues and the failure is shown in status

URL clones always name the configured Git remote `origin`, including when
`clone.defaultRemoteName` is set in Git configuration. URL identity removes at
most one trailing `.git` suffix, so `repo.git.git` remains distinct from
`repo.git` and `repo`. Existing clones from earlier versions are still reused
when their recorded `origin` matches the requested URL.

#### Scenario: Reuse a URL destination only when it is a verified matching workspace

- **WHEN** the canonical destination for a URL already exists
- **THEN** it is reused only if the destination and Git metadata are real directories and regular files, it is a valid worktree with complete reachable objects, and its canonical `origin` matches the requested URL
- **AND** an incomplete, symlinked, unreadable, or different-origin destination is refused without opening or replacing it

#### Scenario: Directory that is not a git repository

- **WHEN** the user enters a path to a directory that is not a git repository
- **THEN** the host offers to initialize a git repository there before registering it

#### Scenario: Invalid path is rejected

- **WHEN** the user enters a path that does not exist
- **THEN** an error is shown and no workspace is registered

### Requirement: Create a workspace from an auto-discovered repo

When repositories exist under the configured root directories, the native create action SHALL present them for selection so the user can register one without typing its path, while still offering a way to type an arbitrary path or URL.

#### Scenario: Pick a discovered repo

- **WHEN** the user triggers the create action and repositories are discovered under the configured roots
- **THEN** a picker lists those repositories and selecting one registers and switches to it

#### Scenario: No repos discovered

- **WHEN** the user triggers the create action and no repositories are discovered
- **THEN** the fuzzy picker opens with an empty seed and Tab opens the path-or-URL
  entry prompt

#### Scenario: Registered-workspace lookup fails

- **WHEN** the picker cannot load registered workspaces from the database
- **THEN** it logs a warning and continues without registered-workspace exclusions

#### Scenario: Create offer appears for an unmatched picker query

- **WHEN** the user types a non-empty query with no exact repo match in the
  fuzzy workspace picker
- **THEN** the final selectable row offers to create that name in the configured
  projects directory, add an existing path, or clone a git URL
- **AND** selecting the row uses the existing manual input flow, including its
  create-project confirmation

#### Scenario: Reload projects directory while the picker is open

- **WHEN** the configured projects directory changes while the fuzzy workspace
  picker is open
- **THEN** a selected create offer remains selected while its destination is
  recomputed
- **AND** submitting during that refresh does not open a different repository
- **AND** after the replacement offer arrives, selecting it uses the new
  projects directory

#### Scenario: Tab carries the active picker text

- **WHEN** the user switches between fuzzy and manual picker modes with Tab
- **THEN** the active field's text is carried into the other field with its
  cursor at the end
- **AND** when both fields differ, the field being switched from takes priority

#### Scenario: Pasted control characters are stripped from picker fields

- **WHEN** the user pastes text containing tabs, escape characters, or other
  control characters into either picker field
- **THEN** the picker strips control characters and inserts the rest as one line

### Requirement: Workspace identity probes release the DB writer before Git

Workspace switches and registered-worktree adoption SHALL read the registry
rows and determine eligible local groups while using the DB writer, then
release it before running Git identity probes on a blocking worker.

#### Scenario: Workspace switch identity capture does not hold the writer

- **WHEN** a workspace switch or worktree adoption needs local Git identities
- **THEN** the DB writer finishes its registry reads before any identity Git
  probe runs
- **AND** the prepared result is sent only after the background probes finish

### Requirement: Removing a live tab or group preserves positional runtime state

When a live tab is removed, the host SHALL discard its tab-scoped runtime
bookkeeping and keep each surviving tab's bookkeeping attached after tab
indices shift. When a whole group is removed, the host SHALL discard its marks
from `respawn_crash_count`, `shell_watchdog_fired`, and
`shell_watchdog_extended`, and shift later groups' marks to their new indices.
The whole-group guarantee in THE-3604 applies to those three positional
collections. Removing one workspace's groups SHALL keep focus on the surviving
group that was active when it belonged to a different workspace, rather than
shifting focus to an unrelated group.

#### Scenario: Close a tab with a neighbor to its right

- **WHEN** a tab exits or is closed while another tab follows it in the group
- **THEN** the surviving tab keeps its own materialization and startup-watchdog
  state, and does not inherit the removed tab's marks

#### Scenario: Remove a group before a surviving group

- **WHEN** a live worktree or terminal group is removed from a session
- **THEN** later groups retain their own respawn and startup-watchdog state at
  their new positions

#### Scenario: Removing another workspace keeps the focused group

- **WHEN** the user removes a workspace while focus is on a group in another
  workspace
- **THEN** the surviving focused group remains active instead of shifting to an
  unrelated group

### Requirement: Delete a workspace with confirmation, keeping files optional

Deleting a workspace SHALL require confirmation and MUST remove the database registration while leaving the workspace's worktree files on disk when the user chooses to keep them, reporting how many worktrees remain, and MUST switch to the next available workspace or fall back to an empty home when none remain; a destructive option that also deletes the branch worktree directories from disk MAY be offered as an explicit confirmed choice.

#### Scenario: Keep files reports orphaned worktrees

- **WHEN** the user confirms deletion of a workspace with the keep-files option and the workspace still has registered worktrees
- **THEN** the registration is removed, the worktree files on disk are untouched, and the status reports how many worktrees remain on disk

#### Scenario: Delete the last workspace

- **WHEN** the user deletes the only remaining workspace
- **THEN** the session falls back to an empty home rather than leaving no context

#### Scenario: Delete a workspace with an already-missing local worktree

- **WHEN** the user deletes a workspace whose registered worktree directory
  has already been removed outside thegn
- **THEN** the missing local directory is skipped, its Git and SQLite
  registrations are forgotten, and stale layout snapshots cannot restore it
- **AND** a provider or unrecognised location is refused instead of being
  treated as a missing local checkout

#### Scenario: Destructive workspace removal keeps failed worktrees visible

- **WHEN** the user confirms destructive removal of a workspace whose worktree
  removals have mixed outcomes
- **THEN** the workspace and failed worktree rows remain visible
- **AND** each successfully removed worktree row disappears as its completion
  arrives

### Requirement: Keep-files worktree deletion reports detach failures

When the user chooses to keep a worktree's files, the host SHALL remove the
worktree's `.git` marker and prune its Git registration. If either operation
fails, the deletion MUST remain failed and the diagnostic MUST include the
underlying OS or Git error in the status message and worker warning.

#### Scenario: A non-removable marker reports its OS error

- **WHEN** the `.git` marker cannot be removed during keep-files deletion
- **THEN** the worktree remains registered and its files stay in place
- **AND** the failure status and worker warning include the OS error text

### Requirement: A remote connection never mutates this machine's worktrees

While the terminal UI is connected to a remote service (`--connect`,
`THEGN_CONNECT`, or the `THEGN_CONTROL_ADDR` alias), a confirmed worktree
delete SHALL be sent to that service as `worktrees.remove`. No worktree, project
or merge-queue action in the UI may remove a directory, run a destroy hook, or
forget a worktree row on the UI's own machine. The following SHALL be refused
with a message that says the action is not available on a remote connection,
before any local work starts:

- closing, renaming or creating a worktree, and forgetting a gone one;
- removing a project;
- adding, retrying, removing, clearing, landing, integrating and draining
  merge-queue entries;
- sweeping merged worktrees.

The startup sweep of expired merged worktrees SHALL NOT run on a remote
connection.

#### Scenario: The same path exists on both machines

- **WHEN** the user confirms deleting a worktree on a remote connection and a
  directory with the same path exists on the UI's machine
- **THEN** the service receives the delete, and the local directory and its
  registry row are unchanged

#### Scenario: The service refuses the delete

- **WHEN** the service refuses the delete, for example because the worktree
  has uncommitted changes and the delete was not forced
- **THEN** the worktree row returns and the status shows the service's reason

#### Scenario: Close is refused on a remote connection

- **WHEN** the user picks close or keep files for a worktree on a remote
  connection
- **THEN** the status says closing is not available on a remote connection and
  no registry row changes

#### Scenario: Merge-queue changes are refused on a remote connection

- **WHEN** the user sweeps merged worktrees, or lands, integrates, drains or
  edits the merge queue, on a remote connection
- **THEN** the UI says the action is not available on a remote connection, and
  no fold, sweep or queue change starts on the UI's machine

### Requirement: Forgetting a registered workspace by path is deliberate

The offline `thegn repo forget` command SHALL resolve a nested path to a
registered workspace only when that path names an existing directory, and MUST
refuse an unmatched path without changing the registry. It MUST leave files
and git worktrees untouched. Its backup and `--copy-from` destination database
and parent directory SHALL be created owner-private before the copy is written.

#### Scenario: A nonexistent nested path does not forget its parent repo

- **WHEN** `thegn repo forget --apply` receives a nonexistent path beneath a
  registered workspace
- **THEN** the command refuses and leaves the registry and filesystem
  unchanged

#### Scenario: forget backups and copied seeds are owner-private

- **WHEN** `thegn repo forget --apply` writes its backup or seeds the destination
  from `--copy-from`
- **THEN** the database file and its parent directory are owner-private

### Requirement: A workspace may belong to a zone

A workspace SHALL optionally belong to exactly one zone within its profile,
recorded as membership in the state database and never inferred from a filesystem
path. The `thegn zone` command SHALL create, rename, list, delete, and assign
zones; assigning ensures the workspace is registered (keeping an existing
workspace's name), and deleting a zone with members is refused unless forced
(which unassigns its members first). Assigning a path outside any git repository
MUST be refused without registering a workspace. Assigning the user's home
directory MUST be refused without registering a workspace or recording
membership even when it is a git repository, while unassigning MUST remain
allowed so an existing home membership can be cleared. A zone MUST NOT be
created or renamed to an empty name, a whitespace-only name, or to `none` in
any casing or `-`, which `zone assign` reads as "unassign".

#### Scenario: Assigning a repo records membership

- **WHEN** `thegn zone assign clientA <repo>` is run
- **THEN** the repo's workspace belongs to zone `clientA` and the zone's member
  count includes it

#### Scenario: The home repository cannot join a zone

- **WHEN** `thegn zone assign clientA <home>` is run while the user's home
  directory is a git repository
- **THEN** the assignment is refused without registering a workspace or
  recording membership

#### Scenario: An existing home membership can be unassigned

- **WHEN** `thegn zone assign none <home>` is run for a home directory that
  already has recorded zone membership
- **THEN** the membership is cleared

#### Scenario: Deleting a non-empty zone is refused

- **WHEN** `thegn zone rm clientA` is run while `clientA` has members
- **THEN** the deletion is refused with a message, unless `--force` is given

#### Scenario: Removing a deleted zone does not target its replacement

- **WHEN** `thegn zone rm clientA` races with deletion and recreation of a zone
  using the same database id, and the competing writer commits first
- **THEN** it reports that `clientA` no longer exists and leaves the replacement
  zone untouched. If removal acquires the write lock first, it may successfully
  remove the original zone.

#### Scenario: Membership is not path-inferred

- **WHEN** a worktree's filesystem path resembles a zone name
- **THEN** its zone is determined solely by recorded membership, not the path

### Requirement: Clone provenance retains in-progress records

The workspace clone provenance ledger SHALL retain every row in the `cloning`
state during pruning, including the row just begun. A local process-ID probe
MUST NOT decide whether an in-progress row is safe to delete because PID
namespaces can make a live owner appear absent. In-progress records remain
available until finalized or reconciled.

#### Scenario: A new clone and other in-progress clones survive pruning under clock skew

- **WHEN** a new clone begins while terminal provenance rows have future
  `started_at` timestamps and other provenance rows remain in `cloning`
- **THEN** the new row and all other `cloning` rows survive pruning until each
  can be finalized or reconciled, even when the owner PID probe returns false

### Requirement: Workspace clone initializes submodules through the shared seam

Workspace creation SHALL perform its ordinary superproject clone and then
invoke the shared strict, configuration-controlled, trust-gated recursive
submodule initializer. It MUST NOT bypass that trust/failure contract by
implicitly recursing repo-controlled submodule URLs during the clone itself.
Remote/provider creation SHALL provide the same accepted/pending/degraded
outcome semantics. Initialization SHALL reject unsupported per-submodule
options because the approval covers paths and URLs, while LOC boundary reads
may ignore options that do not alter those paths. Both readers SHALL refuse
`.gitmodules` text that Git reads differently from its literal form: quoted or
backslash-escaped names and path/URL values, inline `#`/`;` comments in those
values, and a repeated submodule name.

When a staged clone is promoted, its directory mode SHALL match a directory
created normally in the same parent under the current umask, including setgid
or sticky bits inherited by `mkdir` on that platform.

#### Scenario: Clone succeeds while init degrades

- **WHEN** the superproject clone succeeds but an approved recursive submodule
  update fails
- **THEN** the workspace remains registered and the initialization failure is
  surfaced for recovery

#### Scenario: Metadata Git would read differently is refused

- **WHEN** a root `.gitmodules` declares `path = "../outside"`, a URL followed
  by an inline comment, or the same submodule name twice
- **THEN** initialization refuses the metadata instead of approving or running
  a path or URL other than the one Git would use

#### Scenario: Promoted clone preserves the parent’s normal directory mode

- **WHEN** a staged clone is promoted beneath a parent with inherited directory
  permission bits
- **THEN** the promoted workspace has the same mode as a fresh directory made
  in that parent under the current umask

### Requirement: Worktree rename recovery journals are private in shared repositories

Worktree rename recovery SHALL keep its journal in an owner-specific,
owner-only directory opened and used through a held directory handle. Writing
or recovering a journal MUST leave the Git common directory's permissions
unchanged, and recovery MUST read the journal without following a symlink.

#### Scenario: Rename journal is written in a group-shared Git common directory

- **WHEN** a worktree rename writes its recovery journal while the Git common
  directory is group-writable
- **THEN** the common directory mode remains unchanged and the journal is
  published and recovered through the private owner-only directory

### Requirement: Worktree renames refuse ancestor-clashing branch names after recovery

A worktree rename SHALL reconcile any pending rename journal before deciding
whether the requested branch name collides with an existing branch. When an
existing branch is a path ancestor of the requested name (for example `tg`
exists and the user requests `tg/new`), the rename MUST be refused with a
message naming the ancestor and stating that nothing was changed, rather than
suffixing the name or failing inside `git branch -m`. The branch being renamed
MUST NOT count as its own descendant collision. If the apparent ancestor is
only the temporary branch of an interrupted split rename, recovery MUST run
first so the rolled-back branch no longer blocks the requested name and the
rename proceeds.

#### Scenario: Ancestor branch refuses the rename without changes

- **WHEN** branch `tg` exists and a worktree on `feature` requests the name
  `tg/new`
- **THEN** the rename is refused with a message naming `tg` and stating that
  nothing was changed

#### Scenario: Interrupted split rename is recovered before ancestor refusal

- **WHEN** a split rename left a pending journal and temporary branch `tg` and
  another worktree requests `tg/new`
- **THEN** recovery rolls `tg` back to its old branch, clears the journal, and
  the requested rename to `tg/new` succeeds

### Requirement: Live sessions follow a renamed worktree

When the control API renames a worktree, the service SHALL hold the old path
exclusively from before the move until its live sessions are updated. A session
open or fork on the old path in that time MUST be refused as a conflict, and a
rename MUST be refused as a conflict, changing nothing, while a session is
still opening there. After the registry records the new path, every live session
of the worktree MUST report the new path as its worktree, with a working
directory inside the old path moved along, and the service SHALL publish the
sessions event. A failed rename MUST leave session metadata unchanged.

#### Scenario: A session follows the rename and ends with the worktree

- **WHEN** a session is live in a worktree that is renamed, and the worktree is
  then removed by its new path
- **THEN** the session is listed under the new path after the rename and ends
  with the removal

#### Scenario: Open on the old path during a rename

- **WHEN** a session is opened on the old path while the rename is in progress
- **THEN** the open is refused as a conflict and the rename completes

#### Scenario: Rename fails

- **WHEN** the rename is refused or fails before the registry is updated
- **THEN** every session still reports the worktree path it had

### Requirement: Failed creation placeholders restore a nearby focus

When a focused worktree creation placeholder is removed after failure, thegn
SHALL focus the preceding worktree group when one exists, rather than the
unrelated group shifted into the removed placeholder's index.

#### Scenario: Failed focused placeholder has a preceding group

- **WHEN** a focused creation placeholder between its home group and a sibling
  fails
- **THEN** focus returns to the preceding home group

### Requirement: Worktree lifecycle hooks run at defined points

thegn SHALL run configured `[hooks]` command lists at worktree lifecycle
events: `pre_create` before `git worktree add` (cwd = repo root),
`post_create` after the worktree is registered and after built-in env
provisioning (the legacy `[sandbox] prepare` list executes as the head of
`post_create`, preserved as a documented alias), `pre_destroy` before
`git worktree remove` (cwd = worktree), and `post_destroy` after removal
(cwd = repo root). Hooks SHALL be configurable at global,
`[workspace.<slug>]`, and repo `.thegn.toml` scopes; scopes accumulate and
execute sequentially in global → workspace → repo order, declaration order
within a scope. `post_create` runs in parallel with the first pane by
default; an entry with `wait = true` MUST delay the first pane until it
completes.

#### Scenario: Setup runs after provisioning, before the hook's dependents

- **WHEN** a worktree is created with a global
  `post_create = ["pnpm install"]`
- **THEN** the command runs in the new worktree after the built-in
  prepare provisioning, and the first pane does not wait for
  it

#### Scenario: Teardown accumulates across scopes

- **WHEN** both the global config and the workspace declare `pre_destroy`
  entries and the user deletes the worktree
- **THEN** the global entries run first, then the workspace entries, before
  `git worktree remove`

#### Scenario: Failed isolation pin rollback preserves a concurrent retry

- **WHEN** worktree registration fails while persisting its explicit isolation
  pin and another create registers the same deterministic checkout path during
  rollback hooks
- **THEN** the failed registration does not remove the retry's registry row or
  isolation pin

### Requirement: Remote checkout cleanup is bounded and best-effort

After removing a local worktree registered at a remote or provider location,
thegn SHALL attempt to remove that checkout remotely with a finite deadline of
10 seconds. A failed or timed-out remote cleanup MUST warn and leave the local
worktree removal successful, including when `--yes --discard-sandbox` is used.
That forced-removal combination MUST NOT require a live remote branch read to
resolve a registered worktree; it MAY use the recorded branch when the caller
supplied a branch name. Deprecated `--force` has the same behavior.
Over SSH, cleanup MUST rename the checkout into a `.thegn-trash.*` directory
beside it and delete that detached on the host, so the deadline covers only the
rename. An SSH checkout that is not `$HOME/thegn-worktrees/<repo>/<worktree>`
under the host's own `$HOME`, or is reached through a symlinked seed or repo
directory, MUST be refused with a warning and left in place. Provider checkouts
have no seed root and are removed in place.
Cleanup MUST validate the recorded remote path before removing anything and
pass paths as quoted operands after `--`. Paths that lexically name
the remote root or login directory MUST be skipped, including alternate
spellings such as `//`, `/a/..`, and `.`.

#### Scenario: An unreachable remote does not hold up forced removal

- **WHEN** `thegn wt rm <path> --yes --discard-sandbox` removes a worktree whose remote cleanup
  hangs or fails
- **THEN** local removal completes after the bounded remote attempt and the
  cleanup problem is reported as a warning

#### Scenario: A slow SSH delete is not abandoned at the deadline

- **WHEN** a seeded SSH checkout takes longer than 10 seconds to delete
- **THEN** its original path is gone when cleanup returns, without a warning,
  and the host finishes deleting the renamed trash later

#### Scenario: An SSH checkout outside the seed root is refused

- **WHEN** the recorded SSH checkout is outside the host's seed root
- **THEN** cleanup leaves it in place and warns

#### Scenario: Forced removal resolves a registered remote while it is offline

- **WHEN** `thegn wt rm <recorded-branch> --yes --discard-sandbox` removes a registered remote
  worktree whose host cannot be reached
- **THEN** the command uses the recorded branch to identify the worktree and
  completes local removal without a live branch probe

#### Scenario: Cleanup skips alternate spellings of protected paths

- **WHEN** remote cleanup is asked to remove a recorded path that resolves
  lexically to the remote root or login directory, such as `//` or `/a/..`
- **THEN** it skips the remote removal command

### Requirement: Hook failure semantics are per-event with safe defaults

A failing `pre_create` hook SHALL block creation (nothing exists yet). A
failing `pre_destroy` hook SHALL block a user-invoked destroy and offer an
explicit force override, but MUST only warn and continue for unattended
removal (merge-lifecycle reclaim) — a dead teardown script must not wedge the
queue. `post_create`, `post_destroy`, `session_start`, and `session_end`
failures warn. A per-entry `on_failure = "block" | "warn"` MAY adjust within
these bounds, except that repo-sourced entries are always warn-only.

#### Scenario: A failing pre_create aborts cleanly

- **WHEN** a global `pre_create` hook exits non-zero
- **THEN** no worktree is created and the failure (with output tail) is
  surfaced

#### Scenario: A failing pre_destroy blocks with a force path

- **WHEN** a user deletes a worktree and a workspace `pre_destroy` hook fails
- **THEN** the worktree is not removed, the failure is surfaced, and the user
  can force the removal, which skips the failed hook

#### Scenario: Unattended reclaim is never wedged

- **WHEN** merge-lifecycle cleanup removes a merged worktree and its
  `pre_destroy` hook fails
- **THEN** the removal proceeds and the failure is surfaced as a warning

### Requirement: Hooks execute off-loop under one contract

Every hook SHALL run `sh -lc` off the event loop with the curated base
environment plus `THEGN_EVENT`, `THEGN_REPO_ROOT`, `THEGN_WORKTREE`,
`THEGN_BRANCH`, and `THEGN_WORKSPACE` — never thegn's full process
environment. Each hook has a timeout (default 120 s, `timeout_secs` per
entry); on timeout the process group is killed and the hook counts as failed.
Output MUST be captured to a per-worktree state-dir log and a failure
notification MUST include its tail, with credential-shaped output lines
redacted before the tail is shortened. Completion is delivered over the
existing refresh channel with a `TerminalWaker` pulse — no polling, preserving
the idle invariant — and hook processes join the shared resource slice so they
cannot escape `[sandbox.limits]`.

#### Scenario: A hung hook is bounded

- **WHEN** a `post_create` hook exceeds its timeout
- **THEN** its process group is killed, the hook is reported failed with its
  captured output, and the worktree remains usable

#### Scenario: A hook timeout identifies the wait target

- **WHEN** the hook process does not exit before its configured timeout
- **THEN** the failure message says the runner was waiting for the hook process
  to exit, and the host diagnostic records that spawn completed before the
  child-wait deadline and pipe draining had not started

#### Scenario: Hooks do not inherit the user's shell secrets

- **WHEN** thegn was launched from a shell exporting `GH_TOKEN` and a hook
  runs
- **THEN** the hook's environment contains the curated base and `THEGN_*`
  context, not `GH_TOKEN`

### Requirement: Session hooks bracket a worktree's live session

thegn SHALL run `session_start` when a worktree's first pane of a UI session
spawns and `session_end` when its last pane exits or the tab closes. Both are
warn-only and MUST never delay or block pane spawn or close; per-pane setup
remains `init_script`'s job.

If scheduling `session_end` fails because its worker cannot be created, the
end event SHALL remain pending for the next explicit worktree destruction.
This pending event MUST NOT prevent a later `session_start` from being
scheduled.

#### Scenario: One session_start per session, not per pane

- **WHEN** a worktree opens three panes in one session
- **THEN** `session_start` runs once, before or alongside the first pane, and
  not for the second or third

### Requirement: Repo-authored hooks are trust-gated and can never block

Repo `.thegn.toml [hooks]` entries SHALL be trust-on-first-use gated per
event category (`hooks.<event>`), matched by canonical form so an edit
re-prompts. An unapproved repo hook MUST NOT run and MUST NOT block the
operation (which proceeds, with the request surfaced as pending). An approved
repo hook remains warn-only: blocking semantics are reserved for global and
workspace scopes, so a cloned repository can never hold worktree creation or
removal hostage.

#### Scenario: A cloned repo's hook does not run on first open

- **WHEN** a worktree is created from a repo whose `.thegn.toml` declares
  `post_create` hooks with no recorded approval
- **THEN** the hooks do not run, the request is surfaced as pending, and the
  worktree opens

#### Scenario: An approved repo pre_destroy cannot veto removal

- **WHEN** an approved repo `pre_destroy` hook exits non-zero during a
  user-invoked delete
- **THEN** the removal proceeds and the failure is surfaced as a warning

### Requirement: Trusted workspace overlays refuse lossy repository names

When selecting a trusted `[workspace.<slug>]` overlay by repository root,
thegn SHALL use only a valid UTF-8 basename for the legacy slug. A root whose
basename is not valid UTF-8 SHALL select no legacy overlay, so lossy path
conversion cannot alias a trusted block. A registry path containing the Unicode
replacement character SHALL be refused because it may be a lossy rendering of
different filesystem bytes. An explicit path binding remains subject to the
configured path matching rules when the path is representable without loss.
Pure core admission SHALL expand `~` using the generation's captured HOME and
store one normalized absolute binding. The host startup or reload capture
worker SHALL resolve that normalized path to a canonical identity before it
publishes the generation. The event-loop selector SHALL compare the normalized
binding lexically with the caller root. When a canonical identity was captured,
the caller's repository-aware comparison MAY also match, but it SHALL receive
that captured identity rather than the mutable configured spelling. If
canonicalization failed at capture, only an exact lexical match may select the
binding. For tab-slug lookups, repository-aware identity SHALL include both
the working-tree root identity and the live main checkout's `.git` directory
identity, so distinct roots sharing one Git directory remain distinct.

#### Scenario: Non-UTF-8 basename cannot select an ASCII overlay

- **WHEN** a repository root has a basename containing invalid UTF-8 bytes and
  a trusted overlay exists for its lossy ASCII spelling
- **THEN** no trusted legacy overlay is selected for that repository

#### Scenario: Lossy registry path cannot select an overlay

- **WHEN** a repository is resolved from a registry path containing the Unicode
  replacement character
- **THEN** the overlay is refused before any trusted block is selected, and a
  configured agent or tool launch is refused if a path-bound block for that
  repository pins `accounts` or `env_bundle`

### Requirement: Legacy workspace keys cannot select root-scoped authority

A trusted `[workspace.<key>]` block without an explicit `repo_path` binding
SHALL NOT grant root-scoped policy. Root-based consumers SHALL refuse such a
legacy block visibly and apply none of its trusted policy. Key-only display
consumers may continue to read legacy presentation settings. An explicit path
binding is a migration bridge; repository-origin identity remains outstanding.

#### Scenario: Two same-named checkouts cannot share a legacy policy block

- **WHEN** two distinct checkouts have the same basename and a trusted block
  exists only under that legacy basename
- **THEN** neither root-scoped lookup applies the block, and each reports that
  the block needs an explicit checkout binding

#### Scenario: Explicit path binding selects only its checkout

- **WHEN** a trusted block has an explicit `repo_path` for one checkout and a
  second checkout has the same basename
- **THEN** only the bound checkout selects the block, and the other checkout
  refuses it as bound elsewhere

#### Scenario: Explicit path binding follows a symlink to the checkout

- **WHEN** a trusted block's `repo_path` reaches a checkout through a symlink
- **THEN** the checkout selects the block by the canonical identity captured
  for that config generation

#### Scenario: Retargeting a configured symlink cannot change the binding

- **WHEN** a configured symlink is retargeted after the generation captures its
  canonical identity
- **THEN** the new target does not select the block until a later config
  generation captures that target

#### Scenario: A checkout root alias with another basename selects its binding

- **WHEN** a registered tab path reaches the bound checkout through a root
  alias whose basename differs from the configured path
- **THEN** the caller comparison selects the block using the captured binding
  identity and the root-side live checkout identity

#### Scenario: Sharing a Git directory does not merge checkout roots

- **WHEN** two different checkout roots reference the same `.git` directory
- **THEN** the tab-slug selector treats them as distinct and refuses the block
  for the unbound root

#### Scenario: Root lookup does no filesystem I/O

- **WHEN** a repo-scoped consumer on the interactive event loop selects the
  trusted block for a repository root
- **THEN** the selector compares against identities captured by the host before
  publication and never stats the configured path itself, so binding capture
  remains outside the interactive event loop

#### Scenario: Caller identity is limited to the captured binding

- **WHEN** the captured canonical binding and a root have different lexical
  paths, and the caller's comparison says those identities are the same
  checkout
- **THEN** the checkout selects the block using the captured identity, while a
  later symlink target cannot widen the binding

#### Scenario: Bound block with a slugless key is refused at lookup

- **WHEN** a trusted block whose key has no slug (`""`, `"___"`) is bound to a
  checkout by `repo_path`
- **THEN** a root lookup for that checkout refuses the block, independent of
  admission validation

### Requirement: One-repository workspace presentation uses project vocabulary

Sidebar chrome, palette/action labels, prompts, menus, help, configuration
prose, and human CLI help SHALL call thegn's one-repository object a project.
Canonical action ids SHALL use project spellings, while old workspace action ids
remain accepted compatibility aliases and workspace terms remain searchable.
Machine JSON/state identifiers remain stable.

#### Scenario: Project action uses an old keybinding

- **WHEN** existing configuration binds the legacy workspace action id
- **THEN** the canonical project action dispatches with the same chord and no
  duplicate palette row

### Requirement: Multi-repository groups use program vocabulary

The existing multi-repository CLI namespace and capability ids SHALL use
`program`. Exact legacy `project` command/flag/capability forms SHALL retain
their behavior as deprecated compatibility aliases during the bounded window,
with diagnostics excluded from machine-readable output.

#### Scenario: Legacy multi-repo command runs

- **WHEN** a user invokes the former `thegn project` command
- **THEN** the corresponding `thegn program` behavior runs and a human warning
  identifies the canonical spelling

#### Scenario: JSON remains stable

- **WHEN** a compatibility alias is used with machine-readable output
- **THEN** the documented JSON schema/fields are unchanged and no warning is
  mixed into the JSON stream

### Requirement: Worktree info reports independently measured Git facts

Worktree info SHALL report dirty files, ahead of base, upstream name and ahead
of upstream as independent facts. A failure to measure one fact MUST NOT erase
other measured values. An upstream with no configured tracking branch SHALL be
shown as unset, while a failed upstream read SHALL be shown as unknown; ahead of
upstream SHALL be not measured only when no upstream is configured. A workspace
ahead summary SHALL count only visible worktrees with a measured ahead-of-base
count in its denominator, and SHALL be shown as not measured when no visible
worktree has a measured count.

#### Scenario: No visible worktree has a measured base comparison

- **WHEN** Info opens on a workspace whose visible worktree rows all lack a
  measured ahead-of-base count
- **THEN** the workspace ahead summary is shown as not measured rather than as
  zero of zero or zero of some number of worktrees ahead of base

#### Scenario: Mixed measured and unmeasured visible worktrees

- **WHEN** a visible worktree has a measured ahead-of-base count and another
  visible worktree has an unmeasured count
- **THEN** the workspace ahead summary excludes the unmeasured worktree from
  its denominator

#### Scenario: Base comparison fails while the worktree has a tracking branch

- **WHEN** the base comparison cannot resolve its ref but Git reports a dirty
  worktree and a configured upstream
- **THEN** dirty state, upstream name and ahead-of-upstream count remain visible,
  while only ahead of base is unknown

#### Scenario: Worktree Git metadata cannot be read

- **WHEN** the registered worktree directory has disappeared before its
  upstream facts can be read
- **THEN** upstream and ahead-of-upstream are unknown rather than unset and not
  measured

### Requirement: Program assignment requires a repository path

`thegn program assign <name> [repo]` SHALL resolve an omitted path from the
current directory and SHALL refuse an explicitly empty path instead of
interpreting it as the current directory. It SHALL resolve the target program
by name and register or refresh the workspace in the same immediate transaction
as the membership update, so an unknown program name is refused without
inserting or updating a workspace row or changing existing membership.
`thegn program assign none [repo]` SHALL continue to unassign by the stored path
when Git metadata for that checkout is unavailable.

#### Scenario: Empty explicit path is refused

- **WHEN** `thegn program assign <name> ""` runs from inside a checkout
- **THEN** it refuses without assigning the current checkout

#### Scenario: Unknown program name is refused atomically

- **WHEN** `thegn program assign missing <repo>` runs for an unregistered
  checkout or an existing workspace
- **THEN** it fails without registering or refreshing the workspace and leaves
  any existing workspace metadata and membership unchanged

#### Scenario: Removed checkout metadata does not prevent unassignment

- **WHEN** `thegn program assign none` runs from a previously assigned
  directory whose `.git` metadata has been removed
- **THEN** it clears membership using the starting directory path

### Requirement: Merged worktree pruning skips missing or broken worktrees

`thegn wt prune --merged` SHALL continue when a Git-registered worktree's
directory is missing or its Git facts cannot be read, and report that worktree
in `skipped` with a reason (`missing` or `broken: …`). This SHALL apply to
dry-run and apply output, including JSON output.

#### Scenario: Registered worktree directory is gone

- **WHEN** `thegn wt prune --merged` encounters a registered worktree whose
  directory no longer exists
- **THEN** the worktree is skipped with reason `missing`, remaining worktrees
  are processed, and the command does not fail for the missing directory

#### Scenario: Registered worktree has broken Git metadata

- **WHEN** `thegn wt prune --merged` cannot read Git facts for an existing
  registered worktree directory
- **THEN** the worktree is skipped with a `broken` reason, remaining worktrees
  are processed, and the command does not fail for that worktree

### Requirement: Worktree pruning classifies cherry-aware branch state

`thegn wt prune --merged` SHALL classify each existing candidate branch as
`ancestor`, `patch-equivalent`, `empty`, `unique`, or `unknown` (and as
`contained` when `--contained` is enabled), and report the
class in human and JSON inventory output. `--cherry` SHALL allow removal of
patch-equivalent and empty branches in addition to ancestors. `--contained`
SHALL independently allow a branch whose merged tree matches the target or a
local ref already merged into it. Without either option, only ancestors are eligible. Patch classification SHALL be bounded
to 256 branch-only commits; branches without a merge base or above that limit
SHALL be `unknown`. Before removal, the command SHALL recheck the classification
and existing safety guards, including clean state, live processes, provider
sandbox binding, and branch-tip stability.

#### Scenario: Cherry-picked branch is classified and optionally removed

- **WHEN** every commit unique to a branch has a patch-equivalent commit in
  the target
- **THEN** the worktree is classified `patch-equivalent` and is eligible for
  removal only when `--cherry` is set

#### Scenario: Squash merge is not reported as merged

- **WHEN** a multi-commit branch is squash-merged into the target
- **THEN** the branch is classified `unique` or `unknown`, never
  `patch-equivalent` based only on the combined squash commit

#### Scenario: Empty and unbounded branches are reported honestly

- **WHEN** a branch tip equals the target, has no merge base, or exceeds the
  bounded unique-commit limit
- **THEN** it is classified `empty`, `unknown`, or `unknown`, respectively

#### Scenario: Local branch of a remote target is kept

- **WHEN** `--target` names a remote-tracking branch such as `origin/main` and
  a linked worktree is on the local branch that tracks it as upstream or has
  the branch suffix after the configured remote name (`main`, including when
  the remote name contains `/`)
- **THEN** the worktree is kept as the target branch, even with `--cherry`
  and a tip equal to the target, and this protection is checked again before
  apply removes any planned candidate

#### Scenario: Local upstream does not protect a lane from remote-target rules

- **WHEN** `--target` names a local branch and a merged lane tracks that local
  branch as its upstream
- **THEN** the lane is not kept solely because of that upstream configuration

### Requirement: Worktree prune batches repository inventory

`thegn wt prune --merged` SHALL read the selected repository's Git worktree
inventory once and read its merged local branches once, then classify those
rows in memory. Prune SHALL report inventory and apply progress while processing
large worktree sets. `--missing`, `--contained`, `--wip`, and `--merged-into`
SHALL use the selected repository's inventory rather than collecting status and
ahead/behind facts for every known repository.

Prune SHALL walk the target's history once per run and share the result between
worktrees: the patch ids and changed paths of the target commits and of every
candidate commit are read once, and the merged branches are listed once for both
the merged check and `--contained`. The shared walk MAY settle that a branch is
`unique` or `unknown`, and MAY rule out a containing ref that a branch's changes
cannot be in, without asking Git about that branch; `patch-equivalent` SHALL be
reported only after Git's own patch comparison of that branch. A proof from
paths the target never touched SHALL NOT be used when `merge.directoryRenames`
may move a path into a renamed directory, so the exact merge decides. A commit
batch whose output cannot be split unambiguously (a path named like a commit id)
SHALL be classified from exact Git reads. Worktrees SHALL be inspected
concurrently by a bounded pool of at least two workers (one stalled worktree
never holds up the others, whatever the CPU quota), and the decisions SHALL NOT
depend on the order in which inspections finish.

#### Scenario: Large merged inventory reports progress

- **WHEN** prune inspects a repository with many managed worktrees
- **THEN** it reports progress during inventory and uses one worktree listing
  and one merged-branch listing for the selected repository

#### Scenario: Missing worktrees report progress

- **WHEN** most of a repository's registered worktrees have no folder, or
  `--missing` reads many database rows
- **THEN** progress goes to stderr every 25 entries, not only after the
  present worktrees are inspected

#### Scenario: Many candidates edit paths the target edited

- **WHEN** many unmerged branches edit files the target also edited after they
  forked
- **THEN** each is classified `unique`, and narrowed to the refs that can
  contain it, from the one shared walk with no Git run per branch

### Requirement: Worktree prune streams machine-readable results

`thegn wt prune --json` SHALL write NDJSON: exactly one `"type": "worktree"`
line per reported worktree, written once its outcome is final, then one
`"type": "summary"` line with the totals. A dry run and every kept worktree
SHALL be written as soon as that worktree is inspected; with `--apply`, a
planned removal SHALL be written after its removal is settled. Lines MAY appear
in any path order. Each line SHALL reach stdout in a single write with its
newline. SIGINT or SIGTERM SHALL stop the run between lines: the line being
written is finished, no later line and no summary is written, and the exit
status is 130. Progress SHALL go to stderr only.

#### Scenario: A run is terminated while stdout is full

- **WHEN** SIGTERM arrives while the run is blocked writing a line to a full
  pipe
- **THEN** that line is completed once the reader drains it, and the run stops
  before the next one without a summary

#### Scenario: A run is terminated early

- **WHEN** a `--json` run is killed before every worktree is inspected
- **THEN** stdout holds one complete JSON line for each worktree inspected so
  far and no summary line

#### Scenario: One worktree is slow

- **WHEN** Git stalls while inspecting one worktree
- **THEN** the other worktrees' lines are still written without waiting for it

### Requirement: Worktree pruning recognizes contained trees and missing rows

`thegn wt prune --merged --contained` SHALL allow a branch when merging its tip
into the target or a local branch already merged into the target produces the
same tree as that containing ref, and SHALL report the containing ref.
`thegn wt prune --missing` (alias `--orphaned`) SHALL offer missing local
worktree database rows for removal. Remote and provider rows SHALL remain and
report why they were skipped.

#### Scenario: Branch changes are present through an integration branch

- **WHEN** a branch's changes are present in a local integration branch whose
  tip is merged into the target
- **THEN** `--contained` classifies it as contained and identifies that ref

#### Scenario: Missing local row is pruned safely

- **WHEN** `--missing --apply` encounters a local database row with no folder
- **THEN** it removes the stale row while leaving its branch intact

### Requirement: Gone local worktree rows are visible and forgettable

The sidebar and `wt list` SHALL identify a local registry row whose checkout
is absent and no longer registered by Git as folder gone. The sidebar SHALL
dim the row and show a `folder gone` badge. A single-key action SHALL forget
one such row, and a project action SHALL forget all such rows owned by that
repo. Forgetting SHALL remove only registry data and related cached state; it
SHALL NOT remove checkout files or branches. Remote and provider rows SHALL
never be classified as gone by a local filesystem check.

A leftover directory without a `.git` checkout marker SHALL also be marked
gone even while Git still lists the stale registration. Forgetting SHALL
require conclusive filesystem and Git probes; an unreadable path or failed Git
probe SHALL preserve the row. Forgetting SHALL remove only the unchanged
registry row and SHALL leave notification state, cached state, merge-queue
entries, and audit events untouched. Running TUI reconciliation SHALL close a
vanished session group while preserving its registry row. Completion feedback
SHALL report the actual number of removed rows, and failures SHALL replace the
pending status with an error.

#### Scenario: A stale local worktree is forgotten

- **WHEN** the user presses `x` on a folder gone row
- **THEN** its database row is removed without deleting files or its branch

#### Scenario: Gone rows are forgotten for one project

- **WHEN** the user chooses **Forget all gone worktrees** from a project's menu
- **THEN** only that repo's confirmed gone local rows are removed

### Requirement: Doctor previews and removes stale worktree registry rows

`thegn doctor` SHALL preview local worktree registry rows only when the
checkout path is missing or is not a directory and one of the following holds:
the row has no recorded repository path; the repository's successful
`git worktree list` omits it; or the repository is not registered as a
workspace and its path is confirmed missing.
Remote classification SHALL use the user's effective configuration, including
the repository's ambient environment.
`thegn doctor --fix` SHALL remove only the unchanged rows from that preview,
under the shared database maintenance lock, and SHALL report the rows actually
removed. Remote rows, unreadable paths, failed Git probes, and missing paths
with a successful Git listing that still names them SHALL be retained. A row
with no recorded repository path SHALL be eligible only when its checkout path
is confirmed missing.

#### Scenario: Doctor previews stale rows without writing

- **WHEN** `thegn doctor` finds a row whose local checkout is missing and no
  longer Git-listed
- **THEN** the text and JSON reports identify it as a stale-row candidate
  without changing the registry

#### Scenario: Doctor removes only unchanged stale rows

- **WHEN** `thegn doctor --fix` revalidates stale-row candidates under the
  maintenance lock
- **THEN** it removes unchanged candidates and reports the paths actually
  removed while preserving rows that changed during the check

### Requirement: Dirty stale worktrees preserve changes before pruning

`thegn wt prune --stale-days N` SHALL require `--wip`. With both options, a
dirty worktree recorded at least N days old SHALL be committed on its own
branch as `wip: preserved before prune` before removal. Pruning SHALL retain
branches by default. `--delete-branch` opts into deletion, except that a branch
holding a newly preserved WIP commit SHALL be retained so the commit stays reachable.

`--missing` SHALL remove only the stale local database row and path-keyed
caches after revalidating confirmed absence, row identity, provider binding and
cleanup holds. Any surviving Git worktree registration and its branch remain.

#### Scenario: Old dirty worktree is preserved

- **WHEN** `--wip --stale-days N --apply` prunes an old dirty worktree
- **THEN** its uncommitted changes are committed before the folder is removed

### Requirement: Release preparation pins and validates its source

`thegn release prepare` SHALL resolve `--from` to a commit before reading
release files. Reads, the current-branch check, and any release branch creation
SHALL use that same resolved commit. If the target is the current branch,
preparation SHALL refuse unless the resolved commit is the checked-out commit.

#### Scenario: A different source commit cannot overwrite the current branch

- **WHEN** `release prepare` targets the current branch and `--from` resolves
  to another commit
- **THEN** it refuses without changing the checkout, including in dry-run mode

### Requirement: Worktree pruning protects active fleet rows and owns metadata dirt

`thegn wt prune --merged` SHALL keep a Git-locked worktree, a worktree referenced
by a queued or running fleet lane, or a worktree referenced by any merge-queue
row. It SHALL ignore untracked `.thegn/` files only when
`--ignore-thegn-metadata` is supplied; tracked metadata changes SHALL remain
dirty. Before removing such metadata, apply mode SHALL verify its path remains
inside the worktree and SHALL invoke Git worktree removal without force.
It SHALL keep a worktree held by an active dispatch or agent session and report
the reason as `in-flight`.
`--merged-into A,B` SHALL compare exact candidate tips with the resolved base
tips and treat a branch as merged when its tip is an ancestor of either selected
base. Apply mode SHALL re-resolve selected bases and recheck checkout identity,
cleanliness, locks and holds under teardown admission.
When `--delete-branch` is enabled, prune SHALL request Git's merged-only branch
deletion and leave a branch intact when Git cannot prove it is merged.

#### Scenario: Active fleet lane holds its worktree

- **WHEN** a queued or running lane refers to a candidate worktree
- **THEN** prune keeps that worktree with reason `queued-lane`

#### Scenario: Merge-queue row holds its worktree

- **WHEN** any merge-queue row refers to a candidate worktree
- **THEN** prune keeps that worktree with reason `merge-queue-row`

#### Scenario: Only explicitly ignored thegn metadata is dirty

- **WHEN** `--ignore-thegn-metadata` is supplied and all reported changed paths
  are untracked files under `.thegn/`
- **THEN** dry run treats those paths as disposable metadata, and apply removes
  the metadata directory only after checking its canonical containment

#### Scenario: Git has locked the worktree

- **WHEN** prune encounters a Git-locked linked worktree
- **THEN** it keeps the worktree and its metadata intact

#### Scenario: Branch is merged into either selected base

- **WHEN** a branch tip is an ancestor of one of two `--merged-into` bases
- **THEN** prune treats the branch as merged and keeps both selected base branches
