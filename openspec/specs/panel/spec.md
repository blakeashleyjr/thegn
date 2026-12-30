# Panel

## Purpose

The right panel is the in-process information surface for the focused worktree and
the developer's broader work. It is organized into switchable tabs and sections
(git changes, PR/CI, issues, jobs, tests, problems, and a cross-repo "My Work"
view), aggregates issues across multiple trackers, and hydrates its data off the
event loop so it never costs idle CPU.

## Requirements

### Requirement: Half-width commit history stays readable

The Git commits view at Half width SHALL use the full panel width for a
single-line-per-commit list containing the short hash, truncated subject,
author and age. The selected commit's changed files and line counts SHALL
render inline beneath the list. At Full width, the existing history and detail
columns SHALL remain available. Commit decorations with multiple refs SHALL
show the first ref and a count of the remaining refs. An empty stash whose
count is already known to be zero MUST NOT show a loading placeholder.

#### Scenario: Read commits at Half width

- **WHEN** the Git commits view is open at Half width
- **THEN** each history row stays on one line with its hash, subject, author and age, and the selected commit's files and line counts appear below

#### Scenario: Empty stash count is known

- **WHEN** the stash list is empty and the known stash count is zero
- **THEN** the view says `no stashes` instead of `loading stashes`

### Requirement: VELOCITY labels its count window

The VELOCITY headline SHALL identify the number of calendar weeks included in
its commit count. Its strip SHALL plot the newest 12 weeks from that fetched
window.

#### Scenario: Commits fall outside the plotted tail

- **WHEN** the fetched window has commits only in weeks older than the newest 12
- **THEN** the headline shows the wider window's count and labels that window,
  while the strip shows the newest 12 weeks

### Requirement: Copy selected commit details to the system clipboard

In the Git commits view, `y` SHALL copy the selected commit SHA values to the
system clipboard and `Y` SHALL copy their subjects, preserving display order
and separating multiple values with newlines. These actions SHALL use the
system clipboard path and remain distinct from `C`, which stores commits in
the internal cherry-pick clipboard.

#### Scenario: Copy selected commit subjects

- **WHEN** the user presses `Y` with one or more commits selected
- **THEN** their subjects are copied to the system clipboard in display order

### Requirement: Page older commits from a pinned history tip

The Git Commits view SHALL load history in bounded pages. Each older page
SHALL be read from the starting tip and appended in order without duplicate
commits. A page result SHALL be discarded when its worktree, selected ref,
starting tip, or append position no longer matches the current list.

#### Scenario: Load older commits

- **WHEN** the user requests older commits from a history with more than 80
  entries
- **THEN** the next bounded page appears after the current rows without
  duplicates

#### Scenario: Ref changes while an older page is loading

- **WHEN** the selected ref changes before an older page returns
- **THEN** the page from the previous ref is discarded

### Requirement: Commit author metadata can be amended independently

The Git commits view SHALL let a user change the author identity and author
timestamp independently for HEAD or an eligible older commit. The rewrite SHALL
target the selected commit by its exact object id and preserve its message, tree,
and unrelated staged changes. Invalid identity or timestamp input MUST fail
before repository mutation.

#### Scenario: Update metadata on an older commit with a duplicate subject

- **WHEN** the user edits author metadata for one of two commits with the same subject
- **THEN** the selected commit's author metadata changes while its message and tree are preserved,
  and later commits are replayed
- **AND** staged changes remain staged and outside the rewritten commit

#### Scenario: Reject a malformed author timestamp

- **WHEN** the user submits an invalid author timestamp
- **THEN** the rewrite is rejected before the commit or worktree changes

### Requirement: Tabbed panel with switchable sections

The right panel SHALL present switchable tabs (e.g. Git / Work / System) each containing sections, and switching a tab or section MUST NOT recompute chrome geometry.

For cursor-windowed section lists, row navigation SHALL advance through the
complete actionable list, and rendering SHALL keep the selected item in view.
The selected item may move beyond the currently visible rows as the user
navigates.

#### Scenario: Switch panel tab

- **WHEN** the user switches the panel tab
- **THEN** the panel renders that tab's sections without resizing the panel or
  other chrome

### Requirement: Ambient Pipeline section with lane-scoped expansions

The Work tab SHALL include a `pipeline` section that renders the dispatch
roster through the shared `monitor_pipeline::ordered_rows` model and uses the
sidebar's lane identity. Normal width SHALL show lane and stage counts with a
waiting-human cue; Half width SHALL list lanes with their active row, age, and
stage; Full width SHALL show lane rows, worktrees, artifact pointers, verdicts,
and composed My Work, merge queue, CI, and tasks sections. The section SHALL
remain a read-only view and SHALL NOT start, advance, stop, enforce
concurrency, or time out pipeline rows.

