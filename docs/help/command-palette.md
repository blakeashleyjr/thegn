---
id: command-palette
title: Command palette
order: 8
actions:
  [
    palette,
    switch-font,
    switch-account,
    switch-bundle,
    switch-profile,
    switch-identity,
    cycle-theme,
    connect-root,
    clone-open,
    new-environment,
    setup-wizard,
  ]
---

# Command palette

`Ctrl-Space` opens the universal palette. It brings actions, worktrees, files,
issues, settings and help into one searchable surface. Settings search uses
documented configuration keys, section names and the generated reference title;
selecting a setting opens that reference. Terminal output and pull requests /
CI are empty source slots for now. Type a query to filter, `↵` runs the selected
row, `Esc` closes, and `Tab` cycles modes. Each action row shows its effective
chord.
Search also accepts the CLI spelling for mapped operations, such as
`thegn ci runs`, `thegn merge list`, `thegn diff`, and `thegn search`.

## Sections

In All mode, matching rows are grouped in this order:

1. **Actions** — built-in and configured actions.
2. **Worktrees** — workspaces and worktrees to open.
3. **Files** — snapshot entries such as recently opened files. Use `>` to
   search worktree file paths, or `/` to search file contents.
4. **Terminal output** — a source slot for matching output rows; the current
   palette snapshot does not populate it.
5. **Pull requests** — an empty source slot for pull requests and CI.
6. **Issues** — issues.
7. **Settings** — the generated configuration reference.
8. **Help** — help topics.

Each section has a small result limit in All mode. A prefix selects one mode,
so other sections no longer compete for rows. The full terminal history search
is a separate surface; see [[search]].

## Modes and prefixes

Type a prefix at the start of the query, or press `Tab` to cycle through modes.
The no-prefix mode searches across sections. Pressing `Esc` with an empty mode
prefix clears it and returns to All before the palette is dismissed.

| Prefix   | Mode            | Finds                                                           |
| -------- | --------------- | --------------------------------------------------------------- |
| _(none)_ | All             | Actions and available matching sections                         |
| `:`      | Actions         | Actions only                                                    |
| `~`      | Worktrees       | Workspaces and worktrees, ranked by use                         |
| `>`      | Files           | File paths                                                      |
| `/`      | Content         | File contents in the focused worktree                           |
| `@`      | Git             | Branches, commits, stashes and tags                             |
| `#`      | Symbols         | Symbols in the focused worktree                                 |
| `!`      | Tasks           | Runnable tasks                                                  |
| `$`      | Problems        | Diagnostics and problems                                        |
| `%`      | Tests           | Discovered tests                                                |
| `^`      | Pull requests   | Pull requests and CI (empty source slot for now)                |
| `&`      | Issues          | Issues                                                          |
| `=`      | Settings        | Documented configuration keys and sections                      |
| `?`      | Help            | Help topics only                                                |
| `\|`     | Terminal output | Terminal output source (no rows in the current palette)         |
| `h:`     | History         | Local Atuin history (requires `[palette] atuin_history = true`) |

Symbol search uses language servers that are already running and never starts
one.

## Ranking

Sections keep the order above. Within a section, exact matches rank first,
then labels that start with the query, then word beginnings, then fuzzy
matches. Matching ignores case unless the query contains an uppercase
letter. How often and how recently you use an item breaks ties between
matches of the same quality; the `~` worktree opener uses that frecency to
rank workspaces and worktrees.

Actions stay at the top of the All results. Help appears only when no action
or worktree has a strong word-start match. Type `?` to search help directly;
that mode shows matching help topics without the All-mode cap.

## Terminal output and MCP

The `|` mode selects the palette's terminal-output source, but the current
palette snapshot does not populate that source. For retained terminal history,
`Ctrl-Alt-/` searches the focused pane and `Ctrl-/` searches across panes in
the active worktree. Those overlays are separate from the palette.

MCP clients can call `sessions_search` for daemon-retained terminal history
only when the server has `[mcp] terminal_search = true` and the client has
`read` scope. Results are redacted and bounded by the daemon. This MCP search
is separate from the palette and terminal search overlays; see
[[agent-integrations]] and [[search]].

## Atuin history (experimental)

Set `[palette] atuin_history = true` to enable `h:`. Search runs the local
`atuin search` CLI with a 50-result cap and a short timeout. Results are limited
to the active worktree path; type `h:*query` to search all local history. Press
Enter to insert the selected single-line command into a local shell prompt. It
is never submitted. History is unavailable for remote worktrees and stream
panes, and the feature is off by default. This is a small experiment alongside
Atuin's own `Ctrl-R` interface.

## Notable actions

- **Connect to root** jumps from a shell nested in a subdirectory to the
  owning worktree's tab.
- **Clone and open** clones a pasted git URL off-loop and opens it as a
  project.
- **New environment…** opens the add-environment wizard (`[env.<name>]`). It
  offers `local`, `ssh`, `sprites` and `vercel` on stable; additional cloud
  providers are available on the dev channel.
- **Welcome tour…** reopens the first-run [[onboarding]] tour. Press `a` on
  its first screen for the classic setup wizard, also opened by
  `thegn setup`.

These are ordinary actions. Bind a chord to any of them with `[keybinds]`,
for example `connect-root = "Alt ."`. Custom `[[actions]]` configured for the
palette appear alongside built-in actions; see [[configuration]].

Account, bundle, profile, identity, font and theme switchers are actions too.
**Switch font** (`Alt-f`) in the GUI reports that only one bundled monospace
face (DejaVu Sans Mono) is available; its regular, bold and oblique files are
styles of that same family, not selectable terminal families. The Display
settings tab shows the same status.
**Switch identity** pins a named per-tool identity (git config, git SSH key,
`gh` config, GnuPG home, agent accounts) at the focused scope. Each tool it
sets overrides that credential for panes launched afterward, and tools it
leaves unset fall through. It is the reusable, mix-and-match form of a
profile's or bundle's `identity =`.
**Switch profile** launches or focuses a whole-process profile. While its
switcher is open, `Ctrl-Alt-↑/↓` reorders profiles; that order is saved to
`~/.config/thegn/profiles-order.json` (shared across profiles) so it sticks.
The new process starts from the shared profile base and applies that profile's
own config, identity, workspace admission, and credentials. Known source
credential variables and credential path selectors are cleared before the
terminal starts; switching does not copy workspace files or identity bindings.
