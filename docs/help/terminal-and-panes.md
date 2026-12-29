---
id: terminal-and-panes
title: Terminal & panes
order: 4
contexts: [zone:center]
actions:
  [
    enter-replay,
    export-cast,
    toggle-recorder,
    new-tab,
    new-terminal,
    new-pane,
    launch-menu,
    split-down,
    split-right,
    close-pane,
    zoom,
    redraw,
    sync-panes,
    next-tab,
    prev-tab,
    copy-pane,
    toggle-key-lock,
    scroll-up,
    scroll-down,
    lazygit,
    yazi,
    editor,
    open-in-ide,
    show-diff,
    save-layout,
    apply-layout,
    export-layout,
    import-layout,
    detach,
    quit,
    quit-kill,
    focus-left,
    focus-right,
    focus-up,
    focus-down,
    resize-left,
    resize-right,
    resize-up,
    resize-down,
    swap-pane-left,
    swap-pane-right,
    swap-pane-up,
    swap-pane-down,
    rotate-split-cw,
    rotate-split-ccw,
    move-tab-left,
    move-tab-right,
    break-pane-to-tab,
    move-pane-to-prev-tab,
    move-pane-to-next-tab,
    nav-left,
    nav-right,
    nav-up,
    nav-down,
  ]
---

# Terminal & panes

The center is a real terminal multiplexer: each worktree tab holds a tree
of PTY panes.

Below 20 columns or 5 rows, the workspace pauses its normal frame and shows a
`Terminal too small` message until the terminal is resized.

## Tabs

When a tab still has its default number, its chip shows the focused pane's
terminal title when available. Leading spinner glyphs and titles that are only
folder paths are ignored. A custom tab name takes precedence. Set
`[ui] tab_title_from_terminal = false` to keep numeric tab labels.
When the center strip is crowded, longer tab titles use a middle ellipsis and
the strip keeps the active tab visible with counts for tabs hidden on either
side. Chip widths follow terminal cells, including for CJK titles and emoji.
Click an overflow count to reveal the adjacent hidden tab, or use the mouse
wheel over the tab chips to move through tabs. Hover an abbreviated chip to
show its full title in the status line.

- `Alt-t` — new tab on the _same_ worktree; `Alt-T` — a standalone
  terminal tab (no worktree).
- `Alt+1..9` selects a top-level app tab; `Alt+Shift+]` / `Alt+Shift+[` cycle
  them forward / backward.
- `Alt-←/→` — move to the pane on the left / right (see Splits); at the pane
  edge, with no pane left in that direction, it switches to the previous / next
  tab. It never focuses the [[sidebar]] / [[panel]] — that is `Ctrl-←/→`.

Falling off the pane edge is the usual way to change tabs, so `next-tab`
and `prev-tab` carry no chord of their own. Bind them in `[keybinds]` if
you want a direct key.

### Rearranging tabs and panes

- `Shift-Alt-←/→` (`move-tab-left` / `move-tab-right`) — move the active tab
  one slot left / right in the strip. It stops at either end (no wrap). You can
  also **drag a tab chip** along the strip; the lifted chip and insertion marker
  show the drop position, including before the first or after the last tab.
  Release outside the strip or press `Esc` to cancel. A click switches tabs
  when released without moving. A drag cancels if its press is interrupted, the
  tab layout changes, or left-button motion stops for three seconds. Tab order
  is saved with the layout, so it survives detach and restart.
- `Ctrl-Alt-Shift-b` (`break-pane-to-tab`) — move the focused pane into its own
  new tab, placed right after the current one. Nothing happens when it is the
  tab's only pane.
- `Ctrl-Alt-Shift-←/→` (`move-pane-to-prev-tab` / `move-pane-to-next-tab`) —
  move the focused pane into the previous / next tab, beside that tab's focused
  pane, and follow it there. No wrap, and the last pane of a tab stays put.

A moved pane keeps its process: the shell, its scrollback and its agent
session carry on unchanged. All five are in the command palette, and the panel
footer lists their live chords (see [[panel]]).

## Splits