Selecting a lane SHALL scope available worktree-linked rows to that lane, and
clearing the selection SHALL restore the repository view. Selection SHALL be
reconciled against the latest fresh roster, while a failed sample SHALL retain
the last-known selection and rows. A closed Pipeline section SHALL add no
sampling demand; while open, it SHALL share the board's fenced sampler and
cadence. Roster changes SHALL use the existing full chrome recomposition path.
This accepts that cost because roster changes occur at agent or human pace,
while preserving the existing render-decision work shape for unchanged samples.
The one-open-section accordion invariant SHALL remain unchanged.
Configured task runs do not carry a lane or worktree identity, so the lane-
scoped tasks body SHALL state that no task run is linked to the selected lane
rather than showing unrelated repository-wide run state.

#### Scenario: Read the pipeline without opening an overlay

- **WHEN** the Pipeline section is open and the board overlay is closed
- **THEN** the panel shows its width-specific lane view and samples through the
  existing roster fence

#### Scenario: Select and clear a lane

- **WHEN** the operator selects a lane in the Pipeline section
- **THEN** Full width composes the available work sections using that lane's
  worktree scope
- **AND** selecting it again or choosing clear scope restores repo-scoped rows

#### Scenario: Selected lane vanishes from a fresh roster

- **WHEN** a fresh roster removes the selected lane
- **THEN** the selection is cleared and the Pipeline section safely renders the
  remaining lanes

#### Scenario: Roster sample fails

- **WHEN** a roster sample fails while a lane is selected
- **THEN** the last-known rows and selection remain visible with stale status

### Requirement: Telemetry marks unavailable CPU readings

The Telemetry section SHALL render an unavailable CPU percentage as `—` in
Half and Full views, rather than presenting it as a measured zero.

#### Scenario: Memory arrives before CPU

- **WHEN** memory statistics are present and the CPU percentage is unavailable
- **THEN** Half and Full telemetry views show `—` for CPU

### Requirement: Panel summaries and list windows preserve actionable state

Change summaries SHALL identify binary-only changes as `bin` instead of
reporting zero added and deleted lines. When panel height limits an overflowing
list, the selected actionable row SHALL remain visible whenever a body row is
available, and spare rows SHALL identify hidden rows above or below; an
expandable accordion overflow indicator SHALL retain its expand hit target.
The Full-width Files detail and stash regions SHALL stay within their allocated
row budgets; the Files detail SHALL keep its `enter to stage lines` hint visible
when a file is selected. Commit file summaries SHALL display decoded Git-quoted
paths.

#### Scenario: Binary-only change summary

- **WHEN** a change contains binary content and has no text line counts
- **THEN** its summary shows `bin` and does not show `+0` or `−0`

#### Scenario: Selected row remains visible in a one-row window

- **WHEN** an overflowing panel list has one body row and the cursor selects a
  row outside the initially visible range
- **THEN** that selected row remains visible within the panel height limit

#### Scenario: Accordion overflow is above the selected final row

- **WHEN** an overflowing accordion list has a spare body row and its final
  item is selected
- **THEN** the spare row identifies hidden rows above and carries the expand
  action

#### Scenario: Full-width Files detail fits its region

- **WHEN** the selected file has more hunk rows than the Full-width detail region can show
- **THEN** the detail shows only rows that fit and keeps `enter to stage lines` visible

#### Scenario: Commit path requires Git quoting

- **WHEN** a changed path contains characters Git quotes in its patch output
- **THEN** the commit file summary displays the decoded path

### Requirement: Sandbox state stays visible at every panel width

The Sandbox section SHALL show the active worktree's pinned isolation profile
and any startup orphan-container cleanup notice at Normal, Half, and Full
widths.

#### Scenario: Widen the Sandbox section

- **WHEN** the Sandbox section has a pinned profile and a startup orphan cleanup
  notice, and the panel is Full width
- **THEN** it shows both pieces of state alongside the container and timeline
  view

#### Scenario: Navigate beyond the visible rows of a long list

- **WHEN** the selected item in a long section list is below the currently
  visible rows
- **THEN** `j` and `k` can advance to that item and the panel renders it in view

### Requirement: Plain terminal contexts omit Git noise

Hydration SHALL classify a local cwd outside a Git work tree as NotARepo on a
blocking worker and cache that classification per cwd. In that context, the
panel SHALL omit Git sections and the Git tab, fall back from an active Git tab
to Work, and use `[panel] plain_terminal` (`hidden`, `collapsed`, or `shown`)
for its initial visibility. An explicit visibility toggle SHALL be remembered
for that cwd. A Git read failure inside a work tree SHALL remain visibly
unavailable. Repositories with an unborn HEAD SHALL still be classified as
repositories.

