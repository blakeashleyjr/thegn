# thegn

**A terminal workspace with one tab per Git worktree.**

One session brings your repositories, worktrees, terminal panes, and branch review into one
place. Its daemon keeps pane processes running when you detach, and interactive panes run in a
sandbox by default.

[![Latest release](https://img.shields.io/github/v/release/blakeashleyjr/thegn)](https://github.com/blakeashleyjr/thegn/releases)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](LICENSE-MIT)
[![CI](https://github.com/blakeashleyjr/thegn/actions/workflows/ci.yml/badge.svg)](https://github.com/blakeashleyjr/thegn/actions/workflows/ci.yml)

**Public alpha** (`0.1.0-alpha.159`). Linux x86_64 and macOS on Apple silicon are supported;
Windows is deferred. Read [known issues](KNOWN_ISSUES.md) before installing.

![Thegn demo: worktree navigation, split panes, and diff review](docs/assets/demo/hero.gif)

[Open the MP4 version](docs/assets/demo/hero.mp4).

The 19-second preview shows worktree switching, panes, and diff review; it does not show a
sandboxed agent or branch landing.

## What it is

Each repository is a project; each Git worktree is a tab with its own terminal panes. Open and
switch between worktrees from the sidebar, without losing track of which branch is in view.

Thegn is its own terminal multiplexer, written in Rust. A background daemon owns pane processes
so they can keep running while you detach and reattach.

The right panel follows the focused worktree with its diff, pull request, and CI state. A local
merge queue can fold and gate finished branches without checking the target branch out.

Interactive panes run in a sandbox by default. The default `standard` profile is an accident
guard; it hides known credential paths and known adjacent repositories, with backend-specific
limits. It is not a hostile-agent boundary. See the [sandbox threat model](docs/help/sandbox-security-model.md)
for what it does and does not protect.

## Try it

With Nix and flakes enabled, run the stable app directly:

```sh
nix run github:blakeashleyjr/thegn
```

The first Nix run compiles the workspace and its dependencies; on x86_64 Linux it also builds
the musl bridge. Later runs reuse those store paths.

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
| Create a branch workspace and start a program | `git worktree add -b feature ../feature`; start a shell or agent in a terminal | `Alt-w`, then choose a shell, configured agent, or tool |
| See your open worktrees | Track terminal windows and directories yourself | Projects and worktrees appear in the sidebar; `Alt-1..9` jumps to a worktree |
| Read the branch diff and PR state | `git diff`; open your forge separately | `Alt-.` opens the diff and PR panel |
| Keep a process running while detached | In tmux, press `Ctrl-b d` | Open the command palette and choose `detach`; the pane daemon keeps processes available to reattach |
| Isolate an interactive pane | Start it with `bwrap ...` or `podman run ...` | Set `[sandbox] profile = "standard"` for the default accident guard |
| Land a finished branch | Run `git merge --no-ff feature` and your configured gate | Configure a `gate_command`, then run `thegn merge add` and `thegn merge drain` ([gate requirements](docs/help/merge-queue.md#the-gate)) |

The demo uses `Alt-p` for a smart split, `Alt-n` to split down, and `Alt-x` to close the focused
pane or tab. `Alt-X` removes the worktree while keeping its branch.

## Features

| | |
| --- | --- |
| **Worktrees and panes** — a project sidebar, worktree tabs, and split terminals in one session. | ![Parallel worktrees](docs/assets/demo/02-worktrees.png) |
| **Review in context** — the focused branch's diff, pull request, and CI state. | ![Diff and pull request review](docs/assets/demo/04-review.png) |
| **Sandboxed panes** — interactive processes run under a selected sandbox profile. | ![Sandbox admission and policy](docs/assets/demo/07-sandbox.png) |
| **Local merge queue** — fold branches one at a time and advance the target only after the configured gate passes. | ![Merge queue](docs/assets/demo/05-merge-queue.png) |
| **Search terminal output** — search across panes in the active worktree and jump to a match. | ![Cross-pane search](docs/assets/demo/08-search.png) |

## Sandbox: what it does and does not stop

- `standard`, the default, is an **accident guard**, not a boundary against a hostile agent. It
  blocks writes outside the worktree and approved paths, hides known credential locations and
  known adjacent repositories where the backend can, and keeps agent settings read-only.
- The rest of `$HOME` remains readable, including agent login data outside hidden locations.
  Network access is direct by default. Linux shared-kernel backends (`bwrap`, `systemd`, and
  default Podman/Docker runtimes) use the host kernel. On Apple silicon, Apple `container` uses
  a guest VM; macOS OCI can also use a VM-mediated runtime. macOS sandbox support remains
  best-effort and unverified.
- `sealed` hides `$HOME`, denies network access, and drops capabilities where the selected
  backend can enforce those controls. Apple `container` cannot provide sealed or offline panes;
  use Podman or Docker for those on macOS. Shared-kernel backends still share host toolchain and
  package caches read-only.
- The standard profile hides known adjacent repositories, not every repository on the machine.
  The systemd backend has additional visibility gaps when hiding a path would also hide the
  worktree or a mount.
- A private-copy workspace is not available yet. Headless `thegn agent run`, autopilot, test
  discovery and test runs, repo lifecycle hooks, headless tools, headless provider exec, and
  language servers run on the host in this alpha; language servers have a CPU and memory slice.
  Queue agents are held by default and run on the host only under an explicit lower isolation
  policy. The merge gate runs sealed by default with local bwrap; if admission fails, the gate
  is held. Setting `[merge_queue] gate_sandbox = "off"` runs the gate and its setup command on
  the host. Code from a branch also runs on the host when you build or test it there.
- A sandbox cannot protect against kernel exploits.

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
set -eu
curl --fail --location --show-error --output "$ARCHIVE" "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${ARCHIVE}"
curl --fail --location --show-error --output "$CHECKSUM" "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${CHECKSUM}"
sha256sum -c "$CHECKSUM"
tar -xzf "$ARCHIVE" thegn thegn-musl
mkdir -p "$HOME/.local/bin"
install -m 755 thegn "$HOME/.local/bin/thegn"
install -m 755 thegn-musl "$HOME/.local/bin/thegn-musl"
```

The commands above stop at the first failed download or checksum check, before extraction or
installation. Add `$HOME/.local/bin` to `PATH` in a fresh shell before running `thegn`.

`git` is required. Linux sandboxed launches need `bwrap`, Podman, or Docker. On macOS, Apple
`container`, Podman, or Docker can provide the best-effort sandbox; Apple's backend cannot
provide sealed or offline panes. See [installation details](docs/help/getting-started.md) and
[known issues](KNOWN_ISSUES.md) for platform-specific notes.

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
default; AI usage gathering and its network requests are off by default. Background Git fetches
and forge PR/CI refreshes can occur by default when their corresponding local setup exists:
configured remotes for Git, and the local CLI and provider setup for forge refreshes. Cover art
can be fetched by default when media is enabled and a player supplies an artwork URL. See
[Privacy and network use](docs/help/privacy.md) for the client inventory; the first-frame trace
does not establish that the whole application makes no network calls.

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
[CONTRIBUTING.md](CONTRIBUTING.md). Report security issues privately as described in
[SECURITY.md](SECURITY.md).

## License

Licensed under either [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your
option.
