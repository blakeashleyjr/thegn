---
id: workspaces-and-worktrees
title: Projects & worktrees
order: 2
actions:
  [
    new-worktree,
    branch-from-issue,
    new-project,
    new-workspace,
    delete-project,
    close,
    close-worktree,
    close-tab,
    switch-project,
    switch-workspace,
    next-worktree,
    prev-worktree,
    next-project,
    prev-project,
    new-worktree-from-template,
    placement-plan,
    placement-explain,
  ]
---

# Projects & worktrees

The two core objects. A **project** is a repo; a **worktree** is a git
worktree inside it, shown as a tab. git is the source of truth — thegn's
database only caches and resurrects what git already knows.

To create a worktree linked to an issue, select that issue in **Issues** or
**My Work** and choose **New worktree from selected issue** in the command
palette. This is the UI route for `wt new --from-issue` and uses the same
branch derivation and issue-linking flow as the `b` action in those sections.
From another screen, the action opens Issues so you can select a row first.

During background hydration, the sidebar also notices linked worktrees added
outside thegn. It checks the repository's shared Git worktree metadata first,
so an unchanged project causes no Git listing; a changed project is read with
`git worktree list --porcelain -z` and missing rows are added without opening a
pane or running lifecycle hooks. Existing order, folders, hidden state, and
closed-worktree suppression are preserved. Bare, prunable, locked, detached,
and internal gate worktrees stay out of the sidebar. Discovery is add-only: it
does not infer removals.

## Creating

- `Alt-W` — **new project**: pick a repo from your scanned roots
  (`repo_roots` in the config) or paste a git URL to clone and open.
  In the fuzzy picker, a non-exact query also offers a final row to create a
  new repo under `projects_dir`, add an existing path, or clone a URL. Press
  `Tab` to edit the same text in manual mode; Enter on a create offer uses the
  usual project creation confirmation.
  Nothing is scanned until you choose the roots: first-run setup asks
  (prefilled with `~/code` and `~/src`) and saves the answer as `repo_roots`;
  until then only repositories you opened explicitly appear.
  A repository reached through multiple roots, such as symlinked or nested
  roots, is listed once. A broad root such as `/` or your home directory adds
  a `broad root: … (scan limited to 20000 repos)` warning row above the repos;
  the root is still scanned and is not refused.
- `Alt-w` — **new worktree**: branches off the base branch
  (`base_branch = "auto"` follows the current branch), names it with your
  `branch_prefix`, opens a tab, and asks what to run: a coding agent from
  `[[agents]]`, a tool from `[[tools]]`, or a plain shell — optionally
  inside a sandbox. Configured `pre_create` hooks run before git creates it;
  `post_create` hooks run after registration and existing provisioning.
- Saved `[[worktree_templates]]` presets (and existing tmuxinator/sesh
  project files) appear in the "what to run" picker and the
  [[command-palette]]. An imported window that sets its own `root` starts
  in the matching directory of the new worktree (or the path as written,
  when it is outside the project). Relative paths resolve from the worktree,
  and the startup command runs only if changing directory succeeds. Sesh
  templates use the selected worktree as their root.

With `[git] submodules = "auto"` (the default), a clone or newly-added
worktree that has a root `.gitmodules` initializes its submodules recursively
on the existing background creation worker. Provider and remote
materialization follow the same rule. Initialization failure is non-fatal: the
worktree stays registered and usable, and the progress/error notice says that
submodules were not initialized. Set the mode to `"off"` to skip recursive
clone, initialization, and deeper state reads.

Before initialization, thegn normalizes the configured path/URL pairs and uses
the repository-trust approval flow for a distinct submodule request. A
`.gitmodules` that quotes or backslash-escapes a name, path or URL, puts an
inline `#` or `;` comment after a path or URL, or repeats a submodule name is
refused: Git would read it differently from the text you are asked to approve. Denial or
an unavailable approval never enables `protocol.file.allow` and never blocks
the checkout itself. The mode is trusted user/workspace configuration; a repo
cannot turn it on through its own `.thegn.toml`.

