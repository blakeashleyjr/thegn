---
id: search
title: Search
order: 9
actions:
  [
    search-pane,
    search-global,
    palette-files,
    palette-content,
    search-replace-open,
  ]
---

# Search

Start at the [[command-palette]] (`Ctrl-Space`) for actions, files, file
contents, and other searchable sections. Other search surfaces have their own
keys:

| Key               | Searches                                  |
| ----------------- | ----------------------------------------- |
| `Ctrl-Alt-/`      | the **focused pane's** printed output     |
| `Ctrl-/`          | every pane in the **active worktree**     |
| palette, `/` mode | **file contents** in the focused worktree |
| palette, `>` mode | **file names** — fuzzy-open a file        |
| `Ctrl-Shift-H`    | **Search & Replace** across the workspace |
| `F1`, then `/`    | search the help pages                     |

## Terminal search

`Ctrl-Alt-/` and `Ctrl-/` are incremental: results narrow as you type,
`↑↓` walks matches, `↵` jumps to one. Cross-pane search labels each hit
with the pane it came from, so it doubles as "which of these six
terminals printed that error".

Searching never stalls typing or redrawing, even at workspace scope over
hundreds of thousands of lines: matching runs on a background thread and the
list says `searching…` until the ranked results are in. Pressing `↵` in the
meantime jumps to the best hit as soon as it is found.

Each hit is labelled **worktree · tab · program**, followed by how long ago the
line was captured (`now`, `3m`, `2d`), so two panes running the same program in
different tabs are told apart and an error from three days ago does not look
like one from three minutes ago. The panel under the list previews the matched
line with the two lines either side of it, the match highlighted, so you can
recognise the context before you jump. Opening the overlay with an
empty query lists the pane's most recent lines instead of an empty box.
Identical lines from one pane are grouped into a single row labelled with the
repeat count, and `↵` goes to the newest of them.

`↵` scrolls the pane to the exact grid line when the terminal emulator still
holds it and highlights the match. The mark stays until the next key or a
scroll. `n` and `N` step to the next and previous hit without reopening the
overlay; the status line shows which match you are on. When the line has
already scrolled out of the emulator's grid, or came from a full-screen app,
the status line says so and points you to replay (`Alt r`), which has the full
history, instead of scrolling to an unrelated line.

Matching is **literal** by default: the query is a substring, case-insensitive
unless it contains an uppercase letter (smart case). Hits are ranked by match
quality, then most recent first. These keys work in the overlay; the footer
lists them:

| Key      | Effect                                              |
| -------- | --------------------------------------------------- |
| `Alt+c`  | toggle exact case (turns smart case off)            |
| `Alt+w`  | toggle whole-word matching                          |
| `Alt+r`  | toggle regex matching (as in [[search-replace]])    |
| `Alt+f`  | toggle fuzzy matching and back                      |
| `Ctrl+r` | cycle through your recent queries from this session |

Recent queries are kept in memory only, so they are gone after a restart.
The active controls show as `Aa`, `ab`, `.*` and `~` chips beside the scope
in the overlay header.

`Alt+e` filters to common error lines, including compiler errors, and `Alt+a`
filters to panes running configured agent CLIs. `Alt+d` searches captured
commands once per run, so output that mentions the command is not included.
Commands are available only when a pane in the current scope has reported
OSC 133 prompt marks; otherwise the header explains that the integration is
unavailable. Enter on a command result offers `c` to copy the exact command,
`r` to choose a rerun, and `v` to inspect the pinned command and its origin.
Arrow keys scroll the command view. A second Enter confirms the rerun only when
the originating shell is at an untouched prompt. Commands that cannot be
replayed as literal paste are copy-only. Esc closes the search and cancels that
choice. If the originating pane is closed or replaced, or its captured run has
gone away, the command is not sent.

`Ctrl-/` starts at the active worktree. `Tab` widens the scope and `Shift-Tab`
narrows it, through pane, tab, worktree and workspace. Workspace covers every
worktree in the active workspace; there is no wider scope. These scopes are the
presets for how far a search reaches.

The source is the output buffer thegn keeps for each pane: a bounded in-memory
ring of the lines the pane printed. It is not your shell history, and it is not
the terminal's own scrollback. A pane with no output yet shows "no output yet".

Command capture needs OSC 133 prompt marks from the shell. For zsh, add this
snippet to `.zshrc` to emit the prompt and command boundaries:

```zsh
autoload -Uz add-zsh-hook
__thegn_prompt_end() { print -Pn '\e]133;D\a'; }
__thegn_command_start() { print -Pn '\e]133;C\a'; }
add-zsh-hook precmd __thegn_prompt_end
add-zsh-hook preexec __thegn_command_start
PROMPT=$'%{\e]133;A\a%}'$PROMPT$'%{\e]133;B\a%}'
PS2=$'%{\e]133;A;k=s\a%}'$PS2$'%{\e]133;B\a%}'
```

Command records become available after the shell emits OSC 133 `B`, the
input-boundary mark immediately before a command. Prompt-start marks alone do
not enable capture. The snippet marks zsh continuation prompts so they are
excluded from multiline commands. Captured commands apply backspace editing and
are marked truncated if they exceed the 4 KiB capture limit. Records follow the
pane's bounded output history and are removed when their history position is
evicted.

`[search] max_results` caps how many hits are collected — raise it for a
big scrollback, lower it if searching feels heavy. When the cap is reached
the footer shows `N of M+ · too many results` — the count is a lower bound, so
narrow the query or scope. See [[configuration]].

## File search

The [[command-palette]] handles files. `/` greps **contents** in the
focused worktree; `>` fuzzy-matches **paths**. Both open what you pick in
the drawer or an editor pane.

The IDE presets map familiar chords onto the palette and search actions. With
`keymap_preset = "vscode"`, `Ctrl-P` opens `>` mode (go to file),
`Ctrl-Shift-P` opens the universal palette, and `Ctrl-Shift-F` opens `/` mode
(find in files). With `"jetbrains"`, `Ctrl-Shift-A` and `Ctrl-E` open the
universal palette, while `Ctrl-Shift-F` opens Search & Replace. Recent files
appear in the palette's Files section, after Actions and Worktrees when those
sections have hits. The file picker only lists paths once you type a query.

Content search matches the query as literal text, ignoring case unless the
query contains an uppercase letter. It honours `.gitignore`, skips dotfiles
unless `[palette] content_search_hidden = true`, and always skips `.git`,
symlinks, binary files, and files over 2 MiB. Each keystroke cancels the
previous query's search.

This is the one people mix up: `Ctrl-/` searches what the active worktree's
terminals _printed_, the palette's `/` searches what is _on disk_.

## Searching this help

`/` inside the help overlay searches every page. Titles match fuzzily and
bodies by substring; each hit shows the line it matched, and `↵` jumps
straight to that section. A page mentioning your term several times gives
you one result per mention, so you land on the right one. See [[help]].

## Related

- [[copy-and-select]] — scrollback, selections, and registers
- [[panel]]'s **work → attention** section is search-adjacent: it surfaces
  failing CI across every worktree without you asking
