---
id: panel
title: Right panel
order: 5
contexts:
  [
    zone:panel,
    panel:mine,
    panel:pipeline,
    panel:across,
    panel:ci,
    panel:issues,
    panel:problems,
    panel:jobs,
    panel:tests,
    panel:symbols,
    panel:notifications,
    panel:logs,
    panel:hosts,
    panel:telemetry,
    panel:keys#share-forward-media-telemetry-keys,
  ]
actions: [focus-panel, toggle-panel, open-repo-map, open-keys, open-logs]
---

# Right panel

The right panel tracks the focused worktree. `Alt-.` (or `Ctrl-→` from the
rightmost pane) focuses it; `Ctrl-Alt-p` hides it. It is a tabbed
accordion — four tabs, one open section at a time:

- **git** — changes (diff), commits, branches, stash, files
- **work** — pipeline (agent lanes), mine (your unified work feed), attention (failing CI in your
  other worktrees), the branch's PR + the repo's open PRs, CI runs, the merge
  queue, the PR queue, issues, problems, jobs, tests, symbols
- **system** — notifications, logs, sandbox, hosts, environments, shares,
  port forwards, telemetry, keys, media, usage
- **help** — this documentation, docked (a scrollable reader alongside the
  `F1` overlay)

Outside a Git work tree, the Git tab is omitted and a remembered Git selection
falls back to Work. Git rows marked unavailable are reserved for read failures
inside a repository. The panel starts hidden in plain terminals; use
`Ctrl-Alt-p` to open it. `[panel] plain_terminal` chooses the default: `hidden`,
`collapsed` (visible at the resting width), or `shown` (visible at half width).
An explicit toggle is remembered for that terminal directory across restarts.

When the panel is narrow the tab strip compacts its labels first (`gt wk sy
hp`, then `g w s h`) and only then hides tabs, marking the hidden ones with a
trailing `+`. The active tab and `work` are never hidden.

With `[lead]` configured, even when a stable build has it switched off, a pinned
Lead footer takes up to 3 rows at the bottom of the panel at every width; see
[[lead]].

When the section list leaves blank rows, a dim **Layout keys** block sits at
the bottom of the panel, just above the Lead footer (the Lead keeps priority).
It lists split, swap, resize, zoom, lock keys, move tab left / right, pane to
its own tab and pane to previous / next tab — one chord and a short label per
row, read from your live keybinds so a rebind shows up. On a short or narrow
panel the lowest-priority rows drop and long text is cut; set
`[panel] layout_hints = false` to hide it. See [[terminal-and-panes]].

Above it, the rows still blank show the keys for whatever has focus, read from
your live keybinds: **PANE KEYS** while a terminal pane has focus, **DRAWER
KEYS** for the drawer, **BAR KEYS** for the masthead or statusbar, and
**NAVIGATE** while the panel itself has focus. They are the same keys the
statusbar lists, as many as fit (up to 12), and a chord already in the Layout
keys block is not repeated. The block shrinks as panel content grows and
hides when there is no room. Each row puts a bold action on the left and its
keybind in a right-aligned keycap; at narrow widths the action shortens first.
The colors follow the active theme. The sidebar keeps its own footer. Set
`[panel] context_hints = false` to show only the panel's NAVIGATE block.
These reference blocks appear only when the panel has no substantive rows or
when the Help tab is active, so they do not take space from section content.

## Keys

- `Tab` / `Shift-Tab` — cycle tabs; `1`–`9`, `0` jump to the tab's first ten
  sections; later sections have no number
- `j k` / `↑↓` — move through rows; Help, Telemetry, and Keys scroll their
  body. At a section's edge, `j k` flow into the next section, stopping at
  the tab's first/last section.
- `↵` — act on the cursor row (open, jump, link — per section below);
  `Esc` steps back out of the rows
- `e` — cycle the width: normal → half → full-screen; `E` shrinks the width,
  except in git **commits**, where it edits/rewords. The current width shows
  as a chip at the right of the tab row (`normal`, `half`, `full`; `norm`
  when narrow, nothing when narrower) — click it to cycle, the same as `e`.
  The `e more` hint after `normal` means the open section has a richer view
  one keypress away.
- `F1` — open the full help overlay; git-family sections also show their
  own gitui cheatsheet on `?`
- Long lists show `↑N above` and `+N more` at every width; when height is
  limited, the selected row stays visible whenever a body row is available.
  Accordion overflow indicators keep the `e` expand action. At Full width,
  the list sits beside a detail column pinned to the cursor row. `j`/`k`
  advance through the full list, and the rendered window follows the selected
  item as it moves beyond the rows currently shown. Binary-only changes show
  `bin` in their summary instead of zero line counts.