A pasted git URL is cloned into a private staging directory beside the
destination, then renamed into place only after the clone validates. A failed
or cancelled clone leaves no destination; a destination with an origin but no
HEAD is refused as an incomplete clone (`remove it and retry`).
Relative and empty `projects_dir` values place URL clones under your home
directory.
If a clone crashed and left its staging directory behind, a later clone to the
same destination reclaims it only when its process is gone and the directory
is owned by you. Live clones, symlinks and other paths are left alone, and a
failed cleanup does not fail the new clone.
While cloning, thegn holds an owner-only `.<name>.clone-claim` file beside
the destination with the process id and a generation. A second clone is
refused before Git work while the first process is alive; a claim left by a
dead process is reclaimed once. Symlinked, unreadable or unowned claims are
refused with instructions to remove them if no clone is running. The claim is
removed when cloning ends.

A clone keeps the destination's parent directory open while it runs and
promotes the staged clone relative to that directory without replacing an
existing destination. If the parent is replaced during the clone, promotion
is refused and thegn attempts to remove the staging directory through the
original parent directory it still holds open. A failed removal is logged
and can leave the staging directory behind. A
configured workspace directory that is itself a symlink still works; thegn
resolves it first. The parent directory must be owned by you.

A URL clone records where it came from: the credential-free canonical origin, the thegn version and when
the clone started and was validated. `thegn repo provenance` lists the recorded clones newest first,
`thegn repo provenance <path>` shows one, and `--json` emits one JSON array. Each row carries a status
read at that moment: `verified` (the directory exists and its `origin` still matches),
`origin-changed`, `missing` (the directory is gone), `unverifiable` (the origin could not be read),
`cloning`, `interrupted` (the clone's process is gone before it finished) and `abandoned` (the clone
failed or was cancelled). The record never contains the clone URL's credentials and is advisory: the
repository on disk stays authoritative.

At startup, a `cloning` record whose process is gone or was never recorded is
marked `abandoned`, so `repo provenance` no longer reports it as `interrupted`;
a live foreign clone is left alone.

For grouping several repos into one feature, see [[projects]].

Lifecycle hooks apply to every creation door, including the wizard, `wt new`,
issue dispatch, and the daemon's `worktrees.create` request. A blocking
`pre_create` leaves both git and the database unchanged. The wizard schedules
the default asynchronous `post_create` work before its completion event; a
`wait = true` entry gates the first pane. Headless CLI creation waits for its
post-create job before returning, while daemon creation reports the existing
worktree response and completes post-create asynchronously.

A `worktrees.create` reply lists setup that did not complete in `warnings`, as
`{kind, message}` entries: `submodules`, `issue_link`, `folder` or
`post_create_hook`. The worktree still exists and is registered; the daemon log
has the reason. The field is absent when everything completed. If the requested
execution environment cannot be recorded, the create fails and the worktree is
removed.

`thegn wt new <name> --exact-branch` uses `<name>` verbatim as the branch (no configured prefix or numbering) and refuses an existing branch.

`thegn wt new --batch lanes.txt` creates several worktrees sequentially. Each
non-blank, non-comment line contains `<name>` or `<name> <base>`; a per-line
base overrides `--base`. Batch files accept at most 64 lanes, and
`--exact-branch` makes each name a verbatim branch name. In JSON output, a
lane whose worktree was created but whose folder filing failed appears in both
`created` and `failed`.

## Lifecycle and sessions

`pre_destroy` runs before provider teardown and git removal, and `post_destroy`
runs from the repository root after a successful removal. User deletion keeps
the worktree visible when a blocking pre-destroy hook fails; the existing
delete confirmation supplies the force/delete-anyway path. Explicit workspace
cleanup and wizard rollback use force semantics so speculative worktrees do
not leak. Automatic merge reclaim is unattended: it reports hook failures and
continues only after the existing clean guard.

