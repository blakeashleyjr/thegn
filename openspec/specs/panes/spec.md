# panes Specification

## Purpose

TBD - created by archiving change add-multiplexer-parity. Update Purpose after archive.

## Requirements

### Requirement: Materialized panes preserve reserved leaf identity

When a pane leaf id is reserved by the layout, PTY materialization SHALL use
that same id so subsequent layout snapshots continue to refer to the pane.

#### Scenario: Materializing a reserved leaf

- **WHEN** the layout contains a reserved leaf that has no live PTY
- **THEN** materialization creates the PTY under that same pane id

### Requirement: History search results identify their source

History search result rows SHALL identify the source pane using the current
display-safe worktree name, tab title, and pane title (falling back to the
pane's program name), and SHALL show how long before the search the line was
captured. The active scope SHALL filter which panes contribute without removing
available provenance from each result: pane- and tab-scoped rows carry the same
worktree, tab and pane parts as wider scopes, and no row SHALL expose an
internal pane id. History lines SHALL retain their capture time, stamped when
the line was written, so rows can show relative age; search SHALL NOT derive
timestamps from line order or invent time evidence: lines replayed by a daemon
reattach have an unknown capture time and their rows show no age. A row label
that does not fit SHALL shorten the worktree part before the tab or program.
The selected result's
preview SHALL show up to two surrounding lines before and after the match, with
the matched line highlighted. Identical lines from one pane SHALL group into a
single row that reports its occurrence count and resolves to the newest
occurrence.

#### Scenario: Worktree search distinguishes tabs and panes

- **WHEN** a worktree search returns lines from tabs with different titles or
  pane titles/programs
- **THEN** each result labels the actual worktree, tab, and pane source in that
  order, without exposing an internal pane id

#### Scenario: Narrower scopes retain full source provenance

- **WHEN** a pane- or tab-scoped search returns a result
- **THEN** its row identifies the owning worktree, tab, and pane title or
  program name

#### Scenario: Compact results retain time and nearby context

- **WHEN** a search result has a recorded capture time and nearby history
- **THEN** its compact row shows the relative age, and the selected result's
  preview shows up to two surrounding lines on either side with the matched line
  highlighted

#### Scenario: A pane out of the session tree has no invented provenance

- **WHEN** a pane history remains searchable after its owning tab leaves the
  live session tree
- **THEN** its row may be labelled by the pane's safe title or program name, but
  SHALL NOT invent a worktree or tab label

#### Scenario: Repeated lines group into one row

- **WHEN** the same pane printed one identical line six times
- **THEN** search shows a single row reporting six occurrences, and confirming it
  jumps to the newest of them

### Requirement: Pane splits are resizable from the keyboard

thegn SHALL provide keyboard resize actions (`resize-left`, `resize-right`,
`resize-up`, `resize-down`) that shift weight between the focused pane's
branch and its neighbor at the nearest ancestor split matching the direction,
by a fixed step, clamped so no pane's share reaches zero. A resize with no
matching-axis ancestor MUST be a harmless no-op with a statusbar hint. The
adjusted weights MUST persist through the existing tab-layout persistence and
survive resurrection.

#### Scenario: Growing the focused pane

- **WHEN** the focused pane sits left of a sibling in a row split and the user
  invokes `resize-right`
- **THEN** the focused pane's weight grows and the sibling's shrinks by the
  step, the frame repaints, and the new weights are persisted

#### Scenario: Resize cannot eliminate a pane

- **WHEN** the user repeats a resize action until the neighbor reaches the
  minimum share
- **THEN** further repeats leave the weights unchanged rather than collapsing
  the neighbor to zero cells

#### Scenario: No matching axis

- **WHEN** the focused tab holds a single pane and the user invokes a resize
  action
- **THEN** nothing changes and a statusbar hint explains there is nothing to
  resize

### Requirement: Panes swap positions from the keyboard

thegn SHALL provide swap actions (`swap-pane-left/right/up/down`) that
exchange the focused leaf with its spatial neighbor in that direction, where
the neighbor is resolved by the same geometry walk as the `Focus*` actions so
focus and swap always agree. The panes exchange tree positions (each adopts
the other slot's weight); focus follows the moved pane. Swapping toward an
edge with no neighbor MUST be a no-op.

#### Scenario: Swap with the right neighbor

- **WHEN** two panes sit side by side at 70/30 and the user invokes
  `swap-pane-right` from the left pane
- **THEN** the panes exchange positions, the moved pane now occupies the 30%
  slot, and focus stays on the moved pane

#### Scenario: Swap agrees with focus

- **WHEN** `focus-down` from a pane would land on pane B
- **THEN** `swap-pane-down` from that pane exchanges it with pane B, never a
  different pane

### Requirement: Pane borders drag-resize with the mouse

Pane frame borders SHALL act as mouse drag handles: pressing on a shared
border and dragging along the split axis shifts weight between the adjacent
branches continuously (same clamps as keyboard resize), committing one
persisted layout on release. Mouse events inside a pane's content rect MUST
remain governed by the existing pane mouse forwarding — chrome drag behavior
binds only to frame cells.

#### Scenario: Dragging a vertical border

- **WHEN** the user presses on the border between two side-by-side panes and
  drags right
- **THEN** the left pane widens live as the pointer moves and the final
  weights are persisted once on release

#### Scenario: Content clicks still reach the application

- **WHEN** a full-screen application has requested mouse reporting and the
  user clicks inside that pane's content
- **THEN** the click is forwarded to the application and no compositor drag
  begins

### Requirement: Panes rearrange by dragging their frames

Pressing and dragging on a pane's frame/title SHALL lift the pane and show a
live drop-target highlight as the pointer moves: hovering another pane's
center region targets a swap; hovering an edge band targets re-anchoring the
dragged pane as a new split on that side. Release commits the highlighted
operation through the same tree mutations as the keyboard; Esc or release
over a non-target cancels with no layout change. Drop-target resolution MUST
be a pure function of the pointer cell and the pane rects, and drag feedback
MUST render as chrome damage. Every drop outcome MUST also be reachable from
the keyboard (swap actions; splits + swaps compose to any re-anchor). The two
outer cells on a two-cell axis SHALL remain in their respective edge bands, so
short and narrow panes retain both opposing anchor targets.

#### Scenario: Drop on a pane center swaps distinct positional slots

- **GIVEN** panes A and B occupy distinct positional slots
- **WHEN** the user drags pane A's frame onto the center of pane B and releases
- **THEN** A and B exchange positions exactly as `swap-pane` would

#### Scenario: Center drop onto another member of the same stack is a no-op

- **GIVEN** panes A and B are members of the same stack and A is expanded
- **WHEN** the user starts dragging A's frame, the stack's expanded member
  changes to B before release, and the user drops on B's center
- **THEN** the layout remains unchanged because A and B share one positional
  slot

#### Scenario: Drop on an edge re-anchors

- **WHEN** the user drags pane A onto the bottom edge band of pane B and
  releases
- **THEN** A is removed from its slot and B's slot becomes a column split with
  B above A

#### Scenario: Esc cancels a lift

- **WHEN** the user lifts a pane and presses Esc before releasing
- **THEN** the drag ends, the highlight clears, and the layout is unchanged

#### Scenario: Drag feedback never recomposes from pane output

- **WHEN** a lifted pane's process writes output mid-drag
- **THEN** the output renders through the normal pane damage path and the drag
  highlight repaints only on pointer motion or drag-state change

### Requirement: Zoom is remembered per tab

thegn SHALL keep the `Ctrl-Alt-z` zoom level (tiled, maximized, full-window)
on each worktree tab, and SHALL keep each tab's focused pane across tab,
worktree and workspace switches. Activating a tab MUST NOT move its focus
unless the remembered pane no longer exists. The chrome MUST follow the active
tab's level. A full-window tab whose focus moves to the sidebar or panel SHALL
show that chrome until focus returns to the center. The level is not
persisted: a restart comes back tiled.

Normal split operations SHALL resolve their anchor against the tab's current
focus when applied, so earlier split and focus inputs in the same input drain
are observed. Pointer focus changes SHALL pass through the same typed session
operation as keyboard focus changes.

#### Scenario: Rapid split and focus inputs retain their order

- **WHEN** the user splits a pane, focuses another pane, then splits again
  before the compositor renders
- **THEN** the second split is anchored beside the pane focused by the preceding
  focus input

#### Scenario: Returning to a zoomed worktree

- **WHEN** the user zooms the second pane of a split in worktree A, switches
  to worktree B, and switches back to A
- **THEN** A shows that same second pane zoomed, and B was shown with its own
  (unzoomed) layout

#### Scenario: A stale focus is repaired

- **WHEN** a tab is activated whose remembered focused pane is no longer in
  its tree
- **THEN** focus moves to the leftmost visible pane

#### Scenario: Keyboard navigation within a saved stack survives restoring tiled

- **WHEN** the user zooms a saved stack, uses Ctrl or Alt vertical navigation
  to focus a collapsed member, and restores tiled view
- **THEN** the original stack expands that same member and keyboard input
  targets the displayed pane, including stacks nested inside splits

### Requirement: Closing a pane preserves useful focus

Each tab SHALL keep a bounded, deduplicated, runtime-only history of the center
panes it has focused, most recent last. Every focus change that lands on a
center pane MUST record it. Closing the focused pane (by action or process exit)
SHALL focus the most recently focused pane still in that tab's tree, activating
it when it is a collapsed stack member. Closing an unfocused pane MUST leave
focus where it is. Closed pane ids MUST be removed from the history. When no
recorded pane survives, focus SHALL keep the existing first-pane fallback. The
history is not persisted.

#### Scenario: Closing the pane you just returned to

- **WHEN** a tab holds panes A, B and C, the user focuses A, then C, then B,
  and closes B
- **THEN** focus lands on C rather than the first pane in tree order

#### Scenario: Closing a background pane

- **WHEN** the user closes a pane that is not focused
- **THEN** focus stays on the same pane and the closed id is dropped from the
  history

#### Scenario: No remembered survivor

- **WHEN** the focused pane closes and no other pane in the history remains in
  the tree
- **THEN** focus falls back to the tree's first pane, as before

### Requirement: A zoomed tab renders as a pane stack

While a tab is maximized or full-window, thegn SHALL draw the focused pane
expanded and every other pane of the tab as a one-row title bar: panes before
it in tree order above it, and panes after it below. A left click on a bar
SHALL focus and expand that pane. When the center is too short to keep a
usable expanded pane under the bars, the bars SHALL be omitted. Directional
focus navigation SHALL use the tab's real split layout at every zoom level, so
it selects the same pane as tiled navigation. Collapsed members of a real stack
SHALL remain reachable at their title-bar rectangles.

#### Scenario: Stack bars show the hidden panes

- **WHEN** the user zooms the middle pane of a three-pane tab
- **THEN** one collapsed title bar is drawn above the expanded pane and one
  below it

#### Scenario: Clicking a bar

- **WHEN** the user clicks a collapsed bar while zoomed
- **THEN** that pane becomes focused and expanded, and the tab stays zoomed

#### Scenario: Directional navigation keeps tiled geometry while zoomed

- **WHEN** the user moves focus by arrow key in a maximized or full-window tab
- **THEN** focus moves to the same pane it would reach in the tab's tiled split
  layout
- **AND** collapsed members of a real stack remain reachable at their title
  bars

#### Scenario: A stack is too narrow to paint its bars

- **WHEN** a stack is laid out in fewer than two columns
- **THEN** collapsed bars are omitted from both rendering and hit-testing and
  the active member keeps the stack's full rect

#### Scenario: A stack bar is not displayed

- **WHEN** an app tab or loading splash replaces the worktree center, or an
  overlay covers the cell where a collapsed bar would otherwise be drawn
- **THEN** a click there MUST NOT activate the hidden stack member
- **AND** existing modal, drawer and pointer-capture routing retains priority

### Requirement: Paired stack geometry uses one layout walk

Rendering and mouse dispatch SHALL obtain pane frames and stack bars from one
shared layout walk. Callers needing only panes or bars MUST NOT allocate a
discarded vector for the unrequested output.

#### Scenario: A nested stack is rendered or hit-tested

- **WHEN** the caller needs both pane frames and collapsed bars
- **THEN** one layout walk supplies both and agrees with the pane-only and
  bar-only geometry for the same tree and rect

### Requirement: Mouse input targets the pane geometry as drawn

thegn SHALL resolve mouse hits against the pane tree as displayed, which is
the stack while zoomed, and never against hidden split geometry. Selection
anchors and drags, wheel scrolling, pane-app mouse forwarding, and border
gestures MUST use the same rects the renderer drew.

#### Scenario: Selecting text in a zoomed pane

- **WHEN** the user drag-selects inside a zoomed pane
- **THEN** the selection starts at the cell under the pointer in that pane

### Requirement: Layout file paths preserve native paths

Layout export and import prompts SHALL trim surrounding whitespace and expand
a leading `~/` against the user's home directory without converting the path
through UTF-8. An extra slash after `~` SHALL NOT discard the home directory.

#### Scenario: Import or export a home-relative layout

- **WHEN** the user enters `~/layouts/dev.json` or `~//layouts/dev.json`
- **THEN** the path resolves beneath the user's home directory and retains its
  native path representation

### Requirement: Host-side drag selection freezes the visible pane grid

A pane press SHALL NOT move its viewport. A press and release within one cell
per axis and 300 milliseconds SHALL focus the pane without selecting or
copying. When a host-side press becomes a drag, thegn SHALL snapshot the
visible styled cells and use that snapshot for rendering, selection, and
release-to-copy until the drag ends. PTY output SHALL continue into the live
emulator while the snapshot is displayed. This SHALL work for normal-screen,
already-scrolled, and alternate-screen panes. Dragging beyond the snapshot's
top or bottom edge SHALL end the freeze and continue with live autoscroll.
After release, the pane SHALL show live content again. The released selection
text remains available to CopySelection until the user clears or replaces it.
CopyPane SHALL ignore that selection and copy the whole configured pane scope.
`PageDown` and `Shift-PageDown` scroll toward the live tail.

For an alternate-screen pane, a host-side drag SHALL use the same visible-grid
snapshot through release while PTY output continues to be recorded.

#### Scenario: Streaming output arrives during a selection drag

- **WHEN** the user starts a host-side drag selection in a normal-screen pane
  and the pane continues to print
- **THEN** rendering and release-to-copy use the same frozen text even when the
  live emulator scrolls or redraws in place

### Requirement: Native touch snapshots reduce to stable terminal gestures

The frontend-neutral input boundary SHALL reduce timestamped contact snapshots
to taps, long presses, one- and two-finger scrollback, and pinches without platform
types or a platform clock. A tap SHALL require release before the long-press
threshold and movement within the tap slop. A long press SHALL fire once after
the threshold while the contact remains held. Two-finger vertical movement
SHALL emit positive deltas toward older output; separation changes SHALL emit
frame-to-frame pinch scale, with values above one meaning the contacts moved
apart. A multi-touch gesture SHALL never also produce a tap or long press.
One contact that leaves the tap slop SHALL scroll what it started on by the
distance it moves and SHALL NOT also tap, unless it started on a resize edge, a
splitter, or a scrollbar, which it drags at once. A contact that started on the
touch accessory row SHALL never scroll or pinch, alone or as one of two.

#### Scenario: A short stationary contact taps once

- **WHEN** one contact begins, remains within tap slop, and releases before
  the long-press threshold
- **THEN** the reducer emits one tap at the initial contact position

#### Scenario: A held contact long-presses once

- **WHEN** one contact remains within tap slop through the long-press threshold
- **THEN** the reducer emits one long press and does not emit a tap on release

#### Scenario: Two fingers scroll terminal history

- **WHEN** two contacts move vertically together without changing separation
- **THEN** the reducer emits scrollback deltas, positive toward older output

#### Scenario: One finger scrolls

- **WHEN** one contact leaves the tap slop over a terminal, the sidebar, or an
  open surface before the long-press threshold
- **THEN** the part it started on scrolls until it lifts, and no tap follows
- **AND** a program that asked for mouse events receives wheel events instead

#### Scenario: A second finger joins a one-finger scroll

- **WHEN** a second contact begins during a one-finger scroll
- **THEN** scrolling continues from the movement of both contacts, and the second
  contact's position alone causes no scroll

#### Scenario: One finger drags a splitter

- **WHEN** one contact that began on a splitter leaves the tap slop
- **THEN** the splitter follows it without a long press first

#### Scenario: A contact on the key row does not scroll

- **WHEN** a contact that began on the touch accessory row moves, alone or with a
  second contact elsewhere
- **THEN** nothing scrolls or pinches and no key is sent

#### Scenario: Two fingers pinch

- **WHEN** two contacts change separation
- **THEN** the reducer emits the frame-to-frame separation ratio and center

### Requirement: The touch Ctrl key applies to the next typed input

While the touch accessory row is shown, its latched Ctrl key SHALL apply to the
next key press or single-character text commit sent to the focused program,
encoded as that key with Ctrl held, and SHALL then clear. A commit of several
characters SHALL be sent as plain text and SHALL also clear the latch.

#### Scenario: Ctrl then a soft-keyboard letter

- **WHEN** the user taps Ctrl in the accessory row and the soft keyboard commits
  `c`
- **THEN** the focused program receives the byte 0x03 and Ctrl is no longer
  latched

#### Scenario: Ctrl then a whole word

- **WHEN** the user taps Ctrl in the accessory row and the soft keyboard commits
  several characters at once
- **THEN** the program receives them unchanged and Ctrl is no longer latched

### Requirement: A starting pane shows what it is waiting on

A pane that exists but has produced no output yet SHALL show its startup
state instead of a blank cell: thegn's own lifecycle phase (`resolving
environment` → `starting sandbox` → `starting shell` → `waiting for shell
prompt`) with elapsed time, and while the prompt is pending the pane's live
descendant processes (argv[0] basename plus clipped args, with the process
age). The card MUST appear only after a short grace so instantly-ready panes
never flash one, MUST disappear on the pane's first output, and MUST retire
itself after a bounded time. Descendant sampling MUST stay off the event
loop, MUST stop as soon as output arrives, and MUST NOT run at all while no
pane is starting, and only for displayed panes. Once shown, a card MUST stay
visible across phase changes. Reattached sessions and program (non-shell)
panes MUST NOT show the shell-prompt card; pre-fork state MUST be keyed by
group, tab and leaf so a card never appears on another tab. Sampled argv
MUST be redacted (URL userinfo, query tokens, sensitive flag values) before
it is drawn. Publishing a sample MUST require that the pane remains a target
with the same pid that was sampled, so a retired pane or replaced process
cannot receive stale progress.

#### Scenario: An instant spawn never flashes the card

- **WHEN** a pane produces its prompt within the grace window
- **THEN** no spawn-progress card is ever drawn for that pane

#### Scenario: The card retires on first output and at the bound

- **WHEN** the pane produces any output
- **THEN** the card disappears and its sampler stops
- **WHEN** the pane stays silent past the bound since its spawn was kicked
- **THEN** the card retires itself and the pane renders as an ordinary pane

#### Scenario: A recognized startup culprit gets a one-line hint

- **WHEN** a descendant's argv[0] matches the culprit table (direnv, nix,
  version managers, prompt frameworks, git, agents, ssh/mosh, sudo/askpass)
- **THEN** the card shows the table's one-line hint for it

#### Scenario: Sampled argv never leaks a secret

- **WHEN** a sampled descendant's argv contains a token-shaped value
- **THEN** the drawn line carries the redaction placeholder, never the value

#### Scenario: Platforms without /proc keep the phases

- **WHEN** the host does not expose a procfs descendant walk
- **THEN** the card shows the lifecycle phase alone and samples nothing

#### Scenario: Nothing waits, nothing polls

- **WHEN** no pane is between its spawn and its first output
- **THEN** no sampler thread exists and no descendant sampling occurs

#### Scenario: A waiting pane keeps its ticker through an exit race

- **WHEN** a pane becomes visible for spawn progress while the ticker thread
  is releasing ownership to exit
- **THEN** the ticker remains active or a replacement starts, so the card
  continues updating without unrelated input

#### Scenario: A retired pane does not regain a sampler slot

- **WHEN** a pane is removed or its pid changes while its descendants are being
  sampled
- **THEN** the completed sample is discarded and cannot recreate the retired
  slot or overwrite progress for the replacement process

### Requirement: Natural PTY exits are reported without termination grace

When a PTY child has already exited, the host SHALL report its exit without
waiting for the configured termination grace, while still terminating any
surviving members of the owned process group. If the child exits during the
grace, the host SHALL detect that exit promptly. Unix teardown SHALL keep the
leader waitable until after the final process-group signal.

#### Scenario: PTY child exits naturally

- **WHEN** a PTY child exits and its output stream reaches EOF
- **THEN** the host reports the child's exit without the termination grace delay
- **AND** any surviving process group members are still killed

#### Scenario: Child exits while teardown grace is pending

- **WHEN** a PTY reaches EOF while its child is still running and the child
  exits during the termination grace
- **THEN** the host detects the exit during that grace and reports it without
  waiting for the full grace interval

### Requirement: A lost transport never discards a running session's pane

When a pane is attached to a session on a selected remote control peer, the host
SHALL retry transport failures with capped, jittered backoff until the session
attaches, an authoritative roster proves it absent, the peer reports a permanent
protocol mismatch, or the user closes the pane. A pane restored while the peer is
unreachable SHALL say that it is retrying. Other sources SHALL keep a bounded
reconnect budget.

When a pane's transport ends without an exit code, the host SHALL keep the
pane's leaf and its session record, whether or not the pane shares its tab with
others, so that the pane can reattach in place. Keeping the leaf does not by
itself make it eligible to reattach or reopen. When the pane shares its tab and
its host proved the session absent, the host SHALL keep the leaf, drop the
session record, and not reopen the leaf automatically while it runs: there is
nothing to reattach, and a retry could open a second replacement shell.

#### Scenario: A remote peer is unreachable for ten minutes

- **WHEN** the connection to a selected remote peer is lost for ten minutes
  while the session keeps running there
- **THEN** the pane reports no exit and reattaches the same session

#### Scenario: A split pane loses its transport

- **WHEN** a pane that shares its tab with others ends without an exit code and
  its session was not proven absent
- **THEN** its leaf and session record stay in the tab

#### Scenario: A split pane's session is absent and its replacement is unknown

- **WHEN** a pane that shares its tab with others ends without an exit code after
  its session was proven absent
- **THEN** its leaf stays, its session record is dropped, and no shell is opened
  in it automatically

#### Scenario: A remote peer returns with another protocol version

- **WHEN** a pane attaches to a session on a selected remote peer and the peer
  reports a permanent protocol mismatch
- **THEN** the pane shows the error and ends without an exit code, and no fresh
  shell is opened

#### Scenario: A split pane's process exits

- **WHEN** a pane that shares its tab with others reports an exit code and was
  not lost to an out-of-memory kill
- **THEN** its leaf is removed from the tab

### Requirement: Tabs reorder and panes move between tabs

thegn SHALL provide `move-tab-left` / `move-tab-right` (default
`Shift+Alt+←/→`) that swap the active tab one slot within its worktree strip
(no wrap; a move past either end is a no-op), and a drag on the tab strip that
shows the lifted tab and an insertion marker, then moves the pressed tab to the
insertion slot under the pointer. The insertion slot includes the positions
before the first and after the last tab. A click switches tabs only on release
without pointer movement, and Esc cancels an armed drag. Releasing outside the
tab strip cancels. A tab drag SHALL cancel if the group's tab order or
membership changes before release, if the release is not part of the held left
button gesture, or if left-button motion has been idle for three seconds.
thegn SHALL provide
`break-pane-to-tab` (default `Ctrl+Alt+Shift+b`) that moves the focused pane
into a new tab right after the active one, and `move-pane-to-prev-tab` /
`move-pane-to-next-tab` (default `Ctrl+Alt+Shift+←/→`) that move the focused
pane beside the focused pane of the neighbouring tab. A tab's last pane MUST
NOT be moved out. A moved pane keeps its pane id, so its PTY and session stay
alive, and the resulting tab order and membership persist with the layout.

#### Scenario: Dragging a tab to the end of the strip

- **WHEN** the first of three tabs is dragged past the last chip and released
- **THEN** it becomes the last tab and remains active

#### Scenario: Clicking a tab

- **WHEN** a tab chip is pressed and released without pointer movement
- **THEN** that tab becomes active without changing the order

#### Scenario: Cancelling a tab drag

- **WHEN** a tab chip is dragged and Esc is pressed before release
- **THEN** the tab order remains unchanged and mouse capture ends

#### Scenario: Cancelling a tab drag after the tab layout changes

- **WHEN** a tab is lifted and another tab is added, removed, or reordered
- **THEN** releasing the pointer leaves the current tab order unchanged

#### Scenario: Cancelling an interrupted or idle tab drag

- **WHEN** a tab lift receives a release without its original left-button press
  or has had no left-button motion for three seconds
- **THEN** the tab order remains unchanged

#### Scenario: Reordering a tab with the keyboard

- **WHEN** the second of three tabs is active and the user invokes
  `move-tab-right`
- **THEN** it becomes the third tab, stays active, and the order is still
  there after detach and restart

#### Scenario: Breaking a pane out

- **WHEN** a tab holds two panes and the user invokes `break-pane-to-tab`
  on one
- **THEN** a new tab right after the active one holds that pane, the process
  in it is the same one that was running, and that tab is active

#### Scenario: Moving a pane to the next tab

- **WHEN** the user invokes `move-pane-to-next-tab` on a pane of a split tab
- **THEN** the pane sits beside the next tab's focused pane with its process
  alive; at the last tab the action is a no-op

### Requirement: The panel lists the layout keys

When `[panel] layout_hints` is on (default), the right panel SHALL show a
"Layout keys" block in its blank tail space, below the section content and
above the pinned Lead footer, listing split, swap, resize, zoom, lock and the
tab / pane move chords as read from the live keymap. The block MUST drop its
lowest-priority rows and truncate text when space is short, MUST never cover
panel content, and MUST NOT take rows from the Lead footer.
Truncation SHALL follow grapheme display widths, and label width SHALL account
for the chord capsule padding and gap painted by the renderer.

#### Scenario: A rebind shows

- **WHEN** the user rebinds `zoom` to another chord
- **THEN** the block shows the new chord on its next frame

#### Scenario: Disabled

- **WHEN** `[panel] layout_hints = false`
- **THEN** no Layout keys block is drawn

### Requirement: Removed tabs keep ordinal titles contiguous

When a terminal tab is removed because its pane exits while its workspace is
parked, remaining ordinal tab titles SHALL match their one-based tab positions,
while custom titles SHALL be preserved.

#### Scenario: A parked terminal tab exits

- **WHEN** a terminal pane exits while its workspace is parked and its tab is
  removed
- **THEN** remaining ordinal tab titles match their one-based tab positions
- **AND** custom tab titles are preserved

### Requirement: Tab chips can use an agent's terminal title

When a tab has its default ordinal title, the tab strip SHALL display the
focused pane's cleaned terminal title prefixed by its tab ordinal when
`[ui] tab_title_from_terminal` is true (default). Custom tab titles SHALL take
precedence. The cleanup SHALL remove spinner prefixes and ignore titles that
are only folder paths.

#### Scenario: A terminal title names a default tab

- **WHEN** a focused pane sets a terminal title for a tab with its default
  ordinal title
- **THEN** the tab chip shows its ordinal followed by the cleaned terminal
  title on the next redraw

#### Scenario: Custom and path-only titles are ignored

- **WHEN** a tab has a custom title, or its terminal title is only a folder path
- **THEN** the chip keeps the custom or default tab title, respectively

#### Scenario: Terminal title labels are disabled

- **WHEN** `[ui] tab_title_from_terminal` is false
- **THEN** the tab strip keeps the stored tab title

### Requirement: The tab strip lays out long titles within its available cells

The center tab strip SHALL use terminal display-cell widths for tab titles.
When all titles fit, it SHALL preserve them unchanged. When they do not,
it SHALL abbreviate longer titles with a middle ellipsis while keeping titles
distinguishable, and SHALL keep the active tab visible. If even minimum-width
titles do not fit, it SHALL show a contiguous window containing the active tab
and report the hidden tab counts on either side.
It SHALL show separate directional counts when both controls fit and a combined
hidden count when the strip is too narrow for both controls. The layout SHALL
reserve enough cells for the active chip and a hidden-count control whenever
both can physically fit, even if that requires shortening the active title
below the normal minimum. When the strip cannot physically fit both, it SHALL
show the active chip alone. A worktree label SHALL yield space to the active
chip when the masthead is narrow.
Overflow chips SHALL be clickable to select a hidden adjacent tab, and the
strip SHALL route vertical wheel input to adjacent tabs while keeping the
selected tab visible. Hovering an abbreviated chip SHALL show its full title in
the status line and restore the prior status when the pointer leaves.

#### Scenario: Long titles share the strip fairly

- **WHEN** full tab titles do not fit in the strip
- **THEN** longer titles are shortened first and retain distinguishing starts
  and endings

#### Scenario: The active tab is beyond the visible window

- **WHEN** the active tab is past the titles that fit in the strip
- **THEN** the visible window moves to include the active tab and shows the
  hidden count before it

#### Scenario: Wide characters are measured in cells

- **WHEN** tab titles contain CJK characters or emoji
- **THEN** their chip widths and truncation use terminal display cells

#### Scenario: Overflow chips select hidden tabs

- **WHEN** a tab window hides tabs and the user clicks an overflow chip
- **THEN** the adjacent hidden tab is selected and becomes visible
- **AND** the control does not overlap the pin or environment chips

#### Scenario: Wheel input scrolls the visible tab window

- **WHEN** the user wheels over the tab-chip area
- **THEN** the active tab moves in that direction and remains visible

#### Scenario: An abbreviated tab reveals its full title

- **WHEN** the pointer enters or moves over an abbreviated tab chip
- **THEN** the status line shows that tab's full title
- **AND** leaving the tab strip restores the status that preceded the hover

### Requirement: The tab strip reflects newly focused tabs before redraw

When a saved preset opens a new tab in the active worktree, the masthead tab
strip SHALL immediately list that tab and mark it as active. The strip SHALL
derive its labels and active index from the live session after tab creation.
Tabs opened, resumed, or forked by an agent SHALL appear in the strip. A tab
addition or rename SHALL be visible on the next rendered frame.

#### Scenario: Opening a saved preset focuses a visible tab

- **WHEN** a saved preset creates and focuses a new tab
- **THEN** the next frame lists the new tab in the active worktree's strip
- **AND** highlights the newly focused tab

#### Scenario: A newly added or renamed tab repaints

- **WHEN** a tab is added or renamed
- **THEN** the next rendered frame shows the updated tab list

#### Scenario: Agent launches update the strip

- **WHEN** an agent opens, resumes, or forks a tab
- **THEN** the next frame includes that tab alongside the existing tabs

### Requirement: A focused pane's split can be rotated

Thegn SHALL provide clockwise and counterclockwise split-rotation actions that
change the orientation and order of the innermost split directly containing the
focused pane's leaf slot. Clockwise rotation SHALL cycle Row[A,B] → Col[A,B] →
Row[B,A] → Col[B,A] → Row[A,B]; counterclockwise SHALL be its exact inverse.
Branch weights SHALL remain attached to their child panes as children reorder.
A lone leaf or pane whose parent is a Stack SHALL be unchanged.

#### Scenario: Rotate a side-by-side pair clockwise

- **WHEN** the focused pane is B in Row[A,B] and the user invokes
  `rotate-split-cw`
- **THEN** the split becomes Col[A,B], placing B below A, and focus remains on B

#### Scenario: A pane in a stack cannot rotate its parent split

- **WHEN** the focused pane is a member of a Stack child
- **THEN** the tree is unchanged

### Requirement: Dropping a file onto a terminal inserts its literal path

Dropping a file onto a terminal pane SHALL insert a shell-quoted repo-relative
path at the prompt without submitting it. Paths beginning with `=` SHALL be
quoted so zsh does not apply its equals expansion.

#### Scenario: Dropping a path beginning with equals at a zsh prompt

- **WHEN** the user drops a file whose repo-relative path begins with `=` onto
  a terminal pane running zsh
- **THEN** the prompt contains the literal path, such as `'=ls'`
- **AND** the command is not submitted until the user presses Enter
