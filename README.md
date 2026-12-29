# thegn

**A terminal workspace with one tab per Git worktree.**

One session brings your repositories, worktrees, terminal panes, and branch review into one
place. Its daemon keeps pane processes running when you detach, and interactive panes run in a
sandbox by default.

> **Status: public alpha** (`0.1.0-alpha.183`). **x86_64 Linux and macOS on
> Apple silicon are supported;** on macOS install with `brew install blakeashleyjr/thegn/thegn`,
> the release tarball (see [Install](#install)), the flake, or a source build. Pull requests run lean CI checks
> (format, lint, test, smoke); the full gate runs nightly and on demand, and
> the interactive on-device checklist is unfinished. Native Windows remains
> under development, with no published release binary.
> Expect rough edges; see [`CHANGELOG.md`](CHANGELOG.md) and
> [`KNOWN_ISSUES.md`](KNOWN_ISSUES.md), and please file issues.

[![Latest release](https://img.shields.io/github/v/release/blakeashleyjr/thegn)](https://github.com/blakeashleyjr/thegn/releases)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](LICENSE-MIT)
[![CI](https://github.com/blakeashleyjr/thegn/actions/workflows/ci.yml/badge.svg)](https://github.com/blakeashleyjr/thegn/actions/workflows/ci.yml)

![Thegn demo: worktree navigation, split panes, and diff review](docs/assets/demo/hero.gif)

[Open the MP4 version](docs/assets/demo/hero.mp4).

The 19-second preview shows worktree switching, panes, and diff review; it does not show a
sandboxed agent or branch landing.

## What it is

Each repository is a project; each Git worktree is a tab with its own terminal panes. Open and
switch between worktrees from the sidebar, without losing track of which branch is in view.

Linux x86_64 and macOS on Apple silicon are supported. Native Windows remains
under development and is not a supported install path; use the Linux build
inside WSL2 on Windows. See [`docs/help/wsl2.md`](docs/help/wsl2.md) for the
Ubuntu 24.04 steps and [Install](#install) for platform details.

Thegn is its own terminal multiplexer, written in Rust. A background daemon owns pane processes
so they can keep running while you detach and reattach.

The right panel follows the focused worktree with its diff, pull request, and CI state. A local
merge queue can fold and gate finished branches without checking the target branch out.

Interactive panes run in a sandbox by default. The default `standard` profile is an accident
guard; it hides known credential paths and known adjacent repositories, with backend-specific
limits. It is not a hostile-agent boundary. See the [sandbox threat model](docs/help/sandbox-security-model.md)
for what it does and does not protect.

```sh
set -e
TAG=vREPLACE_WITH_RELEASE_TAG
TARGET=x86_64-unknown-linux-gnu
ARCHIVE="thegn-${TAG}-${TARGET}.tar.gz"
CHECKSUM="thegn-${TAG}-${TARGET}.sha256"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' 0
trap 'exit 1' 1 2 15
cd "$STAGE"
curl -fL -o "$ARCHIVE" "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${ARCHIVE}"
curl -fL -o "$CHECKSUM" "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${CHECKSUM}"
EXPECTED="$(awk -v archive="$ARCHIVE" '$2 == archive { print $1 }' "$CHECKSUM")"
[ -n "$EXPECTED" ] || { echo "checksum file does not contain $ARCHIVE" >&2; exit 1; }
if command -v sha256sum >/dev/null 2>&1; then
  printf '%s  %s\n' "$EXPECTED" "$ARCHIVE" | sha256sum -c -
else
  printf '%s  %s\n' "$EXPECTED" "$ARCHIVE" | shasum -a 256 -c -
fi
if [ "${VERIFY_ATTESTATION:-0}" = 1 ]; then
  gh attestation verify "$ARCHIVE" --repo blakeashleyjr/thegn
fi
mkdir extract
tar -xzf "$ARCHIVE" -C extract thegn thegn-musl
mkdir -p "$HOME/.local/bin"
install -m 755 extract/thegn "$HOME/.local/bin/thegn"
install -m 755 extract/thegn-musl "$HOME/.local/bin/thegn-musl"
```

## Try it

Replace `vREPLACE_WITH_RELEASE_TAG` with the tag shown on the [releases
page][releases]. Set `VERIFY_ATTESTATION=1` to require `gh attestation verify`
before extraction and installation; this requires an authenticated GitHub CLI.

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

| Task                                          | Plain Git and terminal tools                                                   | In thegn                                                                                                                                |
| --------------------------------------------- | ------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------- |
| Create a branch workspace and start a program | `git worktree add -b feature ../feature`; start a shell or agent in a terminal | `Alt-w`, then choose a shell, configured agent, or tool                                                                                 |
| See your open worktrees                       | Track terminal windows and directories yourself                                | Projects and worktrees appear in the sidebar; `Alt-1..9` jumps to a worktree                                                            |
| Read the branch diff and PR state             | `git diff`; open your forge separately                                         | `Alt-.` opens the diff and PR panel                                                                                                     |
| Keep a process running while detached         | In tmux, press `Ctrl-b d`                                                      | Open the command palette and choose `detach`; the pane daemon keeps processes available to reattach                                     |
| Isolate an interactive pane                   | Start it with `bwrap ...` or `podman run ...`                                  | Set `[sandbox] profile = "standard"` for the default accident guard                                                                     |
| Land a finished branch                        | Run `git merge --no-ff feature` and your configured gate                       | Configure a `gate_command`, then run `thegn merge add` and `thegn merge drain` ([gate requirements](docs/help/merge-queue.md#the-gate)) |

The demo uses `Alt-p` for a smart split, `Alt-n` to split down, and `Alt-x` to close the focused
pane or tab. `Alt-X` removes the worktree while keeping its branch.

## Features

|                                                                                                                   |                                                                  |
| ----------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------- |
| **Worktrees and panes** — a project sidebar, worktree tabs, and split terminals in one session.                   | ![Parallel worktrees](docs/assets/demo/02-worktrees.png)         |
| **Review in context** — the focused branch's diff, pull request, and CI state.                                    | ![Diff and pull request review](docs/assets/demo/04-review.png)  |
| **Sandboxed panes** — interactive processes run under a selected sandbox profile.                                 | ![Sandbox admission and policy](docs/assets/demo/07-sandbox.png) |
| **Local merge queue** — fold branches one at a time and advance the target only after the configured gate passes. | ![Merge queue](docs/assets/demo/05-merge-queue.png)              |
| **Search terminal output** — search across panes in the active worktree and jump to a match.                      | ![Cross-pane search](docs/assets/demo/08-search.png)             |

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

### Windows (native, experimental)

Native Windows builds are under development and are not a supported install
path. There is no Windows binary in public releases. Contributors and early
testers can build from source with rustup's `x86_64-pc-windows-msvc` toolchain
and Visual Studio Build Tools ("Desktop development with C++"), then run
`cargo install --locked --path crates/thegn-host` inside Windows Terminal.
Windows child processes are scoped by kill-on-close Job Objects, so closing
the app cleans up its process tree. The
`windows` CI job is opt-in and retains a candidate artifact named
`thegn-x86_64-pc-windows-msvc`; it is not a download or install channel, and
the job is not routine until a complete build, kernel-test, and downloaded
artifact smoke run passes. See
[CONTRIBUTING.md](CONTRIBUTING.md#windows-native-notes) for the current
validation status and development notes.

### One-command try (Nix)

`nix run github:blakeashleyjr/thegn` builds and starts the stable app without
adding it to a Nix profile. The first run builds the workspace and dependencies;
on x86_64 Linux it also builds the musl bridge.

Pin a published release with `nix run github:blakeashleyjr/thegn/v<version>`,
or run the experimental channel with
`nix run github:blakeashleyjr/thegn#dev`. The flake's attribute map, including
this app, is documented in [`docs/nix-packages.md`](docs/nix-packages.md).

### Nix / home-manager (recommended)

On x86_64 Linux, the flake is a supported install path alongside the release
tarball (once published; see [Prebuilt binary](#prebuilt-binary-no-nix)).
`nix profile install` works from any Git ref.

```nix
# flake.nix inputs: pin the SAME release tag in both (the latest release tag)
thegn.url = "github:blakeashleyjr/thegn/v<version>";
thegn-release = {
  url = "https://github.com/blakeashleyjr/thegn/releases/download/v<version>/thegn-v<version>-x86_64-unknown-linux-gnu.tar.gz";
  flake = false;
};

# home-manager config
imports = [ inputs.thegn.homeManagerModules.default ];
programs.thegn = {
  enable = true;
  manageConfig = false;  # keep your hand-edited ~/.config/thegn/config.toml
  package = inputs.thegn.legacyPackages.${pkgs.stdenv.hostPlatform.system}.releasePackage inputs.thegn-release;
  worktreesDir = "/home/you/worktrees";
  repoRoots = [ "/home/you/code" "/home/you/src" ];  # scanned by the repo picker
  baseBranch = "auto";
};
```

`releasePackage` is a function: it takes the unpacked gnu archive of a PUBLISHED
release (not a draft) and wraps the prebuilt `thegn` with its runtime tools.
`legacyPackages` exists only on `x86_64-linux`, so the recipe evaluates only
there; gate it in your system flake.

With `manageConfig = false` the module installs the package and desktop
entry but does not generate or overwrite the config; leave it at its default
(`true`) to have home-manager generate the config from the options above
(`agents`, `keymap` and the rest).

To move to a new release, bump the tag in both inputs (three places: the `thegn`
url and twice in the `thegn-release` archive URL), then update the lock and
rebuild:

```sh
# after editing both inputs in flake.nix to the new v<version>:
nix flake update thegn thegn-release
sudo nixos-rebuild switch --flake .#<host>
```

The module installs a desktop entry, so the app launcher starts the stable
`thegn`.

Or just the binary: `nix profile install github:blakeashleyjr/thegn`.

For a dedicated, pinned terminal and font composition, run:

```sh
nix run github:blakeashleyjr/thegn#batteries
```

This launches the stable wrapped `thegn` in Alacritty with FiraCode Nerd Font,
all from the flake's pinned Nixpkgs. The font is visible only through the
launcher-scoped fontconfig file; it is not installed globally. On first launch,
the launcher copies the bundled profile to
`$XDG_CONFIG_HOME/thegn/alacritty.toml` (or
`~/.config/thegn/alacritty.toml`) if that file does not exist. Later launches
reuse your copy. Run `thegn doctor` inside the opened terminal to verify the
resolved terminal capabilities.

Home-manager can compose this without another module option: keep the stable
package as `programs.thegn.package` so it owns the generated thegn config, and
add the batteries launcher with the existing `home.packages` mechanism:

```nix
programs.thegn = {
  enable = true;
  package = inputs.thegn.packages.${pkgs.stdenv.hostPlatform.system}.default;
};
home.packages = [
  inputs.thegn.packages.${pkgs.stdenv.hostPlatform.system}.batteries
];
```

Invoke that installed launcher as `thegn-batteries`. The derivation is
build-tested on x86_64 Linux; a clean-host interactive rehearsal remains an
entry criterion before this path is listed as verified on additional hosts.
From a thegn source checkout, `./install.sh --batteries` also offers a Linux
mode: it reuses host Alacritty or builds pinned Alacritty 0.17.0 under
`~/.local/share/thegn/batteries`, verifies Nerd Fonts v3.5.0 FiraCode by
SHA-256 into `~/.local/share/fonts/thegn-nerd-fonts`, and creates a writable
`~/.config/thegn/alacritty.toml` only when absent. `thegn doctor` reports its
terminal, font, config, and launcher components. This mode has no clean-host
rehearsal evidence yet. The batteries scope otherwise deliberately stops here:
there is no distro package-manager mutation, Homebrew cask,
downloadable unsigned macOS app, Windows Terminal profile, or
Flatpak/AppImage/nix-bundle. Each needs its relevant host, signing, or driver
rehearsal before it becomes an install instruction.

### Platform bundle status

“Bundled” below means owned by the artifact; “generated” is writable user-local
state; “host” remains the user's responsibility. A buildable path is not called
supported until its clean-host rehearsal is recorded.

| Path                        | Terminal                                                                                      | Font                                                                      | Config                                                                          | Binary                                | Status and fallback                                                                                                                                     |
| --------------------------- | --------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------- | ------------------------------------------------------------------------------- | ------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Linux, Nix batteries        | bundled Alacritty                                                                             | bundled FiraCode Nerd Font                                                | generated user-local copy                                                       | flake-built Thegn                     | shipped x86_64 Linux path; run `nix run github:blakeashleyjr/thegn#batteries`                                                                           |
| Linux, standalone installer | host terminal; host Alacritty reused or pinned user-local Alacritty 0.17.0 with `--batteries` | host, or verified FiraCode Nerd Font v3.5.0 user-local with `--batteries` | generated Thegn config; writable user-local Alacritty config with `--batteries` | installed source build                | partial; no clean-host rehearsal; use the ordinary current-terminal path or the Nix batteries path                                                      |
| macOS, Nix batteries        | bundled Alacritty                                                                             | bundled FiraCode Nerd Font                                                | generated user-local copy                                                       | flake-built Thegn                     | composition exists; the macOS clean-host checklist is still open                                                                                        |
| macOS app launcher          | selected host terminal                                                                        | host                                                                      | generated Thegn config and local `.app` launcher                                | installed source build or PATH binary | partial; see the [Finder rehearsal record](docs/release/macos-finder-rehearsal.md); clean-host evidence remains pending                                 |
| macOS app batteries         | bundled Alacritty                                                                             | bundled FiraCode Nerd Font                                                | generated user-local copy                                                       | verified Darwin release binary        | opt-in builder path; clean-host rehearsal remains open                                                                                                  |
| Windows native              | host Windows Terminal                                                                         | host                                                                      | host                                                                            | source build only                     | deferred; under development and unsupported; no release binary; use WSL2 (Linux binary; maintainer validation pending) or a supported x86_64 Linux host |

### nix-darwin (macOS)

The home-manager module above works on darwin unchanged. nix-darwin has no
per-user config-file mechanism, so `darwinModules.default` only puts the binary
on PATH system-wide — compose the two and let home-manager own the config:

```nix
darwinConfigurations."mac" = darwin.lib.darwinSystem {
  system = "aarch64-darwin";
  modules = [
    inputs.thegn.darwinModules.default
    { programs.thegn.enable = true; }        # environment.systemPackages

    home-manager.darwinModules.home-manager
    {
      home-manager.users.you = {
        imports = [ inputs.thegn.homeManagerModules.default ];
        programs.thegn = { enable = true; themeAccent = "#f083ba"; };
      };
    }
  ];
};
```

Enabling both is fine — they install the same store path. Apple silicon only:
the pinned nixpkgs has dropped `x86_64-darwin`, so the flake declares
`aarch64-darwin`, `x86_64-linux` and `aarch64-linux`.

### Prebuilt binary (no Nix)

Release archives are attached to [each published release][releases], starting
for every alpha: Linux x86_64 (GNU and musl) and macOS aarch64 (Apple
silicon). Intel macOS has no release binary. On Linux x86_64, install the GNU
or musl archive for your system. Set `TAG` to the tag shown on the [releases
page][releases]; the following downloads the GNU archive and its checksum
without GitHub CLI:

```sh
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' 0
trap 'exit 1' 1 2 15
cd "$STAGE"
curl -fL -o "$ARCHIVE" "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${ARCHIVE}"
curl -fL -o "$CHECKSUM" "https://github.com/blakeashleyjr/thegn/releases/download/${TAG}/${CHECKSUM}"
EXPECTED="$(awk -v archive="$ARCHIVE" '$2 == archive { print $1 }' "$CHECKSUM")"
[ -n "$EXPECTED" ] || { echo "checksum file does not contain $ARCHIVE" >&2; exit 1; }
if command -v sha256sum >/dev/null 2>&1; then
  printf '%s  %s\n' "$EXPECTED" "$ARCHIVE" | sha256sum -c -
else
  printf '%s  %s\n' "$EXPECTED" "$ARCHIVE" | shasum -a 256 -c -
fi
if [ "${VERIFY_ATTESTATION:-0}" = 1 ]; then
  gh attestation verify "$ARCHIVE" --repo blakeashleyjr/thegn
fi
mkdir extract
tar -xzf "$ARCHIVE" -C extract thegn thegn-musl
mkdir -p "$HOME/.local/bin"
install -m 755 extract/thegn "$HOME/.local/bin/thegn"
install -m 755 extract/thegn-musl "$HOME/.local/bin/thegn-musl"
```

The commands above stop at the first failed download or checksum check, before extraction or
installation. Add `$HOME/.local/bin` to `PATH` in a fresh shell before running `thegn`.

The musl build is statically linked and works on any Linux distribution. The
GNU build needs glibc 2.28 or newer (Debian 10+, Ubuntu 18.10+, RHEL 8+); on
anything older, use the musl archive. The archive contains `thegn`,
`thegn-musl`, `README.md` and licence files at its root. Keep `thegn-musl`
beside `thegn`: the host looks for that sibling executable when starting the
remote bridge used by Sprites and Vercel environments. The `.sha256` sidecar
checks the archive digest. Uncomment the optional `gh attestation verify` line
when you have the authenticated GitHub CLI installed. Put `$HOME/.local/bin` on
`PATH` if it is not already there.
`git` is required at runtime. `fzf` or `gum`, `yazi`, `gdu`, `lazygit` and
`gh` are optional for their related pickers, files drawer, worktree-size
inspector, Git UI and GitHub PR/CI fallback; `delta` is not needed because diff
highlighting is built in. The flake wraps these optional tools onto `PATH`.

`git` is required. Linux sandboxed launches need `bwrap`, Podman, or Docker. On macOS, Apple
`container`, Podman, or Docker can provide the best-effort sandbox; Apple's backend cannot
provide sealed or offline panes. See [installation details](docs/help/getting-started.md) and
[known issues](KNOWN_ISSUES.md) for platform-specific notes.

**macOS (Apple silicon):** `brew install blakeashleyjr/thegn/thegn`. Homebrew
installs `thegn`, `thegn-musl`, and the `tg` symlink. `thegn-musl` is a Linux
x86_64 musl resident bridge helper for supported remote sandboxes such as
Sprites; it cannot run on macOS itself. Vercel uses `vercel-exec` instead of a
resident bridge. Homebrew does not quarantine its downloads, so this needs no
extra step. The `aarch64-apple-darwin` release tarball works too, but it is not
yet signed or notarized, so downloads are quarantined by Gatekeeper. To install
it manually, use `TARGET=aarch64-apple-darwin` in the download commands above
and verify with `shasum -a 256 -c "$CHECKSUM"`; extract both `thegn` and `thegn-musl`,
then install both in the same directory (for example,
`$HOME/.local/bin`). If downloaded through a browser, clear quarantine on both
with `xattr -d com.apple.quarantine ./thegn ./thegn-musl` before launching.
The formula lives in the
[`homebrew-thegn`](https://github.com/blakeashleyjr/homebrew-thegn) tap and is
updated each release. AUR publication is pending owner setup. Nix store paths and the locally generated `thegn.app` are
not quarantined, so neither hits that. The reasoning is in
[`RELEASING.md`](RELEASING.md), which also covers the release process and the
crates.io / `cargo binstall` status.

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
default; AI usage gathering is local by default, while live provider fetches require separate
consent. Background Git fetches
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
- Windows is under development and has no published release binary. Remote offload and provider
  features have separate channel and verification limits.

See [KNOWN_ISSUES.md](KNOWN_ISSUES.md) for the current list.

### macOS app launcher details

thegn is a TUI, so on macOS the launcher entry is a generated `thegn.app` in
`~/Applications` that opens a terminal emulator running thegn — Spotlight,
Raycast, Alfred and the Dock all index it. `./install.sh` writes it
automatically; for Nix installs or Homebrew, generate it from a
checkout. Safe staging requires Python 3.9 or newer (`python3`); batteries
release verification requires Python 3.11 or newer because it uses `tomllib`.
The generator checks the applicable minimum before it pins or changes the app
destination. The opt-in batteries bundle stages an enabled Darwin executable
through the shared release verifier before promotion. The verifier checks the
signed release manifest, workflow run, annotated tag, and source commit before
promotion. Ordinary `--bin` launches remain available for development and
local installs.

It picks the first terminal it finds — Ghostty, WezTerm, kitty, Alacritty, then
Terminal.app — and runs thegn through a login shell so the tools it shells out
to are on `PATH`. Pin one with `--terminal /path/to/binary`. The bundle is
generated on your machine rather than downloaded, so it carries no
`com.apple.quarantine` xattr and Gatekeeper does not block it; a shipped
prebuilt `.app` would need Developer ID signing and notarization first. Re-run
after moving or reinstalling the binary.

### Platform setup notes

**macOS (Apple silicon) is supported; native Windows remains under
development.** Use the release tarball, the flake or the source setup; pull
requests run lean CI checks, the full gate runs nightly and on demand, and the
interactive on-device checklist is unfinished (see
[`KNOWN_ISSUES.md`](KNOWN_ISSUES.md)). Windows has no published release
binary; its source build path is for contributors and early testers, not a
supported install path.

- **macOS:** `./setup-macos.sh` checks every prerequisite (Xcode CLT, Nix or
  rustup + Homebrew deps) and offers to install what's missing, then builds.
  Nothing is installed without asking.
- **Windows (native, no WSL):** use the experimental source path above and
  contributor build notes in [CONTRIBUTING.md](CONTRIBUTING.md#windows-native-notes).
  The Linux binary inside WSL2 is the suggested Windows-host path; maintainers
  have not yet verified WSL2.

Reports from either platform are welcome.

## Docs and contributing

Use `F1` in the app or browse the [help pages](docs/help/). Configuration is described in
[Configuration](docs/help/configuration.md). Development instructions are in
[CONTRIBUTING.md](CONTRIBUTING.md). Report security issues privately as described in
[SECURITY.md](SECURITY.md).

## How it works

A single **Rust** binary (`thegn`, with a short `tg` alias) drives
portable-pty panes, composites them with the chrome into a termwiz surface,
and diff-flushes to your terminal. Panes are owned by a background **pane
daemon**, so quitting the UI detaches your sessions and the next launch
reattaches them, scrollback intact (tmux semantics — disable with `[daemon]
enabled = false`). A bundled SQLite store keeps repo history, worktree state,
session layout, and a PR cache. On the Mac arm64 builder, the release-profile
binary reached first frame submission in 116.8 ± 23.0 ms cold (n=22) and
85.5 ± 22.5 ms warm (n=38); the default 14-worktree fixture measured 0.0210
whole-process CPU cores while idle over an 8-second settled window. These are
Hyperfine means ± standard deviation for launch-to-submission through the
`script(1)` PTY wrapper, not physical-paint latency or a cross-machine
comparison. See the [published measurements](docs/performance-metrics.md) for
the commit, sample ranges and reproduction details.

- **A small Rust workspace.** `thegn-core` (substrate-agnostic domain logic:
  layered config, SQLite, keymap registry, theme, sandbox backends),
  `thegn-svc` (service seams with graceful degradation: gix-native git reads
  with CLI fallback, GitHub via native GraphQL/`gh`, SSH via the `ssh` CLI), and
  `thegn-host` (the compositor: tokio, portable-pty panes, termwiz
  diff-flush rendering, in-process chrome, and the pane daemon).
- **Fully event-driven.** The loop blocks on terminal input with no tick or
  timeout; PTY readers, hydration, and fs-watchers wake it over channels. A
  damage-region render planner repaints only what changed — pane output costs
  a bounded diff, not a chrome recompose. In the published Mac arm64 run,
  `just bench-idle` measured 0.0210 CPU cores on the 14-worktree fixture;
  other machines and workloads may differ.
- **State.** SQLite at `$XDG_STATE_HOME/thegn/thegn.db` (WAL): repos,
  workspaces, worktrees, PR cache, layouts, session state. **git is the source
  of truth** for worktrees; the DB is a cache + resurrection layer. Restarting
  restores your workspace, worktree and pane layout (after a crash the active
  tab can be one switch stale; see [`KNOWN_ISSUES.md`](KNOWN_ISSUES.md)).
- **Worktrees** default to `~/.thegn/worktrees/<repo>/<label>--<digest>`;
  `worktree_mode = "in_repo"` uses `<repo>/.worktrees`.
- thegn has no built-in model or managed agent. `[[agents]]` and `[[tools]]`
  launch any CLI as an ordinary command. An opt-in local model proxy
  (`tgproxy`, enabled only by `[model_proxy]`) exists in the source tree; it is
  not part of the stable shell, is not in the release tarball, and does nothing
  unless you configure it.

### CLI

Bare `thegn` launches the compositor; subcommands run non-interactively:
`pr`, `issue`, `ci`, `diff`, `list`, `program`, `integrate` (drain the local merge
queue), `disk` / `clean` (per-worktree disk usage / reclaim `target/`),
`repos`, `recent`, `config`, `env` (named execution environments), `theme`,
`share`, `forward`, `notify`, `logs`, `doctor`. `--profile <name>`
runs everything under a separate whole-process profile (own state/DB/config).

`thegn mcp serve` is read-only by default: it serves docs and live state
(sessions, worktrees, leases). `--scopes write` and `--scopes git` grant
mutating tools. Register it with
`claude mcp add thegn -- thegn mcp serve` (see [`docs/cli.md`](docs/cli.md)).

## Config

Behavior is configured in `~/.config/thegn/config.toml` — see
[`config/config.toml.example`](config/config.toml.example) for every key,
documented. Home-manager users configure via `programs.thegn.*`. A
repo-root `.thegn.{toml,yaml,yml,json}` overlays per-repo settings
(sandbox, keybinds, env selection). Highlights:

- `projects_dir` is the canonical repository root. The legacy
  `workspaces_dir` key and `THEGN_WORKSPACES_DIR` environment variable remain
  accepted, with warnings, for three stable releases; canonical values win on
  duplicates. Home-manager uses `projectsDir` (and accepts deprecated
  `workspacesDir`).
- `thegn program` manages multi-repo groups, and `wt new --program` creates a
  linked branch across a group. The old `thegn project` and `wt new --project`
  spellings remain behavior-identical deprecated aliases for three releases.

- `[theme]` — `accent` recolors every surface; named theme presets cycle with
  `Ctrl-Alt-t`.
- `[keybinds]` (+ `[keybinds.vim_normal]`, `[keybinds.emacs]`) and
  `[[actions]]` — rebind anything; define shell or composite custom actions.
- `[[agents]]` / `[[tools]]` — the "what to run" picker entries for new
  worktrees, each with an optional `harness`, `model`, `env` overlay (pin an
  account) and headless `permissions`; `[[pipeline.stages]]` overrides them
  per stage.
- `[metrics]` — Prometheus `/metrics` endpoints to scrape; target health and
  allowlisted values render in the chrome, no Prometheus server needed.
- `[merge_queue]`, `[pr_queue]`, `[share]`, `[forward]`, `[media]`,
  `[replay]`, `[lifecycle]` — the optional feature groups.

## Terminal compatibility

thegn renders to whatever terminal it runs in and **degrades gracefully** —
from bare shells (Linux console, plain `xterm`, `screen`/`tmux`, CI capture,
anything honoring `NO_COLOR`) to fully-featured emulators. The project
exercises Ghostty and Alacritty; other emulators are expected to work but are
untested. Color quantizes truecolor → 256 → 16 → mono;
Unicode box-drawing, dots, and the wordmark fall back to ASCII; undercurl and
mouse are enabled per terminal. A bounded startup probe (Device Attributes +
XTVERSION) catches modern emulators behind `ssh`/`tmux` that report a generic
`$TERM`. Override in `[theme]`:

```toml
[theme]
color  = "auto"   # auto | truecolor | 256 | 16 | none/mono   (THEGN_THEME_COLOR)
glyphs = "auto"   # auto | unicode | ascii                    (THEGN_THEME_GLYPHS)
```

Run **`thegn doctor`** (add `--json` for scripts) to see the detected
environment and exactly which features are enabled vs degraded.

## Sandboxing worktrees

By default each worktree's interactive process (agent / shell / tools) runs
inside a container or sandbox using the `standard` profile, an accident guard
that hides well-known credential files and sibling repositories while leaving
the rest of `$HOME` readable and network access available. The opt-in `sealed`
profile hides `$HOME`, denies network access and drops capabilities. On macOS,
`sealed` requires podman or docker because Apple's `container` backend cannot
enforce offline networking. A launch refuses if no backend can meet the
configured isolation floor. Only
**interactive panes** are sandboxed: headless `thegn agent run`, the agent
queue and Autopilot, the merge gate, tests, lifecycle scripts and language
servers run on the host in this alpha, and the merge gate runs sealed by default
(`gate_sandbox`); the ⚠ table in the
[sandbox security model](docs/help/sandbox-security-model.md) lists each
launch. Files outside the worktree are read-only apart from a few carved-back
state directories. `standard` leaves most of `$HOME` readable and network
access available; `sealed` hides `$HOME` and denies network access (see the
[sandboxing help page](docs/help/sandboxing.md)). The worktree stays on the host
and is **bind-mounted at its real path**, so
host-side git reads (sidebar, panel, PR) keep working.

- **Backends** (`[sandbox] backend`): `auto` walks `backend_chain` —
  `podman-rootless` → `podman-rootful` → `docker` → `apple` (macOS `container`)
  → `bwrap` → `jobobject` (Windows Job Objects). `apple` and `jobobject` probe
  absent off their respective OSes. There is no host fallback; a launch with
  no usable backend refuses. `systemd` is also selectable
  explicitly; `wsl`, `smol` and `appcontainer` are reserved and never
  selected. Hardening presets: `open`, `standard` (the default: read-only root,
  accident guard, most of host home readable and network available), and
  `sealed` (opt-in: private home, no network, read-only root, all caps dropped).
  Set `[sandbox] profile = "sealed"`, `[env.<name>.sandbox] profile = "sealed"`,
  or `THEGN_SANDBOX_PROFILE=sealed` to opt in.
- **Named environments** (`[env.<name>]`) place a worktree locally, over
  `ssh`, on Kubernetes, or on a managed provider; `thegn env` inspects and
  selects them. Sprites and Vercel Sandbox environments (and `thegn job run` on
  them) and SSH/mosh remote environments are supported on the stable channel,
  as is host placement. _(Other managed providers and Kubernetes are not
  live-verified; see Known limitations.)_
- **Remote** (`[sandbox.remote]`) runs worktrees on another machine — the
  interactive pane over **mosh** by default, git reads and lifecycle over
  **ssh**; composes with the container backends. Supported on the stable
  channel, as is client/server mode (`thegn serve`, `attach`, `pair`).
- **Opt out** — `backend = "none"` (or `enabled = false`). Agents need
  network and credentials, so `network` defaults to `nat` and
  `env_passthrough` forwards `SSH_AUTH_SOCK`/tokens.

## Channels

The **stable** build — what you get from a release tarball or the supported
Linux x86_64 Nix flake — ships the shell described above. A source checkout can
also build and install it with `./install.sh`. A set of experimental
subsystems is compiled in but **clamped off** outside the dev channel; at
the moment that is the Lead meta agent and the sandbox/remote programme
features that are not yet implemented (`thegn doctor` lists them). Remote
offload (Sprites and Vercel environments, SSH/mosh remotes, host placement) is
stable and works by default.

Plugin app tabs are stable. Voice dictation is also stable, but it is off until
you run `thegn voice setup` or set `[voice] enabled = true`. Native dictation is
available in the Nix package and macOS Apple silicon release, but not in the
Linux/musl tarballs.

Enable them with `channel = "dev"` in `config.toml`, or install the dev build
(`nix run github:blakeashleyjr/thegn#dev` / `nix profile install
github:blakeashleyjr/thegn#dev`, which lands as `thegn-dev` alongside a stable
install). `thegn doctor` prints which channel you are on and what is clamped. On
x86_64 Linux, the `.#dev` package sets `THEGN_BRIDGE_BINARY` to its bundled
static provider bridge unless you set that variable yourself.

## Development

New contributor? Start with [`CONTRIBUTING.md`](CONTRIBUTING.md) —
prerequisites per platform (Linux + macOS), quick start, and the dev loop.
`just doctor` diagnoses a broken dev environment. How thegn is put together,
and the gate behind each invariant, is [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md);
recipes for adding a config key, action, provider or plugin are in
[`docs/extending/`](docs/extending/README.md).

Run inside `nix develop` (rust toolchain + tools).

```sh
just quick [crate]   # inner loop: clippy on lib/bin only (no tests)
cargo nextest run -p <crate> <filter>  # targeted tests while iterating
just build           # one-time workspace debug build
just test            # pre-push correctness gate
just smoke           # pre-push correctness gate
just lint            # deliberate pre-PR/diagnostic gate
just start name=dev  # run the host with an isolated XDG_STATE_HOME
just ci              # final CI gate (coverage; no `just e2e` snapshot suite)
```

Iterate with the scoped commands above; save the heavy gates (`just test`,
`just lint`, `just coverage`, `just ci`) for deliberate pre-push, diagnostic, or
pre-PR validation. For UI work, run the full `just e2e` suite once the change is
settled. See
[`docs/coverage.md`](docs/coverage.md) for the tier breakdown, and
[`docs/testing-with-muse.md`](docs/testing-with-muse.md) for driving and
testing the TUI itself — by hand, in CI, or from an agent.

Contributor docs: [agent workflow](AGENTS.md), [development reference](DEVELOPMENT.md) (architecture + invariants),
[`docs/PORTFOLIO.md`](docs/PORTFOLIO.md) (live alpha projects and issue/spec
links), [`tasks.md`](tasks.md) (long-horizon roadmap), `openspec/specs/`
(accepted behavior), and `docs/superpowers/{plans,specs}/` (design docs per
feature).

## Privacy

What thegn stores, logs and sends is described in the in-app [privacy help
page](docs/help/privacy.md) (press `F1`). In short: no vendor telemetry was
found; crash reports and logs stay on your machine and are never uploaded
automatically; GitHub and other forge, update and provider calls happen only
when you use or enable those features. A first-run network trace of main
`1c5b3de0ab` shows only local Unix-socket connects; see the privacy page for
what the trace covers.

## Security

Please report vulnerabilities **privately** — see
[`SECURITY.md`](SECURITY.md) for the process. Reports about sandbox escape,
credential leakage between worktrees, or command injection through untrusted
repo content are especially valued.

## Acknowledgments

thegn stands on a lot of other people's work: termwiz and wezterm,
alacritty_terminal, tokio, gix, SQLite, tree-sitter, whisper.cpp and many more,
with ideas borrowed from zellij, tmux, Zed, Jujutsu and others. The
[acknowledgments help page](docs/help/acknowledgments.md) (press `F1`) says
who and why; [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) lists every
dependency and its licence.

## License

Licensed under either [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your
option.