`session_start` runs once when the first pane for a worktree session is about
to spawn, and `session_end` runs once when the last pane exits or its tab
closes. Both are asynchronous and never delay pane creation or tab close. See
[[configuration]] for the event lists, working directories, environment, and
repo trust behavior.

### Provider sandboxes

`thegn env down` on a provider environment first pulls the sandbox's commits
back, as `thegn env pull` does. If the branch fast-forwards or is already up to
date, the sandbox is destroyed. If the sandbox head diverged, or the local
checkout has uncommitted changes, the sandbox head is kept in
`refs/thegn/pull/<worktree>` for you to merge, and the sandbox is still
destroyed. If the pull-back fails (the sandbox is unreachable, the worktree is
not on a branch, or the `[sandbox.git]` policy refuses it), nothing is
destroyed; `--force` destroys anyway, and commits that were not pulled back are
lost.

`thegn env down --stop` pulls back the same way, then parks the sandbox
instead of destroying it: `fly` stops the machine and `machine0` suspends the
VM. The worktree keeps its sandbox, and `thegn env up` resumes it. Other
providers have no stop, so `--stop` refuses and the sandbox keeps running.

When the daemon's last session for a provider worktree exits, the daemon pulls
the sandbox's commits back once in the background. A kept ref or a failed
pull-back is reported as an automation event.

`thegn env show` reports the worktree's stored location, its recorded sandbox
and whether this machine provisioned it (a local marker, no network call), and
the effective `[sandbox.git]` mode, transport and credential with what the
sandbox may write under that mode. `thegn env set` refuses an environment that
only the dev channel defines while the running daemon is on the stable
channel.

## Switching

- `Alt-↑/↓` — move to the pane above/below; at the top/bottom pane, with no
  pane left in that direction, it switches to the previous/next worktree within
  the project. It never focuses the top/bottom bars — that is `Ctrl-↑/↓`.
- `Shift-Alt-↑/↓` — previous/next project. One ring: the projects in
  sidebar order, then the terminal hosts, wrapping across the boundary.
  Projects and hosts you have **collapsed** are stepped over — a folded group
  is one you are not working in, so navigation neither stops on it nor expands
  it. Set `[ui] sidebar_nav_skips_collapsed = false` to visit every group.
- `Alt-o` — project switcher; `Alt-1..9` / `Ctrl-1..9` jump by sidebar
  slot; the palette's `~` mode ranks everything by frecency. `Ctrl-<digit>`
  needs a terminal that reports modified keys — [[terminal-compatibility]]
  covers what to do when it does not, and `Alt-o` always works.

Switching to a project that is not already warm shows an `Opening <name>…`
spinner on the status line while its saved state loads off the UI thread; a
warm project switches immediately.
Creating, opening or cloning a project uses this same flow: database and git
work runs off the UI thread, and the status line shows `Opening <name>…` before
the project opens. Deleting the project you are in switches to the first
remaining project in sidebar order (immediately if warm, otherwise with the
spinner); deleting the last project leaves an empty view.

The canonical action ids above use `*-project`. Existing bindings using
`new-workspace`, `delete-workspace`, `switch-workspace`, `next-workspace`,
`prev-workspace`, or `summon-workspace` remain accepted as compatibility
aliases; their chords do not change.

## Closing and deleting

- `Alt-x` closes the focused pane if the tab is split, else the tab.
- `Alt-X` removes the targeted worktree and its tab; **the branch is kept**.
  When the sidebar has focus and its cursor is on a live tab, that tab is the
  target; otherwise Alt-X targets the active tab. For a clean worktree, the
  `confirm_delete` setting controls whether Alt-X asks for confirmation. A
  dirty worktree always gets a warning confirmation. If edits appear after a
  clean status snapshot, Git refuses the background removal and keeps the
  checkout and its edits unless force-delete was explicitly chosen. The Lead
  terminal cannot be closed when Alt-X targets it.
- The sidebar `d` delete chooser offers separate close and delete choices.
  Alt-X uses its own confirmation flow, which follows `confirm_delete` for a
  clean worktree.