#### Scenario: Open a plain terminal

- **WHEN** a panel is hydrated for a cwd outside every Git work tree
- **THEN** it contains no Git unavailable rows and the Git tab is absent
- **AND** an active Git selection falls back to Work

#### Scenario: Git reads fail in a repository

- **WHEN** a Git read fails for a cwd with Git metadata
- **THEN** the affected panel data remains marked unavailable

### Requirement: Worktree branch observations distinguish unborn HEADs

Local Git-backed branch reads SHALL report no branch for an unborn HEAD, matching
the CLI backend. Cheap hydration observations SHALL preserve that absence rather
than presenting the symbolic unborn target as a checked-out branch. Branch-list
cache writes SHALL be rejected when a ref invalidation occurred after the fetch
began, and bounded HEAD-read caches SHALL retain live entries when they reach
capacity. When a fixed-order scan exceeds cache capacity, new misses SHALL NOT
evict live observations that the scan has not reached yet, so a repeated scan
reuses entries within their TTL.

#### Scenario: Hydrate a repository before its first commit

- **WHEN** a registered worktree has an unborn HEAD
- **THEN** its branch observation is unavailable or unborn, never the symbolic
  target as a verified branch

#### Scenario: A ref moves during a branch-list fetch

- **WHEN** ref invalidation occurs after a branch-list fetch starts and before
  it completes
- **THEN** the stale fetch result does not repopulate the shared branch cache

### Requirement: Rollback discard is selection-aware and bound to its worktree

The rollback modal SHALL list the active worktree's non-conflicted changes,
discard marked rows on Enter, and use the cursor row when nothing is marked.
It SHALL identify rows that will be deleted, including staged-new files whose
display status is projected to `M`. Confirmation SHALL be rejected if the
active worktree changed after the modal opened or if the terminal is below the
minimum size at which the modal is rendered.

#### Scenario: Confirm with no marks

- **WHEN** the user opens rollback and presses Enter without marking a row
- **THEN** the cursor row is discarded and the modal's selection and delete counts include it

#### Scenario: Staged-new file has later edits

- **WHEN** a staged-new file is edited again and appears with porcelain status `AM`
- **THEN** rollback keeps the display glyph `M` and warns that discarding deletes the file

#### Scenario: Worktree changes while rollback is open

- **WHEN** a sidebar action activates another worktree before the user confirms
- **THEN** rollback discards no files and asks the user to reopen it for the active worktree

#### Scenario: Terminal shrinks below the modal minimum

- **WHEN** the terminal is resized below its minimum dimensions while rollback is open
- **THEN** pressing Enter does not enqueue a discard

#### Scenario: Rollback batch fails part-way

- **WHEN** a rollback batch discards earlier paths and then a later path fails
- **THEN** the error reports how many files were already rolled back and the failing path
- **AND** the operation stops on the failing path and leaves later paths untouched

### Requirement: Refused untracked line staging preserves index and worktree state

Partial line staging of an untracked file SHALL validate the worktree against
the preview and then enter the selected lines in the index with a single
cached apply that refuses an existing entry. A refused stage SHALL leave the
index exactly as it was before the attempt, including an unborn branch and a
staged deletion, and SHALL leave the worktree contents untouched.

#### Scenario: Untracked file changes after its preview

- **WHEN** an untracked file's content changes after its preview is captured and the stale stage runs
- **THEN** the operation refuses and preserves the edited worktree file without adding an index entry

#### Scenario: Untracked file is staged after its preview

- **WHEN** another writer stages the file after its untracked preview is captured and the stale stage runs
- **THEN** the operation refuses and preserves the staged blob and worktree contents

#### Scenario: Refused staging on an unborn branch or staged deletion

- **WHEN** untracked line staging is refused in a repository with an unborn HEAD or a staged deletion of the same path
- **THEN** the pre-existing index absence is preserved, so the unborn index stays empty and the staged deletion remains staged

### Requirement: Key references do not displace panel content

The PANE KEYS and LAYOUT KEYS reference blocks SHALL render only when the panel
has no substantive content or the Help tab is active.

#### Scenario: A content section is visible on a short terminal

- **WHEN** the panel shows a real section and the terminal has spare rows
- **THEN** key-reference blocks do not occupy those rows

### Requirement: Panel section jump keys match available sections

