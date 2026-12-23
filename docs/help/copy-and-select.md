---
id: copy-and-select
title: Copy & select
order: 15
parent: terminal-and-panes
actions:
  [
    copy-pane,
    search-pane,
    search-global,
    scroll-up,
    scroll-down,
    paste-register,
    paste-image,
  ]
---

# Copy & select

Getting text out of a pane, and finding it in the first place.

## Copying

| Key                           | Copies                                                                  |
| ----------------------------- | ----------------------------------------------------------------------- |
| `Ctrl-Alt-c` / `Ctrl-Shift-c` | the current selection, or the whole visible pane if nothing is selected |

Drag with the mouse to select; the drag itself copies on release. The text stays
highlighted after you let go, and moves with its line as output scrolls it. The
next key or click clears it, and it disappears once its text is erased, the pane
is resized, or its first line leaves the scrollback.

**Double-click** selects a word and **triple-click** the whole line, including
the parts the terminal wrapped onto other rows. Keep the button down and drag to
grow the selection by words or lines. `[clipboard] word_separators` lists the
characters that end a word. A line that only wrapped because the pane is narrow
is copied as one line, without a line break at the edge.

Set `[clipboard] copy_on_select = false` to only highlight: the copy key then
copies the selection.

**Middle-click** pastes what you last selected (the PRIMARY selection) into the
pane under the pointer, or the clipboard when there is no PRIMARY selection, as
on macOS. Selecting text with the mouse writes PRIMARY through `wl-copy`,
`xclip` or `xsel`.

A pane press
never moves the viewport. Once a press becomes a drag, the pane's visible cells
freeze until release, so streaming output and full-screen redraws cannot change
the text being selected. PTY output continues in the background, and the live
pane appears again after release. Dragging past the top or bottom edge ends the
freeze and resumes live autoscroll. A quick single click within one cell
per direction focuses the pane without selecting or copying. Use `PageDown` or
`Shift-PageDown` to scroll toward the live tail.

If there is no selection, the copy key takes the pane's **visible screen** —
including what you have scrolled back to, not just the live tail.

Text goes out two ways at once, so it works whether or not you are over
ssh: an **OSC 52** sequence to the outer terminal, and the local system
clipboard. Anything copied also lands in the default register (`"`). A copy larger than
the 4 MiB out-of-band limit is refused and reported in the status line.
When the terminal accepts the OSC 52 write, the status line reports that the
copy was sent to the terminal clipboard.
Copies thegn makes itself (the copy keys and drag-to-copy) report failed or
abandoned OSC 52 writes the same way.
Pane output cannot read the outer clipboard, and writes are opt-in through
`[clipboard] allow_pane_writes`; see
[[daemon-and-sessions]].
The panel's Logs `y` and `Y` use the same system-clipboard and OSC 52 paths, as does the git Commits `y` (copy sha; see [[panel]]).

Selections are anchored to their **content**, not the screen: scroll the
viewport and the highlight stays on the lines you picked.

> A pane running a mouse-aware app (htop, lazygit) gets left-button presses and
> drags forwarded to it instead. Hold `Shift` to bypass the app and select
> host-side — the convention every terminal uses.

## Scrollback

`Alt-PgUp` / `Alt-PgDn` walk the focused pane's history. Copying while
scrolled takes what you can see.

## Finding text

| Key          | Scope                      |
| ------------ | -------------------------- |
| `Ctrl-Alt-/` | the focused pane's history |
| `Ctrl-/`     | every pane at once         |

Both are incremental: type, arrow through matches, `↵` to jump. The
[[command-palette]]'s `/` mode is a different thing — it searches **file
contents** in the worktree rather than terminal output. See [[search]].

## Replay

`Alt-r` opens time-travel replay of the focused pane — scrub back through
what it printed. Replay and `export-cast` (also available as `e` inside replay)
use the focused center pane. They are unavailable for the corner pin, which does
not keep byte replay history; see [[drawer-and-corner]]. Whole-session recording
(`Ctrl-Alt-r`) is separate and is unaffected.

Needs `[replay]` enabled; see [[configuration]]. When the replay overlay shows
the **partial history** badge, earlier output was evicted or a chunk was
truncated, so replay/search/export may not have the terminal state from before
the retained window. `e` exports the retained history as a `.cast` file under
the recordings directory; when history is partial, the toast and cast marker
identify it as partial.

In the native GUI, replay and cast export also use the selected pane's retained
scrollback and current screen. Export writes that pane-only cast with owner-only
permissions; whole-session recording remains a separate action.

## Registers

Yanks land in named registers, vim-style. `"` is the default and `+` is
the system clipboard. Registers live in memory only by default, so yanked
text is never written to disk and does not survive a restart. To keep them
across restarts, set `[clipboard] persist_registers = true`; the text is then
stored in the state database (`"+` is never stored). The native GUI client
instead keeps its registers in `client-prefs.json` (per profile), so a yank
survives a restart there. **Paste from register** (palette, or bind
`paste-register`) prompts for the register character and pastes it into the
focused pane.

In the native GUI client both register actions open a filterable list.
**Paste from register** lists every register that holds text, each with a
preview, then the system clipboard (`+`); **Copy selection to register** lists
every register name, so an old one is overwritten knowingly. `↵` applies the
highlighted entry and `Esc` leaves everything as it was. The client keeps its
registers in its own settings file (`client-prefs.json`), not in the state database.

**Paste safety.** When the program in the pane has turned on bracketed paste
(shells and editors usually do), thegn wraps the paste in the bracket markers
and removes every escape and other control character except tab, newline and
carriage return from the text first, so a pasted payload cannot close the
bracket and have the rest run as typed input. Newlines inside the bracket are
left alone, so the program decides whether they run. When the program has not
turned bracketed paste on, thegn cannot make a paste safe: the text reaches it
as ordinary keystrokes, newlines included. Review text you copy from an
untrusted page before pasting it into such a program.

## Paste an image

**Paste image** (palette, or bind `paste-image`) takes a screenshot straight
off the clipboard into the focused pane — handy for agent CLIs that accept an
image by file path. thegn reads the clipboard image **once** (only when you run
the action — never on a watcher or timer), checks it against
`[clipboard] max_image_bytes` (10 MiB by default), and drops it as a
generated-name PNG:

- a **local** pane gets a file under thegn's runtime paste dir (`0700` dir,
  `0600` file), and its absolute path is pasted;
- a **remote** pane (ssh / provider worktree) has the bytes streamed over the
  worktree's existing ssh control channel into a confined drop dir in your own
  account (`[clipboard] remote_dir`), and the **remote** absolute path is
  pasted (a relative `remote_dir` is taken from the remote worktree directory).

The register paste `"` `+` does the same when the clipboard holds no text —
text always wins. Old drops are swept on the next paste (`[clipboard]
keep_hours`); nothing runs in the background. Needs a clipboard-image tool
(`wl-paste`, `xclip`, or `pngpaste`); without one you get an honest status
message and nothing is sent. See [[configuration]] for `[clipboard]`.

See [[terminal-and-panes]] for panes and splits, and
[[terminal-compatibility]] if OSC 52 copy is not reaching your clipboard
(`thegn doctor` reports whether your terminal supports it).
