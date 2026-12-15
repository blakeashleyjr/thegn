# thegn

**A terminal-native Git worktree IDE that is its own multiplexer.**

> **Status: public alpha** (`0.1.0-alpha.167`). **x86_64 Linux and macOS on
> Apple silicon are supported;** on macOS install with `brew install blakeashleyjr/thegn/thegn`,
> the release tarball (see [Install](#install)), the flake, or a source build. Pull requests run lean CI checks
> (format, lint, test, smoke); the full gate runs nightly and on demand, and
> the interactive on-device checklist is unfinished. Native Windows remains
> under development, with no published release binary.
> Expect rough edges; see [`CHANGELOG.md`](CHANGELOG.md) and
> [`KNOWN_ISSUES.md`](KNOWN_ISSUES.md), and please file issues.

![thegn workspace overview](docs/assets/demo/01-overview.png)

Open a repository with `thegn open <repo>`.

More launch stills and the GitHub social preview are in
[`docs/assets/demo/`](docs/assets/demo/). The set uses synthetic fixture data;
no live paths or personal data are captured.

A terminal-native git-worktree IDE that is **its own terminal multiplexer**.
One session: each git repo is a **project**, and each git **worktree** gets
its own tabs — a shell, or any configured `[[agents]]` / `[[tools]]` entry
(claude, aider, …) launched as an ordinary command. The chrome — a left
sidebar tree, a right diff/PR panel, masthead, statusbar, and a pinned-program
strip — is rendered in-process by a native compositor, and a **local merge
queue** is built in and on by default (`[merge_queue] enabled = true`; it is
only useful once you set a `gate_command` — see the
[merge queue help page](docs/help/merge-queue.md)). It has no external
multiplexer; `[[plugins]]` extensions run as native processes inside an OS
sandbox unless marked `trusted_native` (see the [plugins help page](docs/help/plugins.md)). (thegn was originally
built on zellij; that architecture was fully stripped and it is now a
from-scratch native compositor.)

Worktree panes run **sandboxed by default** with the `standard` profile. It is
an accident guard: it hides well-known credential files and sibling
repositories, blocks accidental writes outside the worktree except for
approved state paths, and leaves the rest of `$HOME` readable with network
access available. The opt-in `sealed` profile
hides `$HOME`, denies network access and drops capabilities. On macOS, use
podman or docker for `sealed`; Apple's `container` backend cannot enforce its
offline requirement. What is protected, what is not, and which launches still
run on the host is in the
[sandbox security model](docs/help/sandbox-security-model.md); see also the
sandbox-and-credentials note under [First run](#3-first-run).

## Quickstart (Linux x86_64)

Linux x86_64 and macOS on Apple silicon are supported. Native Windows remains
under development and is not a supported install path; use the Linux build
inside WSL2 on Windows. See [`docs/help/wsl2.md`](docs/help/wsl2.md) for the
Ubuntu 24.04 steps and [Install](#install) for platform details.

### 1. Install

For a no-build Linux x86_64 install, use the published release tarball (the same commands as
[Prebuilt binary](#prebuilt-binary-no-nix) below). Use the musl archive on older
distributions, and put `$HOME/.local/bin` on `PATH`:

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

Replace `vREPLACE_WITH_RELEASE_TAG` with the tag shown on the [releases
page][releases]. Set `VERIFY_ATTESTATION=1` to require `gh attestation verify`
before extraction and installation; this requires an authenticated GitHub CLI.

With Nix, you can also run it straight from the flake. There is no public binary
cache yet, so this compiles the workspace from source (expect a long first run):

```sh
nix run github:blakeashleyjr/thegn
```

That builds the stable host and starts it. The bare reference resolves the
flake's default app, so it is the same wrapper `nix profile install` gives you;
the first run compiles the workspace, so it is a build, not a download. See
[One-command try](#one-command-try-nix) for the pinned-ref and dev-channel
variants. Otherwise install it with Nix:

```sh
nix profile install github:blakeashleyjr/thegn
```

### 2. Prerequisites

| Tool                                              | Needed                         | What for                                                                                                     |
| ------------------------------------------------- | ------------------------------ | ------------------------------------------------------------------------------------------------------------ |
| `git`                                             | required                       | worktrees and git operations                                                                                 |
| a sandbox backend (`bwrap`, `podman` or `docker`) | needed for the default sandbox | panes launch inside it; without one a sandboxed launch is refused unless you set `[sandbox] enabled = false` |
| `fzf` or `gum`                                    | optional                       | interactive pickers (a numbered prompt is used without them)                                                 |
| `lazygit`                                         | optional                       | `Alt-g`                                                                                                      |
| `yazi`                                            | optional                       | files drawer (`Alt-y`)                                                                                       |
| `gdu`                                             | optional                       | worktree-size inspector                                                                                      |
| `gh`                                              | optional                       | GitHub fallback for PR/CI views                                                                              |
| `delta`                                           | not needed                     | diff highlighting is built in                                                                                |

Only `git` is required. For a tarball install, put any optional tools you want
to use on `PATH`. The Nix package wraps `git`, `fzf`, `gum`, `lazygit`, `yazi`,
`gh` and `gdu` onto `PATH` for you.

### 3. First run

1. Run `thegn` (or `tg` from the flake or `./install.sh`) in a terminal where
   Alt reaches the application. On macOS, set Option as Meta; see the
   [terminal compatibility help page](docs/help/terminal-compatibility.md).
2. Run `thegn doctor` to see the resolved terminal capabilities and sandbox
   backend.
3. Press `Alt-W` to open or clone a repo as a project.
4. Press `Alt-w` to create a worktree and pick what to run in it.
5. Use `Alt-1..9` to jump to a worktree, `Ctrl-Space` for the command palette,
   `F1` for help, `Alt-x` to close a pane or tab, and `Ctrl-q` to quit. Panes
   keep running; relaunch to reattach.

`Alt-X` (Shift) removes the whole worktree after a confirm prompt; the branch
is kept.

More: press `F1`, or see [getting started](docs/help/getting-started.md).

> **Sandbox and credentials.** Worktree panes use `standard` by default. It is
> an accident guard that hides well-known credential files and sibling
> repositories and blocks accidental writes outside the worktree except for
> approved state paths, while the rest of `$HOME` stays readable and network
> access remains available. The opt-in `sealed` profile hides `$HOME`, denies network
> access and drops capabilities. On macOS, `sealed` requires podman or docker;
> Apple's `container` backend cannot enforce offline networking. Headless agents
> and other automation still have separate
> admission paths; see the [sandbox security model](docs/help/sandbox-security-model.md).
> `[[plugins]]` extensions are sandboxed (bwrap on Linux, `sandbox-exec` on
> macOS) unless marked `trusted_native`. The merge gate runs sealed when Podman
> or Docker is available. See the
> [sandboxing help page](docs/help/sandboxing.md) and the
> [security model](docs/help/sandbox-security-model.md).

## Mental model

thegn is **one session**; switching repos or worktrees is a tab switch,
never a session change.

| Concept       | Maps to                       | Created / toggled by                                                    |
| ------------- | ----------------------------- | ----------------------------------------------------------------------- |
| **Project**   | a repo                        | `Alt-W` — pick/clone a repo                                             |
| **Worktree**  | git worktree (its own tabs)   | `Alt-w` — new worktree off the base branch, then a "what to run" picker |
| **Pane**      | a terminal split within a tab | `Alt-p` smart split (`Alt-n` down, `Alt-N` right)                       |
| **Sidebar**   | native left tree              | repo → worktree; tabs in tabbar; `Alt-s` focus, `Ctrl-Alt-s` hide       |
| **Diff / PR** | native right panel            | tracks the focused worktree; `Alt-.` focus, `Ctrl-Alt-p` hide           |
| **Pins**      | daemon panes in a top strip   | `Ctrl-Alt-1..9` launch/focus a `[[pins]]` program                       |

- **Worktree tabs.** `Alt-w` creates a new git worktree off the base branch,
  opens a tab named after the branch, and prompts for what to run there — a
  plain shell, or any configured `[[agents]]` / `[[tools]]` entry (claude,
  aider, …) launched as an ordinary command — inside a sandbox by default
  (see below; you can opt out per worktree).
- **Right panel.** For the focused worktree: the git diff and the branch's PR —
  state, CI check rollup, review decision — plus CI runs, the merge and PR
  queues, notifications, and shares, organized in panel tabs.
- **Tools, scoped to the focused worktree:**
  `Alt-g` lazygit · `Alt-e` `$EDITOR` · `Alt-/` git diff ·
  `Ctrl-Alt-f` / `Alt-y` bottom files drawer.
- **Quick-jump digits:** `Alt-1..9` jump to a worktree, `Ctrl-1..9` to a
  project, by their slot in sidebar order. `Ctrl-Alt-1..9` launch or focus
  pinned programs.
- **Cleanup.** `Alt-x` is one smart **close** — the focused pane if the tab is
  split, otherwise the tab. `Alt-X` (Shift) escalates to removing the whole
  worktree and its tab (branch kept). Close never deletes a worktree unless you
  reach for the Shift variant.

## Keys

Context-relevant keys are shown in the bottom **status bar**, and
**Ctrl-Space** opens the universal **command palette** for actions and
available results from worktrees, files, issues, and help. Its All mode groups
matching results; action rows show their effective chords. Terminal output,
pull requests / CI, and settings are empty source slots in the current palette
snapshot. Type a prefix to search one mode, or press Tab to cycle modes. A
leading `~` opens the **frecency opener**: projects and worktrees ranked by how
often and how recently you use them — type a fragment, Enter lands in that
worktree's tab.
The palette also carries **Connect to root** (jump from a shell nested deep in
a subdir straight to the owning worktree's tab) and **Clone and open** (paste
a git URL; it clones off-loop and opens as a project). Existing
tmuxinator/sesh project files show up automatically as new-worktree templates.
Defaults (override via `[keybinds]`):

| Key                     | Action                                                                                  |
| ----------------------- | --------------------------------------------------------------------------------------- |
| Ctrl-Space              | universal palette (actions and searchable modes)                                        |
| Alt-←/→                 | focus the neighbouring pane (then sidebar / panel); at the edge, previous / next tab    |
| Alt-↑/↓                 | focus the neighbouring pane; at the edge, previous / next worktree (within the project) |
| Shift-Alt-↑/↓           | previous / next project                                                                 |
| Ctrl-←/↓/↑/→ (h/j/k/l)  | move focus: sidebar ↔ panes ↔ panel (↑/↓ reach the bars)                                |
| Alt-\`                  | bounce between projects region and terminals region                                     |
| Alt-w / Alt-W           | new worktree ("what to run" picker) / new project                                       |
| Alt-t / Alt-T           | new tab on the _same_ worktree / new terminal tab                                       |
| Alt-p / Alt-n / Alt-N   | new pane: smart split / split down / split right                                        |
| Alt-o                   | switch project                                                                          |
| Alt-s / Alt-.           | focus sidebar / focus panel                                                             |
| Ctrl-Alt-s / Ctrl-Alt-p | hide/show sidebar / diff-PR panel                                                       |
| Ctrl-Alt-f · Alt-y      | toggle files drawer (bundled yazi, bottom)                                              |
| Alt-g · Alt-e · Alt-/   | lazygit · `$EDITOR` · git diff                                                          |
| Alt-1..9 / Ctrl-1..9    | jump to worktree N / project N (sidebar order)                                          |
| Ctrl-Alt-1..9           | launch / focus pinned programs (`[[pins]]`)                                             |
| Ctrl-Alt-↑/↓            | reorder the selected project / worktree                                                 |
| Ctrl-Alt-/ · Ctrl-/     | search pane history · search across panes                                               |
| Ctrl-Alt-z              | zoom the focused pane / zone                                                            |
| Alt-r                   | time-travel replay of the focused pane (`[replay]`)                                     |
| Ctrl-g                  | keybind lock (pass every chord through to the pane)                                     |
| Alt-x / Alt-X           | close (pane if split, else tab) / remove worktree                                       |
| Ctrl-q                  | quit                                                                                    |

The defaults follow one modifier grammar, so a chord is predictable from its
modifiers: **Ctrl** moves focus only (and never creates/destroys, so `Ctrl-w`
stays free for the shell's delete-word); **Alt** is object lifecycle + tools
(create is `Alt-<letter>`); **Alt-Shift** is one level up (`Alt-w` worktree →
`Alt-W` project; `Alt-x` close → `Alt-X` remove worktree); **Ctrl-Alt** is
chrome toggles.

_The above is the `Normal` mode. Native `VimNormal` (with a `Space` leader
layer) and `Emacs` presets ship too; switch with `Ctrl-Alt-v` / `Ctrl-Alt-e`
(`Ctrl-Alt-n` back to Normal). `keymap_preset = "vscode"|"jetbrains"` overlays
familiar IDE chords._

## Install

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

`nix run github:blakeashleyjr/thegn` builds the stable host from the flake and
starts it, with nothing added to a Nix profile. It resolves the flake's default
app (`apps.default`), which names the same wrapped `thegn` binary
`nix profile install` would put on your `PATH`: the wrapper supplies the pinned
yazi and the CLI tools it shells out to (`git`, `fzf`, `gum`, `lazygit`,
`delta`, `gh`, `gdu`), so a bare run needs nothing preinstalled beyond Nix
itself. It needs Nix with flakes enabled, and the first run compiles the
workspace — on x86_64 Linux that includes the musl bridge the default package
carries — so expect a long build rather than a download.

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
thegn-release.url = "github:blakeashleyjr/thegn/v<version>";

# home-manager config
imports = [ inputs.thegn.homeManagerModules.default ];
programs.thegn = {
  enable = true;
  manageConfig = false;  # keep your hand-edited ~/.config/thegn/config.toml
  package = inputs.thegn-release.legacyPackages.${pkgs.stdenv.hostPlatform.system}.releasePackage;
  worktreesDir = "/home/you/worktrees";
  repoRoots = [ "/home/you/code" "/home/you/src" ];  # scanned by the repo picker
  baseBranch = "auto";
};
```

`releasePackage` is the gnu release archive of a PUBLISHED release (not a
draft). With `manageConfig = false` the module installs the package and desktop
entry but does not generate or overwrite the config; leave it at its default
(`true`) to have home-manager generate the config from the options above
(`agents`, `keymap` and the rest).

To move to a new release, bump the tag in both inputs and rebuild:

```sh
nix flake lock --override-input thegn github:blakeashleyjr/thegn/v<version> \
  --override-input thegn-release github:blakeashleyjr/thegn/v<version>
sudo nixos-rebuild switch --flake .#<host>
```

The module installs a desktop entry, so the app launcher starts the stable
`thegn`. The release archive is x86_64 Linux only; gate it in your system flake.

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

**The macOS sandbox is best-effort:** a sandboxed pane needs Apple
`container`, podman or docker installed, and the `sealed` profile needs
podman or docker — the `apple` backend cannot run a sealed, offline sandbox
(see [`KNOWN_ISSUES.md`](KNOWN_ISSUES.md)).

[releases]: https://github.com/blakeashleyjr/thegn/releases

### Standalone

```sh
./install.sh    # from a thegn source checkout; not included in the release archive
tg              # thegn in the current terminal
tg --standalone # dedicated Alacritty window with the bundled profile (also: tg -s)
tg-tui          # same as plain `tg` — always the current terminal
```

`./install.sh` runs from a thegn source checkout and needs Rust/Cargo; it is not
included in the release archive. It builds and installs `thegn`, `tg`, `tg-tui`
and an owl app-launcher entry. `tg` and `tg-tui` run directly in the current
terminal, whatever it is; `tg --standalone` (`-s`) opens thegn in its own
Alacritty window using the bundled hermetic profile (`config/alacritty.toml`),
so Alacritty is only needed for that path. The installer also registers thegn
with your launcher, detecting which kind you have: a `thegn.desktop` entry with
the owl icon on Linux/BSD (Exec `tg --standalone`; searchable/pinnable in
GNOME/KDE/rofi/wofi), or a `thegn.app` bundle on macOS (see below).
thegn shells out to `git` (and `gh`/`ssh` as fallbacks where native support has
gaps); `lazygit` is optional.

`./install.sh --uninstall [--dry-run]` removes files recorded in
`$XDG_DATA_HOME/thegn/install-manifest` inside the install roots only when
their SHA-256 still matches. Changed files are kept and reported, your
config is never removed, and a malformed or forged manifest is refused before
removal. Dry-run prints what would be removed or kept. Pass
the same bindir used for installation; uninstall cannot be combined with
`--batteries`.
On Linux, the installer checks the generated desktop entry's structure and
runs `desktop-file-validate` when available before publishing it. A rejected
entry stops installation and restores the previous installation.

### macOS app launcher

thegn is a TUI, so on macOS the launcher entry is a generated `thegn.app` in
`~/Applications` that opens a terminal emulator running thegn — Spotlight,
Raycast, Alfred and the Dock all index it. `./install.sh` writes it
automatically; for Nix installs or Homebrew, generate it from a
checkout. Safe staging requires Python 3.9 or newer (`python3`); batteries
release verification requires Python 3.11 or newer because it uses `tomllib`.
The generator checks the applicable minimum before it pins or changes the app
destination:

```sh
just macos-app                                  # points at `thegn` on PATH
just macos-app "$(command -v thegn)" /Applications
./packaging/macos/make-app.sh --help            # the generator's own options
```

The opt-in batteries bundle stages an enabled Darwin executable through the
shared release verifier before promotion. The verifier uses the pinned
`https://github.com/blakeashleyjr/thegn` repository, obtains the signed release
manifest attestation and workflow run from GitHub CLI, checks the current
annotated tag through Git, and compares the release source commit with the
checked-out source independently of the manifest. Pass `--batteries`, the
Alacritty and font inputs, `--release-tag`, `--release-assets`,
`--release-manifest`, and the exact Darwin `--target`; the builder carries the
verified executable and `Contents/Resources/thegn-release-identity.json` into
the staged app before promotion. Ordinary `--bin` launches remain available
for development and local installs.

It picks the first terminal it finds — Ghostty, WezTerm, kitty, Alacritty, then
Terminal.app — and runs thegn through a login shell so the tools it shells out
to are on `PATH`. Pin one with `--terminal /path/to/binary`. The bundle is
generated on your machine rather than downloaded, so it carries no
`com.apple.quarantine` xattr and Gatekeeper does not block it; a shipped
prebuilt `.app` would need Developer ID signing and notarization first. Re-run
after moving or reinstalling the binary (the launcher falls back to searching
the usual prefixes, but the baked path is what it prefers).

**macOS (Apple silicon) is supported; native Windows remains under
development.** Use the release tarball, the flake or the source setup; pull
requests run lean CI checks, the full gate runs nightly and on demand, and the
interactive on-device checklist is unfinished (see
[`KNOWN_ISSUES.md`](KNOWN_ISSUES.md)). Windows has no published release
binary; its source build path is for contributors and early testers, not a
supported install path:

- **macOS:** `./setup-macos.sh` checks every prerequisite (Xcode CLT, Nix or
  rustup + Homebrew deps) and offers to install what's missing, then builds.
  Nothing is installed without asking.
- **Windows (native, no WSL):** use the experimental source path above and
  contributor build notes in CONTRIBUTING "Windows (native) notes". For the
  suggested Windows-host path, use the supported Linux binary inside WSL2;
  maintainers have not yet verified WSL2.

Reports from either platform are welcome.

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

Enable them with `THEGN_CHANNEL=dev`, or install the dev build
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

Dual-licensed under either

- [MIT](LICENSE-MIT) ([summary](https://opensource.org/licenses/MIT)), or
- [Apache License 2.0](LICENSE-APACHE) ([summary](https://opensource.org/licenses/Apache-2.0))

at your option.

Unless you state otherwise, any contribution you intentionally submit for
inclusion in thegn is dual-licensed under those same terms, with no additional
terms or conditions (per Apache-2.0 §5).