Deleting from disk stops the worktree's programs first. After the
`pre_destroy` hook passes, thegn stops every pane in the worktree, including
dev servers and agents and any daemon-backed session. Each one gets a terminate
signal, then a kill after a short grace period. On Linux, thegn then waits up
to 5 seconds for any other process using the folder to exit. Only then is the
folder deleted. If another process is still there, the delete goes ahead and
the status line names its pid.

Choosing “keep files” removes the worktree's `.git` marker and prunes its Git
registration. If detaching fails, the worktree stays registered and the status
line and warning include the operating system's error.

The repository's main checkout and a worktree locked with `git worktree lock`
are refused before anything is stopped or closed. The status line gives the
reason and, for a locked worktree, the `git worktree unlock` command to run.
The same refusal applies to `thegn wt rm`.

For `thegn wt rm`, `--yes` skips only the confirmation prompt. If pulling
commits or synced files from a provider sandbox fails, or it has uncommitted
changes, the command keeps both the sandbox and its worktree row. Add
`--discard-sandbox` to allow that loss;
without `--yes`, the confirmation names the sandbox and the work that may be
lost. Deprecated `--force` acts as `--yes --discard-sandbox --discard-changes`
and prints a warning. The combined flags retain the legacy hook-veto override and offline
remote branch resolution. If the provider confirms that the sandbox is already
gone, `--yes` can remove the row and reports that there was nothing to lose.

Closing a worktree keeps its checkout but records a suppression entry, so a
later hydration does not immediately rediscover it. Use `thegn wt reopen
<path>` to clear that record and re-register the worktree; reopening does not
start a pane. If close bookkeeping fails, the worktree remains registered and
the status line reports the number of failures and the first reason.

A worktree that another thegn instance on this machine created is never removed
or rediscovered here; `thegn wt claim <path>` takes it over. See
[[two-instances]].

From the sidebar delete menu, the worktree row and its pipeline rows disappear
at once, and focus moves on. If removal fails, the row returns in place and
the status line says `Worktree delete failed for <path>: <reason>`.

While a worktree delete is in flight, jumping to that worktree from the
sidebar, a notification, the command palette, or connect is refused with
`'<name>' is being deleted`. An adopt into it leaves the session headless with
`adopt: <path> is being deleted — session left headless`.

New worktrees live under `~/.thegn/worktrees/<repo>/<label>--<digest>` by
default; `worktree_mode = "in_repo"` keeps them in `<repo>/.worktrees`. The
label is a readable slug of the branch; the 16-hex suffix is the first 64 bits
of a digest of the repository's Git common directory plus the exact branch
name, so `feat/a`, `feat-a` and `feat_a` — or two repos that share a basename —
get distinct checkouts. A digest collision cannot alias two checkouts; it can
only make a later create refuse. Existing worktrees are never moved and keep
their longer 64-hex names; they stay where Git has them. A destination that already exists is refused rather than reused, and a rename
whose `git worktree move` fails rolls the branch rename back. A rename to a
name beneath an existing branch (such as `tg/new` while `tg` exists) is refused
without changing anything, after any interrupted rename journal is recovered. Each rename
writes an owner-only intent record in the repository Git directory; the next
rename or worktree creation in that repository, and a check at every launch,
resolve an interrupted move or refuse an ambiguous state, keep the record and
show the outcome in a launch toast. A path that is not a registered worktree on
the old branch is refused. Before creating a worktree, thegn checks whether
its branch already exists; if Git cannot verify that (for example, because
it times out), creation is refused without changing anything. Failed branch
renames and worktree moves include Git's reason.
The same fail-closed rule covers branch, worktree and base-branch reads:
`thegn wt new` (including batched and issue-driven creation) and autopilot
refuse when Git cannot be read instead of assuming no branches exist or
silently choosing a default. A detached HEAD remains valid and uses the
default branch as its base.
The new-worktree wizard follows the same fail-closed rule in its resolve-base
step: if Git cannot list branches or resolve the base, the step fails with
Git's reason before anything is created.

