---
id: git-and-diffs
title: Git & diffs
order: 10
contexts:
  [panel:changes, panel:commits, panel:branches, panel:stash, panel:files]
actions: [git-push, git-pull, git-fetch, rollback]
---

# Git & diffs

The [[panel]]'s **git** tab is a lazygit-style set of sections for the
focused worktree; `Alt-g` opens the real lazygit in a pane when you want
the full tool.

## The git sections

### changes — the working diff

The changes view omits handoff artifacts under `.thegn/pipeline` and
`.thegn/maintenance`; other `.thegn` files, including hooks, remain visible.
`a` (stage all) still stages those omitted paths.

If git status cannot be read, the changes section says `status unavailable` or
`status unavailable, showing last known` while retaining its previous rows; it
never reports `working tree clean`. The commits section can say `log unavailable`,
and a merge can show `incoming files unavailable`.

Binary and mode-only changes say so instead of showing hunks. `↵` on a file
opens line-level staging at every width; at Normal width it widens to Half,
and Esc retracts that drill. At Half, the inline preview follows the cursor.
At Full width, the selected file's hunk preview fits its detail region and
keeps the `enter to stage lines` hint visible. Commit file summaries decode
Git-quoted paths so spaces, tabs and non-ASCII names display as paths.
`space` stages, `/` filters the file list (stage and discard act on the
highlighted match), and `e` cycles panel width. Untracked files preview as all
additions; the first line stage adds only the selected lines to the index.
A refused first stage leaves the index and worktree untouched. In staging,
line discard is refused in the STAGED pane (unstage with `space`) and on an
untracked file (`d` on its Changes row deletes the file). In staging, `/`
searches the focused staged or unstaged diff; matches are highlighted, `n` and
`N` move between them. Esc closes search first; later Esc presses clear an active
list filter, then a line range, before another Esc leaves staging.
In changes and the commit-files drill, `b` opens blame when available;
untracked and added files are refused, and other unavailable blame states are
reported. An empty stash message becomes `WIP on <branch>`. A commit with
nothing staged is refused before the message box; partially staged changes
and merge states are allowed.

Four stash keys sit in changes. `s` stashes everything, untracked files
included. `S` stashes only the staged changes, which needs git 2.35 or newer;
an older git refuses with a clear error. `U` stashes only the unstaged and
untracked changes and leaves the index as it was. `I` stashes staged and
unstaged tracked changes while leaving the staged changes applied in the index
and worktree. `S` with nothing staged reports `nothing staged to stash`, and `U`
with nothing unstaged reports `no unstaged changes to stash`; neither opens
the message box.
`U` is refused before the first commit and while a merge, cherry-pick or
revert is in progress, because its temporary index commit would end that
operation. A marker probe error also refuses the operation before any change.

For long-running `process` filters such as Git LFS, diffs reuse one filter per
worktree and command, with at most 8 in total; a filter idle for 2 minutes is
closed at the next diff. If a filter cannot run, the diff falls back to Git's
one-shot filter path for that worktree and command, and continues using it for
the next 60 seconds. A required filter that fails shows an error for that
file's diff.

The dirty check and the diff's changed-file walk also reuse filters for drivers
marked `required = true` that have both `clean` and `process` commands. If such
a filter cannot run, those operations use Git's one-shot `clean` filter.

Opening or reading a file does not refresh anything; creating, modifying or
removing a file refreshes the relevant views.

### commits — branch history