**The native GUI client** draws the panel as one scrolling column — changes,
pull request, CI — rather than an accordion. `Alt-.` focuses it. `F6` and
`Shift-F6` move between the sidebar, the panes and the panel (with no pane open,
between the sidebar and the panel); so does `Tab` from the sidebar and from the
panel, which browsers always deliver, and so does **Focus next region** in the
command palette. A panel with nothing to walk yet shows the keyboard as a ring
around the whole panel. `↑` `↓` walk its items: the
**Open full diff** button, Fetch / Pull / Push, each changed file, the pull
request, each CI run; `PgUp` `PgDn` jump a section and `↵` does what a click on
the item does. The column scrolls to keep the focused item on screen, and the
mouse wheel scrolls it too.

The status bar shows each section's keys. [[keybindings]] lists the complete
keymap, including section tables under `Panel · <section>` headings.

`[panel] sections` reorders the accordion or hides sections you never use;
the built-in order is the default. Naming a gated section there shows its
off banner when its feature is unavailable.

## What each section shows

**git**

| Section    | Shows                          |
| ---------- | ------------------------------ |
| `changes`  | the working diff, hunk by hunk |
| `commits`  | branch history                 |
| `branches` | local branches                 |
| `stash`    | stash entries                  |
| `files`    | the worktree tree              |

The `files` body reads `loading files…` until the tracked-file listing
arrives (it is fetched only while `files` is open), and `no tracked files` only
when git lists none.

**work**

| Section     | Shows                                                                                |
| ----------- | ------------------------------------------------------------------------------------ |
| `pipeline`  | pipeline lanes, row detail, lane-scoped work sections                                |
| `mine`      | one feed of everything assigned to you: issues, review requests, PRs                 |
| `attention` | failing CI in your worktrees, grouped by worktree (this project; `a` = all projects) |
| `pr`        | PR state, CI check rollup, review decision for this branch                           |
| `ci`        | run history and per-run state across providers                                       |
| `merge`     | the local merge queue — per-branch land/defer status                                 |
| `prq`       | PR queue (hidden until `[pr_queue] enabled = true`)                                  |
| `issues`    | tracker issues                                                                       |
| `problems`  | compiler, linter, and test diagnostics                                               |
| `jobs`      | configured shell jobs (build, test, run)                                             |
| `tests`     | test results and the pass/fail rollup                                                |
| `symbols`   | the LSP / tree-sitter outline for the file you edit or pick                          |

**system**

| Section         | Shows                                                                     |
| --------------- | ------------------------------------------------------------------------- |
| `notifications` | the notification list (see below)                                         |
| `logs`          | thegn's own log stream                                                    |
| `sandbox`       | live sandbox state for this worktree — see [[sandboxing]]                 |
| `hosts`         | configured `[host.*]` machines and their state                            |
| `environments`  | configured `[env.<name>]` environments                                    |
| `share`         | ports this worktree exposes — see [[share-and-forward]]                   |
| `forward`       | auto port forwards to host loopback                                       |
| `telemetry`     | live frame/loop counters for the running UI                               |
| `keys`          | first chord per action plus panel keys; [[keybindings]] has the full list |
| `media`         | now-playing and transport — see [[media]]                                 |
| `usage`         | AI-account rate-limit usage — see [[ai-usage]]                            |

The `logs` section shows its stream scoped to "this worktree + global" by
default, and to "all worktrees" when widened. Global (untagged) entries always
show; entries with a legacy or unbound worktree tag appear only when widened,
and the detail view labels them (legacy tag, not tied to any worktree; unbound,
path too long to identify).

Use the command palette to search `keys` or `logs` to open the corresponding
System section directly (`open-keys` and `open-logs`).

The header's error and warning counts use the same scope as the rows shown, so
another worktree's errors no longer appear in this worktree's header. Widened to
all worktrees, they count every row.

The `hosts` and `environments` sections are available on the stable channel;
see [[release-channels]].

The merge queue drives the local fold-actor, and the PR queue shepherds
pull requests on the forge — see [[merge-queue]] and [[pr-queue]] for
those workflows.

## Width: memory, DWIM, config, drag

- **Per-section memory** — each section remembers the width you last gave
  it (persisted); hopping sections restores it, so a full-screen Logs and a
  narrow Changes coexist.
- **Width chip** — the right end of the tab row names the current width
  (`normal`, `half`, `full`, or `norm` when narrow). Clicking it cycles the
  width like `e`; clicking a tab label still switches tabs. The git
  full-screen and half-width drill views have no tab row, so the word sits at
  the right of their help row instead and clicks the same way.
