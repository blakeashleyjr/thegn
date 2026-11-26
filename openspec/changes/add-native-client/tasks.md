# Tasks — add-native-client

Each milestone lands alone and leaves the TUI behaviour-identical. Iterate with
`just quick <crate>` and targeted `cargo nextest run -p <crate> <filter>`; the
full gate runs once per milestone.

Lanes that can run in parallel worktrees: **protocol/daemon** (1, 6, 7),
**host extraction** (the `B` steps — the only lane that touches `run.rs`, so it
is serialised through the merge queue), **renderer** (`gui/`, against
fixtures), **terminal** (`thegn-term`), **shells** (after milestone 2).

## 1. M0 — contract hardening

- [x] 1.1 Create `crates/thegn-proto` and move `control_wire`, `control`
      (scopes, verbs, `required_scope`), `control_error`, `capability` and
      `term_snapshot` into it. Relay-lease planning (`plan_leases`, which needs
      the store's row type) stays in `thegn-core`. Core re-exports every moved
      module under its original path, so no call site changes.
- [x] 1.1b Second cut of the same move: the theme palette and roles (the
      agent-glyph resolver stays in core), the `termcaps` tokens, `thread_name`
      (with its thread-name ratchet exemption), and the control DTOs from
      `thegn-svc/src/control/mod.rs`.
- [x] 1.2 `crates/thegn-core/tests/crate_boundaries.rs`:
      `shared_crates_are_wasm_clean` forbids a database, parser grammars,
      process and OS-call crates, an async runtime, and the non-portable
      workspace crates as direct dependencies of a shared crate. `[lints]
workspace = true` is already enforced for every member.
- [x] 1.3 `wasm32-unknown-unknown` in the flake toolchain targets and a
      `just check-wasm` recipe, called from `check-cross`; `thegn-proto` also
      joins the macOS/Windows leaf list. (Skips loudly without the target.)
- [x] 1.4 `thegn-proto` is in the coverage recipe's crate list, in the same
      change as 1.1, so moved code never leaves the 95% gate.
- [x] 1.5 Verify `docs/api/control-v1.json` and the schema test are
      byte-identical after the move.
- [x] 1.6 Hello-first decoding: the client requires `Hello` as the first frame
      and reports transport, decode and version errors distinctly from session
      exit. Unit tests in `thegn-proto` for each error.
- [x] 1.7 Connection-owned detach: a closing socket detaches only its own
      subscription, so an older same-id connection cannot detach its
      replacement. Daemon session-actor test for the race.
- [x] 1.8 Read-only observer: an observer attach requires read scope and the
      server rejects input and resize from it; an interactive attach still
      requires write scope. Route tests for both.
- [x] 1.9 Browser WebSocket authentication: a read- or write-scoped HTTP call
      mints a single-use, short-lived ticket; the attach and event WebSocket
      routes accept it in the subprotocol. Add the catalog row, verb, scope,
      route, `API_CALLS` entry and schema snapshot. Tests: reuse rejected,
      expiry rejected, scope carried.
- [x] 1.10 Publish the binary frame contract: golden frame bytes for every
      `EventFrame` variant under `docs/api/`, decoded by a `thegn-proto` test,
      plus skew fixtures (unknown tag, truncated frame, missing `Hello`,
      stale delta sequence).
- [x] 1.11 Create `crates/thegn-client`: a reconnecting client over the unix
      socket and TCP with attach, events and RPC, reconnect with resnapshot and
      stale-delta discard. Native transport under `src/platform/native.rs`;
      a compiling browser transport stub under `src/platform/web.rs`. Add
      `tokio` ownership for it in `crate_boundaries.rs` and its thread-name and
      platform-cfg ratchet files.
- [x] 1.12 Add a headless `attach-dump` example in `thegn-client` and an
      integration test that runs it against an isolated daemon
      (`testenv::IsolatedState`) through the fixture suite.
- [x] 1.13 Action route audit: classify every `ACTION_SPECS` id as `Local`,
      `Session`, `Catalog` or `HostOnly` in a checked-in table, and list the
      catalog rows that must exist before M4.
- [x] 1.14 Update `docs/superpowers/specs/control-api.md` and
      `docs/help/daemon-and-sessions.md` for the observer scope change, the
      ticket flow and reconnect behaviour.

## 2. M1 — one attached pane in a desktop window

- [x] 2.1 B2: create `crates/thegn-ui-core`; move `compositor::Rect`,
      `center.rs`, `render_plan.rs` and `idle_poll.rs` with their tests. Add a
      `Waker` trait; `TerminalWaker` implements it in the host. Add the crate
      to the coverage list.
- [x] 2.2 B3: create `crates/thegn-term`; move `emulator.rs`. Flip
      `alacritty_terminal` ownership to `thegn-term` in `crate_boundaries.rs`
      and drop the host's direct dependency in the same commit.
- [x] 2.3 Key and mouse encoder in `thegn-term` (application-cursor, CSI-u,
      bracketed paste, SGR mouse), unit-tested against vectors recorded from
      the TUI's `input::key_bytes`.
- [x] 2.4 Create the `gui/` workspace (`exclude` it from the root workspace,
      own `Cargo.lock`, own `deny.toml`) with a test that shared dependency
      versions match the root lock. Extend `crate_boundaries.rs` `members()` to
      read it and add owner rows for `wgpu`, `winit`, `cosmic-text`, `web-sys`.
- [x] 2.5 `gui/thegn-gfx`: device and surface setup, shelf-packed glyph atlas,
      quad and glyph pipelines, retained display lists with sub-range buffer
      writes, the `TextSystem` trait over cosmic-text.
- [x] 2.6 `gui/thegn-gfx` terminal grid renderer: glyph cache, run-length
      backgrounds, cursor, procedural box-drawing; consumes `GridSnapshot` and
      row damage.
- [x] 2.7 `gui/thegn-gui` desktop shell: winit loop in wait mode, proxy as
      `Waker`, shared `idle_poll` and `render_plan`, attach one session via
      `thegn-client`, keyboard, paste, resize, IME.
- [ ] 2.8 Renderer tests: display-list goldens (no GPU) and offscreen
      software-adapter image goldens with pinned bundled fonts.
- [ ] 2.9 `just gui-bench-idle` (zero loop iterations and zero presents over a
      quiet window) and `just gui-bench-frame` (encode time for a 200×50
      full-damage pane under 16 ms). Not in `ci`, like the existing benches.
- [x] 2.11 Frame pacing module: monitor refresh rate (re-read on monitor
      change), budget derived from it, present-mode policy from surface
      capabilities behind `LatencyMode`, one frame of swapchain latency, wake
      coalescing per refresh interval, down-clocking when unfocused or on
      battery, no presents when occluded. Unit tests on the pure pacing policy.
- [ ] 2.12 Frame-stats recorder and work-shape tests: zero uploads for an
      unchanged scene, one row's bytes for one dirty row, one instanced draw
      per pipeline per batch, scrolling by transform. Loud report when the
      adapter is software.
- [ ] 2.13 Text quality: linear-space blending on an explicit sRGB surface,
      subpixel positioning for proportional text, pixel-snapped grid glyphs,
      colour emoji.
- [ ] 2.10 Move `platform::qos` to the `thegn-proc` leaf so GUI threads can
      declare a class; GUI threads use `spawn_named`.

## 3. M1.5 — web and Android spikes

- [x] 3.1 Vendor the patched `alacritty_terminal` (or adopt an upstream
      feature) so `thegn-term` checks on wasm32; add it to `nix/source.nix`
      and `[patch.crates-io]` in both workspaces; write `PATCH.md`.
- [x] 3.2 Browser transport in `thegn-client/src/platform/web.rs` using the
      ticket flow from 1.9.
- [x] 3.3 Web shell: WebGPU with WebGL2 fallback, single-threaded emulator
      slices, the same pane rendering in a browser.
- [ ] 3.4 Android shell: surface recreation across suspend and resume, the same
      pane rendering in an emulator.
- [ ] 3.5 Record the findings and any change of direction (in particular
      whether the cell-diff fallback is needed) in `design.md`.

## 4. M2 — split tree and tabs

- [ ] 4.1 B7: move the model half of `session.rs` (`Session`,
      `WorktreeGroup`, `Tab`, pure mutators) to `thegn-ui-core` with serde;
      persistence and resurrection stay in a host `session_store.rs`.
- [ ] 4.2 R1: `SessionOp` and `apply` in `thegn-ui-core`, with unit tests for
      every op. Implement `add-runtime-session-split` phase 1 on top of it
      (`SessionHandle`, `LocalSession`, the loop's structural sites routed
      through the handle).
- [ ] 4.3 `add-runtime-session-split` phase 2 with typed bodies: the `session`
      topic, `session.model` and `session.apply` catalog rows.
      **TODO (op vocabulary, review R12 F4):** `session.apply` must not carry
      `move_tab`, `break_pane_to_tab` or `move_pane_to_tab` (nor any later new
      op variant) until (a) `Hello.features` advertises an op-vocabulary string
      (for example `session.ops.rearrange.v1`) that a client checks before
      sending them, and (b) a follower that cannot decode a `SessionDelta`
      requests a snapshot (`Replica::resync`) rather than dropping the stream.
      Also decide a late-refusal story for the GUI's local effects (zoom
      reset, navigation) when the authority is remote.
