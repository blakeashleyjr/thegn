---
id: index
title: Welcome
order: 0
---

# thegn

A terminal-native git-worktree IDE that is its own terminal multiplexer.
One process, one session: each git repo is a **project**, each git
**worktree** is a **tab**, and the chrome — the [[sidebar]] tree, the
[[panel|right panel]], the tab bar, the status bar, and the pin strip —
is rendered in-process.

This is a public alpha. Linux on x86_64 and macOS on Apple silicon are supported;
the macOS sandbox is best-effort (it needs Apple `container`, podman or docker,
and `sealed` needs podman or docker). Native Windows is under development and
is not a supported install path; no Windows binary is published. On Windows,
run the Linux build inside WSL2 ([[wsl2]]). Install from the GitHub release
archive or the Nix flake (the README's Install section has both).

In the `F1` overlay, press `/` to search every page; `Tab` switches between
the contents list and the page; `↵` follows a link; `[` goes back. The
docked panel tab scrolls its help body. Press `F1` anywhere to open this help at
the page for whatever has focus.

## Start here

- [[getting-started]] — the mental model in two minutes
- [[workspaces-and-worktrees]] — the core objects and their lifecycle
- [[keybindings]] — every key, with _your_ rebinds applied
- [[projects]] — group repos into programs
- [[quick-reference]] — the core keys on one page, and the actions that delete things
- [[best-practices]] — how thegn wants to be used
- [[comparison]] — thegn next to tmux, Zellij, lazygit and VS Code worktrees

## The screen, by region

- [[sidebar]] — the left tree: projects, worktrees, terminals
- [[terminal-and-panes]] — the center: tabs, splits, tools
- [[panel]] — the right panel: diff, PRs, CI, the merge and PR queues, and more
- [[drawer-and-corner]] — the bottom file drawer and the corner pin
- [[bars]] — the masthead and the status bar

## Doing things

- [[command-palette]] — fuzzy-run any action, open anything
- [[cli-ui-inventory]] — CLI paths mapped to UI actions and internal entry points
- [[theming]] — build, preview, save, and import color themes
- [[search]] — the three search surfaces
- [[copy-and-select]] — selections, scrollback, registers
- [[git-and-diffs]] — the git tab, diffs, push/pull/rollback
- [[workflows]] — task-oriented guides: [[review-a-pr]],
  [[merge-queue]], [[sandboxing]], [[environments]], [[sprites]], [[vercel-sandbox]],
  [[cloud-workers]], [[stop-owned-work]], [[atuin]]

## Beyond one machine

- [[daemon-and-sessions]] — detach, reattach, and serve thin clients
- [[native-client]] — open the desktop client, pair a browser, and enter TUI mode
- [[share-and-forward]] — expose a port, forward a service
- [[cli]] — every command, for scripts and agents
- [[upgrading-and-uninstalling]] — upgrade, roll back, back up your state, uninstall

## Everything else

- [[configuration]] — config layers and the [[config-reference]]
- [[terminal-compatibility]] — colors, glyphs, and `thegn doctor`
- [[release-channels]] — stable vs dev, and what's gated
- [[notifications]] — the inbox, badges, sounds, and outbound routes
- [[debugging]] — diagnose thegn and inspect its debugger limits
- [[troubleshooting]] — symptom first: what you see and what to do
- [[remote-offload]] — stable remote execution setup and troubleshooting
- [[known-limitations]] — what does not work yet
- [[privacy]] — what stays on your machine and what can leave it
- [[media]] — the now-playing controls
- [[help]] — how this help system itself works
- [[acknowledgments]] — what thegn is built on, and who inspired it