- **Auto-widen (DWIM)** — an action that needs a wider view (for example,
  `s` squash at resting width) widens the panel and performs the action in
  one press instead of printing a "widen first" note.
- **`[panel] layout_hints`** — show (default) or hide the Layout keys block.
- **`[panel] context_hints`** — show (default) or hide the focused zone's keys
  in the panel's blank rows.
- **`[panel] plain_terminal`** — choose whether the panel is hidden, at resting
  width, or half width when the active terminal is outside a Git work tree.
- **`[panel] width` / `half_ratio`** — the resting column count and the
  half-screen fraction are configurable (see the configuration reference).
- **Drag** — at the resting width, drag the panel's left separator to resize;
  the grab takes the divider **or the pane edge beside it** (the two read as
  one boundary), the divider keeps its grab offset, and the width persists on
  release and becomes the new resting width. A press that never moves changes
  nothing, and `Esc` cancels a resize, restoring the width you started with.

## The git tab, section by section

### changes — the working diff

The working diff, hunk by hunk, for the focused worktree. Binary and
mode-only changes say so instead of showing hunks. If git cannot produce a
file's diff, the preview says `diff unavailable (git failed)`. `↵` on a file
opens line-level **staging** at every width; at Normal width it widens to Half,
and Esc retracts that drill. At Half, the inline preview follows the cursor;
rapid selection follows the latest row, and results from a previous worktree
are discarded.
`space` stages, and `e` cycles panel width. Untracked files preview as all
additions; the first line stage adds only the selected lines to the index.
A refused first stage leaves the index and worktree untouched. In staging,
line discard is refused in the STAGED pane (unstage with `space`) and on an
untracked file (`d` on its Changes row deletes the file).

{{keys:changes}}

Config: the
`[git] structural_diff` setting renders the read-only diff surfaces
through difftastic. See [[git-and-diffs]].

### commits — branch history

At Half and Full width, the detail region follows the cursor and shows the
commit as a read-only `git show` view. `↵` opens that commit's files with the
selected file's diff shown read-only. Mark lines with `space` to start a
custom patch; `W` diffs the selection against the mark. `E` edits
(interactive rebase stopping at the commit); bare `e` is always the panel
width cycle. `B` marks the rebase base for `i` and `r`; see
[[git-and-diffs]] for the base-mark behavior.

`y` copies the selected commit sha(s) (full, one per line for a `v` range) to
the system clipboard via OSC 52; the terminal must allow clipboard writes. `C`
stays the internal cherry-pick clipboard, pasted with `V`.
`L` loads the next bounded page of older commits from the current branch tip.

{{keys:commits}}

See [[git-and-diffs]].

### branches — local branches

Local branches: check out, create, delete; open-PR badges ride each row.
At Normal width, `↵` widens to Half; the selected branch's recent commits
appear at Half and Full width. `p` pulls HEAD when its row is selected, or
fast-forwards the selected branch without checking it out; `P` pushes HEAD or
the selected branch without changing its upstream. `n` opens the new-branch
name input. Menu pull and push still operate on HEAD only. Before the first load, the list says
"loading…"; a failed read names the error instead of appearing empty.

{{keys:branches}}

See [[git-and-diffs]].

### stash — stash list

At Normal width, `↵` widens to Half. The stash diff appears and scrolls at
Half and Full width, including untracked files. The diff follows the stash
entry by its object ID. Apply, pop, and drop remain available from the stash
list. See [[git-and-diffs]].
Before the first load, the list says "loading…"; a failed read names the
error instead of appearing empty.

{{keys:stash}}

Inside the git-family sections (changes/commits/branches/stash — not
files), `?` shows that section's own key cheatsheet.

### files — the worktree tree

The worktree's file tree; `/` filters it (directories stay while any
descendant matches; Esc clears), `↵` previews a file inline, `o` pages
it in bat, `O` opens your editor, `y` reveals it in yazi. A .docx shows its
text (bounded, sanitized; tab-stop definitions are not rendered as tabs). A
zip, jar, whl, tar or tar.gz previews as an entry listing; an unknown binary previews as a
hex dump of its first 4096 bytes. If `git ls-files` fails, the section says the
file list is unavailable (with the reason) and shows only the changed files,
rather than presenting a short tree as the whole repository. See
[[git-and-diffs]].

{{keys:files}}

## The work tab, section by section

### pipeline — agent lanes