- `Alt-p` — smart split (along the pane's longer dimension)
- `Alt-n` / `Alt-N` — split down / split right
- `Ctrl-←/↓/↑/→` (or `h/j/k/l`) — move focus between panes and out to the
  [[sidebar]] / [[panel]]
- `Alt-←/→` — move to the pane on the left / right, but a move that runs off
  the pane edge falls through to a previous / next tab switch, so one key walks
  the row of panes and keeps going into tabs. Unlike `Ctrl-←/→` it never steps
  into the [[sidebar]] / [[panel]].
- `Alt-↑/↓` — move to the pane above / below; at the top / bottom pane it
  switches to the previous / next worktree within the current project. This
  never focuses the top / bottom bars — that is `Ctrl-↑/↓`.
- `Alt-H/J/K/L` — swap the focused pane with its neighbour; `Ctrl-Shift-←/↓/↑/→`
  — resize it (tab and pane moves are under "Rearranging tabs and panes" above)
- `Alt+]` / `Alt+[` (`rotate-split-cw` / `rotate-split-ccw`) — rotate the
  focused pane's innermost split, changing side-by-side panes to stacked panes
  and cycling their order. Repeating the action cycles through all four
  arrangements.
- `Ctrl-Alt-z` — zoom the focused pane; cycles tiled → maximized → full-window
  → tiled (see Zoom below)
- `Ctrl-Alt-y` — sync panes: broadcast typed and pasted input to every pane in the tab

Closing the focused pane (or its process exiting) moves focus to the pane you
most recently used in that tab that is still open, so a close lands you back
where you were rather than on an arbitrary neighbour. Closing an unfocused pane
leaves focus where it is.

### Zoom

`Ctrl-Alt-z` grows the focused pane in two steps: **maximized** fills the
center while the sidebar, panel and bars stay; **full-window** hides the side
chrome too, keeping only the bars `[ui] fullscreen_keep_masthead` /
`fullscreen_keep_statusbar` leave up. A third press goes back to the split.

- While zoomed the tab is drawn as a **stack**: the focused pane expanded, and
  every other pane collapsed to a one-row title bar above or below it, in
  order. The statusbar shows `MAX` / `ZOOM`.
- **Click a collapsed bar** to expand that pane. Arrow-key focus follows the
  tiled split layout at every zoom level, so each direction reaches the same
  pane it would in the unzoomed tab. Collapsed members of a real stack remain
  reachable at their title-bar positions. At an edge, navigation carries on as
  usual (worktree switch / bars).
- Zoom is **per tab**: each worktree tab remembers its own zoom and pane. Leave
  a zoomed worktree and come back, and the same pane is still zoomed. Other
  worktrees keep their own layout. Moving focus to the sidebar or panel from a
  full-window tab brings the chrome back until focus returns. A restart comes
  back tiled.
- Mouse selection, the wheel and pane apps all target the expanded pane.

### While a pane is starting

A pane that has been opened but has not printed its prompt yet is not blank:
it shows a small dim card with what the pane is doing right now.

- The first line is thegn's own phase — `resolving environment`,
  `starting sandbox` (local sandbox wrappers only), `starting shell` or
  `waiting for shell prompt` — with the time spent in that phase. Panes that
  run a program rather than a shell, and reattached sessions, get no card.
- Under it, the live child processes under that pane's shell (up to three,
  Linux only), each with its age: `direnv export bash 0.6 s`,
  `nix print-dev-env 2.1 s`. Program names come from the kernel's process
  table; arguments are clipped, and URL credentials, URL query tokens and
  `--token=…`-style values are redacted before drawing (best effort: a bare
  positional secret cannot be recognised by shape).
- When a known startup culprit is recognised, a one-line hint follows it, e.g.
  `direnv is loading .envrc` (version-manager init, prompt framework init,
  prompt git status, agent startup or key prompt, connecting, waiting for
  input).

The card appears only after a short grace (~150 ms) so a pane whose shell is
promptly ready never flashes one, disappears on the pane's first output, and
always retires itself within 30 s — a pane that stays silent past that is left
alone. Nothing is polled while no pane is starting.

## Launch menu

`Ctrl-Alt-l` (or the **Launch menu** command in the [[command-palette]]) opens a
picker that launches something into the active worktree: your `[[presets]]`
first (each with its description), then the same agents, tools, and `shell` the
new-worktree wizard offers.

- Picking an **agent** opens a new tab running it and remembers it as the
  worktree's agent (so a restart and the activity dots follow the launch).
- Picking a **tool** or **shell** opens a new tab; the remembered agent is left
  alone.
- Picking a **preset** applies its whole shape: `mode = "split"` opens all its
  commands as an even split in one new tab, `mode = "tabs"` opens one tab per
  command. Each command resolves first as an `[[agents]]`/`[[tools]]` name (with
  its command, sandbox, and provider), otherwise runs via the login shell. A
  preset never changes the remembered agent — it only launches panes.

Presets are declared in `[[presets]]` (name, description, `commands`, `mode`,
worktree-relative `cwd`, an `env` overlay, and an optional saved-`layout` ref).
A saved layout loads off the UI thread with status `Loading preset <name>…`,
then opens in a new tab; a missing layout falls back
to the commands. If you switch worktree while it loads, the preset is not
applied. Put secrets behind `env:`/`file:` refs, never raw. A
`[[worktree_templates]]`
entry can carry `preset = "<name>"` to open with that shape at creation, and
`thegn open <repo> --preset <name>` applies one on arrival (see [[cli]]).

### Resize & move

- `Ctrl-Shift-←/↓/↑/→` — **resize** the focused pane one step toward that side,
  growing it and shrinking the neighbour it shares that border with. It stops
  before a pane collapses to nothing, and a direction with no neighbour to give
  up room says so in the statusbar rather than doing anything.
