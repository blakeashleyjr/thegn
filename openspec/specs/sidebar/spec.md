# Sidebar

## Purpose

The sidebar is the in-process navigation tree for the session: it shows
workspaces (repos) and their worktrees (tabs), reflects per-row activity, and
supports keyboard-driven navigation and manual ordering. Selecting an item is a
tab switch within the single session, never a session teleport.

## Requirements

### Requirement: Cold sidebar Git glyphs fill in after the first frame

The sidebar body SHALL publish immediately with cached Git glyph facts. A row
whose dirty/ahead/behind facts have not been read SHALL set `git_pending` and
use zero counts as unknown; the daemon SHALL fill in those facts in bounded
parallel background reads and clear `git_pending` in a later frame.

#### Scenario: Cold Git facts do not delay the first sidebar frame

- **WHEN** the daemon builds the sidebar while some worktree Git facts are
  uncached
- **THEN** the first body arrives with `git_pending` set on those rows before
  their Git reads finish, and later bodies clear it as facts are cached

### Requirement: The sidebar body stays compact and readable by older clients

The sidebar body SHALL carry each workspace's display name and kind once, in a
`workspaces` table that rows reference by index. Every row SHALL carry its id,
path, tab name, repository root and workspace slug, so a client that predates
the table can build the full tree, and SHALL omit any other field that holds its
default value. Rows SHALL be sent in manual order within each repository, and
SHALL NOT carry a separate position or creation time.

#### Scenario: A large fleet fits one frame

- **WHEN** the daemon builds the sidebar for 2500 worktrees across ten
  workspaces with typical managed paths, an observed sandbox backend on every
  row, and Git, PR and CI facts
- **THEN** the body fits one wire frame with every row and is not truncated

#### Scenario: A body from an older daemon keeps its labels

- **WHEN** a client reads a body with no `workspaces` table
- **THEN** it takes the workspace name and kind from the row itself

### Requirement: Worktree name emphasis explains unread agent state

Worktree-name bolding SHALL default to unread agent turns that have finished
and are waiting for the next prompt, or requests for user input. Merge-queue
and gate states SHALL NOT bold a worktree name in the default mode. The
`[sidebar] emphasize` setting SHALL accept `ready`, `attention`, `activity`,
and `off`, with `ready` as the default. The cursor row SHALL display a short
reason beside the worktree name when it is emphasized.

#### Scenario: Finished unread agent turn is emphasized

- **WHEN** an agent finishes and the user has not visited its worktree since
- **THEN** the worktree name is bold and its row says `agent ready`

#### Scenario: Gate state does not look like agent readiness

- **WHEN** a merge gate errors without an unread agent turn
- **THEN** the worktree name is not bold in the default mode and its queue
  status remains visible

#### Scenario: Emphasis mode can be changed

- **WHEN** `[sidebar] emphasize` is `off`
- **THEN** no worktree name is bold because of activity or attention

### Requirement: Workspace/worktree tree model

The sidebar SHALL render workspaces and, under each, their worktrees from a
host-side tree model, and selecting a worktree MUST switch to its tab within
the one running session rather than spawning or teleporting to another
session. Tabs (pages) MUST NOT appear in the sidebar — they live in the
tabbar. A dormant workspace's subtree SHALL be structurally identical to its
live rendering: same folders, sort order, pin behavior, and gutter alignment.

#### Scenario: Selecting a worktree switches tabs

- **WHEN** the user selects a worktree row
- **THEN** the session switches to that worktree's tab without spawning or
  teleporting to a separate session

#### Scenario: Tabs never render in the tree

- **WHEN** a worktree owns multiple tabs
- **THEN** no page child rows appear under it (tab switching lives in the
  tabbar)

#### Scenario: Dormant and live trees match

- **WHEN** the same workspace renders live and then dormant (parked)
- **THEN** the tree shape — folders, order, pinned rows — is identical

#### Scenario: A creation in flight never renders as a worktree row

- **WHEN** the new-worktree wizard's speculative checkout exists on disk while
  its form is open, or the form is cancelled before submit
- **THEN** no worktree row appears for that checkout while the creation is in
  flight, and cancelling leaves no row behind

#### Scenario: A terminal creation failure retires its worktree row after cleanup

- **WHEN** registration or launch-spec composition fails after the checkout
  was registered
- **THEN** the wizard removes its registry row after successful checkout
  rollback, preserves the row if rollback is refused before removal so the live
  checkout retains its selected environment, backend, isolation profile, and
  agent, and reports a registry cleanup failure if row deletion fails after
  successful checkout rollback

#### Scenario: A stale create preview does not remove its registered workspace

- **WHEN** workspace creation is superseded after its preview row is shown and
  hydration replaces that row with the registered workspace
- **THEN** the stale create result leaves the registered workspace visible

#### Scenario: A different cold switch removes an outstanding create preview

- **WHEN** a cold workspace switch lands while a different create preview is
  still pending
- **THEN** the unrelated preview row is removed from the sidebar

### Requirement: Bulk close/delete explains skipped marks by row kind

Bulk close/delete SHALL report marked workspace rows separately from dormant
worktree rows that cannot be acted on until their workspace is open. Live
worktree marks SHALL continue into the close/delete confirmation.

#### Scenario: A marked dormant worktree is skipped beside a live worktree

- **WHEN** the user marks a dormant worktree and a live worktree, then invokes
  close/delete
- **THEN** the live worktree enters confirmation and the status identifies a
  dormant worktree was skipped and says to open its project first

#### Scenario: Marked workspace and dormant worktree rows are distinct beside an actionable worktree

- **WHEN** the user marks a workspace row, a dormant worktree row, and a live
  worktree, then invokes close/delete
- **THEN** the live worktree enters confirmation, and the status reports the
  project and dormant worktree separately

### Requirement: Missing local worktree folders remain recoverable

Sidebar hydration SHALL retain a local worktree registry row when its checkout
is absent and Git no longer lists it, and SHALL also mark a `.git`-less remnant
as gone even when Git still has a stale registration. It SHALL render a dimmed `folder gone`
badge after normal worktrees in that workspace. The check SHALL run during
background hydration; rendering SHALL NOT perform filesystem I/O. Rows whose
location or effective environment is remote SHALL never be marked gone by a
local filesystem check.

#### Scenario: An externally removed local worktree stays visible

- **WHEN** a local worktree's folder is absent and Git no longer lists it
- **THEN** hydration marks the row `folder_gone` and the sidebar renders it at
  the bottom of its workspace with a dimmed `folder gone` badge

#### Scenario: Remote worktrees are exempt from local folder checks

- **WHEN** a registered worktree has a remote location or an effective remote
  environment
- **THEN** its missing local path does not mark it `folder_gone`

### Requirement: Restored linked worktrees are discovered after hydration

Add-only worktree discovery SHALL notice when a previously prunable linked
worktree's checkout-side Git metadata is restored, even when the shared Git
administrative directory did not change, and SHALL add the eligible worktree
to its registered workspace.

#### Scenario: A prunable worktree is restored

- **WHEN** a linked worktree excluded as prunable becomes usable without any
  change to the shared worktree administration directory
- **THEN** a later hydration relists it and adds its row to the sidebar

### Requirement: Worktree lifecycle actions are discoverable from context