- [ ] 4.4 Interim publisher: a daemon-enabled TUI publishes its session model.
- [ ] 4.5 GUI: the dock, the `CenterTree` solver generic over its unit, tabs,
      split borders, per-pane attach and focus.
- [ ] 4.6 Extend the `render_plan` tests: a layout delta is `Full`; an
      attached, quiet client is `Skip`.

## 5. M3 — sidebar, panel and status from the daemon

- [ ] 5.1 B5: move the model half of `seg.rs`; `Tok::resolve` takes the palette
      and colour depth; painters stay in the host.
- [ ] 5.2 B6: move `element/mod.rs` and `statusbar_fit.rs`; hit spans address
      rows and segment ranges.
- [ ] 5.3 B8: view-model DTOs in `thegn-proto` and `vm_project.rs` in the host,
      with a test that every projected field round-trips through serde.
- [ ] 5.4 `TextMeasure` and the build/fit/paint split for the statusbar and one
      panel section, with a test that the cell measure reproduces today's rows
      byte for byte.
- [ ] 5.5 Hydration scope: replace the `panel/scope.rs` statics on the
      hydration path with an explicit scope value; hydration takes `Waker`.
- [ ] 5.6 The view stream: `ViewSnapshot`/`ViewDelta`/`ViewGone`, the
      subscriber-gated publisher in the daemon, `views.subscribe`, `views.get`
      and `views.fetch` catalog rows, `thegn views tail`.