The panel keys reference SHALL list only section-jump chords that are valid for
the active tab. It SHALL omit the jump row when the active tab has no sections
and show `1` when it has exactly one section.

#### Scenario: Active tab has no or one section

- **WHEN** the user opens the panel keys reference on a tab with zero or one section
- **THEN** no jump row appears for zero sections and the row shows `1` for one section

### Requirement: Full Keys keeps group order and resolves every row

The Full Keys cheatsheet SHALL split its key groups across two columns without reordering them, so reading the left column then the right column yields the groups in their declared order. Pressing `↵` on a row in either column SHALL resolve that row's binding, not only rows in the left column.

#### Scenario: Groups spill into the right column

- **WHEN** the groups `a`, `b` and `c` do not fit in one column and `b` is long
- **THEN** the left column holds `a` and the right column holds `b` then `c`, never `a, c | b`

#### Scenario: Enter on a right-column key

- **WHEN** the cursor is on a key that renders in the right column and the user presses `↵`
- **THEN** the panel shows where that key is bound

### Requirement: Issues aggregate across multiple trackers

The panel SHALL aggregate issues from all active tracker providers (the `IssueRouter` fans out and concatenates), and a failing provider MUST contribute an empty result rather than breaking the others.

#### Scenario: Two trackers configured

- **WHEN** two issue providers are active and one errors
- **THEN** the Issues section still shows the working provider's issues and logs
  the failure

### Requirement: Issues list is team-scoped and opens a detail page

When the loaded issues span more than one team key (`THE` in `THE-12`), the Issues section SHALL show one team by default (the team of the issue linked to the active worktree, else the team with the most issues), MUST show the scope in the list, and `T` SHALL cycle each team and then all teams. `↵` SHALL open a detail page for the cursor issue that fetches the full issue from the tracker off the loop and shows its state, assignee, labels, priority, project, link, description and comments; linking the issue to the worktree MUST be its own key (`l`).

#### Scenario: Another team's issues are hidden by default

- **WHEN** the tracker returns issues from teams `THE` and another team, with more `THE` issues and no linked issue
- **THEN** the Issues section lists only the `THE` issues and labels the scope `[team THE]`

#### Scenario: Filters hide every loaded issue

- **WHEN** the tracker returned issues but the team or project filter leaves none visible
- **THEN** the Issues section says no issues match the current filters, not that there are no open issues, in every list width

#### Scenario: Tracker is genuinely empty

- **WHEN** the tracker loaded successfully and returned no issues
- **THEN** the Issues section says there are no open issues

#### Scenario: Enter opens the fetched issue

- **WHEN** the user presses `↵` on an issue row
- **THEN** the panel shows the issue's cached fields at once, fetches the full issue off-loop, and shows its comments when the fetch lands, or says the fetch failed and keeps the cached fields

#### Scenario: Blocked issues are marked in every list width

- **WHEN** an issue has one or more blockers
- **THEN** Normal, Half, and Full list rows show `⊘` in red

### Requirement: Cross-repo "My Work" surface

The panel SHALL provide a cross-repo `Mine` section listing actionable work (assigned issues, review-requested PRs, high-priority unread notifications). Enter MUST jump to a linked worktree; when none is linked, it MUST open the in-app PR view for a same-repo PR, otherwise open the browser when the row has a URL. Pressing `b` on an issue row MUST branch from that issue when a local checkout is available.
When branch names provide issue evidence, the complete issue key SHALL be
bounded by the start or `/` or `-` on the left and by the end or `/` or `-` on
the right.

#### Scenario: Row links to an existing worktree

- **WHEN** the user selects a My Work row whose issue is linked to a worktree
- **THEN** the session switches to that worktree

#### Scenario: Enter opens an unlinked row

- **WHEN** the selected row has no linked worktree
- **THEN** Enter opens the in-app PR view for a same-repo PR, otherwise opens
  the browser when the row has a URL

#### Scenario: `b` branches an issue row

- **WHEN** the selected row is an issue and a local checkout is available
- **THEN** pressing `b` branches from that issue

#### Scenario: Branch issue evidence respects key boundaries

- **WHEN** a branch contains a longer key before a later complete issue key,
  or contains the key only inside another segment's text
- **THEN** the complete key matches while the embedded key does not

### Requirement: Panel data hydrates off the event loop