The sidebar and selected-worktree action catalogs SHALL expose typed folder,
reopen, and remove operations searchable by their task names and CLI aliases
(`wt folder`, `wt reopen`, and `wt rm`). Folder assignment and clearing SHALL
use the existing repo-scoped folder mutation path. Reopen SHALL be scoped to
the selected repository and identify registered closed worktrees that are
absent from the active worktree list. Remove SHALL preserve the existing
destructive-choice confirmation and transaction. Every operation SHALL carry
the exact repository and worktree identity from its selected context.

#### Scenario: Folder actions assign and clear in the selected repo

- **WHEN** the user invokes the folder action from a selected worktree and
  assigns or clears a folder
- **THEN** only that exact worktree in its owning repository is changed

#### Scenario: Reopen finds a closed worktree

- **WHEN** the user invokes reopen from a repository with a registered closed
  worktree
- **THEN** the closed worktree is offered despite being absent from the active
  worktree list, and a successful reopen refreshes the sidebar

#### Scenario: Remove cancellation preserves the checkout

- **WHEN** the user cancels the remove confirmation
- **THEN** the checkout and its registration remain intact

#### Scenario: Cleanup failure preserves the row and explains the reason

- **WHEN** worktree cleanup fails after the user confirms removal
- **THEN** the exact worktree row is preserved or restored and the UI reports
  the failure reason

### Requirement: Manual ordering independent of recency

Workspace ordering in the sidebar SHALL default to an explicit persisted
position and MUST NOT be reordered implicitly by last-active time. A config
key (`[ui] sidebar_workspace_sort = "attention"`) MAY opt workspaces into
attention bubbling: a stable, tier-granular sort by each workspace's most
urgent worktree in which equal-tier workspaces MUST keep their manual order.

#### Scenario: Reorder persists

- **WHEN** the user reorders a workspace via the reorder keybinding
- **THEN** the new position is persisted and the sidebar order is preserved across
  restarts, independent of which workspace was most recently active

#### Scenario: Opt-in bubbling floats the urgent workspace

- **WHEN** `sidebar_workspace_sort = "attention"` and one workspace's worktree
  becomes blocked on the user
- **THEN** that workspace moves above equal-or-less-urgent workspaces while the
  rest keep their manual order

### Requirement: Per-row activity indication

The sidebar SHALL surface per-row activity (e.g. activity dots) driven by the
host-side activity state machine.

The indication SHALL distinguish four things: that a worktree is **working**;
that its agent has **finished** and awaits the user; that its agent is
**blocked on the user**; and whether the user has **seen** an awaiting state.
Working, finished, and blocked MUST be visually distinct from one another, and
seen-versus-unread MUST be carried on a separate axis from that distinction so
the two read independently.

Whether an awaiting worktree is blocked rather than merely finished SHALL be
taken from its attention tier, so the loud state is reserved for cases with real
evidence behind them (an agent asking for input, a queue needing a human) rather
than inferred from output.

A worktree with no agent MUST NOT show any awaiting state (see the
`activity-signals` capability).

#### Scenario: Background activity shows on its row

- **WHEN** a non-focused worktree produces activity
- **THEN** its sidebar row reflects that activity state

#### Scenario: Finished and blocked read differently

- **WHEN** one worktree's agent has finished and another's is blocked on the
  user
- **THEN** their rows show visually distinct awaiting indications

#### Scenario: Seen but still waiting

- **WHEN** the user focuses a tab whose worktree is awaiting them
- **THEN** the row's indication changes to the seen form while keeping the same
  finished-versus-blocked distinction, and is not cleared

#### Scenario: Mark unread

- **WHEN** the user marks a worktree row whose indication is the seen form as unread
- **THEN** the row returns to its filled awaiting form, ranks up in the attention
  sort, and stays so until the tab is focused again; a row with no awaiting
  indication is unchanged, and every marked row is flipped together

#### Scenario: A plain terminal never demands attention

- **WHEN** a worktree with no agent goes busy and then quiet
- **THEN** its row shows the working indication and then none, never an awaiting
  one

### Requirement: Worktrees default to newest-first insertion

Within a workspace, the main checkout (`home`) SHALL remain anchored first.
Each newly registered worktree SHALL be inserted directly below `home`, ahead
of older worktrees, so the most recently added worktree is first. Insertion
MUST preserve the relative order of all existing worktrees, including a
manually arranged order. Manual ordering SHALL persist explicitly, and Manual
SHALL be the default display sort: the tree never reorders itself unless the
user picks a computed sort. Urgency still surfaces at the default through
activity dots, the statusbar needs-you chip, and the attention jump key.

#### Scenario: New worktrees appear below home, newest first

- **WHEN** worktrees are added to a workspace
- **THEN** the home checkout remains first and the newest worktree appears
  immediately after it, ahead of older worktrees

#### Scenario: Adding a worktree preserves the existing manual order

- **WHEN** a worktree is added after the user has manually reordered existing
  worktrees
- **THEN** it appears immediately after home and the existing worktrees retain
  their relative order

#### Scenario: Attention signals alone do not reorder the default

- **WHEN** the sort mode is the (default) Manual and a worktree becomes
  blocked on the user
- **THEN** the displayed order is unchanged (the row's dot/chip reflect the
  urgency instead)

#### Scenario: Manual worktree reorder persists

- **WHEN** the user reorders worktrees
- **THEN** the new order persists across restarts

#### Scenario: A manual move under a computed sort switches to manual

- **WHEN** the user reorders a worktree while a computed sort is active
- **THEN** the workspace switches to manual ordering and the move is visible
  and persisted

### Requirement: Worktrees carry a tiered attention score

Every worktree SHALL carry an attention score derived off-loop from existing
signals (activity state machine, unread notifications, PR/CI caches, merge
queue), tiered most-urgent-first: blocked-on-user, failure, finished-awaiting
-user, ready-to-land, working, idle. A dirty working tree MUST NOT raise a
tier on its own. Ties within a tier SHALL order longest-waiting first using
real event timestamps where the source has them.

#### Scenario: Blocked outranks failure outranks finished

- **WHEN** one worktree has an unread agent-attention notification, another a
  failing CI check, and a third an idle-after-activity (waiting) dot
- **THEN** the attention order is blocked, then failure, then waiting

#### Scenario: Dirty alone stays idle

- **WHEN** a worktree's only signal is uncommitted changes
- **THEN** its tier is idle (dirty only sub-ranks within idle)

### Requirement: One-key jump to the next worktree needing the user

A bindable action (`attention-next`, default `Alt a`) SHALL focus the most
urgent worktree needing the user (tiers blocked/failure/waiting), cycling
through that set on repeat with wrap-around. It MUST work regardless of the
active sort mode and MUST cross workspaces (switching workspace when the
target lives in a dormant one). When nothing needs the user it MUST be a
harmless no-op with a status message. By default, the cycle SHALL include only
worktrees in the active worktree's repository; a terminal tab uses its session
repository. The System ▸ Notifications `g` toggle SHALL widen the cycle to all
worktrees, and toggling it back SHALL restore the repository scope.

#### Scenario: Jump cycles the needs-you set

- **WHEN** the user presses the jump key repeatedly with three worktrees
  needing attention
- **THEN** focus visits them most-urgent-first and wraps back to the first

#### Scenario: Jump defaults to the active repo and the all-worktrees toggle widens it

- **WHEN** the user presses `Alt a` while a worktree in repo A is active and a
  sibling repo B also has a worktree needing attention
