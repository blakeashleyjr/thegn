# gui/ — thegn's GPU client (desktop + browser)

A separate cargo workspace (excluded from the root one, with its own
`Cargo.lock` and `deny.toml`) so wgpu, winit and cosmic-text never enter the
TUI's build or `just ci`. Spec: `openspec/changes/add-native-client/design.md`,
"The UI layer" and "Performance contract".

Its workspace version follows the root workspace version; `just lint` checks
that `gui/Cargo.lock` resolves cleanly with `just gui-lock-check`.

| crate       | what                                                                                                                                                                                                                                                                                                                                                                                        |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `thegn-gfx` | renderer library: device/surface/offscreen setup, glyph atlas (grows, then evicts), four WGSL pipelines (free + 16-byte cell instances), retained `Scene`, `TextSystem` (cosmic-text), terminal `GridRenderer` (procedural box drawing, attributes, highlights, row ring), animation clock, frame pacing policy, frame-stats recorder, optional software renderer. No windowing dependency. |
| `thegn-gui` | the app. A **library** (platform-neutral state machine, layout, hit-testing, actions, sidebar model, view, network drivers) plus two thin shells over one winit `ApplicationHandler`: the desktop binary (`src/main.rs`) and the browser entry (`src/web.rs`, wasm32).                                                                                                                      |

`gui/Cargo.toml` mirrors the root's `[patch.crates-io] alacritty_terminal`
(the vendored 0.26.0 with its PTY modules feature-gated) — a root `[patch]`
does not reach this workspace.

## Install / run on NixOS (Linux, Wayland or X11)

