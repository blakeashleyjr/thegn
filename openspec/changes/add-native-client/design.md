# Design — native client

## Context

Verified state of the tree this design builds on:

- `thegn-host` has no `lib.rs`. `run.rs::event_loop` is one function of about
  22,000 lines with about 232 locals. There is no message enum and no reducer;
  action dispatch is an inline `match` and mouse hit-testing is inline.
- Several pieces are already renderer-neutral and only need a home:
  `center.rs` (`CenterTree`, serde), `render_plan.rs` and `idle_poll.rs`
  (pure), `emulator.rs` (`PaneEmulator` and neutral grid types), the model half
  of `seg.rs` (`Seg`/`Line`/`Tok`), `element/mod.rs`, and `keymap_specs.rs`.
- `chrome.rs` `FrameModel` is not a wire type. It mixes domain data, per-client
  view state (selection, scroll, focus flags) and config mirrors, has no serde,
  and its fields reference about twenty host-only types.
- The daemon is the same binary as the host and already opens the database and
  git. It streams an ANSI snapshot plus raw PTY bytes; every client runs its
  own emulator.
- `thegn-core` is substrate-free but not wasm-clean (bundled SQLite,
  tree-sitter grammars, `std::process`).
- `alacritty_terminal` 0.26 does not compile for `wasm32-unknown-unknown`: its
  `tty` module imports `polling`, which rejects the target. Its `term` and
  `grid` modules do not reference `tty`.

## Crate topology

Shared crates join the root workspace. Everything that links a GPU, windowing
or text-shaping crate goes in a second workspace at `gui/` with its own
`Cargo.lock`.

| Crate           | Workspace | Holds                                                                                                                                                                   |
| --------------- | --------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `thegn-proto`   | root      | `control_wire`, `control` scopes and verbs, `control_error`, `capability`, theme palette and roles, `termcaps` tokens, control DTOs, `thread_name`, view-model types    |
| `thegn-ui-core` | root      | geometry, `CenterTree`, session model and `SessionOp` reducer, actions and keymap over a neutral key type, `Seg`/`Line`/`Tok`, element contract, render and idle policy |
| `thegn-term`    | root      | `PaneEmulator`, grid types, the alacritty-backed emulator, a key and mouse encoder                                                                                      |
| `thegn-client`  | root      | reconnecting control client; native transport and browser transport behind `src/platform/`                                                                              |
| `thegn-gfx`     | `gui/`    | wgpu renderer: atlas, quad and glyph pipelines, retained scene, terminal grid renderer, text system                                                                     |
| `thegn-gui`     | `gui/`    | the application and its desktop, web and mobile shells                                                                                                                  |

The four root crates must compile for every native target, for
`wasm32-unknown-unknown`, and for iOS and Android.

**Why a second workspace.** GUI dependencies in the root lock would add
duplicate-version lines to `test/dup-crates-ratchet.txt`, change the nix
derivation hash on every GUI dependency bump, put a GPU crate graph in every
agent worktree's `target/`, and expose the MSRV check to wgpu's toolchain
floor. The cost is two lock files; a test asserts the shared dependencies
(serde, serde_json, tokio) resolve to the same versions in both.

**Re-exports.** `thegn-core` re-exports the modules that move to
`thegn-proto`; `thegn-host` re-exports from `thegn-ui-core` and `thegn-term`.
A move is therefore a move plus a re-export and existing call sites compile
unchanged.

**Alacritty on wasm.** Vendor a patched copy under `vendor/alacritty_terminal`
with a `PATCH.md`, following the `vendor/termwiz` precedent: the `tty`,
`event_loop` and `thread` modules go behind a default-on `pty` feature and
their dependencies become optional. `thegn-term` depends on it without default
features. Check for an upstream release that already offers this before
vendoring. If the patch proves costly, the fallback for web only is a
daemon-rendered cell diff, since the daemon holds an authoritative emulator per
session.

## Extraction order

Each step is independently landable and leaves the TUI behaviour-identical.

| Step | Moves                                                                    | Coupling to cut                                                                                                             |
| ---- | ------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------- |
| B1   | protocol modules and control DTOs to `thegn-proto`                       | lease-row and agent-glyph helpers stay in core; `docs/api/control-v1.json` stays byte-identical                             |
| B2   | `Rect`, `center.rs`, `render_plan.rs`, `idle_poll.rs` to `thegn-ui-core` | none; add a `Waker` trait that `TerminalWaker` implements                                                                   |
| B3   | `emulator.rs` to `thegn-term`                                            | none                                                                                                                        |
| B4   | `sequence.rs`, keymap, key tables                                        | termwiz key types become a neutral `KeyChord`; the host converts at its one decode site                                     |
| B5   | the model half of `seg.rs`                                               | palette slot enum leaves `chrome.rs`; `Tok::resolve` takes the palette and colour depth as arguments; painters stay in host |
| B6   | `element/mod.rs`, `statusbar_fit.rs`                                     | hit spans address rows and segment ranges, not cell rectangles                                                              |
| B7   | the model half of `session.rs`                                           | persistence and resurrection stay in the host; add serde                                                                    |
| B8   | new view-model DTOs and a host projection from `FrameModel`              | `FrameModel` itself does not move                                                                                           |
| B9   | zone builders split into build, fit and paint                            | rides `add-ui-component-contract` phases 2–3                                                                                |