- **THEN** the cycle stays within repo A by default, and includes repo B only
  while the System ▸ Notifications `g` toggle is enabled

### Requirement: Statusbar needs-you chip with drill-down

The statusbar SHALL show a chip counting worktrees that need the user, colored
red while any is blocked or failing and amber when only finished work waits,
and silent at zero. Activating the chip MUST open a detail list (worktree —
reason — age) whose rows focus their worktree on Enter.

#### Scenario: Chip counts and colors

- **WHEN** two worktrees wait for review and one agent is blocked on input
- **THEN** the chip shows 3 in red

### Requirement: Configurable, resizable sidebar width

The sidebar's width SHALL be adjustable at runtime and persisted, by three
equivalent routes writing one stored width: the zone keys `<` / `>` (aliased
`,` / `.`) while the sidebar has focus, the bindable actions
`sidebar-narrower` / `sidebar-wider` (defaults `Ctrl Alt ,` / `Ctrl Alt .`)
from any zone, and dragging the sidebar's separator with the mouse.
`[ui] sidebar_width` SHALL set the resting width a fresh install starts at,
and `[ui] sidebar_wide_ratio` the fraction of the window the wide expand
(`e`) claims; a stored runtime width MUST take precedence over the config
key. A resting or stored runtime width MUST clamp to a floor of 12 columns
and a ceiling of ~half the window. The wide expand uses its configured ratio,
with the configured resting width as a floor. For example,
`sidebar_width = 150` and the default ratio on a 160-column window requests
150 columns in Wide mode before the layout fits the other panes.
Every width adjustment route MUST report the width it settled on so a nudge
that reaches the clamp is distinguishable from a dead key.

The drag's grab target SHALL be a two-column band — the separator column plus
the adjacent pane frame cell, the second vertical rule at that boundary —
with the extra cell skipped whenever it is pane or drawer content
(`hit_pane`); the separator column itself always grabs. The divider SHALL
hold its grab offset for the whole drag, so it stays under the cursor instead
of jumping to it on the first sample. A press that never moves MUST change
nothing: no width change, no drop out of the wide expand, no persist, and no
width report — a bare click on the divider is a no-op.

Width applies to the **full** tree only. In rail mode the nudge and the drag
MUST be refused with a pointer rather than persisting a width that
`effective_cols` ignores. Setting a width while the wide expand is active
MUST drop out of the expand so the requested width takes effect; for the
drag, the drop-out happens when the gesture becomes real (the first pointer
sample that moved), not on the press. `Esc` while a width drag is in flight
MUST cancel it, restoring the pre-drag width and persisting nothing; Esc
never half-applies.

Below the sidebar's minimum window width (76 columns) the full tree
auto-hides. There `focus-sidebar` SHALL open the full tree as a temporary
overlay at a fixed readable width, with the panel stepping aside, whatever
mode is saved. The overlay SHALL close when a row is activated, when focus
leaves the sidebar, when the mode toggle is used, or when the window grows
to the minimum. It MUST NOT change or persist the sidebar mode, and MUST
refuse width adjustments.

#### Scenario: A phone-width terminal shows worktree names

- **WHEN** the user runs `focus-sidebar` on a 45x25 terminal
- **THEN** the full tree is shown with readable worktree names
- **AND** the saved sidebar mode is unchanged

#### Scenario: Selecting a row closes the narrow overlay

- **WHEN** the narrow overlay is open and the user activates a worktree row
- **THEN** focus moves to the center and the overlay closes

#### Scenario: Nudge, drag, and config agree on one width

- **WHEN** the user drags the separator, then restarts
- **THEN** the sidebar returns at the dragged width, and `<` / `>` continue
  from it rather than from `[ui] sidebar_width`

#### Scenario: The ceiling follows the window

- **WHEN** the user widens the sidebar to the clamp on a 200-column window
- **THEN** it stops at 100 columns, and the status line names that width

#### Scenario: Rail refuses a resize

- **WHEN** the user presses `>` or drags the separator while the sidebar is
  in rail mode
- **THEN** no width is stored and the status line points at the key that
  grows the rail back

#### Scenario: The band grabs the divider or the frame cell beside it

- **WHEN** the user presses on the pane frame cell adjacent to the separator
  while that cell is not pane or drawer content
- **THEN** the width drag grabs as if the divider itself had been pressed

#### Scenario: The extra cell yields to pane and drawer content

- **WHEN** the user presses on the band's extra cell in a row where the
  bottom drawer's content occupies it
- **THEN** the press reaches the drawer (or pane), not the width drag; only
  the separator column itself grabs there

#### Scenario: A click on the divider changes nothing

- **WHEN** the user presses the separator and releases without moving the
  pointer while the sidebar is wide-expanded
- **THEN** the sidebar stays expanded, no width is stored, and the status
  line does not report a width

#### Scenario: The divider keeps its grab offset

- **WHEN** the user presses one column off the separator and then drags
- **THEN** the separator trails that one-column offset for the whole drag
  instead of jumping to the pointer

#### Scenario: Esc cancels a width drag

- **WHEN** the user presses `Esc` after dragging the separator to a new width
- **THEN** the sidebar returns to the width it had at the press and nothing
  is persisted

### Requirement: The scroll window reaches the end of the list

The sidebar's scroll offset SHALL be state independent of the cursor, clamped
only to `[0, max_scroll]` where `max_scroll` is the smallest offset whose
remaining rows fit the viewport. Every row MUST therefore be reachable,
including the last. Moving the cursor MUST NOT be the only way to move the
window, and a rebuild that repositions the cursor while the sidebar is
unfocused MUST NOT reposition the window.

#### Scenario: The bottom row is reachable

- **WHEN** the tree is taller than the sidebar viewport and the user scrolls to
  the end
- **THEN** the last row is laid out in full, not clipped or omitted

#### Scenario: An unfocused rebuild leaves the window alone

- **WHEN** the sidebar is scrolled away from the active worktree, is unfocused,
  and a hydration tick or git-watch event rebuilds the rows
- **THEN** the scroll offset is unchanged and the same rows stay on screen

#### Scenario: The wheel scrolls the viewport, not the selection

- **WHEN** the user scrolls the wheel over the sidebar
- **THEN** the window moves and the cursor stays on its row; a subsequent
  cursor-relative key first re-anchors the cursor into the visible window so no
  action can target an off-screen row

### Requirement: Native sidebar virtualization preserves daemon-backed rows

The native sidebar SHALL build hit regions only for rows in the viewport and
its bounded overscan window, while keeping every row in the full daemon-backed
sidebar model. Scrolling SHALL preserve the selected stable `RowKey` and the
worktree roster and sidebar detail supplied by the daemon. A context-menu
pointer event SHALL target the row beneath the pointer after the virtualized
window moves. The accessibility tree SHALL expose off-window rows beneath its
tree root; focusing one SHALL select and reveal it, and activating it SHALL
select it without losing its stable identity.

#### Scenario: A long roster scroll replaces a bounded row window

- **WHEN** the user wheels a long registered-worktree list far enough to move
  beyond the current overscan window
- **THEN** the native sidebar builds a new viewport and overscan window with a
  bounded number of hit regions, while the selected `RowKey`, daemon worktree
  roster, and daemon sidebar detail remain unchanged

#### Scenario: A context menu follows the scrolled row

- **WHEN** the user right-clicks a worktree row after scrolling the virtualized
  window