The `pipeline` section shows lane and per-stage counts at Normal width (44
columns), the active row for each lane at Half width, and row, worktree,
artifact, and verdict details at Full width. At Half or Full width, press
`Enter` on a lane to scope the composed My Work, merge queue, CI, and tasks
bodies to it; press `Enter` on the selected lane again, or choose **clear
scope**, to return to the repo view. Task runs have no lane identity in the
roster, so the scoped task body says when no task run is linked to that lane.
The Pipeline section is an accordion section, so selecting a lane leaves the
one-open-section rule intact. Its roster refresh follows the existing slow
sampler only while Pipeline is open; roster changes use the panel's existing
full chrome recomposition path.

### mine — your unified work feed

Everything waiting on _you_, aggregated across tools and grouped as
**Review requested** · **Needs attention** · **Assigned to me**: issues
assigned to you (every configured `[issues]` provider), PRs where your
review is requested or that you authored (via `gh search`), and
high-priority notifications. Scoped to the active repo by default; `a`
widens to every repo. A `◈` marks a row already linked to a worktree.
Enter opens the linked worktree when present, otherwise the PR view in-app
for a PR in this repo, otherwise the browser. `b` branches only from issue
rows and refuses when there is no local checkout, including in all-repos
scope. `s` starts an issue row the same way the issues section does (below).

Tracker issues use this repo's effective `[issues]` overlay when configured.
Otherwise, the section infers exact issue references from linked issues, local
Git branch refs that match listed tracker issues, and Linear integration
attachments whose repository identity matches this repo's `origin`. A branch
prefix by itself does not scope unrelated tracker rows. If there is no evidence,
it shows issues from all accounts and suggests setting `[issues] accounts` in
`.thegn.toml`.

{{keys:mine}}

If the repo has no `origin` remote the repo-scoped PR search cannot run;
the section says so rather than silently searching every repo.

### attention — failing CI in your worktrees

A read-only list of what needs you across your worktrees. Right now that
is each worktree's failing CI (the latest run per workflow), grouped by
worktree. When multiple worktrees share a label, each group header also shows
a short distinguishing directory or path component, kept visible in the Full
view when the header is clipped. The hint line reads
`(this project · a = all projects)`: the
list covers the active project by default, and `a` switches it to every
project. Press `a` again to go back. `↵` jumps to that worktree's tab,
or opens the registered worktree if it has no open tab.

The section was called `across` before; that name still works as the
`[panel] sections` key, and keybindings and help contexts still use
`across`.

{{keys:across}}

### pr — the branch's PR, and the repo's open PRs

The top shows the current branch's PR: state, CI check rollup, review
decision, and unresolved review threads. Below it, **OPEN PRS** lists the
repo's other open PRs (`◈` = that branch already has a local worktree),
so the section answers "what's open on this repo", not only "what's open
on this branch".

The open-PR list is shared by the repository's worktrees and refreshes at most
once per `[watch].pr_interval_secs` while a worktree from that repository is
focused. Branch-specific PR details keep their own worktree cache.

OPEN PRS rows are selectable. Enter on one jumps to its worktree when
available, or opens a read-only view of that PR; write actions are refused
there. `w` creates or jumps to a worktree on that PR's head branch. `M`
asks for a merge method (squash by default), lists blockers, and pins the
merge to the PR head shown in the panel. If the PR moved, nothing is merged
and the status says so; a forge that cannot pin the head refuses. `c`
comments when a PR exists and asks before creating one otherwise; `r` needs
a PR. Enter on the branch PR opens its view. At Full width it shows a
two-column page: header and checks beside threads and OPEN PRS.

{{keys:pr}}

See [[review-a-pr]] for the full workflow.

### ci — pipeline state and cached logs

Every run is listed. The header counts the latest run per workflow, so the
`✓/✗` numbers match the current-state summary; cancelled and skipped runs use
the `⊘` marker. Fan-out workflows (several sibling runs from one trigger) use
a failing sibling for the summary when there is one. At Half and Full width,
the detail follows the highlighted run.

{{keys:ci}}

`v` (or Enter) opens the run's detail popup. The **f** action is available
inside that popup, not as a panel key. The drill reads bounded, redacted
job-log windows (newest lines, or a window around the first failure) from the CI
cache first and labels their source, age, truncation,
and redaction state while a missing or stale entry is fetched off-loop. In
`suggest` mode, the same **f** action is available from the actionable
notification when its evidence-ready message appears. The cache policy is controlled by
`[ci].log_cache_runs`, `log_tail_lines`, and `log_max_bytes`; `[ci.autofix]` is
off by default and can suggest or safely hand a verified failure to the
existing PR-queue agent. The action rechecks PR context, head, agent policy,
and attempt budget off-loop, and fails closed if any check no longer holds.
In the section and in its popup, **r** reruns failed jobs, **R** reruns all
jobs, and **c** cancels after a second press. On GitLab, **r** retries failed
and canceled jobs together, while **R** is refused because GitLab has no full rerun.
The checks surface also offers trigger, rerun and cancel actions, and the
searchable palette has matching trigger, rerun and cancel commands. The
selected worktree is shown in the surface title and mutation notices name the
run or workflow before dispatch. Trigger uses the selected row's workflow and
currently sends no workflow inputs; the control API applies the shared
workflow/input validation and provider capability check.
The checks surface also offers a trigger action for the selected workflow and
searchable palette actions for trigger, rerun and cancel. Trigger currently
sends the workflow with no inputs; the control API applies the same workflow,
input and provider capability validation as the CLI.