**The measurement seam.** Zone builders today cut and shed by cell width.
They split into a semantic build (rows, shed priorities, hit actions), a fit
stage parameterised by a `TextMeasure` trait, and paint. The TUI's
implementation measures with `unicode-width` and must reproduce today's output
exactly; the GUI measures shaped text in pixels. This is what "rows and
segments shared as data, not cell geometry" means in code.

**The reducer arrives in three cuts**, never as a rewrite of the loop:

1. `SessionOp` — a serde enum with `apply(&mut Session, SessionOp)`. It is the
   in-loop mutation, the `session.apply` payload and the layout delta body: one
   type for reducer, wire and daemon.
2. Zone reducers on the existing `handlers/*Ctx` pattern — sidebar first, then
   panel, bars, and overlays last.
3. An action route on every `ActionSpec`: `Local`, `Session(SessionOp)`,
   `Catalog(capability id)` or `HostOnly`. Inline arms migrate one at a time.
   Two shrink-only ratchets pin the arms still inline and the `HostOnly` set.

GUI action parity is bounded by catalog coverage, not by how much of the loop
has been carved.

## Daemon-published view model

`hydrate::build_model` runs inside the daemon process **only while a view
subscriber exists**. With no subscriber the daemon runs no hydration, no file
watchers and no forge polling.

Prerequisites: hydration takes the `Waker` trait rather than a
`TerminalWaker`; the per-process "active worktree" statics in `panel/scope.rs`
are replaced on the hydration path by an explicit scope value; models are keyed
by worktree.

Frames, emitted only on the new view stream, so existing clients never see an
unknown tag and `PROTO_VERSION` stays 1:

```text
ViewSnapshot { topic, rev, schema, body }
ViewDelta    { topic, base_rev, rev, patch }
ViewGone     { topic }
```

- Topics: `session`, `sidebar`, `panel:<worktree>:<section>`, `status`, `pins`,
  `config`, `plugins`.
- The first delta format is whole-topic replace. A `base_rev` that does not
  match the client's revision makes the client resubscribe for a snapshot — the
  same rule pane deltas already follow.
- Per-section panel topics and a paged fetch keep every body under the 1 MiB
  wire cap.
- `Hello` gains a defaulted `features` list. Every body carries a `schema`
  number, defaults every field, and tolerates unknown enum variants.

**What stays per client:** the emulator grid and scrollback view, selection,
zone focus, sidebar selection, scroll and filter, the open panel section and
its width, overlays, font size and window geometry.

**Multi-client defaults:** the session is authoritative in the daemon, and each
client holds its own view (`group`, `tab`, `pane`, `follow`). The TUI follows
the shared focus; the GUI does not. The latest interactive writer sets a PTY's
size; other clients render the grid letterboxed; observers never resize.

**One API for every interface (owner decision, 2026-11-18).** The TUI, the
GUI, the web client, the CLI and any future client use the exact same control
API — locally and remotely. This supersedes the earlier plan in which the TUI
kept its own in-process data path.

- **One seam.** Everything a frontend reads or does goes through `ControlApi`
  (and the streams it serves): view topics for what is drawn, `SessionOp` for
  layout, catalog capabilities for actions, attach for panes. The compositor
  does not open the database, run git, call a forge, or spawn a process on its
  own behalf.
- **Same API, two transports.** A local TUI talks to the daemon over the unix
  socket. `[daemon] enabled = false` does not get a second code path: the same
  service is hosted in-process and reached through the same trait, so the only
  difference is the transport.
- **Remote is the same client.** `thegn --connect <origin>` (token or pairing
  link) runs the TUI against a remote daemon over TCP with exactly the calls a
  local one makes. Nothing in the frontend branches on "remote".
- **Enforced, not promised.** A shrink-only ratchet pins every compositor file
  that still reaches around the API (database, git, forge, filesystem scans,
  subprocesses). New code cannot add one; migrating a zone deletes its lines.
  The capability catalog's coverage test already fails a route that has no
  catalog row.
- **Migration order** follows the data: the view stream replaces in-process
  hydration zone by zone (sessions and worktrees, then panel sections, bars,
  the rest); the daemon-owned session model replaces loop-local layout; each
  action moves to a `SessionOp` or a catalog capability, with the audit in
  `action-routes.md` as the worklist. A zone is done when its ratchet lines
  are gone and it renders identically from the stream.