- **THEN** the row under the pointer becomes selected and its context menu
  contains actions for that worktree

#### Scenario: Off-window worktrees remain accessible

- **WHEN** an accessibility client focuses or activates a worktree outside the
  currently built row window
- **THEN** the row remains reachable from the accessibility tree, keeps its
  stable key, and is selected and revealed without requiring pointer scrolling

### Requirement: Truncation is never silent

WHEN the sidebar viewport cannot show every row, it SHALL indicate this — a
scroll position affordance plus a count of the rows hidden in each direction.
Rows MUST NOT be dropped from the bottom (or top) of the list without a visible
signal, because a clipped row is otherwise indistinguishable from a deleted
workspace.

#### Scenario: Hidden rows are counted

- **WHEN** the tree is taller than the viewport
- **THEN** the sidebar shows how many rows are hidden below (and above, once
  scrolled), and the indication disappears in a direction as soon as nothing is
  hidden that way

#### Scenario: The affordances are not click targets

- **WHEN** the user clicks the scroll affordance or the hidden-row count
- **THEN** the click resolves to the row beneath it, exactly as if the
  affordance were not painted

### Requirement: A live agent pipeline shows as one compact sidebar row

While the agent-dispatch roster holds live rows, the sidebar SHALL show a single
compact rollup row naming the pipeline and the number of live dispatches, with
the human-parked count shown separately in the attention tone when it is
non-zero. The row SHALL count roster ROWS, not worktrees, so a fan-out of chunk
rows inside one worktree is not under-reported.

The row SHALL NOT appear when the roster has no live rows: it is evidence of
running work, not permanent chrome.

The row is a door, not a destination: it SHALL NOT be a navigation target, a
collapsible header, or a member of the multi-select set, and `↵` or a click on it
SHALL run the pipeline-board action through the same seam both input paths
already share, so keyboard and mouse cannot diverge.

Its data SHALL come from the existing off-loop hydration pass — the same roster
read that already produces the per-worktree stage tags — introducing no new query
and no new wake source, and a roster change SHALL repaint the sidebar without
forcing a full chrome recompose.

The row SHALL be placed at the tail of the tree, after every workspace row,
because it appears and disappears with the roster and the sidebar cursor is a
visible-row index: a placement above the workspace rows would move the cursor off
the row under it every time an agent started or finished.

#### Scenario: Running agents earn a row

- **WHEN** the roster holds three live dispatches, one of them parked on a human
- **THEN** the sidebar shows one pipeline row reporting three live and one
  waiting, the waiting count in the attention tone

#### Scenario: An idle roster shows nothing

- **WHEN** the roster holds no live rows
- **THEN** no pipeline row is present in the tree

#### Scenario: The row opens the board

- **WHEN** the user presses `↵` on the pipeline row, or clicks it
- **THEN** the pipeline-board action runs

#### Scenario: The row does not move the cursor's neighbours

- **WHEN** the roster gains its first live row while the cursor rests on a
  worktree
- **THEN** the pipeline row appears below every workspace row and the cursor
  still rests on the same worktree

### Requirement: Submodule state has a distinct optional indicator

The sidebar SHALL be able to render a separate submodule-dirty/conflicted
indicator from the cached Git read model, controlled by its `[ui]` visibility
setting. Disabling that indicator MUST NOT change Git state or other dirty
signals.

#### Scenario: Indicator is hidden by preference

- **WHEN** the submodule-status visibility setting is disabled
- **THEN** the submodule glyph is omitted while all underlying state and other
  sidebar indicators remain unchanged

### Requirement: Header rows read in tiers

The full sidebar SHALL render its structural rows in visually distinct tiers:
workspace (and terminal-host) headers as the strongest tier, folder headers
as a clearly secondary tier, and worktree/terminal rows as the body tier. A
workspace header and a folder header MUST be distinguishable at a glance by
more than indentation alone, and the distinction MUST NOT rely on color
alone — it survives 16-color and mono quantization through weight and
layout. All styling MUST resolve through the theme slot / capability-glyph
chokepoints; no color or glyph literal at a draw site.

#### Scenario: A repo and its folder are told apart

- **WHEN** a workspace containing a "Merged" folder is rendered in the full
  sidebar
- **THEN** the workspace header and the folder header use visibly different
  emphasis (not merely different indent), with the folder subordinate

#### Scenario: The hierarchy survives a mono terminal

- **WHEN** the same tree renders with colors quantized to mono
- **THEN** workspace headers, folder headers and worktree rows remain
  distinguishable by weight and layout

### Requirement: Adjacent projects are visibly separated

The sidebar SHALL separate one project's subtree from the next by an
alternating background tint, gated by `[ui] sidebar_dividers` (default on).
Each project block — its header row and every row beneath it up to the next
block head — SHALL share one tint, and consecutive blocks SHALL alternate
between the `panel` and `panel_alt` palette slots; a section banner SHALL
reset the alternation so a following region always opens on the base tint.
Project and terminal-host headers SHALL keep their recessed `bg0` band on
both parities, and `panel_alt` SHALL be derived to sit between `bg0` and
`panel` and never past their midpoint, so a header still reads as the start
of its block whichever tint the block took.

Because the separation costs no layout rows, it SHALL apply in rail mode and
while the `/` filter is active, and row geometry SHALL be identical with
`sidebar_dividers` on and off. With `sidebar_dividers = false` every block
SHALL render on the base tint.

The separation MUST NOT be a blank separator row: an earlier form of this
requirement spent one screen row per project, which on a tree of a dozen or
more repos consumed a large fraction of the column it was meant to make
legible.

#### Scenario: Two repos no longer read as one

- **WHEN** two projects render consecutively with `sidebar_dividers = true`
- **THEN** the second project's rows carry a different background tint from
  the first's, and no blank row lies between them

#### Scenario: A project block is tinted as a unit

- **WHEN** a project block contains worktree rows, folder headers and a
  derived `Pipelines` folder
- **THEN** every one of those rows carries the same tint as its project
  header's block, so the block reads as one thing

#### Scenario: The header band survives both parities

- **WHEN** a project header renders on an alternate-tinted block
- **THEN** it keeps the `bg0` band, which stays at least as distinct from the
  block tint as the two block tints are from each other

#### Scenario: Separation costs no rows

- **WHEN** the same tree is laid out with `sidebar_dividers` on and off
- **THEN** the two layouts have identical row heights and scroll geometry,
  differing only in the background tint of alternate blocks

#### Scenario: The tint survives the rail and a filter

- **WHEN** the sidebar is in rail mode, or a `/` filter is active
- **THEN** consecutive project blocks still alternate tint

#### Scenario: Alternation can be turned off

- **WHEN** `[ui] sidebar_dividers = false`
- **THEN** every project block renders on the base `panel` tint

### Requirement: Pipeline rows only ever nest under a project

The sidebar SHALL render derived pipeline folders only inside the project that
owns their worktrees. No pipeline-shaped row — group, lane, worktree mirror, or
roster rollup — SHALL be emitted at the root of the tree.

A lane's project SHALL be resolved from the first of its worktrees that
resolves through the live session groups or the DB-registered worktrees; when
none does, it SHALL be resolved from the directory holding that project's other
worktrees, and a directory claimed by more than one project SHALL be treated as
ambiguous and ignored. A lane that resolves to no project SHALL contribute no
rows to the tree; it remains on the pipeline board, which is the complete view
of the roster.