At Half width, the history uses the full panel width with one line per commit:
short hash, subject (trimmed with an ellipsis), author and age. The selected
commit's changed files and line counts appear beneath the list. At Full width,
the detail region follows the cursor and shows the commit through `git show`,
read-only. `↵` opens the commit's files with the selected file's diff shown
read-only. Long ref decorations collapse to the first ref and a count of the
remaining refs. Mark lines with `space` to start a
custom patch; `W` diffs the selection against the mark. Merge commits show
their diff against the first parent. If there are no changed files, the view
says so; if commit files cannot be read, it reports that state. `E` edits
(interactive rebase stopping at the commit); bare `e` is always the panel
width cycle. `r` rewords the selected commit; `u` opens author/date editing,
where the author identity (`Name <email>`) and RFC3339 author timestamp can
be changed independently by leaving either prompt blank. Rebase `s` (squash),
`f` (fixup), and `d` (drop) ask for confirmation first; `i` plans from the
selected commit and refuses merge ranges. `B` marks the selected commit as a
rebase base; press `B` on the
marked commit to clear it, or on another commit to move the mark. With a mark,
`i` plans the commits after it up to HEAD and refuses if the mark is HEAD, is
not an ancestor, or is gone (press `B` to
re-mark). Without a mark, `i` plans from the selected commit.
Interactive rebase plans, reword, amend, retag and move hold the repository
mutation lock for the whole operation, so another thegn git action on that
repository waits or is refused while the rewrite is in progress.
A rewrite verifies its plan against one HEAD commit and checks HEAD again
immediately before starting Git. If HEAD moved in between, it refuses with
`HEAD moved from <old> to <new> after the rebase plan was verified — reload
and retry; nothing was changed`; Git is not started.
While a rebase or `git am` is already in progress, a new plan, retag, move,
edit stop or older-commit reword is refused with `a rebase or sequencer is
already in progress` before the new rebase starts; the existing operation is
not amended, continued or aborted and keeps its HEAD and todo. An older-commit
reword with staged changes parks them in the `thegn reword` stash before this
check, so the index is left clean and the staged changes stay in that stash
until the active operation is finished or aborted and the stash is popped.
A rebase result is reported only when its sequencer state can be read. If an
apply-backend rebase or `git am` state is present, thegn reports an error and
leaves recovery to you; inspect the repository, then use the appropriate
`git rebase --continue`, `git rebase --abort`, `git am --continue`, or
`git am --abort` command.
If a patch cannot be reapplied after it is moved, the error says to undo with
`z`; if `rebase --abort` fails after an edit stop, the error gives the command
to run.
A rebase, move, retag, reword or amend whose oldest commit is the shallow-clone
boundary is refused with a hint to fetch more history first; it is not rewritten
as a root.
If an old-commit amend cannot start, the fixup is removed only while the branch
still points at that verified fixup commit. If a concurrent writer moved the
branch, the error leaves its new tip untouched. If a reword cannot start while
another rebase backend is active, its staged changes stay in the `thegn reword`
stash; finish or abort the active operation before popping that stash.

### branches

Branches shows local branches, remote-tracking refs, and tags with a type label;
the full Git ref distinguishes rows with the same short name. Check out, create,
delete, pull, push, fast-forward, and rebase actions apply only to suitable
local branch rows. Open-PR badges ride local branch rows. At Normal width, `↵`
widens to Half. The selected ref's recent commits appear at Half and Full width.
`p` pulls HEAD when its local branch row is selected, or fast-forwards another
selected local branch from its tracked upstream (remote and branch name from
`branch.<name>.remote` and `.merge`, else `origin` and the same name) without
checking it out; `P` pushes HEAD or the selected local branch without changing
its upstream. `n` opens the new-branch name input.
The menu's pull and push actions still operate on HEAD only.
`W` opens the read-only diff viewer for the selected branch ref, including
staged and unstaged tracked changes, without changing the index.
If reading a branch log fails, its block says `log unavailable` and shows the
first error line. In the fused two-column view at Full and wide Half widths,
clicking a row in either column moves the cursor to that row, and the wheel
follows the column under the pointer: over the main column it steps the drill
cursor or scrolls the detail; over the side list it walks the list unless a
drill view is open, when it does nothing.
With a rebase base marked, `r` rebases the commits after the mark onto the
selected branch. In staging and patch, dragging across lines selects a range
like `v`; narrow Half keeps the stacked behaviour.
In the fused two-column view, dragging past the top or bottom of the main
column moves the cursor by up to three lines per pointer movement; a still
pointer does not scroll.

### stash