The flake builds the client as a package: `packages.<system>.thegn-gui` (and
`apps.<system>.thegn-gui`), x86_64/aarch64 Linux. It is built from its own
source set (`nix/gui-source.nix`: `gui/` plus the four root crates it
path-depends on), so GUI edits never rebuild the TUI and the reverse. The binary
carries the window-system and GPU libraries it `dlopen`s (Vulkan loader,
Wayland, xkbcommon, X11, EGL) in its own `RUNPATH`, plus
`/run/opengl-driver/lib`, so **no `LD_LIBRARY_PATH` is needed**: the system's
Mesa/NVIDIA driver and ICD files are found the NixOS way. DejaVu is bundled as
the always-available font choice; on Linux, the native font picker also reads
installed monospace families from the host fontconfig configuration. A desktop entry
(`thegn-gui.desktop`, `StartupWMClass=thegn-gui` = the window's app id) and an
icon are installed under `share/`. The desktop entry launches `thegn-gui`
without file or URI arguments because the GUI does not yet implement a
document-opening protocol.

`thegn-gui` is built from the separate pin `nixpkgs-gui` (the revision of the
desktop's NixOS system), not the flake's `nixpkgs`: the GPU driver is loaded
from the system into this process, and a driver built against a newer glibc
cannot be loaded by an older one ("`GLIBC_2.44' not found"). When you update the
system, move the pin with it:
`nix flake update nixpkgs-gui --override-input nixpkgs-gui github:NixOS/nixpkgs/<rev>`
(`cat /run/current-system/nixos-version` ends in the short rev).

**Do not compile it on your workstation.** Build it on the build box and pull
the result. On the box (already done by whoever ran the packaging lane):

```sh
nix build .#thegn-gui -L --out-link ~/thegn-gui-result      # first build: whole GUI dep graph
readlink -f ~/thegn-gui-result                               # the store path
```

On your machine, pull it from the box. The box's store paths are unsigned, so
the copy needs `--no-check-sigs`, which Nix honours for `trusted-users` (you are
one on a NixOS workstation):

```sh
BOX=<box-ip>                                                 # user@$BOX must accept your ssh key
OUT=$(ssh user@$BOX readlink -f thegn-gui-result)           # or paste the store path
nix copy --no-check-sigs --from "ssh-ng://user@$BOX?remote-program=/data/home/user/.nix-profile/bin/nix-daemon" "$OUT"
"$OUT/bin/thegn-gui" --demo                                  # opens a window
nix profile install "$OUT"                                   # puts thegn-gui on PATH + a launcher entry
```

`nix copy` sends only what your store lacks, and because the package is built
from your system's nixpkgs revision, Wayland/xkbcommon/vulkan-loader/glibc are
already there; what moves is the binary and a few small libraries. The
`remote-program=` part is required: the box's Nix is single-user and not on the
PATH of a non-login ssh command, so a bare `ssh-ng://user@$BOX` fails with
"nix-daemon: command not found" (checked). The closure is about 85 MiB
(`nix path-info -Sh`), less after the copy skips what you already have.

Fallback, **which compiles locally** (the whole wgpu/winit graph, several
minutes of every core): from a checkout on your machine,
`nix run .#thegn-gui -- --demo`. `test/gui/run-local.sh` wraps all three ways to
run it (demo, local daemon, a daemon on another machine over an ssh socket
forward) and prefers `$THEGN_GUI`, then `thegn-gui` on `PATH`, then `nix run`.

Window and GPU problems: `RUST_LOG=info thegn-gui --demo` logs the adapter and
backend it picked; `WGPU_BACKEND=vulkan|gl` forces one;
`THEGN_GUI_ALLOW_SOFTWARE=1` permits a software rasteriser (lavapipe) when there
is no GPU. Device loss recreates the renderer on the same window; logs include
`GPU device lost`, `GPU recovery failed`, `GPU out of memory`, and sampled
`wgpu error #n` lines, while a stalled present shows a retry notice.

## Run

From `gui/`. On Linux the window needs Wayland or X11 and a Vulkan or GL
driver (the nix package above wires this itself; with a plain `cargo run` on NixOS outside a nix shell you need `export LD_LIBRARY_PATH=/run/opengl-driver/lib:$(nix build --no-link --print-out-paths nixpkgs#vulkan-loader)/lib`).

```sh
cargo run --release -p thegn-gui -- --demo          # fake data + scripted output, no daemon
cargo run --release -p thegn-gui                    # live: $THEGN_CONTROL_SOCKET, else the one
                                                    #   $XDG_RUNTIME_DIR/thegn/*/daemon.sock
cargo run --release -p thegn-gui -- --socket /run/user/1000/thegn/<scope>/daemon.sock
cargo run --release -p thegn-gui -- --session <id> [--interactive]   # attach on start
cargo run --release -p thegn-gui -- --theme nord    # any thegn_proto::theme preset
cargo run -p thegn-gui --example net-probe -- <socket> [session]     # headless network check
```

`thegn-gui attach …` (the old proof-of-concept command) is accepted as an
alias. Env: `THEGN_GUI_STATS=1` (log a frame summary every 240 frames),
`THEGN_GUI_LATENCY=low|balanced|power`, `THEGN_GUI_POWER=low`,
`THEGN_GUI_ALLOW_SOFTWARE=1`, `RUST_LOG=info`, `WGPU_BACKEND`.

### macOS app bundle

Build the native executable from `gui/Cargo.toml`, then stage it on macOS with:

```sh
packaging/gui/macos-app.sh --binary <executable> --version <version> --dest '/path with spaces/thegn-gui.app'
```

The script creates the unsigned local app
bundle at the exact `--dest` path, validates its plist, and atomically refuses
to replace an existing path. It does not change the TUI launcher in
`packaging/macos/make-app.sh`.

The app carries its icon in `Contents/Resources`. DejaVu fonts, help pages, and
renderer shaders are embedded in the executable at build time, so startup does
not depend on the current directory or an install-time resource path. Check the
installed entry point from another working directory with
`cd /tmp && open -n "/path with spaces/thegn-gui.app" --args --demo`, then
inspect the bundled help and verify readable sans and monospace text. For a
live launch, set `SOCK` to the absolute socket path for the intended daemon and
`SESSION` to a session ID it serves:

```sh
APP='/path with spaces/thegn-gui.app'
SOCK='/absolute/path/to/thegn/daemon.sock'
SESSION='<session-id>'
cd /tmp && open -n "$APP" --args --socket "$SOCK" --session "$SESSION"
```

Obtain `SOCK` from the intended daemon's `THEGN_CONTROL_SOCKET` environment or
list the sockets in its runtime directory with
`find "$XDG_RUNTIME_DIR/thegn" -type s -name daemon.sock -print`; choose the
path belonging to that daemon if several are listed. Finder launches have no
arguments and may not inherit `THEGN_CONTROL_SOCKET` or `XDG_RUNTIME_DIR`. If
the app cannot discover a socket in that environment, it exits before opening
a window and prints guidance to pass `--socket`, set `THEGN_CONTROL_SOCKET`,
or run `--demo`. An explicit socket retains the existing local peer
authorization. Interactive macOS product smoke is tracked separately in
THE-2496.

### A daemon on another machine

The desktop client reaches a `thegn serve` daemon by a unix socket, HTTP or
HTTPS. Over plain HTTP the token and every keystroke would cross a network in
the clear. Three ways to do it safely:

```sh
# 1. An SSH forward to a loopback address (nothing to opt into):
ssh -N -L 8484:127.0.0.1:8484 box &
THEGN_TOKEN=... thegn-gui --connect http://127.0.0.1:8484
# 2. A trusted private network (a tailnet, WireGuard) with the explicit opt-in:
thegn-gui --connect http://100.64.0.7:8484 --token-file ~/.config/thegn/box.token \
    --allow-plaintext-remote          # or THEGN_ALLOW_PLAINTEXT_REMOTE=1
# 3. A daemon behind a TLS proxy (`[serve] topology = "tls-terminated"`):
thegn-gui --connect https://box.example --token-file ~/.config/thegn/box.token
```

Without `--allow-plaintext-remote` a non-loopback `http://` origin is refused at
startup with a message that names the flag. An `https://` certificate must name
the host and chain to one of the bundled WebPKI roots; nothing skips that check,
so a private CA needs an SSH forward. TLS is `thegn-client`'s `tls` feature,
enabled for desktop targets only: an Android build has none and refuses
`https://`. The browser build has no such flag, ever: it connects to its own origin.

### Browser

```sh
gui/web/build.sh                                    # → gui/web/dist (wasm + js + index.html)
python3 -m http.server -d gui/web/dist 8090         # http://127.0.0.1:8090/#demo
DEMO_THEGN_BIN=$PWD/target/debug/thegn test/native-client-demo/serve-demo.sh   # live, paired
```

**Deploying the bundle.** Serve `dist/` as is, from one origin. Two things for
the server: `.wasm` should be `Content-Type: application/wasm` (the loader
re-wraps the response with that type, so streaming compilation works either way,
but the right type lets the browser cache the compiled module) and compressed
(`gzip`/`br`: 10.7 MB raw is 4.1 MB gzipped); `python3 -m http.server` sends the
type. `help-pages.txt` is fetched, same origin, the first time the help opens.
The page streams the wasm (`WebAssembly.instantiateStreaming` through
wasm-bindgen's init), shows the bytes received with a moving bar, and ignores
keys until the app has started (there is no canvas to receive them before).

`build.sh` builds a cdylib for `wasm32-unknown-unknown --release` (native
builds never link one), runs the wasm-bindgen CLI at
`<repo>/target/tools/bin/wasm-bindgen` (must equal the crate's pinned
0.2.130; override with `WASM_BINDGEN`), runs `wasm-opt` when installed, and
copies `web/index.html`. The page picks its mode from the URL:

- `#demo` → the demo (banner shown);
- `#pair=<code>&api=<origin>` → redeems the code (`POST /v1/pair`), stores the
  token in `sessionStorage["thegn.token:<origin>"]` by default, strips the code from the
  URL, connects over `Endpoint::web`. A link that names an origin this browser
  has not already chosen first shows a confirmation with the **full origin**
  (see "Pairing links" below); `#remember=local` opts into persistent
  `localStorage` (see "Security");
- a stored token for the last origin (`?api=<origin>` overrides) → connects;
- nothing → the demo, with a banner saying how to pair.

`#backend=webgpu|webgl` forces a wgpu backend; otherwise WebGPU is used only
when `navigator.gpu` exists and `requestAdapter()` returns an adapter, and the
reason for the choice is logged at info. The status bar names the backend.
Paste uses `navigator.clipboard.readText()` (needs the key press as the user
gesture; a refusal shows in the status bar).

A definite refusal (the daemon's `unauthorized` error code for a revoked,
expired or unknown token) discards the stored token and asks for a new pairing
link. A token redeemed under `[serve] require_approval` also gets a 401 until an
operator runs `thegn pair approve`; that is _not_ a refusal: the token is kept
(with a `thegn.pending:<origin>` marker so a reload keeps waiting), the masthead
shows "awaiting approval", and the page retries with jittered backoff until it
works. Today's daemon answers `unauthorized` for both cases, so the client
tells them apart by what it knows (the pairing response said `approved: false`);
a daemon that sends the distinct code `pending_approval` is understood without
that. Anything that is not the daemon's error envelope (a proxy's 401, a
network error) never discards the token. Startup
failures go to `console.error` and to the page's `#status` box; panics go
through `console_error_panic_hook`; the chosen wgpu adapter/backend (WebGPU or
WebGL2) is logged. `?theme=`, `?latency=low|power`, `?stats` also work.

### Pairing links

`#pair=<code>&api=<origin>` makes the page send the code to `<origin>`, makes
that origin the remembered default, and from then on types the user's
keystrokes into whatever it serves. So the code is **not** sent until the
decision `thegn_client::platform::decide_pairing` says it may be:

| link names                                                             | page served from | result      |
| ---------------------------------------------------------------------- | ---------------- | ----------- |
| the remembered origin                                                  | anywhere         | pair        |
| the page's own origin (or none)                                        | —                | pair        |
| a loopback daemon                                                      | a loopback page  | pair        |
| anything else (a new remote, loopback from a hosted page, a downgrade) | —                | **confirm** |

The confirmation is a modal drawn by the app core (`app/pair.rs`): the full
origin is wrapped, never truncated, with warnings for plaintext `http`, an
https page pointing at `http`, an unusual port, and `xn--` (punycode) host
labels. Origins are ASCII only: an internationalised name must arrive as
punycode, so a lookalike is visible instead of rendering as the brand it
imitates; credentials in the origin are refused outright. **Cancel is the
default** (Enter on a fresh prompt cancels; Escape and a click outside cancel);
pairing takes a deliberate Tab/arrow to "Pair" then Enter, or a click on it.
The origin being talked to is always shown in the masthead.

## Security

- **Token storage.** The token is a long-lived bearer credential. By default
  it lives in tab-scoped `sessionStorage`. Add `#remember=local` to the pairing
  link to opt into persistent `localStorage`, which every script on the same
  _origin_ can read.
  Serve the web app from an origin of its own: a loopback demo on
  `http://127.0.0.1:8090` shares that origin with whatever dev server later
  reuses the port, and that server can read the token and drive your
  terminals. A session token dies with the tab and is not shared with other
  tabs. This is a mitigation, not a boundary: any script that runs in the
  page's origin while the tab is open can still read it.
- **Saved layout (browser).** The tabs, splits and which panes you type into
  are kept in `localStorage` under `thegn.layout.v1:<hash of the daemon's
origin>` (a different daemon has a different key; the token is never part of
  it), capped at 256 KiB. It holds no terminal content. It is applied only
  after the daemon has greeted AND sent its first live sessions roster, panes
  whose sessions are gone are dropped (their split collapses, one notice says
  how many), and what survives re-attaches the normal way: panes you typed
  into ask for an interactive attach, so the daemon's rules still decide who
  may type. Demo mode stores nothing; a revoked token or a detach forgets the
  layout; a private window or a full disk is reported once, not on every save.
  Nothing is written until the restore has run, so closing the page early
  cannot replace the saved layout with an empty one.
- **Saved layout (desktop).** The profile's own daemon saves to
  `gui-session.json` in the state directory. Every other target saves to
  `gui-session.thegn.layout.v1-<hash>.json`, hashed from the `--connect` origin
  (the browser's key), the `--forwarded-socket` path or the `--socket` path, so
  one target's session ids are not restored into another (two hosts forwarded
  to the same local address in turn still share a file). A pane's inherited
  socket counts as the profile's own when it is that profile's endpoint,
  whatever the pane's `XDG_RUNTIME_DIR` says, else as a forwarded socket.
  That file is restored by the browser's rules: only after the greeting and the
  first live sessions roster, with vanished panes dropped under one notice and
  nothing written until then.
  A restore only re-attaches: it never starts a shell or a drawer program, on a
  local or a remote daemon.
  `--session` attaches on top of the restored layout.
- **Reconnects.** While a pane's stream reconnects, typed input is held, not
  queued for later: when the connection is back only what was typed within 3 s
  is sent, the rest is dropped with one notice. A reconnect sends no resize of
  its own and never re-asserts this window's size over a PTY another client
  resized meanwhile.
- **Content-Security-Policy.** `web/index.html` carries a strict policy as a
  `<meta>`: `default-src 'none'`, scripts only from `'self'`, the page's one
  inline module script (pinned by hash) and `wasm-unsafe-eval`, styles by hash,
  no `unsafe-inline` for scripts, `base-uri`/`form-action` `'none'`, and
  `referrer: no-referrer`. `connect-src` allows this page's origin and
  loopback only, so the loopback demo (page and daemon on different loopback
  ports) works as is. For a **remote** `thegn serve` on another origin, build the
  page with the daemon's exact origin pinned:
  `THEGN_WEB_CONNECT_ORIGINS=https://tg.example.net:8443 gui/web/build.sh`
  (space/comma separated; each adds its `https:` and `wss:` forms to
  `connect-src`; wildcards, paths and plaintext non-loopback `http:` are
  refused), or send an equivalent CSP header from the static host. The daemon
  must also list the page's origin in `[serve] cors_origins`. Do not allow
  generic `https:`/`wss:` sources.
  A `<meta>` cannot set `frame-ancestors` or report violations: a server that
  can send headers should repeat the policy with `frame-ancestors 'none'`.
  `test/native-client-demo/check-csp.sh` verifies (or, with `update`, refreshes)
  the two hashes after editing the inline blocks.
- **Daemon trust.** The native client talks to the unix socket only if its
  parent directory is a real directory owned by you without group/other write
  and the peer that accepted runs as you; snapshot geometry from a daemon is
  bounded to the PTY limits before anything is allocated.

## Zones

Masthead (connection chip, daemon version from `Hello`, live-session and
worktree counts) · sidebar (worktrees grouped by repo, sessions under their
worktree with live / working / waiting / done / exited markers, smooth
scrolling, drag its edge to resize) · tab bar (one tab per session view,
active indicator, × / middle-click detaches) · center (a `CenterTree` split
of terminal panes with headers, a mode chip, draggable borders, a focus
ring) · right panel (`git.status`, `pr.status`, `ci.runs` for the selected
worktree; each part says "unavailable: …" on error) · status bar (focused
pane's mode, session id and size, p50/p99 CPU frame ms, presented/skipped,
refresh rate, present mode, latency mode) · command palette.

**Observer by default.** A session the GUI did not open (your live work)
attaches as an observer: no keys, no resize, kill refused; its PTY keeps its
own size inside the pane (outlined). Ctrl+Shift+I re-attaches it interactive.
Sessions the GUI opens (`+`, Ctrl+Shift+N, splits) are interactive and sized
to their pane.

The right panel follows the **focused pane's** worktree (and the sidebar
highlights it); a sidebar pick wins until focus moves back into a pane. Its
git status refreshes itself 400 ms after a pane in that worktree goes quiet,
at most every 2 s — a single deadline that exists only while a refresh is
pending. Panel failures read "not configured" (HTTP 412/501), "none" (404) or
"unavailable" with the detail wrapped below.

The status bar's p50/p99 are **warm** frames only; frames that rasterised new
glyphs (atlas warm-up: start, a new pane, a zoom) are counted apart as
"cold ≤ max ms". It also shows the last frame's draw calls and upload bytes.

Lists are poll-on-event: one `worktrees.list` + `sessions.list` on connect,
then again only on an event-feed `Sessions` / `SessionExit` / `Lagged` frame
or a re-greeting. Nothing polls on a timer.

## Keymap

Bindings are data (`src/actions/keymap.rs`): the default table below plus the
user's `[keybinds]`-style overrides (`App::apply_keybinds`, one `action-id =
"chord"` line each, the TUI's chord grammar: `"Ctrl Alt x"`, a capital letter
means Shift, `"leader g"`). Action ids are the TUI's `ACTION_SPECS` ids where
the TUI has the same action (`palette`, `toggle-sidebar`, `split-right`,
`toggle-key-lock`, …) so one keymap drives both frontends; GUI-only actions
are `gui-…`. Conflicts (same chord twice, a chord that is also a sequence
prefix) are reported by `Keymap::conflicts`; `App::help()` returns the
bindings grouped by context for the palette and F1 help overlay.

**Who gets the key.** The focused thing decides.

- _Interactive pane_ — the program owns the keyboard. Only **reserved** chords
  reach the app: the Ctrl+Shift family (no terminal sends them), the leader and
  its sequences, Cmd chords (macOS; Cmd is never sent to a program), Ctrl+Tab,
  Ctrl+PageUp/Down, Shift+PageUp/Down, Shift+Insert, and the explicit Ctrl+Alt
  app chords. Alt+letter/digit/arrows,
  F-keys, Ctrl+K and Ctrl+-/=/0 **go to the program** (readline's Alt+B/W,
  tmux, htop's F1…) unless `Keymap::app_first` is set. A binding the user sets
  themselves is reserved. Bare-key user sequences (`g g`) never apply here.
- _Sidebar, observer pane, palette_ — no program is typing, so every binding
  for that context applies (Alt chords, F1, Ctrl+K, j/k in the sidebar…).
- _Leader_ (default **Ctrl+Shift+Space**): a prefix that makes every action
  reachable from an interactive pane, including in browsers that swallow
  Ctrl+Shift chords. A sequence is abandoned after 1.5 s or on any key that
  does not continue it; the timer exists only while one is pending.
- _Key lock_ (`toggle-key-lock`, Ctrl+Shift+K or `leader z`): in an interactive
  pane every key but the lock chord goes to the program.

| keys                                                                          | action                                                                                                            |
| ----------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| Ctrl+Shift+P · Ctrl+Space · Alt+P · leader p                                  | command palette (fuzzy; Enter runs, Esc closes)                                                                   |
| Ctrl+Shift+N / T · Alt+T · leader n                                           | new shell in the selected worktree (new tab)                                                                      |
| Ctrl+Shift+E · Alt+\\ · leader e / Ctrl+Shift+O · Alt+- · leader o            | split right / split down                                                                                          |
| Ctrl+Shift+W · Alt+x · leader w · leader x (tab)                              | close pane (detach) / close tab                                                                                   |
| Alt+X                                                                         | close worktree                                                                                                    |
| Ctrl+Shift+B · Alt+B · leader b / Ctrl+Shift+G · Alt+G · leader g             | toggle sidebar / right panel                                                                                      |
| Alt+1 … Alt+9 · leader 1 … 9                                                  | summon worktree n / switch to tab n                                                                               |
| Ctrl+Shift+F · leader f                                                       | focus sidebar (↑↓/j k move, Enter attaches or folds, ←/→ fold, n or + new shell, Esc/Tab back)                    |
| Ctrl+Tab · Ctrl+PageDown · leader ] / Ctrl+Shift+Tab · Ctrl+PageUp · leader [ | next / previous tab                                                                                               |
| Alt+←↑→↓ · leader h j k l / arrows                                            | focus pane in that direction                                                                                      |
| Ctrl+Shift+I · leader i                                                       | toggle observer ↔ interactive                                                                                     |
| leader u                                                                      | cycle latency mode                                                                                                |
| Ctrl+Shift+L                                                                  | redraw                                                                                                            |
| Alt+W                                                                         | new worktree                                                                                                      |
| F1 · leader ?                                                                 | help                                                                                                              |
| Ctrl+Shift+H                                                                  | Search & Replace                                                                                                  |
| Ctrl+Shift+R · leader r                                                       | refresh lists                                                                                                     |
| Ctrl+Shift+Q · leader q                                                       | quit                                                                                                              |
| leader t                                                                      | next theme                                                                                                        |
| leader < / leader >                                                           | narrow / widen the sidebar                                                                                        |
| Shift+PageUp/PageDown · wheel / touchpad                                      | local scrollback (see the wheel rules below)                                                                      |
| Ctrl+Shift+V · Shift+Insert · Cmd+V · leader v                                | paste (bracketed when the program asked; interactive panes only)                                                  |
| Ctrl+Shift+C · Cmd+C · leader c                                               | copy the selection (`gui-copy-selection`); never reaches the program as ^C                                        |
| Ctrl+Alt+C                                                                    | copy the focused pane's visible screen, selection or not (`copy-pane`)                                            |
| Ctrl+Shift+S · Ctrl+Alt+/ · Cmd+F · leader /                                  | search the pane (`search-pane`): Enter / Shift+Enter next / previous, Esc closes and restores the scroll position |
| Ctrl+Shift+Home / End                                                         | scroll to the oldest line / the live tail                                                                         |
| Ctrl+Shift+= / - / 0 · Ctrl+= / - / 0 (observer, sidebar) · leader = / \_ / 0 | terminal font zoom in / out / reset                                                                               |
| Esc (in an observer pane)                                                     | focus sidebar                                                                                                     |

GUI defaults follow the TUI defaults except for the rows allow-listed in
`src/actions/keymap/parity_tests.rs`.

**Terminal features** (`src/term_grid.rs`, `src/app/{selection,search,links,scroll,blink}.rs`).
The grid is painted from the pane's published snapshot with every attribute
(wide glyphs, combining marks, underline styles and colours, strikeout, dim,
hidden), the cursor in the shape the program asked for (hollow when the pane
is not focused, blinking from a timer that exists only while a blinking cursor
is in front), and damage from the emulator rather than snapshot diffs. The
pointer selects text (drag; double click a word; triple click a line; Alt+drag
a block; Shift+click extends); a program that reports the mouse gets the
presses unless Shift is held. The selection is anchored in absolute lines, so
it stays on its text while output scrolls; dragging past the edge scrolls from
a timer that lives only during the drag. `App::copy_on_select` copies on
release. The wheel and touchpad scroll smoothly (sub-row offset, settling to a
row), with a draggable scrollbar while the view is back in history. Links (OSC 8
and plain `http(s)://` URLs) underline and show their target on hover and open
with Ctrl+click; **only `http` and `https` ever open**, control, invisible and
direction-changing characters and `user@` are refused, and a link whose text
differs from its target needs a second Ctrl+click after its full address is
shown (`app::links::vet_url` is the one gate; the shell re-checks).

**Typing.** Keys reach a program through `thegn_term::input::encode_key_event`
with the emulator's modes (application cursor and keypad, modifyOtherKeys /
CSI-u, kitty flags when the program pushed them). The platform edge
(`src/keys.rs`) resolves layout quirks _before_ the app sees a key:
**AltGr is not Alt** — `AltGr+ß` types `\`, `AltGr+q` types `@`, `AltGr+a` on a
Polish layout types `ą`; AltGraph held, or Ctrl+Alt (Windows' AltGr
convention) with committed text, delivers that text with no modifiers, never an
Alt chord and never ESC-prefixed. **macOS Option types characters** by default
(`Option+L` → `¬`), as in every Mac terminal; set `option_as_meta`
(`ChordGate::set_option_as_meta`) for ESC-prefixed Option chords. Ctrl chords
use the physical key, so Ctrl+C works on a Cyrillic layout. Ctrl+/ and Ctrl+-
send 0x1f. The numeric keypad is distinct (NumLock on: digits/SS3 in
application-keypad mode; off: navigation). Dead keys and compose results arrive
as text. IME composition is held in the app (`App::preedit`) for the view to draw
at the caret; no key events are forwarded while composing, and the commit is
typed as text.

**Mouse.** The click that focuses a pane is never sent to its program. In a
mouse-reporting program Shift+click/drag bypasses reporting (the local
selection owns it; `app::input::press_route`). The wheel goes to the program when it
enabled mouse reporting, becomes Up/Down arrows on the alternate screen when
the program did not (xterm's alternate scroll, DECSET 1007), and otherwise
scrolls local history; Shift+wheel always scrolls locally
(`app::input::wheel_route`).

Mouse: every palette action has a mouse path — the masthead's "Commands"
chip opens the palette and its two window icons toggle the sidebar and panel;
each pane header has fit-to-pane / split-right / split-down / close buttons
and a clickable OBSERVER/INTERACTIVE chip. **Fit to pane** (on by default for
observers) shrinks an observer's font until its PTY grid fits the pane, down
to 7 px physical, below which it clips; the header shows "fit N%" and, while
scrolled back, "scrolled · N lines". Click a session to attach, click a worktree to select it, `+` on a
hovered worktree for a new shell, drag the sidebar/panel edges and split
borders, click a pane to focus, wheel scrolls the sidebar (animated per
notch, 1:1 on touchpads) and panes (sent to the program when it enabled mouse
reporting, else local scrollback). The palette also lists "Attach session",
"Switch to tab", "New shell in <worktree>", "Kill focused session" and every
theme preset.

## Settings, help, key bindings, notifications

`thegn-gui/src/surfaces/` holds the app-chrome surfaces (state and pure
decisions; painting is `view/surface.rs` and `view/toasts.rs`).

- **Settings** (`Ctrl+,`, `Cmd+,`, leader `S`, palette): theme picker over every
  `thegn_proto::theme` preset with a live preview (arrows preview, Enter keeps,
  Esc puts the old theme back), font size, frame latency, reduced motion, high
  contrast,
  blinking cursor, copy on select, OSC 52 writes, **app keys first** and
  Option-as-Meta. Until a theme is chosen here or with `--theme`, the client
  follows the daemon's `[theme]` live. Each change is applied at once and saved: `gui.toml` is edited
  in place (comments and `[keybinds]` survive), `localStorage["thegn.config"]` in
  the browser. "App keys first" makes F1 and the other chords the app shares with
  terminal programs win over the program; the masthead shows an `APP KEYS` chip
  while it is on.
- **Help** (`F1`, `?` in the sidebar, leader `?`): the TUI's own
  `docs/help/*.md`, embedded in the desktop client (`surfaces/help_pages.rs`; a test
  keeps the list equal to the directory), searchable, with links, history and a
  keybindings page generated from the keymap in force. The pages name the TUI's
  default chords; each is shown as this client's binding for the same action, or
  marked `(palette)` when it has none and `(terminal UI only)` when the action is
  not in this client. The browser bundle embeds a
  12 KB core (welcome, how to use the help, getting started, the command palette)
  and fetches the rest (`help-pages.txt`, built next to the wasm by `web/build.sh`,
  about 0.59 MB, 0.22 MB gzipped) the first time the help is opened: the header
  says "loading the other pages", a failed fetch keeps the core and says so, and
  opening the help again retries.
- **Key bindings** (leader `K`): every binding with its context, the user's marked
  and conflicts flagged. Read-only until the `bindings.*` capability exists.
- **Notifications** (leader `N`, the status bar's `N new` chip): toasts (timed,
  stacked, dismissable; deadline-driven, no timer while none is showing) and the
  inbox they land in. The older one-line notices are mirrored into toasts.
- **Git diff** (leader `D`, the panel's "Open full diff…"): one focus model.
  The commit message editor holds the keyboard on open and takes **every** key
  except Esc (leave) and **Ctrl+G** (hand the keyboard to the diff and back):
  Tab, the arrows up and down, Ctrl+U and Ctrl+P do nothing else while you type,
  Enter adds a line, **Ctrl+Enter** commits once per press (a held key's repeats
  are latched). With the diff focused, Up/Down step through files, PgUp/PgDn
  through hunks, Tab flips unified and side by side. A ring shows who has the
  keyboard (and a window with no room for the editor gives it to the diff). The
  line under the editor names the files a commit would take (the panel's staged
  set); with nothing staged, Commit is off and says why.
  **With a daemon that advertises `git-index.v1`** a second row names the view of
  the file list by what it compares: **Branch** (worktree against the branch's
  base, read only), **Unstaged** (worktree against the index) and **Staged** (the
  index against `HEAD`); keys `1`/`2`/`3`. Every button comes from one pure
  function (`surfaces/diff_bar.rs`) that also gives the reason it is off, which the
  caption, the click, the key and the accessibility description all use. In the
  Unstaged view `s` stages the selected lines (click a line, Shift+click or
  Shift+Up/Down for a range; Esc drops the selection) or else the hunk, `f` the
  file; in the Staged view the same keys unstage. A stage is sent under the
  `diff_id` the file's hunks were read with; staging clears it, reloads the list at
  the place you were, and a refusal because the diff moved on says so and does the
  same. `d` (or the **Discard…** button, or `d` on a panel row, or the row's menu
  on `m` / right click) opens a confirmation that names the files and says it
  cannot be undone, with Cancel focused; its destructive button sends
  `confirm:"discard"` with each file's `blob` from the daemon, and the daemon's
  `skipped` list is shown with the reason for each. The panel's Changes rows show
  the status in two columns (staged, then unstaged), carry `+`/`-` chips, and
  take `s`, `u`, `d` on the focused file; "Unstage all" clears the index.
  Push and Pull are never one keystroke: every entry point (palette, leader chord,
  panel and diff buttons, the `git-push`/`git-pull` action ids) opens a
  confirmation naming the worktree, branch and remote, **Cancel is the default**,
  and nothing is sent without a selected worktree or while another git operation
  runs. Replies are matched to the request they answer (`app/reqs.rs`): a slow
  answer for a file or worktree you have left is dropped, and git/review requests
  run as their own tasks so a slow push never holds up a keystroke.
- **Stale data.** A view body is stale when it is the daemon's persisted last
  copy or what was held across a lost connection. It is shown, dimmed and dated
  (`as of 7m ago`, sidebar header and panel; the age is read at paint, nothing
  ticks it, so an idle window stays at 0%), stage/commit/pull/push are off with
  the reason (`waiting for a live update`, also the accessibility description),
  and the first live frame lifts it. Fetch only reads, so it stays on.
- **Status bar widgets** from the `weather`, `metrics` and `usage` topics, shed
  lowest priority first like the TUI's (`surfaces/widgets.rs`).
- **Pane search, replay, export and the drawer** (`search-global` `Ctrl+/`,
  `enter-replay` `Alt+R`, `export-cast`, `files-drawer` leader `Shift+O`, `yazi`
  `Alt+Y`, `drawer-cycle`, `drawer-pick`, `sandbox-profile`; each also on the
  leader where the direct chord yields to a program). Pane search is the palette
  over the retained text of the panes this client has opened (`Alt+S` cycles the
  scope: pane, tab, worktree). Replay and export work on the GUI's own recordings
  (desktop only; native equivalents, not the TUI's pane-history replay); the
  drawer is a pane docked above the status bar whose program runs in a daemon PTY
  (it needs a `[[tools]]` entry, `yazi` or `lazygit`). Pane search and the drawer are partial. Details
  and limits: `openspec/changes/add-native-client/action-routes.md`.
- **File search and replace** (`gui-search-files`, `Ctrl+Alt+F`, a GUI-only action,
  distinct from the TUI's `search-global` pane-history search above;
  `search-replace-open`, palette only): daemon-backed (`search.v1`). The limits the daemon enforces (query 4 KiB,
  replacement 8 KiB, 16 globs of 256 bytes, no absolute or `..` globs, at most
  three wildcard groups) are checked in the field that breaks them before any
  request (`surfaces/search_rules.rs`). A replacement is a preview, then an apply
  of that preview's `plan_id`; the apply lists the daemon's per-file outcome, a
  `failed_precondition` means the files moved on (nothing was written: preview
  again, never an automatic retry), `unavailable` means another search or git
  operation is running, `resource_exhausted` means narrow it, `no_scope` names the
  scope the connection lacks. A short window drops the option buttons, the field
  captions, the globs and the replacement field, in that order, rather than the
  list (`search::plan`), and Tab only visits the fields that are drawn.
- **Calendar** (`open-calendar`, `Alt+D`, `calendar.v1`): the client has no zone
  database. The body carries each zone's UTC offset and its next change
  (`next_transition_at_ms`, `offset_after_minutes`) and each event's start and end
  as a date and minute of day in the display zone, with an all-day marker; the
  client only adds. "Today" is the client's clock plus the home offset; world
  clocks tick from the same clock and switch offsets at the transition instant;
  the one timer (the next minute change, or sooner a zone change) exists only
  while the calendar is open. A window too small for the month shows the selected
  week, its agenda and the clocks instead.
- **Pipeline board and shares** (`open-pipeline-board`, leader `B`; `open-shares`):
  read only, event-driven bodies with no clock in them. A run's elapsed time is
  the client's arithmetic on `dispatched_at_ms`, shown only for runs still going;
  the single deadline (`surfaces::pipeline::next_tick_ms`) exists only while the
  board is open, its snapshot is live and some run is going.
- **Launch menu** (`launch-menu`, `Ctrl+Alt+L`): the daemon's catalog of presets,
  agents, tools and the shell; the launch is by id, `no_scope` (exec) is explained,
  an id the daemon no longer knows reloads the list, and a preset's several
  sessions open as one split tab or as tabs as the reply says.
- **Theme builder** (`theme-builder-open`, `Ctrl+Alt+Shift+T`, palette): pick a base
  preset, edit any of the twenty colour roles (type `#rrggbb`, or Alt+Up/Down to
  lighten and darken, Shift for larger steps), see each role's contrast against
  the surfaces it is drawn on with the AA verdict, and watch the whole app change
  as you type. Esc puts the old theme back; Save stores the theme in `gui.toml` as
  a `[theme.NAME]` table (every role), selects it, and offers it in Settings, the
  palette and the theme cycle beside the presets.
- **Switch font** (`switch-font`, `Alt+F`) lists usable installed monospaced
  families plus bundled DejaVu Sans Mono in the native client. The browser
  offers the bundled face. Picking a face reshapes the terminal and recomputes
  cell metrics without replacing emulator state or scrollback; the choice is
  saved in `gui.toml` (or browser `localStorage`). If a saved native family is
  unavailable, the client uses the bundled face and reports the fallback; the
  bundled face remains selectable even when it is the only choice.

## Sidebar: worktree lifecycle and parity

`sidebar_state.rs` (pure decisions), `model.rs` (the rows), `app/sidebar_ops.rs`
(behaviour), `app/dialog.rs` and `app/menu.rs` (their models and geometry) and
`view/dialog.rs`, `view/sidebar.rs` (painting).

- **Rows** carry what the TUI's do: an activity dot in the attention tier's
  colour (a hollow ring when there is nothing to report), the branch, a pin, and
  chips for live sessions, ahead/behind, dirty, PR and CI. Chips drop from the
  least important end before the branch is clipped. Folders sit under their
  project; home stays first, pinned worktrees next, then the manual order.
- **Keys** (sidebar focus): `n` new worktree (a dialog: name, base, project,
  open / start a shell), `N` new project, `b` branch off, `f` file in a folder,
  `r` rename, `p` pin, `d` / `Del` close (Cancel is the default; deleting the
  files is the explicit, never-default third answer), `m` or right-click the row
  menu, `/` filter as you type (Enter keeps it, Esc clears), `c` copy the path,
  `Shift+Up/Down` (or `Ctrl+Alt+Up/Down`) reorder, `+` a shell in the worktree.
  Drag a worktree to reorder it. Every one is also in the palette, under the
  TUI's action id where the TUI has one (`new-worktree`, `close-worktree`,
  `move-worktree-to-folder`, ...). `attention-next` falls back to the worktree
  whose tier asks for you when no pane has rung.
- **What the daemon must offer.** `worktrees.create` and `folders.assign` exist
  today and are used as they are. The rest is a **proposal**, advertised as the
  `sidebar.v1` feature and not built daemon-side yet: the `sidebar` view topic
  (`SidebarDetail`: per-worktree dirty / ahead / behind, PR, CI, tier, pin,
  folder in manual order, plus folders and template names), a `base` and
  `template` on `worktrees.create`, and `POST /v1/sidebar/ops` carrying
  `remove_worktree`, `rename`, `move`, `add_project` and `remove_project`
  (`net/sidebar.rs` has the exact bodies). Without the feature an action says
  which verb it needs and sends nothing, the row menu shows the entry disabled
  with its reason, and the sidebar notes that badges are not available.
  `--demo` plays a daemon that has all of it.
- **Pins** are this seat's own: `pinned_worktrees` in `gui.toml` (or
  `localStorage`), never sent to the daemon.
  They work on any daemon.

## TUI mode

A bridge while the native UI reaches parity: the whole of thegn's terminal UI,
full-window, so a desktop or browser user has every TUI action today. It is a
terminal session whose program is `thegn` itself (opened on the daemon with
`sessions.open`, attached interactively), not the TUI compiled to wasm and not
a pane inside the native panes.

- **Enter:** palette ("TUI mode: full-window thegn terminal UI"; also one
  "share thegn session" entry per other live `thegn` session), `thegn-gui
--tui`, or `#tui` / `?tui` on the browser page (entered once the daemon
  greets). Action ids: `gui-tui-enter`, `gui-tui-leave` (bindable).
- **Everything goes to the TUI**, the keymap included, with one exception: the
  leader chord (default Ctrl+Shift+Space) returns to the native UI. Keys are
  encoded for the modes the TUI sets: it runs xterm `modifyOtherKeys` level 2,
  so Ctrl/Super + character is sent as `CSI 27 ; mods ; code ~`
  (`app/tui_mode/keys.rs`), tracked from its output (`net/keymodes.rs`).
  Mouse (SGR), bracketed paste, focus reports and the alternate screen are the
  ordinary pane paths. A window resize reaches the PTY after an 80 ms trailing
  debounce (250 ms ceiling).
- **Leaving detaches**; the TUI keeps running and this client re-attaches its
  own session next time (another client's is only joined from the palette). If
  the TUI quits, or fails to open, the native UI returns with a notice (and a
  `console.error` / log line for failures). While it starts or the connection
  drops a one-line banner covers the last row; the PTY is never resized for it.
- **Terminal identity:** `TERM=xterm-256color`, `COLORTERM=truecolor`,
  `LC_CTYPE=C.UTF-8`, `TERM_PROGRAM=thegn-gui`, `THEGN_PROBE_MS=0`: truecolor
  with the basic glyph level (no symbol font is bundled). Nothing answers the
  TUI's DA/XTVERSION probe: the daemon runs no query responder for sessions.
- **Daemon notes:** the hosted TUI attaches to the same daemon through the
  `XDG_*` environment it inherits (it does not read `THEGN_CONTROL_SOCKET`); its
  own panes appear in the session roster beside it.
- Demo mode (`--demo --tui`, `#demo&tui`) hosts a stand-in that shows the bytes
  it is sent. `net-probe <socket> --tui` drives the real thing headlessly.

## Accessibility

A platform-neutral tree (`thegn-gui/src/a11y.rs`, `a11y/from_app.rs`) is built
from the same hit regions pointer input uses, so it cannot drift from what is
drawn. Each control is named with the **text the painter drew for it**
(`Painter::name`, recorded beside the pixels; off, and free, unless a screen
reader is connected), roles say what a thing is (`tree`/`treeitem` for the
sidebar, `tablist`/`tab`, `dialog` with a default button, `combobox` over a
`listbox` for the palette, `log` for the focused terminal), state is exposed
(selected, expanded, checked, disabled with its reason where the model has
one), siblings are in paint order, and while a modal layer is open only it and
the notifications are reachable. Read-only zones (the panel, the status bar)
and overlay content (a help page, a pull request, a check's log) become text.
`Tree::dump` is the screen-reader view the `tests/golden/a11y_scene/*.txt`
goldens record; `tests/a11y.rs` checks every painted control has a node, a
name and an action, ids are unique, nothing is unreachable, and an unchanged
app yields an unchanged tree.

- **Browser:** the tree is mirrored into a visually hidden ARIA subtree
  (`a11y/web.rs`) on non-empty diffs only.
- **Desktop:** `--features a11y` builds the AccessKit adapter (`a11y/native.rs`,
  accesskit 0.25 + accesskit_winit 0.34: AT-SPI over D-Bus on Linux, UIA,
  NSAccessibility; pure Rust, no new library at run time). The window is created
  hidden and shown after the adapter exists; the tree is built and pushed only
  while a screen reader is connected and only after a frame that was drawn
  anyway (no timer, no per-frame update). **It is not a default feature:**
  accesskit_unix's connection runs a `blocking` thread-pool thread that wakes
  twice a second forever, which breaks the 0% idle rule (measured: 40
  switches / 20 s, all on that thread; the client's own threads stay at 0).
- **High contrast** (`Theme::high_contrast`, the Display setting, the browser's
  `prefers-contrast: more` / `forced-colors`): text 15:1, secondary text 10:1 and
  7:1, borders, focus ring and accent 7:1, as far as the palette allows.
- **Touch:** the key row reserves a band under the panes (`Layout::bottom_band`)
  instead of covering them, and its keys shrink in a narrow window.

Not verified: no real screen reader (Orca, NVDA, VoiceOver, TalkBack) has been run
against either adapter.

## Status

Done and unit-tested (`cargo test`: layout, hit-testing, action dispatch,
keymap, fuzzy match, sidebar model, tab/pane lifecycle, observer safety, pane
output ⇒ `Panes` plan with no chrome rebuild, no events ⇒ no frame, zero
uploads for unchanged lists, smooth-scroll settling, demo scripts). Verified
against a real isolated daemon with `examples/net-probe` (list, open, typed
input round-trip, resize, observer attach, detach, panel errors).

**Not verified:** anything visual — no window could be opened where this was
built. Not done: clipboard copy/paste and text selection, IME preedit
display, DPI-aware cursor-blink (there is no
blink), sidebar virtualisation (all rows are one list; fine to a few hundred),
terminal scrollback is line-wise (not pixel-smooth), tab overflow is reachable
only through the palette, battery detection off Linux,
`extended_keys` (Shift+Enter sends Enter), a view-model stream (lists are
re-fetched on feed hints).

**Key chords on the web.** winit's web backend delivers a chord's
`KeyboardInput` _before_ the `ModifiersChanged` carrying its flags (and
automation may send no Control/Shift keydown). `keys::ChordGate` holds each key
press until its modifiers are known (the next `ModifiersChanged`, the next
event, or the end of the batch) and unions in modifier keys seen held. The
canvas calls `preventDefault` on key events.

## Design rules

1. **Redraw only on damage.** `ControlFlow::Wait`; the wake sources are window
   events and one coalesced `EventLoopProxy` user event (the
   `thegn_ui_core::Waker` the network driver pulses on a clean→dirty pane or
   a new event). An open overlay never schedules a frame by itself.
2. **The render decision is the TUI's `thegn_ui_core::render_plan`**, unchanged
   (`Skip` / `Incremental` = "Panes" / `Full`). Pane output never rebuilds
   chrome; hover/selection rebuild only the sidebar zone.
3. **No per-frame shaping.** UI strings are shaped once per (text, style); the
   grid caches per cluster.
4. **Unchanged costs nothing.** Zones rebuild into scratch and commit only
   when instances differ; the sidebar scrolls by its list transform.
5. **App logic is pure.** `App::update_at(UiEvent, now, wall_ms) -> Vec<Effect>`;
   layout and hit-testing are functions; the shells only translate toolkit
   events. The app and the view never read a clock: every handler sees the
   moment of the event it is handling (`App.now`), handed in at the edge
   (`src/clocked.rs`, which also provides the `update(UiEvent)` convenience
   for tests and scenes). `test/gui-purity-ratchet.txt` is empty and stays so.

## Robustness: what the GUI does with the client library's answers

- **Deadlines belong to the library.** `live::calls::Budget` names the
  per-call timeout handed to `thegn_client` (reads 15 s, search 25 s, quick
  changes 20 s, opening/launching/CI/worktree changes 60 s, git mutations the
  daemon's 15 min deadline plus 30 s). The driver has no timers of its own for
  HTTP calls; only a stream's open keeps a 15 s guard.
- **A mutation is sent once.** If its reply is lost (`OutcomeUnknown`, or the
  daemon's `outcome_unknown`) the app says "outcome unknown — checking",
  re-reads what the request touched, keeps every control that could repeat it
  off (`app::outcome`), and settles on the first fresh body of the affected
  topic. It asks again every 4 s while connected, gives up with a warning
  after three asks, and never gives up while disconnected. Nothing retries a
  mutation: the daemon has no idempotency keys yet.
- **A rate-limited read is repeated** (up to 3 times, after the advertised
  wait, with a one-second countdown in the status line); a rate-limited
  mutation is told and left to the user. `in_progress` reads "already
  running", `gone` removes the thing and refreshes.
- **Input freshness has one owner.** The library holds typed input across a
  reconnect and drops what is older than 3 s with one `input_dropped` notice;
  the GUI only parks input typed before the stream exists.
- **A body this build cannot read** (`ViewData::Malformed`) marks its topic
  unreadable in the view store: the last readable copy stays, marked stale;
  surfaces say "This data could not be read (newer daemon?)" instead of
  loading or showing nothing. The library bounds the re-requests.

## Frame pacing (`thegn-gfx/src/pacing.rs`)

- **Idle = zero frames.** No damage ⇒ no redraw request, no deadline.
- **Budget from the display.** Interval = `1 / refresh` of the window's
  current monitor (`MonitorHandle::refresh_rate_millihertz`), re-read on
  move and scale-factor change: 8.3 ms at 120 Hz, 6.9 ms at 144 Hz. 60 Hz is
  only the fallback when the platform reports nothing.
- **Coalescing.** Output wakes inside one interval produce one frame: the
  loop sleeps with `ControlFlow::WaitUntil(last_present + interval)` — a
  deadline that exists only while output is pending. Input, resize and focus
  redraw immediately.
- **Present-mode policy** (from `surface.get_capabilities()`):

  | `LatencyMode`        | order tried                   | tears?                                                   | frame latency |
  | -------------------- | ----------------------------- | -------------------------------------------------------- | ------------- |
  | `Balanced` (default) | Fifo                          | never                                                    | 1             |
  | `LowLatency`         | Mailbox, FifoRelaxed, Fifo    | only if it falls back to FifoRelaxed and a frame is late | 1             |
  | `PowerSaver`         | Fifo (output capped at 30 Hz) | never                                                    | 2             |

  Immediate (tearing) is never chosen. `Balanced` deliberately avoids
  FifoRelaxed (adaptive vsync): it presents a late frame immediately, which
  tears. We only render on damage, so Mailbox never spins.

- **Input echo is immediate.** The shell calls `FramePacer::note_input(now)`
  on every key press; pane output arriving within `ECHO_WINDOW` (50 ms) is the
  echo of what was typed, so `decide` returns `Pace::Now` for it instead of
  deferring to the next interval (`FramePacer::in_echo_window`).
- **Down-clocking.** PowerSaver, battery, or an unfocused window cap
  output-driven frames at 30 Hz; an occluded or minimised (0×0) window
  presents nothing and keeps its damage for when it is visible again.
  Battery is detected on Linux (UPower, or `/sys/class/power_supply`).
  TODO: IOPowerSources on macOS, `navigator.getBattery` on web — the seam is
  `FramePacer::set_on_battery`.

Per-platform seams (TODO, not implemented in this cut):

- **macOS ProMotion.** `CAMetalLayer` presents at up to 120 Hz only when the
  app asks: drive redraws from a `CADisplayLink` (winit's redraw pacing on
  macOS already rides the display link) and set
  `preferredFrameRateRange` from `FramePacer::output_interval`.
- **Wayland.** Use frame callbacks: winit's `pre_present_notify()` (called
  before every present here) lets it throttle `RedrawRequested` to the
  compositor's frame callback, which already gives per-output, VRR-aware
  pacing; the deadline logic stays as the coalescing floor.
- **Web.** `requestAnimationFrame` _is_ the frame clock: map `Pace::Now` and
  `Pace::At` onto one rAF request; never run a free `setTimeout` loop.
- **Android.** `Choreographer` vsync callbacks plus
  `ANativeWindow_setFrameRate` / `Surface.setFrameRate` hints from the pacer;
  drop GPU state on suspend and recreate on resume.

## GPU work shape (`thegn-gfx/src/{scene,upload,renderer}.rs`)

One render pass per frame; per display list at most one instanced draw per
**non-empty channel** (free quads, cell backgrounds, cell highlights, cell
decorations, free glyphs, cell glyphs) — never a draw per glyph, and only
occupied instances are drawn; persistent instance buffers with power-of-two
growth; `queue.write_buffer` for the dirty **ranges** only (several per
channel, coalesced when close — a cursor row plus a bottom row do not upload
everything between); atlas pixels go up as at most one `write_texture` per
page per frame, straight from a CPU mirror; the upload plan, draw order and
row scratch are reused, so a warm frame allocates nothing on the hot path.

**Two instance families.** Chrome and proportional UI text use 64-byte _free_
instances at float positions. The terminal grid uses **16-byte cell
instances** decoded in the shaders: a cell quad is `(col, row slot, span,
dx/dy, w/h, style, colour)`, a cell glyph is `(col, row slot, bearing,
size, atlas texel, colour + flags)`. Positions are **pane-local**; the pane
origin, opacity, rounded clip and the grid's ring offset live in the per-list
uniform (48 bytes, one dynamic-offset write).

**What that buys** (pinned by `tests/work_shape.rs`, no GPU needed; 200×60
pane, real text):

| event                         | uploaded                                       |
| ----------------------------- | ---------------------------------------------- |
| first frame, 12,000 glyphs    | 150–300 KB (was ~3 MB of fixed 64-byte slots)  |
| nothing changed               | 0 bytes, 0 uniform writes                      |
| scroll one line               | ~1 row (≤ 3.7 KB) + one 48-byte uniform        |
| six panes each get one line   | ≤ 6 rows, < 25 KB, six uniforms (was ~18.5 MB) |
| drag a splitter / move a pane | 0 instance bytes, one uniform                  |
| edit one row                  | ≤ 1 row                                        |
| cursor jump row 10 → 50       | 2 rows in 2 separate writes                    |
| fade or slide a list          | one uniform, no instances                      |

**The row ring.** Instances carry a physical row _slot_; the screen row is
`(slot + rows − row_offset) % rows`. Scrolling N lines is
`row_offset += N` and rewriting the N slots that wrapped to the bottom; rows
that merely moved are untouched. `GridRenderer` keeps a 64-bit content hash
per row, so a shift is found even when the caller only says "all rows
changed"; an emulator that knows its scroll delta calls
`GridRenderer::scroll(lines)` and lists only the new rows as damaged.
Each channel is an append-with-slack pool: a row rewrites its run in place
when it still fits, re-appends when it grew, and the pool compacts when more
than half is dead, so the draw count tracks content.

**Layers, all in the one pass.** `DisplayList` has `z`, `clip` (scissor),
`clip_radius` (rounded clip per fragment, for overlays), `opacity` (fades),
`translate` (slides). `QuadInstance::shadow` is an analytic Gaussian shadow of
a rounded rect (one quad, no blur passes); `Scene::dim_layer` is the layer
under a modal. `tests/golden/layers.png` shows them.

**Animation** (`thegn_gfx::anim`): `Tween` + `AnimationClock`. The clock's
`next_frame(now, interval)` is `Some(deadline)` only while a tween is moving
and `None` the moment the last one lands, so an animation adds wake-ups only
while it runs; driving opacity/translate/clip_radius per frame writes
uniforms and uploads no instances.

**WebGPU / WebGL2.** Nothing needs a feature outside both: instanced
triangle strips, `Float32x4`/`Uint32x4` attributes, two bind groups (one
dynamic-offset uniform), `R8Unorm`/`Rgba8UnormSrgb` read with `textureLoad`
(no samplers, no storage buffers, no compute), premultiplied blending, and
at most 31 inter-stage components. `thegn_gfx::gpu::requirement_problems`
checks a device's limits against `REQUIRED_LIMITS` (tested against the WebGPU
and WebGL2 downlevel defaults); `Gpu::log_adapter()` logs name, backend,
driver, the limits in use and format support. The WGSL is validated by naga
in `tests/shaders.rs` without an adapter.

`tests/offscreen.rs` asserts the GPU-side shapes (draw calls per occupied
channel, zero bytes for an unchanged scene, one row's bytes for one dirty row,
zero atlas writes when the glyph cache is warm, uniform-only fades). It needs
an adapter: with none it prints a loud `SKIPPED` line and passes, so a laptop
without a GPU still builds, but **`THEGN_GFX_REQUIRE_ADAPTER=1` turns a
missing adapter into a failure** — set it on the dev box and in CI so a green
run means pixels were drawn.

## Terminal rendering (`thegn-gfx/src/{grid,boxdraw}.rs`)

- **Procedural glyphs.** Box drawing, blocks, shades, braille, sextants and
  Powerline symbols (U+2500–259F, U+2800–28FF, U+1FB00–1FB3B, U+E0A0–E0A2,
  U+E0B0–E0B7) are rasterised to a mask of exactly `cw × ch` pixels, cached
  per `(codepoint, cw, ch)`, and drawn at the cell origin without the text
  contrast curve. Straight segments are whole-pixel rectangles computed from
  the cell size alone, so the arm leaving one cell lands on the pixels the
  next cell starts on at any size or scale; tests assert this for every
  box-drawing character at eight cell sizes. Shades are uniform 25/50/75 %
  coverage (not dithered).
- **Wide and combining cells.** `GridSource::cell_extra` reports a cell's
  width (`Narrow`/`Wide`/`Spacer`) and combining marks; a wide glyph is drawn
  once across two cells (centred when its advance differs) and the spacer
  draws nothing; base + marks shape as one cluster.
- **Attributes.** Dim blends toward the background, hidden draws nothing,
  strikeout and the five underline styles (single, double, curly, dotted,
  dashed; separate colour) are decoration quads placed from the font's own
  metrics, pixel-snapped; the patterns are evaluated in the shader.
  Cursor: block (the text under it uses `cursor_text_color`, a readable
  inverse), beam, underline, and a **hollow** block when the pane is
  unfocused (`GridRenderer::set_focused`).
- **Selection and search.** `GridRenderer::set_highlights(kind, ranges,
style)` fills a separate quad layer between backgrounds and text; changing
  it never touches the glyph buffer, except rows whose style sets a text
  colour (inverse text), which rebuild only those rows.
  `selection_ranges` turns two cells into linear or block ranges.

## Text

- **Gamma-correct blending with a contrast curve.** Targets are sRGB; shaders
  decode colours to linear and blend — glyph coverage included — in linear
  light. Linear blending makes light-on-dark text bolder and dark-on-light
  thinner than blending in sRGB space (what most terminals do), so glyph
  coverage goes through `coverage^e`, `e = (1 + k·L) / (1 + k·(1 − L))`,
  `L` the text colour's luminance, `k = 1.2 · contrast`. One knob:
  `Renderer::set_text_contrast(c)` — `0` is pure linear light, `1` approximates
  sRGB-space blending, default `0.5`. **Not verified by eye** (no window in
  the build sandbox); the CPU renderer shows the effect on the goldens.
- **Subpixel positioning.** Glyph rasters are cached at four horizontal
  subpixel offsets. Runs shaped with `TextSystem::shape` sit at whole pixels;
  for proportional UI text at a fractional origin use
  `split_subpixel(x)` and `shape_at(text, style, step, atlas)`, cache per
  `(text, style, step)`, and emit at the whole pixel. Baselines are
  pixel-snapped (the vertical subpixel bin is always zero).
- **Pixel-snapped grid.** Cell size is rounded to whole pixels; glyph origins
  are integer cell offsets. At fractional scale factors (the browser test runs
  2.65) the grid is still gap-free (`tests/golden_png.rs`).
- **Colour emoji** go to the RGBA atlas page, untinted. swash composites COLR
  layers premultiplied; the text system un-premultiplies them so the page is
  straight alpha (tested with a real colour font). **Bundling:** with the
  `bundled-emoji` cargo feature the build includes Twemoji Mozilla (COLR/CPAL
  v0, `fonts/TwemojiMozilla.ttf`): +1.47 MB raw / ~0.73 MB gzip in the wasm
  (a verbatim data segment), CC-BY-4.0 artwork, attribution in
  `fonts/LICENSE-Twemoji.md`. Off by default. Without it call
  `CosmicText::register_font(bytes)` (or the trait method) with any colour font
  — e.g. lazy-fetch Noto Color Emoji (OFL, bitmap CBDT, ~10.7 MB; swash
  renders it) — and caches keyed on `TextSystem::generation()` reshape.
- **Fonts and fallback.** Bundled: DejaVu Sans Mono (regular/bold/oblique) and
  DejaVu Sans (`fonts/LICENSE-DejaVu`). Native builds also load installed
  system faces for the monospace picker; the default remains bundled DejaVu.
  Web builds use bundled faces. A glyph missing from the mono face falls back
  through the other loaded faces (tested: Arabic in a mono cell draws a real
  glyph, not the notdef box). No Nerd-font symbols or CJK face is bundled;
  register one at runtime.
- **The atlas grows, then evicts, and never caches a miss.** A full page
  doubles (instances address texels, so every slot stays valid) up to 4096² (the
  colour page 2048², and the device's `max_texture_dimension_2d`). At the
  ceiling it evicts whole shelves, least recently used first — never one used
  this frame or one a retained display list still draws from (the renderer
  publishes those rows after each `prepare`). A refused insert is **not**
  remembered as a blank glyph: the next shape retries. Caches that hold
  `AtlasSlot`s compare `atlas.epoch()` and test `atlas.is_live(slot)`;
  the grid does. `atlas.dump()` is a text dump for a debug overlay.
- Not done: IME.

## Software renderer and goldens (`cpu` feature)

`thegn_gfx::cpu::CpuRenderer` draws a `Scene` with no wgpu, no GPU and no
Vulkan loader, and `CpuFrame::to_png` writes it: golden-image tests and
screenshots on any machine. `cargo test -p thegn-gfx --features cpu --test
golden_png` compares against `tests/golden/*.png` (±3 per channel on at most
40 pixels; `THEGN_GFX_UPDATE_GOLDEN=1` re-records; a mismatch writes
`<name>.actual.png`); `cargo run -p thegn-gfx --features cpu --example
screenshot -- <dir> [scale]` writes the three showcase scenes.

**Fidelity, stated plainly.** Each fragment function is a line-for-line port of
the WGSL, the framebuffer is 8-bit sRGB blended in linear light per draw like
the GPU's sRGB target, and pixel coverage follows the rasteriser's centre rule.
It is **not** bit-exact with any GPU (hardware sRGB curves, `pow`/`sin` last-ulp)
and has **not** been compared against a GPU output — the sandbox it was built in
has no adapter. The shaders themselves are only validated (naga), not executed,
here. Treat it as a faithful model of the shaders, good for catching layout,
tiling, colour and attribute regressions.

## Measurement

`THEGN_GUI_STATS=1` enables `thegn_gfx::FrameRecorder`: a fixed ring of the
last 240 frames (no allocation when recording) reporting p50/p99 CPU frame
time, upload bytes, draw calls, instances and presented vs skipped frames.
Disabled, it is one branch per frame. `gui-bench-frame` (an example)
measures the CPU cost of a 200×50 full-damage frame and of a single-dirty-row
frame; it is machine-dependent and advisory, like the root `just bench*`.
