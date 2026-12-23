---
id: quick-reference
title: Quick reference
order: 18
actions: []
---

# Quick reference

These are the default chords. Start at the [[command-palette]] (`Ctrl-Space`)
for actions, files, file contents, and other searchable sections. [[search]]
covers terminal search, Search & Replace, and help search. [[keybindings]] is
generated from your config, including rebinds; [[config-reference]] lists
every shipped config key.
`Alt-x` means hold Alt and press x; `Alt-X` means Alt+Shift+x.

## Move around

| Keys                          | Does                                                                                            |
| ----------------------------- | ----------------------------------------------------------------------------------------------- |
| `Alt-←` / `Alt-→`             | Focus the neighbouring pane, then sidebar or panel; at an outer edge, previous / next tab       |
| `Alt-↑` / `Alt-↓`             | Focus the neighbouring pane; at an outer edge, previous / next worktree                         |
| `Ctrl-←↓↑→` or `Ctrl-h/j/k/l` | Move focus only; never switch tab or worktree                                                   |
| `Shift-Alt-↑` / `Shift-Alt-↓` | Previous / next project                                                                         |
| `Alt-1..9`                    | Jump to worktree N in sidebar order                                                             |
| `Ctrl-1..9`                   | Jump to project N; needs a terminal that sends modifyOtherKeys (see [[terminal-compatibility]]) |
| `Alt-o`                       | Switch project                                                                                  |
| `Alt-s` / `Alt-.`             | Focus the sidebar / diff and PR panel                                                           |
| ``Alt-` ``                    | Bounce between the projects and terminals regions                                               |

## Create

| Keys    | Does                                          |
| ------- | --------------------------------------------- |
| `Alt-W` | Create a project by opening or cloning a repo |
| `Alt-w` | Create a worktree, then choose what to run    |
| `Alt-t` | Create a tab on the same worktree             |
| `Alt-T` | Create a terminal tab                         |
| `Alt-p` | Create a smart split                          |
| `Alt-n` | Split down                                    |
| `Alt-N` | Split right                                   |

## Tools and panels

| Keys                            | Does                                                  |
| ------------------------------- | ----------------------------------------------------- |
| `Alt-g`                         | Open lazygit                                          |
| `Alt-e`                         | Open your `$EDITOR`                                   |
| `Alt-/`                         | Open the git diff                                     |
| `Alt-y` or `Ctrl-Alt-f`         | Open the files drawer                                 |
| `Ctrl-Alt-s`                    | Cycle the sidebar: full, rail, hidden                 |
| `Ctrl-Alt-p`                    | Show or hide the diff and PR panel                    |
| `Ctrl-Alt-z`                    | Zoom the focused pane                                 |
| `Ctrl-Alt-/`                    | Search pane history                                   |
| `Ctrl-/`                        | Search across panes                                   |
| `Ctrl-Shift-H`                  | Search & Replace across the workspace                 |
| `Alt+f` (in search)             | Toggle literal / fuzzy matching                       |
| `Alt+c` / `Alt+w` / `Alt+r`     | In search: exact case / whole word / regex            |
| `Ctrl+r` (in search)            | In search: cycle recent queries                       |
| `Tab` / `Shift-Tab` (in search) | Widen / narrow scope (pane, tab, worktree, workspace) |
| `Ctrl-g`                        | Lock keybinds and pass every chord to the pane        |
| `F1`                            | Open help; press `/` there to search its pages        |
| `Ctrl-q`                        | Quit the UI; daemon-backed panes keep running         |

## Close and quit

| Keys or action       | Does                                                                                                                                                                                                          |
| -------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Alt-x`              | Close the focused pane in a split, otherwise close the tab                                                                                                                                                    |
| `Alt-X`              | Remove the worktree (see Destructive actions)                                                                                                                                                                 |
| `Ctrl-q`             | Ask to quit (`[ui] confirm_quit`); Confirm is selected by default, `Ctrl-q`/`y` confirms, Down/`j` selects Cancel, Enter accepts the selection, and `n`/`q`/`Esc`/Ctrl-c/Ctrl-g cancels. Daemon panes survive |
| Palette: `detach`    | Detach while keeping everything running                                                                                                                                                                       |
| Palette: `quit-kill` | End the sessions instead of detaching                                                                                                                                                                         |