Panel data refresh SHALL run off the loop (background worker → channel →
`TerminalWaker` pulse) with no polling timeout, preserving the ~0% idle
invariant. Git hunk and submodule preview jobs SHALL share a small global
concurrency bound, coalesce repeated submodule scans to one active and one
pending request per worktree generation, and discard results whose worktree,
generation, operation, or path ownership is no longer current.
Panel hunk, submodule preview, and submodule scan reads for a provider-backed
worktree SHALL use that worktree's registered bridge authority and exact
provider workdir. They SHALL carry typed outcomes and a shared cancellation
signal; a canceled provider read SHALL complete only after the bridge confirms
process-tree cleanup. Providers without the acknowledged cancellable bridge
read SHALL report unavailable, and SSH command-prefix reads SHALL remain
unavailable.

#### Scenario: Background refresh

- **WHEN** panel data is refreshed
- **THEN** the work runs off-loop and wakes the loop only when new data is ready

#### Scenario: Refresh leaves the panel unchanged

- **WHEN** a refresh returns the same panel data while task runs, logs, diagnostics, symbols, a repo map, or now-playing media are present
- **THEN** those entries are kept and the refresh causes no repaint and no hunk preview refetch

#### Scenario: Read panel Git data in a provider worktree

- **WHEN** a provider worktree has a connected bridge that supports acknowledged cancellable reads
- **THEN** hunk, submodule preview, and submodule scan commands run through that authority at its recorded workdir
- **AND** cancellation does not complete until the bridge acknowledges process cleanup

### Requirement: Rollback confirms current change state

The rollback window SHALL mark untracked files and index-added files with
subsequent worktree edits as deletions. When an accepted panel hydration changes
a listed file's stage or deletion behavior, the rollback window SHALL remove
that stale row and its selection before confirm. A selection with no surviving
rows SHALL produce no confirmation payload. The window SHALL remain bound to
the worktree where it opened and SHALL not confirm after the active worktree
changes. Refresh reconciliation SHALL preserve row identity by path and stage.

#### Scenario: Added then modified file is marked for deletion

- **WHEN** a file is staged as new and then edited before opening rollback
- **THEN** the rollback window marks it `(delete)` even though its displayed
  status is `M`

#### Scenario: File changes stage while rollback is open

- **WHEN** a listed file's stage changes while the rollback window is open
- **THEN** the stale row is removed from the window and cannot be discarded by
  confirming that old selection

### Requirement: Content tabs with in-panel preview and auto-expand

The panel SHALL expose content tabs (e.g. DIFF, FILES, PR, CHECKS, TESTS) and render file/diff previews in-panel (syntect highlighting, no pager subprocess); drilling into a diff or preview MAY auto-expand the panel and MUST retract it on exit.

#### Scenario: Open a file preview in-panel

- **WHEN** the user opens a file from the FILES tab
- **THEN** it renders in the panel via in-process highlighting, without spawning a
  pager subprocess

#### Scenario: Diff file boundaries and prefixless blank context

- **WHEN** a multi-file unified diff has a prefixless blank context line at the
  end of one hunk
- **THEN** the line remains an aligned blank row with both side line numbers
  advanced, only added and removed lines count as edits, and the next file's
  headers remain unhighlighted metadata

#### Scenario: Auto-expand on drill

- **WHEN** the user drills into a diff or preview
- **THEN** the panel widens for reading and retracts when the user exits the
  drilled view

### Requirement: Full in-app PR workflow view

The panel SHALL open a full-screen PR view when the user activates (Enter) the
`PR` section for a worktree that has a pull request, so the complete review
workflow happens inside `thegn` without a browser. The view MUST present the
PR's checks, conversation (comments + submitted reviews + review threads), and
unified diff, and MUST let the user act on the PR — merge, approve,
request-changes / comment reviews (each with a body), post a PR-level comment,
reply to a review thread, re-run failed checks, and post an inline review
comment anchored to a diff line. Opening the PR in the browser MUST remain
available (`o`) as an escape hatch.

#### Scenario: Open PRs from the home checkout

- **WHEN** the user views Open PRs from a home checkout and a PR branch has an
  available linked worktree in that repository
- **THEN** the PR row shows the linked marker (`◈`) and Enter or `w` jumps to
  that worktree
- **WHEN** no matching linked checkout is available, including when its
  registry row records a deleted checkout
- **THEN** the row has no linked marker, Enter opens the read-only PR view, and
  `w` can create a worktree from the home checkout

The Files tab MUST render each expanded file's review threads inline at their
exact rendered new-side anchor lines. Unresolved threads MUST render by default;
resolved threads MUST be available through a view-local toggle. Missing,
outdated, deleted-side, and general feedback MUST remain visible in explicitly
unanchored buckets rather than being guessed onto a line or silently dropped.
Thread rows MUST be selectable for navigation, reply, IDE location, and agent
handoff. Files and panel review summaries MUST expose unresolved counts.
Git-quoted diff paths SHALL decode valid UTF-8 exactly. A pathname whose bytes
are not valid UTF-8 MUST remain distinct from every other pathname and MUST NOT
be coerced onto a replacement-character spelling that could name another file
or become an actionable file path. Cached PR diffs SHALL apply the same checked
line-number advancement as freshly parsed diffs, so malformed headers and
counters past the `u64` limit carry no anchors rather than wrapped values.