The daemon serves a cached CI run list only while it is younger than
`[ci] ttl_secs` and recorded for the worktree's current branch; otherwise it
asks the provider. When the provider fails or returns an incomplete run list,
the daemon keeps its cached list (an incomplete list never replaces it) and
serves the last good list recorded for the same branch and provider as
`source: "stale-cache"` with a `stale_reason`; with no such list, the error is
returned. If a run's job detail cannot be fetched, the drill says "job detail
unavailable", keeps the cached run, and refuses **f**. Cached job logs written
under an older redaction policy are redacted and bounded into a window again
when read. When no CI provider resolves for the worktree, `ci.runs` and a
cache-missing `ci.logs` request refuse with `failed_precondition` (HTTP 412)
and a message starting `no-provider:`. `ci.runs` never serves a cached list
for a worktree with no provider.

Cached run lists are shown when their recorded provider context matches the
worktree's current context. A different cached context shows "refresh pending
(g)" until refresh; when current provider context is unavailable, cached rows
are withheld from current-state summaries. CI autofix gives
the PR-queue agent a redacted log excerpt starting 20 lines before the first
recognised failure, or the newest lines if none is found; omitted lines are
marked.
Sidebar attention follows the same provider-context rule: a cached CI
failure from another context does not mark a worktree for attention, while an
unknown current context does not count a cached failure as current.
It also skips runs cached for another branch, or with no recorded branch, in
the sidebar and **attention**; when the current branch is unknown, cached runs
still count.
Background log ingestion reuses a cached job log as evidence only when it
was fetched for the worktree's current provider context
(`<system>:<host>/<project>`). CI autofix records that context with each claim,
so a failure under another project is a new candidate; claims without a
recorded context never re-fire. When a person authorizes a suggested CI fix,
the worktree's current provider context is checked again before any claim or
agent start. A mismatch starts nothing and records one `needs_human`
notification per candidate; autofix mode `off` stays silent. An unknown
current context matches no cached log, not even one whose context is also
unknown. If the cached log a suggested fix names was dropped or replaced (by
retention, a re-run attempt or a context purge), authorizing it starts nothing
and records a `needs_human` notification asking you to refresh CI.
That stale suggestion is retired in place so it no longer offers its fix
action. Only the evidence-ready suggestion offers the action: a held
candidate never does, whatever its job is named. If the worktree's recorded
location cannot be read or its remote or provider descriptor is not
recognised, CI autofix holds instead of assuming a local worktree, both for
automatic dispatch and when you authorize a suggested fix. The status line
also reports the hold, including when the state database cannot save its
notification.
CI autofix also keys its once-only claim by the provider's run attempt when one
is reported (GitHub). A re-run attempt of the same job at the same commit is a
new candidate, while an attempt is never claimed twice. An unknown attempt is
separate from every known attempt, and the `needs_human` notification for a
suggested fix carries the attempt used when authorizing it. A prior claim made
while the attempt was unknown does not block its later known attempt. The PR
queue's agent-attempt cap still bounds the spend.

#### CI log retention and privacy

The CI cache keeps logs for the newest `log_cache_runs` terminal runs per
worktree (default 10). Each job is limited by `log_tail_lines` (default 2000)
and `log_max_bytes` (default 1 MiB), with hard caps of 100,000 lines and
4 MiB. Logs are stored only in the local state database; thegn itself never
uploads them, but redacted excerpts are passed to the agent command you
configure for the PR queue and CI autofix. They are purged when provider
context changes. Redaction is pattern-based and best-effort, so treat cached
logs as sensitive. Set `log_cache_runs = 0` to disable persistence.
During streaming capture, if the first PEM marker observed is an END marker,
the collector conservatively redacts every still-retained preceding line while
preserving its line endings; lines already evicted by the retention bounds are
gone and cannot be recovered.

Thegn does not run workflows locally. To run them locally, add a tool such as
`act` and launch it from the tool picker:

```toml
[[tools]]
name = "act"
command = "act"
```

### merge — the local merge queue