- [ ] 5.7 A test that no publisher, watcher or poller starts with zero view
      subscribers, and an ARM `just bench-soak-daemon` proof with one native
      `views tail` subscriber on sidebar and panel topics; record database
      descriptors, Git subprocesses and settled activity.
- [ ] 5.8 GUI: sidebar tree, panel accordion and sections, masthead and
      statusbar from view topics, virtualised rows, accesskit roles.
- [ ] 5.9 B9: split the remaining zone builders under
      `add-ui-component-contract` phases 2–3; shrink `test/element-ratchet.txt`.

## 6. M4 — actions, palette and keymap

- [ ] 6.1 B4: neutral `KeyChord`; move `sequence.rs`, the keymap and key tables
      to `thegn-ui-core`; the host converts at its one decode site.
- [ ] 6.2 R2: zone reducers — sidebar, then panel, bars, overlays.
- [ ] 6.3 R3: add `route` to `ActionSpec`; `ui_core::dispatch` and the host's
      `run_effects`; two shrink-only ratchets (inline arms, `HostOnly` set)
      wired into `test/ratchet.sh`.
- [ ] 6.4 `actions.list` and `actions.invoke` catalog rows; the catalog rows
      identified by the audit in 1.13.
- [ ] 6.5 GUI: command palette, which-key, rebinds from the `config` topic,
      context menus, mouse and touch hit-testing through the element contract.