Apply, pop, and drop stash entries. At Normal width, `↵` widens to Half to
show the stash diff, including untracked files. It follows the entry by its
object ID and can be scrolled at both Half and Full widths.
Apply, pop, and drop act on the selected entry by object ID even if stashes
were pushed meanwhile; a stash that no longer exists is refused.
For local worktrees, nuke (the changes section's Nuke menu choice),
unstaged-only stash, and undo hold the git lock for their full multi-command
operation. If restoring the index after an
unstaged-only stash fails, the error says the temporary `[thegn] temp index`
commit remains on `HEAD`.
Thegn records the HEAD before each history-rewriting operation under the
host-side worktree key, so remote worktrees sharing a sandbox path keep separate
undo histories. Undo and redo match full object IDs exactly; old abbreviated
marks are ignored. If the mark database cannot be read, undo and redo are
refused; if recording fails after an operation, its result says
`undo provenance not recorded`. On upgrade, legacy marks are kept only for
registered host worktree keys; ambiguous sandbox-path marks are discarded.
Undoing a checkout returns to the previous branch, and a further `z` keeps
walking back through earlier actions; redo replays the checkout. A finished
rebase undoes and redoes as one step, restoring the branch from before the
rebase.

### files

The worktree's file tree; `/` filters it (directories stay while any
descendant matches; Esc clears; at Half width the preview and `↵` follow the highlighted row), `S` stashes only staged changes and `U` only unstaged ones, `↵` previews a file inline, `o` pages it
in bat, `O` opens your editor, `y` reveals it in yazi. A .docx shows bounded,
sanitized paragraph text; heading styles and table layout are not preserved.
If the text cannot be read, its part listing appears with a note. A zip, jar,
whl, tar, tgz or tar.gz (and other zip-based files such as xlsx, pptx and odt)
previews as a bounded entry listing with sanitized names and sizes; a corrupt
archive shows an unavailable note and a bounded hex prefix. Other unknown
binaries preview as a hex dump of their first 4096 bytes.
Dragging a Files row onto a terminal pastes a shell-quoted path without running
it; onto a Markdown editor it pastes a relative link. Read-only preview drops
are ignored, and a click without pointer movement only selects the row.
The local files list uses NUL-separated Git output, so names containing
newlines or quotes remain intact as individual paths.
PDF previews show the first page on a graphics-capable terminal, or extracted
text otherwise. When `bwrap` is usable, PDF and Mermaid renderers run without
network access in a read-only system view; home, `/tmp`, `/var/tmp` and `/run`
are hidden, and only private scratch is writable. PDF and Mermaid rendering
are refused when `bwrap` is unavailable or unusable, with a safe text fallback
that reports containment as unavailable on every platform.

Inside the git-family sections (changes/commits/branches/stash — not
files), `?` shows that section's own key cheatsheet only after entering row
mode. A drill's temporary auto-widen retracts when Esc leaves the last drill;
shrinking to resting width returns to the section's home view. Marks, ranges,
and flows follow lazygit conventions. An action key that needs a wider view
**widens the panel and performs the action** in one press (the status crumb
says so); drill detail views at the half width carry a breadcrumb (`changes
› staging · esc back`) so the way back is always visible.

## Submodule pointers

A submodule is shown as the superproject's atomic gitlink, not as a text
directory. Its change row uses the terminal-safe submodule marker, path, and
abbreviated old and new object IDs, followed by a state such as `forward`,
`rewind`, `diverged`, `dirty`, `uninitialized`, or `unavailable`. It never
shows a made-up `+0/-0` diffstat.

Opening the row asks a background worker for a bounded commit summary using
objects already present locally. This view never fetches; when either object is
missing it keeps the two IDs visible and says that the range is unavailable.
`space` still stages or unstages the whole gitlink. Enter does not open line
staging, because submodule pointers are atomic.

Configure lifecycle reads with `[git] submodules = "auto"` (the default) or
`"off"`. `auto` acts only when a root-level `.gitmodules` exists; `off` skips
initialization and deeper state queries. `THEGN_GIT_SUBMODULES` is the matching
environment override. This is trusted user/workspace configuration, not a key
a repository may set through `.thegn.toml`.