The fold-actor's per-branch land/defer status. Scoped to the active
project by default; `g` widens to every project. `c` sweeps landed rows
after a second press. Enter widens to the Full detail.

{{keys:merge}}

See [[merge-queue]].

### prq — the PR queue

The queued pull requests on the forge and what blocks each one — the
merge queue's counterpart for a **shared** repo. Hidden until
`[pr_queue] enabled = true`; listing it in `[panel] sections` while disabled
shows a one-line off banner with no live keys.
Enter widens to the Full detail.

{{keys:prq}}

The CLI equivalents are `thegn pr queue …`. See [[pr-queue]].

`c` clears the queue after a second press. The `h` key invokes the configured
handoff for a selected queued PR.

### issues — the repo's tracker

Issues from the configured `[issues]` providers for this repo. Before the
first load, the list says "loading…"; a failed read names the error instead
of appearing empty. A Busy tracker refresh is retried.

When issue numbers are shared across tracker accounts, each row shows its
account in parentheses, including in My Work and the palette. If a tracker
listing stops early, an amber `partial results: <accounts> — ...` line names
the accounts and says whether the last complete list, partial list or cached
rows are shown. A list that only reached `[issues] max_issues` is not partial:
it refreshes normally and issue automations still fire.
Notifications for a shared issue number name the account, and overdue notices
for two accounts stay separate. With
`[issues] move_on_merge` enabled, a linked issue that cannot move to Done when
its PR merges raises an `automation_failed` inbox notification with the error
redacted; the same issue and error are reported once.

The list is scoped to one team by default: the team of the issue linked to
the active worktree, else the team with the most issues. The scope shows in
the header (`[team THE]`) and `T` cycles each team, then all teams. A
blocked issue is marked with a red `⊘` in the list at every width. A
configured Linear `team_id` already limits what is fetched. `↵` opens a
detail page for the issue: state, assignee, labels, priority, project,
blockers and link, with the description and comments rendered as light
markdown. The page shows the cached fields at once and fetches the full
issue from the tracker; a failed fetch says so and keeps the cached fields.
`↵` again returns to the list, and while the page is open `l`, `o` and `b`
act on that issue. `l` asks for confirmation before linking an issue and shows
its target path, tracker account, and any warning about an account or team with
no link history in this repository. Team history is kept separate by tracker
account. The main worktree is identified in the prompt. Issue detail shows the
stored link account and time, including legacy unscoped links. Press `l` on a
link from a different account to confirm replacement; `l` on the matching link
removes it (`◈` marks linked rows). `o` opens the issue in the browser.

`s` starts work on the selected issue (also from My Work issue rows). When the
issue already has a linked worktree that is open or registered, `s` focuses it.
Otherwise it creates a worktree in the background, opens and focuses its tab,
and links the issue to it (the link survives a restart). The branch comes from
`[issues.start] session_name_template` (default `{identifier}-{slug}`, tokens
`{identifier}`, `{slug}` and `{provider}`): it is lowercased, reduced to
letters, digits and dashes, capped at 48 characters, given the usual
`branch_prefix`, and suffixed `-1`, `-2`, … when the name is taken. No agent is
launched by default. With `[issues.start] auto_launch_agent = true` the first
configured `[[agents]]` entry runs as the new tab's pane with the issue's
title, body and URL in `THEGN_ISSUE_*` and its task in `THEGN_PROMPT`, each
bounded in size; with no agent configured the tab opens with a shell and the
status line says so. With `auto_create_worktree = false`, `s` only focuses a
linked worktree and otherwise says to branch one with `b`. A failed creation is
reported like any other worktree creation. `b` (branch, no agent) and agent
dispatch keep working as before.

{{keys:issues}}

### problems — diagnostics

Compiler/linter/test diagnostics, collected from two sources: parsed
output of tasks you run in **jobs**, and language-server pushes for the
files you touch. Only the active worktree's diagnostics are shown — other
projects' problems never bleed in. `↵` opens the editor at file:line.
The Problems list also shows a warning for each active-worktree language server
backing off after a failed start: `LSP server <name> failed to start (N
failure(s)); retrying in Ns` (`lsp:health`). Rows are bounded by the per-root
server cap and refresh with the model swap; they clear when backoff ends and
the server starts. While a server is starting, backing off or degraded (running
again after earlier failed starts or quick crashes), one Info row also reports
`LSP servers: N running, M starting, K backing off` for the active worktree
root. A `states:` list is optional and bounded: when present, it names server
states (`ready`, `starting`, `degraded(N)`, `backoff(Ns)`) within the available
detail space. The list may be omitted if long registry keys fill the 512-byte
detail limit. The row can also appear without `states:` under host-only
pressure. While the host has at least 48 live or starting language servers,
the row also shows the host-wide count and worktree-root count. It is absent
when every server is ready and the host is below that threshold; expired
backoffs and servers without an installed binary are not counted.