- **Cost accepted.** A local TUI now pays a socket hop for data it used to
  compute in-process. The budget is unchanged (sub-300 ms to first frame,
  16 ms frames, 0% idle), so view snapshots must be available from a warm
  daemon without waiting on git, and the first frame may draw from the last
  published snapshot.

## The UI layer

- **Loop.** A winit application handler in wait mode. The event-loop proxy
  implements the shared `Waker` trait and is handed to the transport task. The
  wait decision calls the shared `idle_poll::poll_timeout`. A redraw is
  requested only when damage is non-empty; no timer runs unless a visible
  element owns a deadline.
- **Damage.** `render_plan::plan` is reused unchanged. `Skip` encodes and
  presents nothing. `Panes` rewrites only the dirty rows of that pane's
  instance buffer. `Full` relays out and rebuilds the dirty zone display lists.
- **Scene.** One retained display list per zone and per pane, persistent GPU
  buffers, and two pipelines: rounded-rectangle quads and atlas glyphs.
- **Text.** cosmic-text behind a `TextSystem` trait with an owned atlas, so the
  shaping library is replaceable.
- **Terminal grid.** No per-frame shaping: a glyph cache keyed on cluster,
  style and size; run-length background quads; procedural box-drawing.
- **Layout.** A hand-rolled dock with the TUI's zones, in pixels, and the
  `CenterTree` solver made generic over its unit. Long lists are virtualised.
- **Input.** The GUI encodes keys and mouse for the PTY itself
  (application-cursor mode, CSI-u, bracketed paste, SGR mouse). The encoder is
  new code in `thegn-term`, tested against vectors recorded from the TUI.
- **Accessibility.** accesskit, with node ids derived from `ElementId`.
- **Web.** WebGPU with a WebGL2 fallback; single-threaded, so the emulator
  advances in short slices and re-wakes itself; a hidden text area carries IME
  and raises mobile keyboards. The bundle is served from a configured static
  directory, not embedded in `thegn`.
- **Mobile.** GPU state is dropped and recreated across suspend and resume; an
  accessory key row supplies Esc, Ctrl, Tab and arrows; reconnect with
  resnapshot is mandatory because the OS closes background sockets.

## Performance contract

Owner requirement (2026-11-17): everything is GPU-accelerated, performance is
the product, and the refresh rate adapts to the display.

- **Frame pacing is a module, not a side effect.** Idle presents nothing. While
  something is animating, scrolling or streaming, frames are paced to the
  current monitor's real refresh rate, re-read when the window changes monitor.
  The frame budget is derived from that rate (8.3 ms at 120 Hz, 6.9 ms at
  144 Hz); 16 ms is never assumed.
- **Variable refresh.** The present mode is chosen from the surface's
  capabilities by an explicit, documented policy that favours low latency
  without tearing, behind a `LatencyMode` setting (low latency, balanced, power
  saver). The swapchain keeps one frame of latency.
- **Coalescing.** Any number of pane-output wakes inside one refresh interval
  produce one frame. Input requests a frame immediately.
- **Down-clocking.** On battery, in power-saver mode, or when the window is
  unfocused, the animation rate is capped. An occluded or minimised window
  presents nothing.
- **GPU work shape.** One render pass per frame; one instanced draw per
  pipeline per batch; persistent buffers with uploads only for dirty rows and
  lists; no allocation on the hot path; no shaping or rasterisation once the
  glyph cache is warm; scrolling moves a list by a transform instead of
  re-uploading its instances.
- **Text quality.** Linear-space blending onto an explicitly chosen sRGB
  surface; subpixel positioning for proportional text; pixel-snapped glyphs in
  the terminal grid; colour emoji from the colour atlas.
- **Measured, and gated on work shape.** A frame-stats recorder (encode time,
  bytes uploaded, draw calls, instances, frames presented and skipped) is built
  in behind a flag. Tests assert the deterministic quantities — draw calls,
  bytes uploaded, zero uploads for an unchanged scene, zero presents when idle
  — because wall-clock numbers are machine-dependent. Wall-clock benches are
  advisory, as they are for the TUI.
- **No silent software rendering.** The app requests a high-performance adapter
  and reports loudly if it lands on a software one; software adapters are for
  tests.
- **Per-platform pacing sources:** display-link pacing on macOS (ProMotion),
  frame callbacks on Wayland, `requestAnimationFrame` on the web, and the
  choreographer with frame-rate hints on Android.

## Render and event-loop impact

- **Damage channel:** none new in the TUI. A view or layout delta on a
  socket-backed client is a `Full` frame; pane output stays `Panes`; an idle
  wake stays `Skip`. The `render_plan` tests move with the module and gain
  these cases.