- `Alt-Shift-h/j/k/l` — **swap** the focused pane with the neighbour in that
  direction (the same neighbour `Ctrl`-focus would land on). The two panes trade
  places, each adopting the other's slot size, and focus follows the pane you
  moved. A whole stack moves as one unit. Both resize and swap survive detach —
  the new weights persist with the tab layout.
- **Mouse on a pane's frame** — clicking a pane's title bar or outer edge
  focuses that pane (without typing into it), the same click a drag starts
  from: press on the frame and move to **rearrange** — drop onto a pane to
  swap with it, onto an edge to anchor beside it. On a pane only two cells
  wide or tall, each outer cell still targets its corresponding edge. `Esc`
  abandons the drag and a release without motion never moves anything.
- **Drag a file onto a pane** — press on a file in the panel's Files list and
  drag it onto a terminal pane to type its repo-relative path at the prompt,
  shell-quoted when needed (`a b'c.txt` becomes `'a b'\''c.txt'`). Nothing is
  executed: the path is inserted like a paste, and you press `Enter` yourself.
  A path holding control characters is refused, a plain click still just
  selects the row, and a release anywhere other than a center pane (sidebar,
  panel, drawer, an open popup) does nothing.

## Tools, scoped to the focused worktree

- `Alt-g` lazygit · `Alt-e` `$EDITOR` · `Alt-/` git diff
- `Alt-y` / `Ctrl-Alt-f` — the bottom files drawer (see [[drawer-and-corner]])

**Open focused worktree in IDE** (`open-in-ide`) is a separate palette action:
it hands the whole worktree to the provider selected by `[editor] provider` (and
the trusted `[workspace.<slug>] editor` override). Windowed providers launch
detached; terminal providers open in a thegn tab. It has no default chord, so
use the [[command-palette]] or bind the action id yourself. The `editor` action
and `Alt-e` remain the terminal editor tool.

IDE handoff is **outbound only**: thegn asks your editor to open a worktree or
file (this action, the Ctrl-O file-open keys, and `editor.open` on the control
API and MCP), and nothing hands work back into thegn from an IDE or the OS;
thegn registers no `thegn://` link handler or desktop/OS URL association,
ships no IDE extension, and has no IDE-specific reveal request or socket. The
`thegn://` names
in the MCP resource list identify documents inside MCP, and a pairing link is
something thegn shows you for a companion to open; neither is a link handler.

## Copy, search, replay

- `Ctrl-Alt-c` (or `Ctrl-Shift-c`) — copy the selection, or the whole
  visible pane when nothing is selected. Mouse drags select and copy on
  release.
- `Ctrl-Alt-/` — search the focused pane's history; `Ctrl-/` searches
  across panes. Every hit says which worktree, tab and program it came from,
  and how long ago the line was captured.
- `Alt-r` — time-travel replay of the focused pane. Replay is enabled by
  default on stable and the starter config; set `[replay] enabled = false` to
  turn off its bounded per-pane history. `Ctrl-Alt-r` toggles the session
  recorder.
- Inside replay, `e` (or the **export-cast** palette action) writes the
  retained history to an asciicast `.cast` file under the recordings dir and
  reports the path and the timespan it covers. It is honestly a tail — only what
  the `[replay]` budget still holds — and fails with a clear message when replay
  is disabled or the pane has nothing recorded.
- In the native graphical client, **export-cast** asks before saving a separate
  copy of the replay or the selected pane's history. Cancel leaves the recordings directory untouched;
  confirming after the shown replay has changed or closed reports a failure
  without writing.

[[copy-and-select]] covers all of this properly, including scrollback,
registers, and what happens over ssh.

## When keys collide

Every chord thegn does not bind passes through to the pane with its modifiers
intact, whether or not the keymap is locked. `Ctrl-g` locks the keymap, letting
a TUI use chords thegn owns. Use it when a TUI inside the pane needs those
chords.

## Fixing a garbled screen

`Ctrl-Shift-l` forces a full redraw — the classic Ctrl-L "fix my screen"
escape hatch. Reach for it if the display drifts (repeated or leftover
lines) after the outer terminal window regains focus: some terminals
repaint their alt screen imperfectly and thegn gets no event to heal it
automatically.

## Layouts

Named layouts snapshot a tab's pane tree: save, apply, export, and import
them from the [[command-palette]]. Export and import paths accept `~/...` for
files under your home directory.

## Leaving

- **detach** — leave everything running and drop back to your shell.
- **quit** — close the UI; daemon-backed panes keep running.
- **Quit and kill sessions** (`quit-kill`) — the explicit "I'm done":
  ends the sessions too.

When a restored or crashed pane shows the bottom relaunch prompt, credential-
shaped command arguments are redacted on screen. Pressing `Enter` still replays
the original command line.

Only the first two are things you reach for daily; `quit-kill` has no
default chord and lives in the palette. [[daemon-and-sessions]] explains
what survives which.