Within an attributed lane, a worktree leaf with no live-session or registered
worktree target SHALL be omitted when every dispatch row in that lane naming
the path has a terminal status. An unresolved leaf with any nonterminal or
unknown row SHALL remain visible and inert. Empty lane and `Pipelines` headers
left by omitted leaves SHALL also be omitted, with child counts reflecting the
remaining rows.

The flat layout has no project rows to nest under and SHALL therefore emit no
pipeline rows.

Durable registered worktree paths that have no roster lane SHALL retain a
path-keyed lane identity derived from the normalized path identity. That
identity SHALL be independent of persisted-path input order and equivalent
path spellings, and SHALL NOT collide with any roster lane key.

The pipeline board SHALL remain reachable independently of any sidebar row, via
`Action::OpenPipelineBoard`.

#### Scenario: A lane nests under the project owning its worktrees

- **WHEN** a lane's worktree resolves to a registered project
- **THEN** its `Pipelines` group, lane folder and worktree mirrors render
  inside that project's subtree, and none of them at depth 0

#### Scenario: An unregistered sibling worktree still finds its project

- **WHEN** a lane's only worktree is not in the session or the database, but
  sits in the directory holding that project's registered worktrees
- **THEN** the lane files under that project

#### Scenario: A finished unresolved worktree is hidden

- **WHEN** a lane's worktree has no live-session or registered target and all
  dispatch rows naming that path are terminal
- **THEN** its leaf is omitted, along with any now-empty lane or `Pipelines`
  headers

#### Scenario: An unsettled unresolved worktree stays visible

- **WHEN** a lane's worktree has no live-session or registered target and at
  least one dispatch row naming that path is nonterminal or unknown
- **THEN** its inert leaf remains visible

#### Scenario: An unattributable lane is left out of the tree

- **WHEN** no worktree of a lane resolves to any project, directly or by
  sibling directory
- **THEN** the tree contains no group, lane or mirror row for it, and no
  top-level `Pipelines` group is created to hold it

#### Scenario: The flat layout grows no pipeline rows

- **WHEN** the sidebar is in the flat layout and the roster has lanes
- **THEN** no pipeline group, lane or mirror row is emitted

#### Scenario: The board is reachable without a sidebar row

- **WHEN** the sidebar renders no pipeline rows at all
- **THEN** `Action::OpenPipelineBoard` still opens the board

#### Scenario: Durable path lane identity is normalized and distinct

- **WHEN** durable registered paths include aliases of one path, or a roster
  lane key matches a durable path lane identity
- **THEN** the sidebar emits one lane per path identity with an order-stable
  normalized key distinct from every roster lane key

### Requirement: The row-drag drop target covers the sidebar's rect

Dragging a row to reorder it SHALL resolve the release against the full
visual extent of the sidebar's rows: a release anywhere inside the sidebar's
rect SHALL land on the nearest row, with the blank tail below the last row
landing at the end of the list, and a release outside the sidebar's rect
SHALL cancel the drag without moving anything. The drop target MUST NOT
shrink to the painted text of a row: the whole row line is live.

#### Scenario: The blank tail below the last row is a live drop zone

- **WHEN** the user drags a row and releases in the blank area below the
  last row, still inside the sidebar
- **THEN** the dragged row lands at the end of the list

#### Scenario: A release outside the sidebar cancels

- **WHEN** the user drags a row and releases outside the sidebar's rect
- **THEN** nothing moves, exactly as `Esc` would leave it

### Requirement: A mouse drag reorders sidebar rows by the row-slot rule

Releasing a sidebar drag over a row SHALL place the dragged item in the slot that
row occupied before the drop, and the displaced row SHALL shift one step toward
where the dragged item came from. The rule MUST NOT depend on where within a row
the pointer sits: a sidebar row can be one terminal cell tall, so a rule that
splits a row into halves is undefined for it.

Consequently every slot of a run MUST be reachable, including the last one:
hovering the final row of a run SHALL land the dragged item at that run's end.
The tail of a run the source does not already belong to SHALL remain reachable
through that run's header — a folder header files at the end of its folder, and a
workspace header unfiles at the end of the loose run.

The `home` row SHALL remain anchored at the head of its workspace's loose run: it
is never a drag source, and its slot is never a destination. A worktree drag
SHALL NOT cross workspaces.

The insertion rule SHALL stay within the row-content columns when the list
overflows, leaving the scrollbar gutter visible throughout the drag.

A drop SHALL name its destination by a stable row identity rather than a resolved
index, and SHALL be abandoned when that row has vanished or moved to another run
mid-drag, rather than landing the item at a guessed slot.

#### Scenario: Dropping on a row takes that row's slot

- **WHEN** a run reads `[a, b, c, d]` and `a` is dragged onto `c`
- **THEN** the run reads `[b, c, a, d]`

#### Scenario: Dropping on the last row lands at the end

- **WHEN** a run reads `[a, b, c, d]` and `a` is dragged onto `d`
- **THEN** the run reads `[b, c, d, a]`

#### Scenario: Dropping from below takes the hovered row's slot

- **WHEN** a run reads `[a, b, c, d]` and `d` is dragged onto `b`
- **THEN** the run reads `[a, d, b, c]`

#### Scenario: The rule holds at every row height

- **WHEN** the same drop is made with the sidebar unfocused, focused, and under
  each `sidebar_focus_detail` setting — that is, with rows one or two cells tall
- **THEN** the resulting order is the same in every case

#### Scenario: A vanished anchor abandons the drop

- **WHEN** the row a drop is aimed at is deleted or re-filed before the release
- **THEN** nothing is reordered

### Requirement: A drag gesture holds the sidebar's geometry and the pointer

While a sidebar drag is armed or in flight, sidebar row heights SHALL stay as the
pressed frame painted them. Focus changes and cursor movement otherwise resize
rows through the focused-detail tier, which moves rows under a stationary pointer
and silently changes the drop target.

A live drag SHALL also capture the pointer: mouse events MUST NOT be forwarded to
or consumed by a mouse-reporting pane for the duration of the gesture, so the
release always reaches the sidebar and the gesture always ends. Pressing `Esc`
SHALL abandon an in-flight drag without reordering anything.

Edge autoscroll during a drag SHALL advance in proportion to how far past the
list edge the pointer is, so that a burst of motion samples coalesced into one
still travels the distance the pointer travelled.

#### Scenario: Focus arriving after the press does not move the rows

- **WHEN** a row is pressed while the sidebar is unfocused and focus then moves to
  the sidebar
- **THEN** every screen row still resolves to the row it resolved to at press time

#### Scenario: A release over a mouse-reporting pane still ends the drag

- **WHEN** a drag's pointer crosses a pane whose application requested mouse
  reporting, and the button is released there
- **THEN** the gesture ends and does not affect any later drag

#### Scenario: Esc abandons a drag

- **WHEN** `Esc` is pressed during a drag
- **THEN** the gesture ends and no row has moved

### Requirement: A drop applies as a single resolved order

A mouse drop SHALL compute the complete new order once and apply it once, for
worktrees, folders and workspaces alike. A drop that is refused — because the
workspace order is computed by attention, or because a participant is pinned and
therefore floated by the renderer — SHALL leave the order exactly as it was.

#### Scenario: A refused workspace drop changes nothing