## Destructive actions

These cannot be undone from inside thegn. Read the prompt before confirming.

| Action                                                               | What it does                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    | Safety net                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| -------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `Alt-X` (remove worktree)                                            | Deletes the worktree checkout directory from disk and closes its tab. The branch stays. The home checkout cannot be deleted. Choosing a delete option loses uncommitted work in that directory. Deleting stops the worktree's programs first. A locked worktree is refused.                                                                                                                                                                                                                                                                                                     | With the default `confirm_delete = true`, a clean worktree shows a menu with “delete worktree files from disk (branch kept),” “delete anyway (ignore blocking hooks),” “keep files (safe),” and “cancel.” “keep files (safe)” is preselected, so Enter detaches the checkout and keeps every file; the menu body says the branch and its commits are kept. Read the list before choosing a delete option. If confirmation is disabled, a clean worktree is deleted immediately. A dirty worktree, or one whose status is not yet known, always shows “Delete N worktree(s) with UNCOMMITTED changes?” with Cancel preselected. |
| Sidebar `d` on a worktree                                            | Opens “Close or delete this worktree?” Close keeps the branch and files. The delete choices remove the worktree checkout from disk (the menu text mentions the branch, but the branch ref is kept); “delete anyway” also ignores blocking hooks.                                                                                                                                                                                                                                                                                                                                | The chooser always opens. Close is preselected for a clean worktree; the two delete choices are marked dangerous. If the worktree has uncommitted changes, or its status is unknown, the title becomes “Delete N worktree(s) with UNCOMMITTED changes?” and Cancel is preselected.                                                                                                                                                                                                                                                                                                                                             |
| `thegn wt rm TARGET [--yes] [--discard-sandbox] [--discard-changes]` | Removes the worktree after its destroy hooks. `--yes` skips the prompt; `--discard-sandbox` permits losing unpulled or uncommitted sandbox work after confirmation. `--discard-changes` permits deleting uncommitted and untracked files in the local checkout; without it Git refuses. Deprecated `--force` aliases `--yes --discard-sandbox --discard-changes` and warns. Remote checkout cleanup is bounded to 10 seconds; a failure warns after local removal. `--delete-branch` also force-deletes the branch with `git branch -D`, without checking whether it is merged. | A failed blocking hook leaves the worktree in place; legacy `--force` skips the hook veto.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `thegn land`, `thegn merge land`, or `thegn integrate --all`         | `thegn land` folds a branch into the target (default `main`); `thegn merge land` lands an eligible queue row. Both advance the target ref, and a land is awkward to walk back. `integrate --all` folds every eligible branch, including work in progress.                                                                                                                                                                                                                                                                                                                       | `integrate` prints its plan and confirms first; `--dry-run` previews it. By default, only queued branches fold; `--all` includes every eligible branch.                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `thegn pr merge`                                                     | Merges the worktree’s pull request on the forge.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | Confirms the pull request number at its reviewed head first. `--yes` skips the prompt.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `rollback` (palette)                                                 | Discards the marked uncommitted changes, or the cursor file when nothing is marked: tracked files return to HEAD; untracked and newly added files are deleted.                                                                                                                                                                                                                                                                                                                                                                                                                  | Read [[git-and-diffs]] and the action’s prompt before confirming.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| “Quit and kill sessions”                                             | Ends every daemon-backed session instead of detaching.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | Choose it deliberately; `Ctrl-q` alone leaves daemon-backed panes running.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |

Closing with `Alt-x` is routine; removing with `Alt-X` is deliberate. Git is
the source of truth, so a removed worktree’s branch can be checked out again
with `git worktree add`.

## Where to go next

For AI-usage totals from the shell, run `thegn usage [--json] [--tokens]` (see [[ai-usage]]).

- [[keybindings]] — every key, with your rebinds
- [[command-palette]] — find and run actions
- [[terminal-and-panes]] — tabs, splits, and panes
- [[workspaces-and-worktrees]] — projects and worktree lifecycle
- [[cli]] — command-line reference
- [[merge-queue]] — queue and land branches