- [x] 6.6 `docs/help/native-client.md`; update any help page whose actions
      changed. `just help-ratchet-update` only to shrink.

## 7. M5 — web product

- [ ] 7.1 Static bundle serving from a configured directory: the config key,
      its example, generated help, env-overlay coverage and ratchets.
- [ ] 7.2a Browser/mobile IME composition through the hidden input: preedit,
      committed text and reconnect/resnapshot, with the candidate anchor kept
      at the focused pane's real caret geometry.
- [ ] 7.2b Clipboard; refusal of a non-loopback plaintext origin with an
      explanation.
- [ ] 7.3 Browser smoke test: pair, attach, type, drop the connection,
      reconnect and resnapshot.

## 8. M6 — mobile product

- [ ] 8.1 iOS and Android shells and packaging under `gui/platform/`.
- [ ] 8.2 Soft keyboard with an accessory key row; tap, long-press, two-finger
      scrollback, pinch to resize text; safe-area insets.
- [ ] 8.3 Adaptive layout: one zone at a time on narrow screens.
- [ ] 8.4 Emulator and simulator smoke test: pair, type, background, resume and
      resnapshot.

## 8a. TUI mode in the native client (owner request 2026-11-18)

- [x] 8a.1 A full-window "TUI mode" in the desktop and web client: open a
      session running `thegn` against the same daemon and attach to it
      interactively with the client's chrome hidden, so every TUI action is
      available while the native UI reaches parity. Palette action, masthead
      entry and a `#tui` URL switch; one escape chord back to the native UI.
- [ ] 8a.2 Verify in a real browser against the demo backend: the TUI's
      chords through the key encoder, mouse reporting, resize, truecolour and
      glyph detection, and a clean return when the TUI exits.

## 8b. One API for every interface (owner decision 2026-11-18)

- [x] 8b.1 Inventory every place the compositor bypasses the control API
      (database, git, forge, filesystem scans, subprocesses), grouped by zone,
      and seed a shrink-only ratchet (`test/api-bypass-ratchet.txt`) wired into
      `test/ratchet.sh` / `just lint` / `just ratchet-update`.
- [ ] 8b.2 Host the daemon service in-process behind `ControlApi` for
      `[daemon] enabled = false`, so the disabled mode uses the same interface.
- [ ] 8b.3 The TUI draws sessions and worktrees from the view stream; delete
      their in-process hydration and ratchet lines.
- [ ] 8b.4 Panel sections, bars and remaining zones move to view topics, one
      zone per change, each deleting its ratchet lines.
- [ ] 8b.5 The TUI's layout goes through the daemon-owned session model
      (`SessionOp`), completing `add-runtime-session-split`.
- [ ] 8b.6 Every action dispatches as a `SessionOp` or a catalog capability
      (worklist: `action-routes.md`); add the missing catalog rows.
- [ ] 8b.7 `thegn --connect <origin>`: the TUI against a remote daemon over
      TCP with a scoped token; smoke test against an isolated `thegn serve`.
- [ ] 8b.8 Startup budget: first frame from the last published snapshot;
      `just bench` before/after recorded.

## 9. Validation

- [ ] 9.1 At the end of each milestone, run `just ci` once (includes
      `openspec-validate`) plus the milestone's exit test below.
- [ ] 9.2 Exit tests: M0 — `attach-dump` passes the fixture suite and the
      shared crates check on wasm32. M1 — attach, type and resize in a window;
      idle and frame benches pass. M1.5 — the pane renders in a browser and an
      Android emulator. M2 — a split made in the TUI appears in the GUI. M3 —
      a GUI on a host with no repository or database shows the sidebar and
      panel. M4 — every action id has a route or a ratchet line. M5 and M6 —
      the smoke tests in 7.3 and 8.4.