`Alt-/` opens a plain `git diff` in a pane; `thegn wt diff` prints one
from any shell. Without `--base`, it diffs against the branch point with the
default branch that `origin/HEAD` names: the local branch when it is current,
or the remote-tracking `origin/<branch>` when the local branch is missing or
strictly behind it.

## Structural diffs (difftastic)

`[git] structural_diff` renders the **read-only** diff surfaces — the
full-screen diff view and `thegn wt diff --structural` — through
[difftastic](https://difftastic.wilfred.me.uk/) instead of a line diff:

- `off` (default) — thegn's internal unified view.
- `auto` — structural when `difft` resolves (a `[managed_tools.difft]` path
  override, then `PATH`), the internal view otherwise. Managed downloads are
  disabled until reviewed SHA-256 pins ship.
- `difft` — always structural in the full-screen modal. If the tool is missing,
  the modal falls back to its internal view with a one-line notice; if a
  resolved tool fails, the modal also falls back with a notice. Managed
  downloads are unavailable until THE-182 supplies a reviewed release pin.

The `thegn wt diff --structural` CLI flag forces structural mode even when
`structural_diff = "off"`. A missing tool falls back to the internal diff,
but a resolved difftastic command that fails returns an error from the CLI.

In the full-screen structural view, **`t`** toggles between the
structural render and the internal unified view. Setting `structural_diff`
also makes `Alt-/` open this native view even when a `[[tools]] diff` is
seeded — an explicit opt-in wins over the default.

In the internal full-screen diff, **`e`** opens the selected file in your IDE;
on an added or context line it includes that new-side line number. A deleted
line has no new-side location, so thegn opens the file and says why. The flat
structural rendering has no stable selected file—press `t` first.

Structural output is **read-only**: it is never fed to `git apply`, and
every _stageable_ diff (inline hunks, line staging) keeps the sanitized
flags regardless of this setting. Provide `difft` on PATH or via
`[managed_tools.difft] path`; `thegn doctor` shows which one resolved. Its
**Source-control workflow posture** section also reports the git version against
the merge-queue fold's floor, jj colocation, and custom merge drivers, which
folds refuse to run. The driver probe has a three-second deadline; when its
output exceeds the cap, doctor reports the probe as incomplete.

## Coexisting with jujutsu

In a repo colocated with [jujutsu](https://jj-vcs.github.io/) (a `.jj/`
beside `.git/`), thegn stays out of the way rather than fighting it:
worktree rows carry a jj marker (`ĵ`, or `j` on an ASCII terminal; hide it
with `[ui] sidebar_show_jj = false`), detached `HEAD` (jj's normal state) is
not shown as an error, and the panel header reads `HEAD (jj working copy)`.
The Full git view shows a `jj: git index ignored` chip, and the Changes section
ends with "jj colocated: staging here does not change jj's working copy."
Successful staging and commit actions add a status-line note that jj ignores
the git index, and background `auto_fetch` skips the repo unless
`[git] auto_fetch_colocated = true`. Reads are unchanged; mutations are
warned about, not blocked.
Thegn still talks only to git: it is not a jujutsu client. There is no jj
backend, it runs no `jj` commands, and native jj parity (changes, operations,
revsets) is out of scope.

## Syncing

Push, pull, and fetch act on the **focused worktree**. They have no
default chords — run them from the [[command-palette]], or bind them by
id in `[keybinds]`:

| Action     | Id          |
| ---------- | ----------- |
| Git: push  | `git-push`  |
| Git: pull  | `git-pull`  |
| Git: fetch | `git-fetch` |

Because each worktree is its own checkout, these never touch a branch you
are not looking at — which is what makes running several at once safe.
Push and fetch run outside the git lock, so a slow transfer does not block
other git actions. A current-branch fast-forward uses a locked
`merge --ff-only`; a local fast-forward of a non-current branch downloads
unlocked and locks only the branch update. Pull and fast-forwards on remote
worktrees stay locked.

A background `[git] auto_fetch` that moves no remote refs does not trigger a
badge refresh. When remote refs do move, the ahead/behind badges are patched
for that repository's checked-out worktrees, including a provider worktree's
own checkout; their status and diff counts are left alone when the row can be
patched (a detached or unmatched checkout is rescanned instead). The
background fetch runs ssh in batch mode, except that a local fetch keeps an
ssh program you chose with `GIT_SSH` when neither `GIT_SSH_COMMAND` nor
`core.sshCommand` is set. Local fetches stop after 45 seconds, including when
the selected ssh program stalls.

Live sidebar git status uses a 30-second default busy cadence for visible,
recently touched, pane-bearing, or agent-bearing worktrees. Other registered
rows keep their last-known status until the quiet safety TTL expires. Set
`THEGN_BG_MODEL_REFRESH_MS` to override the busy interval (`0` scans every
background row each pass); `THEGN_BG_SAFETY_GLYPH_TTL_MS` overrides the quiet
TTL, which defaults to ten minutes.

## Rollback

`rollback` opens a discard window over the worktree's uncommitted changes
— the cleanup for "the agent made a mess". It is palette-runnable and
bindable like the sync actions. `space` marks a file, `a` marks all, `c`
clears the marks, and `enter` discards the marked files (or the file under
the cursor when nothing is marked); `esc` cancels. Discarding is permanent:
tracked files go back to their HEAD version (index and working tree), and
untracked or newly added files are **deleted**, including staged additions
edited afterward. Rows marked `(delete)` and the delete count in the header
show which. Conflicted files are left out. Rows whose stage or delete behavior
changes while the window is open are removed before confirmation; if no marked
row survives a refresh, confirmation has no payload. The window is bound to
the worktree whose rows it opened; switching worktrees cancels it, and
confirmation checks the worktree before enqueueing a discard. Enter does not
confirm while the terminal is too small to show the window.
If snapshot creation fails, thegn restores the index; if that restoration also
fails, the error says the changes are staged. If moving a patch to the index
stops on a conflict, the patch is kept and staged once you resolve and continue
(or skip) in thegn; aborting leaves the original commit as it was. Continuing
with `git rebase --continue` outside thegn does not restage it; the stopped
operation says the patch was not moved and directs you to recover it with `z`.
If a patch cannot be reapplied after it is moved, the error says where it was
saved and to undo with `z`; if `rebase --abort` fails after an edit stop, the
error gives the command to run. Removing a whole-commit patch drops that
commit; splitting one out leaves the commit unchanged.

## Which git does what

thegn reads git natively where it can and falls back to the `git` CLI
otherwise, so nothing depends on a feature the native backend has not
covered yet. Writes always go through the CLI.

One consequence worth knowing: **git is the source of truth**, and
thegn's database is a cache. Deleting a worktree with `git worktree
remove` behind thegn's back is safe — the tree reconciles on the next
launch.

## The merge-guard hook

thegn can install a `pre-merge-commit` hook in the repo's shared hooks
directory. It refuses a raw `git merge` of the main checkout from inside a
sandbox and points at `thegn integrate`. Startup never prompts on the raw
terminal or installs the hook without recorded consent. Until consent is
recorded, your hooks are left untouched. To enable it, write `yes` to
`thegn-merge-guard` in the shared git directory (the common directory reported
by `git rev-parse --git-common-dir`); write `no` to record that choice, or
set `[git] merge_guard = false` to disable the feature. `thegn doctor` reports
the hook's state. If the hook slot and `.thegn-orig` hold different user hooks,
startup preserves both and skips installation; `thegn doctor` explains how to
combine their behavior before restarting.

## Landing work

Diffs are where a branch starts; [[merge-queue]] is where it ends. The
fold-actor merges queued branches entirely in the git object database
without checking anything out, so it works even while you are using the
repo. When it snapshots uncommitted work, a failed snapshot restores the index;
if that restoration also fails, the error says the changes may still be staged.
See also [[review-a-pr]].