All GitHub writes MUST run off the event loop and, on completion, MUST trigger a
PR refresh that re-hydrates the panel cache and re-fetches the open view's data
so newly-posted comments/reviews become visible. The view's diff, conversation,
and complete identity-bearing review snapshot MUST load off the loop. A total
refresh failure that supplies no new conversation or diff MUST preserve the last
matching complete snapshot and render an honest stale/loading/unsupported status.
When a partial delivery supplies a newly fetched conversation or diff but no
matching complete review snapshot (including when the fetch has no matching
cache entry), the view MUST discard its previous snapshot so Files and handoff
cannot present feedback that no longer matches the visible data.

#### Scenario: Enter opens the PR view

- **WHEN** the `PR` section is focused for a worktree whose branch has an open PR and the user presses Enter
- **THEN** a full-screen PR view opens showing Overview / Checks / Conversation / Files tabs, and its review data loads asynchronously

#### Scenario: Post a comment from inside the app

- **WHEN** the user opens the composer in the PR view, types a body, and submits
- **THEN** the comment is posted via the forge seam off the loop, and after it lands the view re-fetches so the new comment appears

#### Scenario: Composer preserves pasted lines and keeps the active line visible

- **WHEN** the user pastes line breaks into the composer and continues typing in a draft taller than the composer viewport
- **THEN** the line breaks survive submission, and the active line and caret remain visible

#### Scenario: Inline line comment

- **WHEN** the user expands a file in the Files tab, selects an added/context line, opens the composer, and submits a body
- **THEN** an inline review comment is posted on that new-side line, anchored to the PR head commit SHA

#### Scenario: A thread appears under its exact diff line

- **WHEN** an unresolved thread's path and line match a rendered new-side line in an expanded PR file
- **THEN** the thread renders directly beneath that line and its selectable row can reply, open the location, or be handed off

#### Scenario: Unanchored feedback is not dropped

- **WHEN** a thread is outdated, has a deleted/missing line, names an absent path, or has no path
- **THEN** it remains visible in an explicitly unanchored bucket and is never attached to a guessed line

#### Scenario: Non-UTF-8 diff paths remain distinct

- **WHEN** a PR diff contains distinct Git-quoted pathnames whose bytes are not valid UTF-8
- **THEN** each parsed pathname remains distinct and cannot be acted on as another file's path

#### Scenario: Legacy cached overflow anchors are cleared

- **WHEN** a cached PR diff holds wrapped line anchors after a counter reaches the `u64` limit
- **THEN** loading the snapshot clears those post-overflow anchors while keeping later hunks usable

#### Scenario: Resolved threads stay out of the way

- **WHEN** the resolved toggle is off
- **THEN** resolved thread bodies are hidden, and enabling the toggle renders them marked as resolved

#### Scenario: A total refresh failure preserves a matching snapshot

- **WHEN** a refresh fails without supplying a new conversation or diff after a complete matching snapshot loaded
- **THEN** the matching snapshot remains visible with an honest status

#### Scenario: Partial refresh has no matching cached review

- **WHEN** the conversation fetch succeeds, the diff fetch fails, and no matching complete review snapshot is available
- **THEN** the newly fetched conversation may remain visible, the prior review snapshot is cleared, and handoff reports `review feedback is still loading`

#### Scenario: Browser escape hatch preserved

- **WHEN** the user presses `o` on the `PR` section or in the PR view
- **THEN** the PR opens in the system browser

### Requirement: Submodule changes render as pointer moves

Changes and drilled diffs SHALL identify submodules separately from files and
show old/new gitlink pointers plus forward, rewind, diverged, or unknown
direction. A bounded local commit summary MAY enrich the move when the objects
exist; absence SHALL degrade to pointers without fetching. Git numstat `-/-`
MUST NOT render as a zero-line edit.

#### Scenario: Offline pointer move stays useful

- **WHEN** the new gitlink object is unavailable locally
- **THEN** the panel shows old and new pointers and no network operation occurs

#### Scenario: Submodule paths with spaces remain intact

- **WHEN** recursive submodule status reports a path containing spaces
- **THEN** the panel retains the full path while ignoring optional describe metadata

### Requirement: Panel staging treats gitlinks atomically

The staging UI SHALL offer whole-entry stage/unstage/restore for a submodule
and MUST NOT offer or submit a partial line patch.