{{keys:problems}}

### jobs and tests

**jobs** runs configured and auto-discovered tasks, each in its own slot;
tests run in a separate slot. `↵` or `r` on a running job asks you to press
again to restart it. `s` stops only the selected job, which is labelled
`stopped`. A job killed after `[limits] test_timeout_secs` is labelled
`timed out after Ns`. While a job is running, its Half and Full detail shows
a `live output` tail of up to the last eight lines, bounded to 16 KiB. When a
finished job exceeded the capture limit, its record keeps the start, a
`[output truncated: N bytes not shown; the end follows]` marker, and the last
16 KiB, so the detail, output pager, and Problems show the real end. Test runs
keep the start only.

{{keys:jobs}}

**tests** is the test-runner view.

`f` reruns every failing test; `R` reruns the whole suite; `O` opens the
last run's output; `/` filters results (Enter commits the filter; Esc clears
it while editing); `u` rediscovers tests. The view also offers file and
package selection, debug launch, editor opening, and output peeking. Enter on a
failure opens its captured source location when one is available; failure text
is never treated as a path.

{{keys:tests}}

### symbols — outline & references

The outline targets the focused editor pane's file when it was opened from
thegn, otherwise a changed file you pick with `f`, otherwise the file
picker. Language server first, tree-sitter fallback. `r` opens references;
Esc returns to the outline. With no language server, references say so, and
remote worktrees say `no language server for remote worktrees`;
`h` reports when hover is off. A language server for a worktree you are not
in that sits unused for 30 minutes is stopped and restarts on next use. When
the worktree's language server is overloaded, outline and hover say
`language server busy` on the status line and references say so in the view;
try again. Esc out of references cancels a references lookup still in flight;
switching worktree cancels outline, references and hover lookups.
A language-server binary that is world-writable, or owned by a user other than
you or root, is refused on Unix. For languages with a tree-sitter grammar, the
outline falls back to the tree-sitter parse when the server cannot start.
The server executable is checked again just before it starts; if it was
replaced, retargeted or had its mode changed, it is refused. Paths that are not
valid UTF-8 round-trip losslessly to and from the language server, so files
with such names get outline, hover and references like any other.

Search for **map**, **repo map**, or **semantic.map** in the command palette to
open the ranked, line-budgeted map for the selected worktree. In map view, `f`
scopes to the selected row's file, `o` returns to all files, `y` copies the
structured JSON result, `Enter` opens the selected entity at its source line,
and `Esc` returns to the per-file outline.

{{keys:symbols}}

## The system tab, section by section

When thegn is attached to a remote service (`--connect` or `THEGN_CONNECT`),
**sandbox** lists the service host's containers and **usage** shows the
service's accounts. Every other system section still shows the machine you
are typing on and carries a dim `seat` label. On a remote service the sandbox
section's stop, restart and logs keys are refused, because they would run
the container engine on your own machine.

### notifications

The inbox. In row mode, `x` marks the row read and `d` **deletes** it. **/** searches
every unread row; a committed filter stays visible. The header counts alert,
unread, low-priority, and shown rows. The inbox retains every unread row and
the newest 50 read rows. Read rows older than 30 days are deleted from the
state database. Unread `process_failed`, `agent_failed`, and `test_failed`
rows older than seven days are marked read, then deleted after 30 days; other
unread rows are retained. At Half width the highlighted row shows its whole
message; Full width puts it in the detail column.
At the next background maintenance round, read rows for a removed worktree
are deleted regardless of age; unread rows for other notification kinds are retained.

{{keys:notifications}}

Enter jumps to the row's worktree or section and marks it read; `space`
expands the whole message in place. **o** opens an HTTP(S) source link.
`a` clears the inbox and acknowledges live "needs you" signals. It asks
for confirmation. With a non-empty filter, a menu offers "only the N
filtered" first and "all in scope" second; with no filter it stays a plain
confirm. `g` toggles scope between
this repo and every worktree. The popup's `a` also asks for confirmation;
see [[bars]].

Additional keys: **A** shows read rows · **/** searches the inbox.

An agent's `OSC 9` / `OSC 777` "I need you" is not a row here: it is live
state, shown as the sidebar dot and the `✋` chip and cleared when you
answer, unless you turn on `[notifications] agent_attention_inbox` for an
audit trail (one current row per session, not one per turn).

### logs