Worktree tabs are named `<repo>/<exact branch>`. See the [[config-reference]]
for every knob.

### Pruning merged worktrees

`thegn wt prune --merged` inventories lane worktrees against the target and
classifies each branch as `ancestor`, `patch-equivalent`, `empty`, `unique`, or
`unknown`. It removes ancestor worktrees by default and leaves their branches.
Prune reads the selected repository's worktrees, merged branches and target
history once, inspects worktrees in parallel, reports progress while it inspects
and applies a large plan, and keeps per-worktree safety checks immediately
before removal.
Add `--cherry` to also allow
patch-equivalent branches (all branch-only commits have equivalent patches in
the target) and empty branches (the branch tip equals the target). Cherry
classification is limited to 256 branch-only commits; branches without a merge
base or above that limit are `unknown`. `--merged-into A,B` selects multiple
protected bases and treats a branch as merged when either resolved base
contains its exact tip.
When supplied, the list replaces the default base; `--target` still selects the
classification target. `--ignore-thegn-metadata` opts into pruning untracked
files beneath its root `.thegn/` directory. Tracked changes remain dirty. Prune rechecks
checkout identity, dirt, holds, locks and base tips under teardown admission,
then asks Git to remove the worktree without force. `--apply` performs removals; without it
the command is a dry run. `--target <branch>` overrides the target (default:
the repo's merge target). `--json` writes one JSON line per worktree, with its
class, as soon as that worktree is decided, in no particular order. A summary
line comes last. If the run is interrupted, the lines already written are still
usable and the summary is missing. A bare `wt prune` is refused.

A worktree owned by another thegn instance is skipped and reported as
`owned by <instance>`, and its branch is kept (see [[two-instances]]).

A worktree is kept when it is the primary checkout, holds the target branch,
is bound to a provider sandbox, is locked in Git, or has a detached HEAD.
Worktrees held by an agent session or active dispatch are reported as
`in-flight` and are not removed.
Merge eligibility depends on the selected pruning mode: default mode accepts
branches whose tips are ancestors of the target; `--cherry` also accepts
patch-equivalent and empty branches; `--contained` also accepts branches whose
changes are already present in the target tree or a local branch merged into
the target; and `--merged-into` accepts branches whose exact tips are ancestors
of any selected base. Branches classified `unique` or `unknown` remain
ineligible. A clean branch whose tip equals the target is kept unless it is
merged into a selected `--merged-into` base or `--cherry` is enabled and
classifies it as `empty`. A worktree is also kept when it has uncommitted or
untracked files, has a process running inside it (Linux and macOS), is held by a
live session or dispatch, or is referenced by a queued or running fleet lane
or a merge-queue row. Only with
`--ignore-thegn-metadata` are untracked files under the worktree's root
`.thegn/` metadata directory treated as disposable (tracked changes there still
keep it); on apply, that directory is removed only after its canonical path is
confirmed inside the worktree, then Git removes the clean worktree without
force. Each worktree is re-checked just
before removal and skipped if it changed meanwhile. A removal that fails is
reported and the rest continue; the exit status is non-zero if any failed.
Git-registered worktrees whose directories are already gone are skipped with
reason `missing` and do not stop the command.

Add `--contained` to include branches whose changes are already present in the
target tree or in a local branch merged into the target; the inventory names
the containing ref. Add `--missing` (alias `--orphaned`) to remove stale local
database rows for missing worktree folders. Remote and provider rows are kept
with an explanatory reason. `--delete-branch` opts into deleting branches;
otherwise pruning only removes the worktree or stale row. With `--wip
--stale-days N`, a dirty worktree recorded at least N days old is committed to
its own branch as `wip: preserved before prune` before removal. This option
requires `--wip` and only writes the commit when `--apply` is also set.
The WIP branch remains reachable even if `--delete-branch` is also supplied.
For `--missing`, prune removes only the absent local database row and
path-keyed caches; a surviving Git worktree registration and its branch remain.

## Info screen

The Info screen answers "what is actually in force here, and who set it" for a
workspace or one worktree: identity, git facts, live sessions, the effective
sandbox settings, which backend would launch, and any per-worktree overrides.

| Surface   | How                                                                          |
| --------- | ---------------------------------------------------------------------------- |
| Sidebar   | `I` on a row (workspace or worktree)                                         |
| Anywhere  | the palette action "Info screen" (`open-info`); no chord is bound by default |
| CLI       | `thegn info [--workspace SLUG\|PATH] [--worktree PATH\|BRANCH]`              |
| CLI, JSON | `thegn info --json`                                                          |

The target is the row under the sidebar cursor when the sidebar is focused,
otherwise the active worktree. The CLI defaults to the worktree you are in. The
screen opens at once and fills in when the report is gathered; it reads the
database, so it is not available while the schema is being refused.

## Placement detail

From the Hosts panel, `P` opens the read-only **placement plan** and `E` opens
the **last placement decision** for the selected worktree. Both are also
available as the palette actions `placement-plan` and `placement-explain`.
The plan shows the chosen placement plus every candidate's eligibility reason;
the recorded view shows the last broker trace. The reason `disk_floor` means the
host's last probe measured less than 2 GiB of free disk, so it takes no new
worktrees until space is freed. Disabled placement and empty
history are labeled as unavailable data rather than presented as a fresh plan.
An explicitly configured `[env.<name>] placement = "local"` stays local when
`[placement] enabled = true`, unless that environment also has an explicit
`host` pin.

`--json` prints the same report the screen renders, with `"schema": 1`. The
shape is a stable API: changes are additive only.

### Source labels

Every value names the layer that set it, or says why it has none.

| Label                                | Meaning                                                                        |
| ------------------------------------ | ------------------------------------------------------------------------------ |
| builtin                              | the compiled-in default                                                        |
| global, profile file                 | your global or profile config file                                             |
| runtime                              | a runtime override                                                             |
| loaded (differs)                     | the file on disk no longer matches what thegn loaded; restart or reload        |
| profile table, workspace, repo, zone | the named layer or table in your own config                                    |
| env NAME                             | the environment definition that supplied it                                    |
| placement                            | forced by where the worktree runs                                              |
| worktree pick, worktree db           | a choice saved for this worktree                                               |
| probed now                           | checked while building the report                                              |
| recorded                             | the last value thegn saw, not a fresh check                                    |
| cache NAME, 3m ago                   | a cached value and its age                                                     |
| git, daemon, database, sidebar       | where a live fact was read from                                                |
| not measured                         | nothing was read; the TUI only shows ahead/behind/dirty from the sidebar cache |

Secrets and credential-bearing URLs are never shown, and error text from the
merge queue and pull requests is redacted.

### Config path and unknown values

The TUI explains against the `--config` path it was started with (the default
path when none was given). `--set` overrides are not replayed by the explain, so
a value you set that way can show its file layer instead. A value that could not
be read says "unknown", never "unset": a failed state-database read shows
`unknown: state db read failed: <error>` and is marked as a warning. That
includes the per-worktree disk size.

### Which backend would launch

The backend candidates list shows each candidate's state, isolation class and
whether it meets the isolation floor. "Selected backend" is the first candidate
that is ready and meets the floor, using the same rule as a real launch. The
settings use the same trust resolution as launch, including the zone ceiling.

Limits:

- Remote placements (ssh, Kubernetes, provider sandboxes) are never probed:
  waking a sprite could start billing. The screen shows "decided inside
  <placement> at launch; not probed" and the last recorded backend.
- The workspace view resolves for the repository's root checkout, as launch
  does. When `sandbox.main_env` is set, a note says new worktrees resolve
  `default_env` instead.
- `devcontainer.json`, the sealed-home gate and the compose gate are applied at
  launch and are not reflected; a note on the screen says so.
- Ahead/behind and dirty come from the sidebar cache in the TUI ("not
  measured" when absent). The CLI reads them from git for the one worktree it
  describes.