#### Scenario: Whole-entry stage

- **WHEN** the user stages a submodule row
- **THEN** the recorded gitlink is staged atomically

### Requirement: Compact test failures retain typed source locations

The compact Tests snapshot SHALL retain a failing test's optional typed source
location separately from its display text. Enter SHALL open only a captured
source location; failure messages SHALL remain display text.

#### Scenario: A failure message resembles a file location

- **WHEN** a location-less failure message ends in `:3` and the user presses Enter
- **THEN** the editor is not opened from that message

#### Scenario: A source path ends in whitespace

- **WHEN** the selected failure has a captured source path ending in whitespace
- **THEN** Enter opens that exact path at its captured line

### Requirement: Staging rows preserve meaningful whitespace

Staging and custom-patch rows SHALL make tabs and literal carriage returns
visible so whitespace-only edits remain distinguishable. Ordinary CRLF
carriage returns SHALL stay hidden in the display, and rendered indicators
MUST NOT alter the raw patch text used for apply.

#### Scenario: A recipe tab changes to spaces

- **WHEN** a staged diff replaces a leading tab with spaces
- **THEN** the tab is shown with a visible marker and the spaces remain spaces

#### Scenario: An unterminated line contains a carriage return

- **WHEN** a diff row ending in a literal carriage return is followed by a no-newline marker
- **THEN** the row shows a visible carriage-return marker while ordinary CRLF rows omit it

### Requirement: Full-screen diffs separate local changes from PR-head feedback

The full-screen diff SHALL retain **Worktree** as its default source with local
and staging semantics unchanged. When a complete identity-matching review
snapshot is available, it SHALL offer an explicit **PR review** source that uses
the PR-head diff and renders exact inline threads plus outdated/general and
top-level feedback. Review feedback SHALL NOT be attached to local uncommitted
lines. Missing, stale, loading, and unsupported snapshots SHALL be labeled.

#### Scenario: The reviewer switches to PR review

- **WHEN** a matching complete review snapshot is available and the user switches the full-screen diff source
- **THEN** the view renders the PR-head diff with its anchored and unanchored review feedback

#### Scenario: The local worktree has drifted

- **WHEN** local uncommitted lines differ from the PR head
- **THEN** Worktree mode remains feedback-free and PR comments appear only in the separately labeled PR-review source

### Requirement: Compare the working tree with the selected branch

The Branches section SHALL let the user open the full-screen read-only diff
viewer against the selected branch ref. The comparison SHALL include tracked
staged and unstaged changes and SHALL leave the index unchanged.

#### Scenario: Compare against a selected ref with staged and unstaged changes

- **WHEN** the user selects a branch and opens its working-tree comparison
- **THEN** the diff is based on that branch ref and includes both staged and
  unstaged tracked changes
- **AND** the index remains unchanged

#### Scenario: Trailing diff whitespace is preserved

- **WHEN** a working-tree comparison hunk ends in a blank context line or a
  final added line with trailing whitespace
- **THEN** the parsed diff keeps that final line and its whitespace

### Requirement: Review feedback can be handed to the active worktree's agent

From a selected review-thread row in the PR view, `p` SHALL format that thread
and `P` SHALL format all unresolved feedback with PR identity, location, diff
hunks, and comments only when a complete matching review snapshot is available.
When no such snapshot is available, `p` and `P` SHALL report `review feedback is
still loading` and MUST NOT open a confirmation prompt or dispatch a handoff. A
recognized live agent pane in the active worktree SHALL
receive one bounded sanitized bracketed paste without a trailing newline, move
focus to that pane, and wait for human submission. The action SHALL NOT target a
focused arbitrary pane or another worktree.

With no live target, a configured headless agent/command SHALL require explicit
confirmation and dispatch the same selected or all-unresolved feedback through
the existing off-loop `PrReview` runner and sandbox/isolation-floor policy. With
no target, or on a fail-closed isolation-floor miss, the action SHALL report why
and do nothing. Remote text entering a PTY SHALL have terminal controls stripped
and embedded 7-bit or 8-bit bracketed-paste terminators neutralized. Text from
comments, submitted reviews, and diff hunks, whether sent to a live pane or a
headless agent, SHALL have shared `is_format` format controls removed, with
U+2028 LINE SEPARATOR and U+2029 PARAGRAPH SEPARATOR visibly replaced by U+FFFD
rather than silently dropped. Sanitization SHALL run before data-frame tag
defanging so no invisible format control can hide a frame tag from the defang
scan. Review metadata such as paths SHALL use the shared single-line terminal
text policy; ordinary line breaks in framed comment and diff bodies SHALL remain
readable. Feedback SHALL be bounded to 32 KiB of UTF-8 bytes, report both
aggregate and per-field clipping with a truncation marker, and close any open
data frames before that marker.