The live thegn log stream, scoped to this worktree + host-global lines by
default. `/` filters by text (Esc clears), `l` cycles the minimum level,
`y` copies the highlighted line and **Y** every visible line, `a` toggles
tail-follow, `g` widens to every worktree, and `w` exports visible lines
to a file. Moving up in the rows pauses tail-follow; `a` resumes it. Rows
show `HH:MM:SS` below Full width, and Half adds the target and worktree.
Copies go to the system clipboard and via OSC 52; a failed system copy is
reported. The summary counts the live stream.
Requires logging to be on (`THEGN_LOG`, or `[log] file = true`).

{{keys:logs}}

### sandbox, hosts, environments

**sandbox** shows the focused worktree's sandbox state. Containers not
proven to belong to this profile are listed read-only: ownership requires
this profile's expected name (or its recognized `-tgvpn`/`-tgagent`
companion) for a known worktree, on that worktree's launch backend.
A user's `thegn-foo`, another profile's container, or the same name in the
other Podman store is foreign; a new container may appear foreign until the
next refresh. `s` and `r` are refused with a status for foreign containers,
while `l` still opens their logs. Actions on owned containers ask first.
`g` scopes the full table too; Half-width `g` rows are selectable.
When sandboxing is off, a one-line banner says so. See [[sandboxing]]. **hosts** manages `[host.*]`
machines: `n` adds one, `p` provisions, `r` re-probes, `m` opens the
action menu (which holds removal), `c` allows thegn to install a container
runtime, `x` forgets cached state. The selected host expands to show its
address (and jump host), OS, architecture and runtime once probed, whether
it was reached and when it was last probed, its provisioning state with a
one-line reason and the next key to press, what uses it (envs bound with
`host = "<name>"` and the `[jobs]` runner), its base image, and install
consent in plain words. Consent `never (config)` means the host's config
sets `install_runtime = "never"`: thegn will never install a runtime there,
and `c` cannot override it; install one yourself or change the setting to
`"ask"`. Long values wrap under their label. See also `thegn host status`. **environments** lists `[env.*]`: `↵` (re)binds the
env to this worktree. If placement changes, it asks first; new panes move
to the new placement while running panes stay where they are. A same-placement
bind is immediate. `t` tests provider env tokens only, `n` adds, `x` removes
(confirmed).
The environment currently bound to the worktree carries a visible bound marker.
At Half and Full width, the highlighted environment's detail shows its
placement, host, target, data, sandbox, failover, and provider token variable
with a present or missing status. It never shows the token value.

At Full width, hosts shows the host list beside the highlighted host's
details, including its SSH/reach target.

{{keys:sandbox}}

{{keys:hosts}}

{{keys:environments}}

### share, forward, media, telemetry, keys

**share** and **forward** list the worktree's tunnels and port forwards
(`↵` copy · `o` browser · share's `x` stops). In **share**, `n` starts a
share; in **forward**, `n` watches a port, `a` adds a forward, and `x` removes
a forward — see
[[share-and-forward]].
**media** is the docked now-playing view ([[media]]): `Alt-m` and the media
badge focus the same System section. Its Normal/Half/Full widths progressively
show track, controls, and queue/artwork.

{{keys:media}}

Additional keys: **+**/**-** adjust volume · **[**/**]** move chapters · **f**
toggles fullscreen.

{{keys:share}}

{{keys:forward}}

**telemetry** scrolls and shows live stats/loop-profiler data; DISK shows
one row per device with used percent.

{{keys:telemetry}}

**keys** is a cheatsheet with the first chord per action plus panel keys;
rows are grouped by section. Numbered section-jump keys reflect the active
tab's available sections, with no jump row when the tab has none. `/` filters,
and Enter reports where an action is bound. [[keybindings]] has the complete
list.

{{keys:keys}}

### usage — AI-account rate-limit usage

The docked twin of the `Alt-u` AI-usage overlay (see [[ai-usage]]):
accounts listed worst-first, the one nearest a limit at the top. The
width ladder applies — at the resting width one row per account showing
its worst limit, at half width every limit, at full width the identity
facts line plus a legend. `r` re-gathers now instead of waiting out the
poll. On by default; `[usage] enabled = false` turns the feature off
and hides this section. The `[usage] warn_percent` / `crit_percent`
thresholds colour it with the same gauge and overlay.

{{keys:usage}}

## The help tab

**help** shows this documentation in the docked panel. `j`/`k`, `↑`/`↓`,
PgUp/PgDn, `g`/`G`, and the wheel scroll the body. `↵` or `F1` opens the
overlay at the same page and position; the overlay's `o` docks that page at
the same position. The docked page and position persist across restarts.
`Tab` switches panel tabs. No config; the content itself is described in
[[help]].