- **WHEN** a workspace drop is refused because a participating workspace is pinned
- **THEN** the on-screen and stored workspace order are unchanged

#### Scenario: A mouse drop persists what is on screen

- **WHEN** a worktree is dropped into a new position
- **THEN** reloading from the database reproduces the on-screen order exactly, and
  any change of folder membership survives with it

### Requirement: A unified chooser guards close and delete

The sidebar's delete key (`d` / `Delete`) SHALL open a row-kind-aware
disambiguation modal, never act directly: for worktrees, Close (keep branch
and files, the pre-selected default) versus Delete-from-disk (danger arm)
versus Cancel. When any target has uncommitted changes the modal MUST name
the dirty worktrees, pre-select Cancel, and open regardless of any
confirmation config. Removing a workspace MUST pre-select the keep-files arm,
and an unprompted workspace removal MUST NOT delete files from disk. Deleting
a folder MUST move its worktrees back to the workspace root without touching
disk.

Deleting a remote worktree MUST identify its provider sandbox or SSH host and
path. The confirmation MUST explain that the normal delete pulls back sandbox
commits before destroying the sandbox, while the keep-running choice cancels
the delete and leaves the sandbox in place. If provider results are marked as
not pulled back, the dialog MUST warn about those commits; the force choice
MUST say that it skips the pull-back.

When Alt-X targets the active group, it SHALL use the group that the session
resolves for display, including when its stored active index is stale. If the
sidebar has focus and its cursor points to a live tab, Alt-X SHALL target that
tab instead of the active group. The Lead terminal SHALL remain open when
Alt-X targets it, matching the sidebar row guard.

For a clean worktree, Alt-X confirmation SHALL follow `confirm_delete`; a dirty
worktree SHALL always receive a warning confirmation. The sidebar delete
chooser SHALL remain separate and SHALL always offer its close-or-delete
choice.

#### Scenario: d on a clean worktree defaults to the safe close

- **WHEN** the user presses `d` on a clean worktree row and hits Enter
- **THEN** the worktree closes with its branch and files intact

#### Scenario: Dirty targets pre-select Cancel

- **WHEN** `d` targets a worktree with uncommitted changes
- **THEN** the modal names it, warns the work would be lost, and Enter alone
  cancels

#### Scenario: Unprompted workspace removal keeps files

- **WHEN** `confirm_delete_workspace = false` and the user removes a workspace
- **THEN** the workspace is forgotten but every worktree directory stays on
  disk

#### Scenario: Palette project removal follows the focused sidebar selection

- **WHEN** the sidebar is focused and the cursor is on a terminal banner or
  empty hint
- **THEN** removing a project is consumed with a status message and does not
  target the active project

#### Scenario: Alt-X preserves the Lead terminal when it targets the Lead

- **WHEN** Alt-X targets the Lead terminal and the user presses the key
- **THEN** the terminal stays open and the status says it can't be closed from
  the sidebar

#### Scenario: Alt-X follows a live sidebar cursor target

- **WHEN** the sidebar has focus, the cursor is over a live branch tab, and the
  Lead terminal is active
- **THEN** Alt-X targets the branch tab and does not post the Lead refusal

### Requirement: The context menu is the canonical action catalog

Every sidebar action SHALL be reachable from the row context menu (`m` or
right-click), grouped per row kind, with each entry showing the keyboard
shortcut that fires it directly and destructive entries rendered as danger.
The menu and the keyboard MUST dispatch through the same outcome path. If the
entries exceed the sidebar height, keyboard and wheel navigation MUST keep the
selected action visible, and clicking a menu row MUST run the action displayed
on that row.

#### Scenario: The menu teaches the keys

- **WHEN** the user opens a worktree row's menu
- **THEN** entries like "Rename…" and "Move to folder…" display their key
  chips (`r`, `f`) and "Delete worktree files… (branch kept)" renders as danger

#### Scenario: Sidebar hint and menu columns use terminal display width

- **WHEN** a navigation chord or menu shortcut contains a wide Unicode glyph
- **THEN** the hint labels stay aligned and the menu shortcut remains
  right-aligned by terminal display columns

#### Scenario: Folder rows have folder actions

- **WHEN** the user opens a folder row's menu
- **THEN** rename, new-worktree-here and delete-folder (keeps worktrees) are
  offered

#### Scenario: A short sidebar keeps the selected menu action visible

- **WHEN** the menu has more entries than the sidebar has rows and the user
  navigates with the keyboard or wheel
- **THEN** the selected action stays visible, and clicking its row runs that
  displayed action

### Requirement: Creation and organization are reachable from the sidebar

While the sidebar owns focus, single keys SHALL cover the creation and
organization surface: `n` new worktree in the cursor row's workspace (new
terminal in the terminals region, also the empty hint's Enter action), `N`
new workspace, `b` a new worktree branched from the cursor row's branch,
`r`/F2 rename (worktree branch or folder name), `f` move-to-folder for a
worktree (new-folder on a workspace/folder row), and `c` copy path. The `s`
key SHALL open an explicit sort-mode menu (current mode indicated) rather
than blind-cycling.

#### Scenario: n creates where the cursor points

- **WHEN** the cursor rests on another workspace's worktree and the user
  presses `n`
- **THEN** the new-worktree wizard opens rooted at that workspace's repo

#### Scenario: Plain-directory projects refuse repo creation and queue actions

- **WHEN** the cursor is on a `dir` (plain-directory) project, including a
  directory nested inside a Git checkout, and the user presses `n` or `b`, or
  picks "New worktree" or "Branch from this…" from a row menu
- **THEN** no wizard opens and the status says the project is a plain
  directory, not a Git repository
- **AND** the project menu omits "Open merge queue" and the project-wide queue
  controls, and stale menu entries refuse dispatch without reaching the
  enclosing repository

#### Scenario: Creation retains its folder context

- **WHEN** the user starts a worktree from a folder row or a worktree filed in
  that folder
- **THEN** completion files the registered worktree into the captured folder
  only while its repository, ID and name still match; a recoverable Halted
  creation retains this filing behavior, and terminal events consume only
  their own creation generation
- **AND** a changed or deleted destination leaves the worktree unfiled without
  creating a folder; a deferred write rechecks the destination and repository

#### Scenario: F2 renames like an explorer

- **WHEN** the user presses F2 on a non-home worktree row
- **THEN** the rename prompt opens seeded with the current branch name
- **AND** when a completed move arrives after the user switches workspaces,
  the registry is re-keyed from the old path to the new path even though the
  worktree is no longer in the live session

### Requirement: The sidebar documents itself

A `?` key SHALL show a grouped cheatsheet of the sidebar's key surface
(dismissed by any key), and while the sidebar owns focus the statusbar SHALL
lead with a curated handful of essential hints.

#### Scenario: Help is one key away

- **WHEN** the user presses `?` in the sidebar
- **THEN** a card lists the navigate/create/organize/act/view keys, and any
  key dismisses it

### Requirement: Full mouse support with keyboard parity

Selecting a resident worktree by mouse SHALL invalidate the center contents
in the same frame as the sidebar selection. Switching to another workspace
SHALL retain the existing workspace switch behavior.

