# thegn

**A terminal workspace with one tab per Git worktree.**

One session brings your repositories, worktrees, terminal panes, and branch review into one
place. Its daemon keeps pane processes running when you detach, and interactive panes run in a
sandbox by default.

[![Latest release](https://img.shields.io/github/v/release/blakeashleyjr/thegn)](https://github.com/blakeashleyjr/thegn/releases)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](LICENSE-MIT)
[![CI](https://github.com/blakeashleyjr/thegn/actions/workflows/ci.yml/badge.svg)](https://github.com/blakeashleyjr/thegn/actions/workflows/ci.yml)

**Public alpha, `0.1.0-alpha.159`.** Linux x86_64 and macOS on Apple silicon are supported;
Windows is deferred. Read [known issues](KNOWN_ISSUES.md) before installing.

![thegn workspace overview](docs/assets/demo/01-overview.png)

## What it is

Each repository is a project; each Git worktree is a tab with its own terminal panes. Open and
switch between worktrees from the sidebar, without losing track of which branch is in view.

Thegn is its own terminal multiplexer, written in Rust. A background daemon owns pane processes
so they can keep running while you detach and reattach.

The right panel follows the focused worktree with its diff, pull request, and CI state. A local
merge queue can fold and gate finished branches without checking the target branch out.

Interactive panes run in a sandbox by default. The default `standard` profile is an accident
guard; read the [sandbox threat model](docs/help/sandbox-security-model.md) for what it does and
does not protect.

## Try it

With Nix and flakes enabled, run the stable app directly:

```sh
nix run github:blakeashleyjr/thegn
```

On macOS with Apple silicon, install with Homebrew:

```sh
brew install blakeashleyjr/thegn/thegn
```

## Why a worktree workspace

Parallel branches and agent sessions are easy to start and hard to keep in view. Thegn keeps
each worktree attached to its own tabs and panes, with the branch diff and review state
alongside the terminal. You can see what is running, return to its output, and decide what is
ready to land.

## A day with thegn

| Task | Plain Git and terminal tools | In thegn |
| --- | --- | --- |
| Create a branch workspace and start a program | `git worktree add …`; start a shell or agent in a terminal | `Alt-w`, then choose a shell, configured agent, or tool |
| See your open worktrees | Track terminal windows and directories yourself | Projects and worktrees appear in the sidebar; `Alt-1..9` jumps to a worktree |
| Read the branch diff and PR state | Run Git commands and open your forge separately | Focus the worktree; its diff, PR, and CI appear in the right panel |
| Keep a process running while detached | Set up a separate terminal multiplexer | Detach; the pane daemon keeps its process available to reattach |
| Isolate an interactive pane | Configure a container or sandbox yourself | Worktree panes use the configured sandbox profile by default |
| Land a finished branch | Run your own merge and gate commands | Configure a `gate_command`, then queue and integrate the branch |

## Features

| | |
| --- | --- |
| **Worktrees and panes** — a project sidebar, worktree tabs, and split terminals in one session. | ![Parallel worktrees](docs/assets/demo/02-worktrees.png) |
| **Review in context** — the focused branch's diff, pull request, and CI state. | ![Diff and pull request review](docs/assets/demo/04-review.png) |
| **Sandboxed panes** — interactive processes run under a selected sandbox profile. | ![Sandbox admission and policy](docs/assets/demo/07-sandbox.png) |
| **Local merge queue** — fold branches one at a time and advance the target only after the configured gate passes. | ![Merge queue](docs/assets/demo/05-merge-queue.png) |
| **Search terminal output** — search across panes in the active worktree and jump to a match. | ![Cross-pane search](docs/assets/demo/08-search.png) |

## Sandbox: what it does and does not stop

- `standard`, the default, is an **accident guard**, not a boundary against a hostile agent. It blocks writes outside the worktree and approved paths, hides known credential locations and sibling repositories, and keeps agent settings read-only.
- The rest of `$HOME` remains readable, including agent login data outside hidden locations. Network access is direct by default, and the kernel is shared.
- `sealed` hides `$HOME`, denies network access, and drops capabilities. It still shares host toolchain and package caches read-only, and uses the host kernel.
- A private-copy workspace is not available yet. The merge gate runs sealed by default with local bwrap; headless agent runs, queue agents, tests, and language servers run on the host in this alpha.
- A sandbox cannot protect against kernel exploits, and code from a branch runs on the host when you build or test it there.

See the full [sandbox security model](docs/help/sandbox-security-model.md), including the backend and launch-class details.

## Install

Choose an install path:

- **Homebrew (macOS Apple silicon):** `brew install blakeashleyjr/thegn/thegn`.
- **Nix:** `nix profile install github:blakeashleyjr/thegn`, or use the [Home Manager module and package options](docs/nix-packages.md).
- **Release archive:** download a Linux x86_64 or macOS Apple silicon archive from [GitHub Releases](https://github.com/blakeashleyjr/thegn/releases). The archive includes a SHA-256 sidecar; macOS archives are unsigned and unnotarized.

For a direct Linux x86_64 GNU archive install, replace the tag with a published release tag:

```sh
TAG=vREPLACE_WITH_RELEASE_TAG
TARGET=x86_64-unknown-linux-gnu
ARCHIVE="thegn-${TAG}-${TARGET}.tar.gz"
CHECKSUM="thegn-${TAG}-${TARGET}.sha256"
curl -LO "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${ARCHIVE}"
curl -LO "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${CHECKSUM}"
sha256sum -c "$CHECKSUM"
tar -xzf "$ARCHIVE" thegn thegn-musl
mkdir -p "$HOME/.local/bin"
install -m 755 thegn "$HOME/.local/bin/thegn"
install -m 755 thegn-musl "$HOME/.local/bin/thegn-musl"
```

`git` is required. A sandbox backend (`bwrap`, `podman`, or `docker`) is needed for the default sandboxed launches. See [installation details](docs/help/getting-started.md) and [known issues](KNOWN_ISSUES.md) for platform-specific notes.

## First five minutes

1. Start `thegn` in a terminal where Alt reaches the application. On macOS, configure Option to send Alt/Meta.
2. Run `thegn doctor` to check terminal capabilities and the sandbox backend.
3. Press `Alt-W` to open or clone a repository.
4. Press `Alt-w` to create a worktree and choose what to run in it.
5. Press `Ctrl-Space` for the command palette, or `F1` for help.

For the full walkthrough, see [Getting started](docs/help/getting-started.md).

## Compared with other tools

Thegn combines worktree navigation, terminal panes, and branch review in one terminal app. It
does not replace your shell, tmux configuration, or graphical editor. It can also run inside
tmux. See [the comparison guide](docs/help/comparison.md) for where tmux, Zellij, lazygit, or
VS Code may fit better.

## Privacy and network use

The source has no analytics or crash-upload client. Stable builds check for releases daily by
default; AI usage gathering and its network requests are off by default. Git operations and
enabled PR, CI, or other integrations contact the remotes and services they are configured to
use. See [Privacy and network use](docs/help/privacy.md) for the client inventory; the
first-frame trace does not establish that the whole application makes no network calls.

## Known rough edges

- The application is public alpha; configuration and CLI surfaces can change before 1.0.
- Some terminals do not send Alt chords as expected; on macOS, set Option as Alt/Meta.
- macOS is supported on Apple silicon, but its Apple `container` backend cannot provide offline
  networking or the `sealed` profile.
- Windows is deferred. Remote offload and provider features have separate channel and
  verification limits.

See [KNOWN_ISSUES.md](KNOWN_ISSUES.md) for the current list.

## Docs and contributing

Use `F1` in the app or browse the [help pages](docs/help/). Configuration is described in
[Configuration](docs/help/configuration.md). Development instructions are in
[CONTRIBUTING.md](CONTRIBUTING.md).

## License

Licensed under either [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your
option.