#### Scenario: Selected thread is pasted to a live agent

- **WHEN** the user presses `p` on a thread and a recognized agent pane exists in the active worktree
- **THEN** only that bounded thread prompt is pasted without a trailing newline and the pane waits for the user to submit

#### Scenario: All unresolved feedback is dispatched headlessly

- **WHEN** the user presses `P` with no live pane, a headless target resolves, and the user confirms
- **THEN** all unresolved feedback is dispatched off-loop as a `PrReview` task under the resolved isolation-floor policy

#### Scenario: No safe target exists

- **WHEN** neither target resolves or the headless isolation floor fails closed
- **THEN** status explains the missing or unsafe target and no agent launches

#### Scenario: Hostile remote text enters a live paste

- **WHEN** a comment contains terminal controls or an embedded bracketed-paste terminator
- **THEN** the controls are stripped and the marker is neutralized before one non-submitting paste is written

#### Scenario: Invisible format controls are stripped from hostile feedback

- **WHEN** a comment, submitted-review, or diff-hunk body contains Unicode tag
  characters, bidi overrides, zero-width characters, or U+2028/U+2029, including
  a frame tag split by an invisible character
- **THEN** the shared `is_format` controls are removed, U+2028/U+2029 are
  replaced visibly with U+FFFD, and data-frame tags are defanged after
  sanitization so the emitted frames stay balanced

#### Scenario: Review feedback is clipped safely

- **WHEN** a comment field or the aggregate handoff exceeds its bound, including
  with multibyte UTF-8 text
- **THEN** the handoff stays within 32 KiB, ends with a truncation marker, and
  keeps every emitted data frame balanced

#### Scenario: Review metadata contains a line break

- **WHEN** a review path contains a newline
- **THEN** the path remains on its metadata line while ordinary body newlines
  remain inside their framed body

### Requirement: The panel separator drag grabs a two-column band

At the resting width the panel's width SHALL be resizable by dragging its
left separator with the mouse, persisting the settled width as the section's
memory and reporting it like the keyboard routes. The grab target SHALL be a
two-column band — the separator column plus the adjacent pane frame cell
beside it (the second vertical rule at that boundary) — with the extra cell
skipped whenever it is pane or drawer content (`hit_pane`); the separator
column itself always grabs. The divider SHALL hold its grab offset for the
whole drag, so it stays under the cursor instead of jumping to it on the
first sample. A press that never moves MUST change nothing: no width change,
no persist, and no width report — a bare click on the divider is a no-op.
`Esc` while the drag is in flight MUST cancel it, restoring the pre-drag
width and persisting nothing; Esc never half-applies.

#### Scenario: The band grabs the divider or the frame cell beside it

- **WHEN** the user presses on the pane frame cell adjacent to the panel
  separator while that cell is not pane or drawer content
- **THEN** the width drag grabs as if the divider itself had been pressed

#### Scenario: The extra cell yields to pane and drawer content

- **WHEN** the user presses on the band's extra cell in a row where a pane's
  or the drawer's content occupies it
- **THEN** the press reaches that content, not the width drag; only the
  separator column itself grabs there

#### Scenario: A click on the divider changes nothing

- **WHEN** the user presses the separator and releases without moving the
  pointer
- **THEN** no width is stored and the status line does not report a width

#### Scenario: Esc cancels a width drag

- **WHEN** the user presses `Esc` after dragging the separator to a new width
- **THEN** the panel returns to the width it had at the press and nothing is
  persisted

### Requirement: Filtered Changes hits follow the emitting renderer

With a live Files filter, the accordion SHALL emit source indices for file hits,
and the Git frame SHALL emit filtered display indices. Click dispatch SHALL
resolve the source row and display cursor from the active renderer before
changing layout. The semantic footer SHALL use the total Changes row count as
its hit index, and entity hits SHALL continue sequentially after the footer.
Submodule checks and file actions SHALL use source identity; cursor tint and
scrolling SHALL use display identity.

#### Scenario: Click a filtered Git frame row after an earlier source row

- **WHEN** the Git frame shows filtered source rows `[1, 2]` and the user clicks
  display row `1`
- **THEN** activation targets source row `2` and stores cursor display row `1`

#### Scenario: Click the semantic footer in a filtered merge

- **WHEN** a filtered Changes view includes local and incoming rows and the user
  clicks the semantic footer
- **THEN** the footer hit remains distinct from every file and entity hit