The sidebar SHALL support: left-click select+activate (caret cell folds,
Ctrl-click marks), double-click that commits keyboard focus to the center
(or folds a header), right-click opening the row's context menu (which then
owns clicks and wheel), wheel navigation, and press-drag-release to reorder
worktrees within their run, folders among their workspace's folders, or
workspaces among themselves — with drops onto a folder filing the worktree
and onto its workspace header unfiling it. A drop resolved _between_ two
rows SHALL land the worktree in the run those rows belong to, filing it if
that differs from its current run, and MUST NOT spill past the end of that
run into the next one. Drag feedback (source lift, insertion rule, target
highlight) MUST derive from the same layout pass the renderer paints. Drops
MUST reuse the keyboard reorder/file machinery (persisted positions,
computed-sort→Manual flip, home anchoring; cross-workspace drops are
invalid). Mouse reporting MUST be enabled only when the outer terminal
supports it, and every mouse gesture MUST have a keyboard equivalent.
Clicking the full-mode chip or rail glyph SHALL cycle full → rail → hidden
like the keyboard toggle, while preserving the pre-click focus zone except
that hiding a sidebar that owned focus SHALL return focus to the center.

#### Scenario: Mouse selection repaints a quiet terminal

- **WHEN** two resident worktrees have different terminal contents and the user
  clicks the inactive worktree while both terminals are quiet
- **THEN** the first frame displaying the new selection also displays that
  worktree's terminal contents, without requiring further input or output

#### Scenario: Right-click opens the menu at the row

- **WHEN** the user right-clicks a worktree row
- **THEN** the cursor moves there and its context menu opens anchored under
  the row; clicking an entry runs it, clicking outside dismisses

#### Scenario: Drag files a worktree into a folder

- **WHEN** the user drags a worktree row onto a folder header of the same
  workspace and releases
- **THEN** the worktree files into that folder immediately (optimistic),
  with the durable write deferred

#### Scenario: Drag feedback rejects home's anchored slot

- **WHEN** a worktree is dragged over the home row, even when another pinned
  worktree appears earlier in the loose run
- **THEN** the sidebar shows no insertion target and releasing there does not
  move the dragged worktree

#### Scenario: Dropping inside a folder files and positions in one move

- **WHEN** the user releases a dragged worktree between two worktrees that
  are filed into a folder
- **THEN** the worktree is filed into that folder and placed at exactly the
  spot the insertion rule showed

#### Scenario: A drag can reorder folders

- **WHEN** the user drags a folder header above another folder in the same
  workspace and releases
- **THEN** the folders swap order and each folder's worktrees stay with it

#### Scenario: Drags never cross workspaces

- **WHEN** a worktree row is dragged over another workspace's subtree
- **THEN** the affordance shows an invalid drop and releasing changes nothing

#### Scenario: No mouse escapes on dumb terminals

- **WHEN** the host starts on a terminal without mouse support (e.g.
  `TERM=linux`)
- **THEN** no mouse-reporting escape sequences are emitted and the keyboard
  surface is unaffected

### Requirement: Worktrees can be filed into folders

A workspace's worktrees MAY be filed into named folders. A folder SHALL
belong to exactly one workspace, render as a collapsible header with its
worktrees nested beneath it, and persist across restarts. Filing a worktree
into a folder MUST NOT move it on disk or change its git state. Deleting a
folder SHALL return its worktrees to the workspace root rather than deleting
them. A worktree whose recorded folder has no header in its workspace MUST
still render at the workspace root, never vanish from the tree.

#### Scenario: A filed worktree nests under its folder

- **WHEN** the user files a worktree into a folder
- **THEN** it renders beneath that folder's header and stays there across a
  restart, with its checkout and branch untouched

#### Scenario: Deleting a folder keeps its worktrees

- **WHEN** the user deletes a folder that contains worktrees
- **THEN** the folder disappears and its worktrees reappear at the
  workspace root

#### Scenario: A folder cannot be deleted or renamed while its creation is pending

- **WHEN** the user attempts to delete or rename a folder that still has an
  optimistic negative id
- **THEN** the folder remains visible with its pending name: deletion and
  rename are refused before any optimistic edit or durable write, and the
  user can retry once its persisted id is available

#### Scenario: Folder names stay unique after concurrent sidebar changes

- **WHEN** another write creates a case-insensitive, trimmed duplicate name
  after the sidebar hydrated and before a folder create or rename is persisted
- **THEN** creation reuses the existing folder and reports that it already
  exists, while rename is refused and the existing folder names remain intact

### Requirement: Manual ordering is scoped to a sibling run

Within a workspace, a worktree's ordering neighbourhood SHALL be its
**run**: the loose list of unfiled worktrees, or the folder it is filed
into. A manual reorder MUST move a worktree only among its own run's
members, and MUST NOT change the order of any other run. `home` SHALL be
anchored at the head of the loose run: it never moves and nothing may be
placed above it.

Moving a worktree past the head or tail of its run SHALL carry it into the
adjacent run — landing at the end of the previous run, or the head of the
next — and MUST update its folder membership to match. A **collapsed**
folder MUST be stepped over rather than entered, so a reorder can never hide
a worktree inside a folder the user has closed.

Reordering MUST work for workspaces that are not currently loaded into the
session.

#### Scenario: Reordering inside a folder leaves other runs alone

- **WHEN** the user reorders two worktrees filed into the same folder
- **THEN** their order within that folder changes and the loose list and
  every other folder keep their order

#### Scenario: Crossing a run edge re-files the worktree

- **WHEN** the user moves the first worktree of a folder upwards
- **THEN** it leaves that folder, lands at the end of the run above it, and
  its folder membership is updated to match

#### Scenario: A collapsed folder is stepped over

- **WHEN** the user moves a loose worktree down past a collapsed folder
- **THEN** the worktree skips that folder's contents entirely rather than
  being filed into a folder it cannot see

#### Scenario: A dormant workspace still reorders

- **WHEN** the user reorders worktrees in a workspace that is not loaded
  into the session
- **THEN** the new order applies and persists

### Requirement: Folders are manually ordered

Folders SHALL carry an explicit persisted position within their workspace
and be reorderable both by keyboard (with the cursor on the folder header)
and by dragging the header. A folder's worktrees MUST travel with it, so
reordering folders never changes any worktree's position or membership.

#### Scenario: Reordering a folder carries its worktrees

- **WHEN** the user moves a folder header up one slot
- **THEN** the folder and its nested worktrees move together, and the order
  of worktrees inside it is unchanged

### Requirement: A reorder persists the exact on-screen order

A manual reorder SHALL persist the workspace's whole resulting sequence
(`position = index`) rather than exchanging two positions, so a reload
reproduces exactly what the tree was showing. A single reorder MUST be
applied atomically: it can never leave a partially-reordered state.

#### Scenario: Reload reproduces the tree

- **WHEN** the user reorders worktrees and the workspace is re-read from
  the database
- **THEN** the restored order equals the order that was on screen, even if
  the rows started with absent or tied positions

### Requirement: Persisted sidebar view state is tombstone-free and pruned

The sidebar's persisted view state SHALL live in the single global `ui_state`
scope `sidebar`. Collapse keys are boolean; pin keys store their ordinal in
the pin order. Both MUST be deleted when they return to their default state,
never tombstoned with a `"0"` value. Loading MUST sweep legacy tombstone rows,
accept legacy `pin:* = "1"` values, and rewrite legacy sort-mode spellings
(`activity`) to the canonical value. Removing a workspace, worktree, or folder
MUST prune its `collapse:`/`pin:` keys by prefix so `ui_state` never
accumulates orphans.