- **Wake paths:** the TUI gains none. The `Waker` trait is an abstraction over
  the existing `TerminalWaker`. The daemon's view publisher wakes only on a
  hydration result and exists only while subscribed.
- **SQLite:** no schema change and no `user_version` bump in M0–M2. Any later
  change is called out in the milestone that makes it.
- **Help contexts:** the GUI adds no zone. It reuses the TUI's `zone:*` and
  `panel:*` context keys, so the same `docs/help/` pages apply. A new
  `docs/help/native-client.md` page covers install, pairing and
  platform-specific input.

## Security

- **No new authority.** Pairing codes and scoped bearer tokens remain the only
  credentials. View topics are read-scoped; `session.apply` and
  `actions.invoke` are write-scoped and route through `required_scope`.
- **Observer is enforced server-side.** An observer attach is read-scoped and
  the server rejects input and resize from it. A client that wants to type
  attaches interactively with write scope.
- **Browser WebSocket authentication** uses a single-use, short-lived ticket
  minted by an authenticated HTTP call and presented in the WebSocket
  subprotocol. Bearer tokens never appear in a URL.
- **Remote web requires TLS.** The existing plaintext-non-loopback fail-safe
  applies to the web client unchanged; the GUI refuses a non-loopback plaintext
  origin and explains why.
- **View bodies are display data.** Clients treat text in a view as untrusted:
  it is shaped and drawn, never interpreted as escape sequences or markup.
- **Version skew is a normal state.** A client that meets an unknown topic,
  variant or schema degrades that zone and stays connected.

## Alternatives considered

- **GPUI.** Proven and fast on desktop, but it does not target the browser or
  mobile, so two of three platforms would need a second renderer.
- **egui.** Runs everywhere today, but it is immediate-mode and works against
  redraw-only-on-damage.
- **A fresh client that leaves the TUI untouched.** Fastest to a first window,
  and guarantees two drifting implementations of about 300 actions.
- **Moving `FrameModel` to a shared crate.** Rejected: it would drag host-only
  types into the wire and conflate per-client state with shared state.
- **An exact cell mirror of the TUI.** Near-total code sharing, but it is a
  bundled terminal and gains little on a phone.

## Open questions

- Whether upstream `alacritty_terminal` accepts a `pty` feature, which would
  remove the vendored patch.
- Whether row-level deltas for `sidebar` are needed before M5, or whole-topic
  replace is enough at realistic sizes.
- Where the web bundle is built and published, given the GUI is not in the
  default flake output.


## Landing programme (2026-12-12)

The parity reference is `tg/native-client-parity` at `cf3435a3d2`. It is
reference material, not a branch to merge: re-merge `tg/gui-integ` daily with
rerere, carve slices by checking out only their owned paths, and review each
carve against that parity commit. The landing ledger in `tasks.md` names all 68
slices. Security reviews S1, S2 and S3 gate their respective waves.

Parity-written databases with `user_version` 119 or 120 and the `allow_topics`
column are refused with a typed error before any write; the database file stays
untouched. `sessions.layout_update` remains available for one release after
`session.apply` lands and is removed in D6. The daemon serves the web bundle
same-origin; this is new work in G9 because parity has no `/` route. The GUI
ships on the dev channel first. Mobile is deferred, and Windows follows the
first Linux and macOS release. The GUI workspace keeps its own lockfile,
checked by `just gui-lock-check` in `just lint`; its version tracks the root
workspace version. The root `Cargo.lock` is not copied from parity.
`docs/api/control-v1.json` remains
the client-neutral contract. `THE-2593` and `THE-2594` are already on main and
are not part of this landing ledger.

### Session operation contract

The daemon owns structural session state bound to the authenticated
`LayoutBinding`; focus, zoom and shown group/tab selection stay local. The
`session.apply` batch RPC identifies `session_id`, carries `expected_epoch`,
`base_rev`, ordered operations and a client operation id, and defines its own
`Ack`, `Delta` and `NeedsSnapshot` outcomes. This batch envelope is distinct
from parity's single-op `OpRequest` and `Reply` types: parity `Reply` has `Ack`
and `Delta`, while `NeedsSnapshot` is a `DeltaError`. The daemon checks the
request epoch against the current binding. It returns an accepted operation's
original outcome for an authorized replay before applying stale-revision
handling to new operation ids. The daemon advertises supported operation
vocabularies in its daemon-to-client `Hello.features`; the client checks that
advertisement before sending rearrangement operations, so the request needs no
separate client-capability signal. For resync, the client fetches a snapshot,
then passes it to `Replica::resync(&mut self, snapshot: Resync)`. The shared
reducer is `SessionModel::apply(&mut self, op: &SessionOp)`.