#### Scenario: Unpinning deletes the key

- **WHEN** the user unpins a row
- **THEN** its `pin:` key is removed from `ui_state` rather than set to `"0"`

#### Scenario: Pin order survives restart

- **WHEN** the user pins rows in a chosen order and the sidebar state is loaded
  after restart
- **THEN** the pinned rows retain that order regardless of their key order in
  `ui_state`

#### Scenario: Removing a workspace prunes its view keys

- **WHEN** a workspace is removed
- **THEN** every `collapse:`/`pin:` key under its slug (including folder and
  worktree variants) is deleted

### Requirement: Sidebar glyphs are capability-routed and degrade to ASCII

Every glyph the sidebar renders SHALL come from the capability-resolved glyph
table, and rendering under ASCII capabilities MUST produce pure 7-bit ASCII
output. Chrome glyphs MUST be Basic-Multilingual-Plane characters with
display width 1 (no astral-plane or emoji-presentation characters). The
merge-queue status vocabulary SHALL be a single shared mapping consumed by
every surface that renders it.

#### Scenario: ASCII terminal renders pure ASCII

- **WHEN** the sidebar renders under `Ascii` glyph capabilities with folders,
  terminals, badges and the detail line populated
- **THEN** every cell of the frame is 7-bit ASCII

#### Scenario: Sidebar and panel agree on merge-queue glyphs

- **WHEN** a branch's merge-queue status renders in the sidebar detail chip
  and the panel's queue section
- **THEN** both show the same glyph and hue for that status

### Requirement: Detail branch fallback respects the configured list

When the detail line is visible and the row title does not already show the
branch, the sidebar SHALL show the branch as the default detail only when
`sidebar_detail_fields` is empty. If the list names fields that are all
disabled by their legacy gates, the sidebar SHALL render no detail line.

#### Scenario: An empty detail list uses the branch fallback when visible

- **WHEN** `sidebar_detail_fields = []`, detail visibility is enabled, and the
  row title does not already show the branch
- **THEN** a worktree shows its branch as the default detail line

#### Scenario: Gated fields do not trigger the branch fallback

- **WHEN** `sidebar_detail_fields` names only `branch_stat` or `pr` and its
  corresponding `sidebar_detail_branch_stat` or `sidebar_detail_pr` gate is
  disabled
- **THEN** the worktree shows no detail line

### Requirement: The TERMINALS section visibility is configurable

The sidebar SHALL show the TERMINALS section banner by default even when no
terminals exist (with an actionable empty hint), and
`[ui] sidebar_terminals_section = "nonempty"` MUST hide the entire section
until a terminal exists.

#### Scenario: Empty section hides under nonempty

- **WHEN** `sidebar_terminals_section = "nonempty"` and no terminals exist
- **THEN** neither the TERMINALS banner nor its hint row renders

### Requirement: Rail mode preserves row-kind identity

The slim rail SHALL keep workspaces and terminals identifiable: workspace
rows show a bold initial, terminal rows show the activity-dot + initial
treatment worktrees get, and empty-hint rows render nothing.

#### Scenario: A terminal keeps its identity at rail width

- **WHEN** the sidebar is in rail mode with a terminal row
- **THEN** that row shows a dot cell and the terminal's first letter rather
  than a generic divider

### Requirement: Attention sort is available and churn-stable

The sidebar SHALL provide an Attention sort mode that orders worktrees within
a workspace by their attention rank. The persisted legacy value `activity`
MUST parse as Attention. Ordering MUST be hysteresis-stable: rows reorder
only on a tier or membership change, never from cache refreshes or timestamp
ticks; before the first hydration pass the mode MUST degrade to the manual
order.

#### Scenario: Saved activity mode migrates

- **WHEN** a session's persisted sort mode is the legacy string `activity`
- **THEN** it loads as the Attention sort mode

#### Scenario: Cache churn does not reshuffle

- **WHEN** the PR cache refreshes with no underlying state change
- **THEN** the displayed worktree order is unchanged

#### Scenario: Manual move under attention sort flips to manual

- **WHEN** the user manually reorders a worktree while Attention sort is active
- **THEN** the sort mode flips to Manual so the move is visible and persists

### Requirement: The sidebar header names the flat or grouped layout

The full sidebar header SHALL show a layout chip naming the current layout,
`flat` in the accent colour or `grouped` in a quiet colour, to the left of the
sort chip. The chip SHALL derive each frame from the same flat/grouped state
that builds the rows and is persisted, SHALL share one geometry with its mouse
hit target, and clicking it SHALL toggle the layout exactly as `g` does. At
narrow widths chips SHALL drop out whole rather than clip: in grouped mode the
layout chip gives way before the sort chip, and in flat mode it is the last
chip on the header row. While the filter input is open or a filter is set, and
in the slim rail, the header SHALL show no layout chip.

#### Scenario: The user switches to flat mode

- **WHEN** the user invokes `g` to switch to flat mode
- **THEN** the rows change, the setting persists, and the chip reads `flat` in
  the same frame

#### Scenario: The user returns to grouped mode

- **WHEN** the user invokes `g` or clicks the layout chip while flat mode is
  active
- **THEN** grouped rows return, the setting is cleared, and the chip reads
  `grouped` in the same frame

#### Scenario: The session restores a persisted flat mode

- **WHEN** a compositor starts with flat mode persisted
- **THEN** the restored flat rows and `flat` chip appear together in the first
  complete sidebar frame

#### Scenario: The sidebar header has constrained width

- **WHEN** the header is too narrow to show every chip
- **THEN** chips disappear whole rather than being clipped; in grouped mode the
  layout chip gives way before the sort chip, and in flat mode the layout chip
  outlasts the sort chip until it too no longer fits

#### Scenario: Filtering is active

- **WHEN** the filter input is open or a filter is set
- **THEN** the header shows no layout chip, and it returns when filtering ends

#### Scenario: The sidebar is the slim rail

- **WHEN** the sidebar is reduced to the slim rail
- **THEN** the rail shows no layout chip and exposes no layout-chip hit target

### Requirement: A terminal filter can reveal rows in collapsed host groups

Terminal rows SHALL remain in the sidebar row model while their host group is
collapsed, marked invisible until a filter matches them. A matching terminal
filter SHALL reveal the terminal row together with its host group and the
TERMINALS section.

#### Scenario: Filter a terminal under a collapsed host

- **WHEN** the user collapses a terminal host group and filters for one of its
  terminals
- **THEN** the matching terminal, its host group, and the TERMINALS section
  become visible

### Requirement: Inactive workspace rows

`[sidebar] inactive_workspaces` MUST accept `"all"` (the default) and
`"main"`. In `"main"` mode, the sidebar MUST show all rows in the workspace
holding the active worktree, and only the workspace header and its `home`
worktree row for every other workspace. If a workspace has no `home` row, its
header is the only row shown. A folded header MUST show the number of hidden
worktree rows and the most urgent hidden state (failed, blocked, waiting).
Hidden rows MUST not be navigation or drag targets. Enter or clicking the
folded header MUST expand it for the session while that workspace remains
inactive; switching workspaces MUST fold the workspace being left and fully
show the newly active workspace in the same rebuild. This fold composes with
batch groups, external-worktree groups, folders, filters, and row limits.
The option applies to the grouped workspace tree; flat layout has no workspace
headers to fold.
