# Tasks — add-native-client

THE-2522 review follow-up: sidebar/worktree membership and selected panel/bar
view consumption, startup from the last published snapshot, and shared TUI/native
renderer parity remain open. The existing implementation in this worktree does
not complete those tasks. Keep the specialized Git watcher and numerical
performance-budget evidence in their separate issues; no Mac-hosted gate receipt
is available for the reviewed implementation commit.

Each milestone lands alone and leaves the TUI behaviour-identical. Iterate with
`just quick <crate>` and targeted `cargo nextest run -p <crate> <filter>`; the
full gate runs once per milestone.

Lanes that can run in parallel worktrees: **protocol/daemon** (1, 6, 7),
**host extraction** (the `B` steps and D1 — the slices that touch `run.rs`,
serialised through the merge queue), **renderer** (`gui/`, against
fixtures), **terminal** (`thegn-term`), **shells** (after milestone 2).

## 0. Landing sequence (epic THE-3198)

Only P1 is delivered by this documentation slice. The remaining slices land from
`tg/gui-integ` by path-level checkout and are reviewed against parity ref
`tg/native-client-parity` at `cf3435a3d2`; do not merge the parity branch as a
unit.

### P — programme and contract

- [ ] P0 (THE-3199) reconcile the programme scope and source history.
- [x] P1 (THE-3200) record the catch-up programme, landing sequence and issue mappings.
- [ ] P2 (THE-3201) establish the landing and compatibility policy.

### A — shared API and transport

- [x] A1 (THE-3202) enforce shared-crate boundaries and wasm coverage.
- [x] A2a (THE-3203) move protocol modules into `thegn-proto` with core re-exports.
  - Landed `control_error`, `term_snapshot`, `termcaps`, `terminal_text` and `thread_name`.
  - The parity `ControlErrorCode` additions are deferred to B2; the current schema stays byte-identical.
- [ ] A2b (THE-3204) move remaining shared theme, terminal and control DTOs.
- [ ] A2c (THE-3205) complete shared protocol extraction and ratchets.
- [ ] A3 (THE-3206) carry shared protocol contract documentation.
- [ ] A7 (THE-3207) add the native client and headless fixture path.
- [ ] A4a (THE-3208) establish model and operation protocol foundations.
- [ ] A4b (THE-3209) add client input encoding and action transport.
- [ ] A5 (THE-3210) move the compositor model into `thegn-ui-core`.
- [ ] A6 (THE-3211) extract the host session seam and route structural operations.
- [x] A8 (THE-3212) aarch64-linux-android compile check (`just check-android` in `check-cross`; TLS-free client WebSocket; TLS is the opt-in `tls` feature the desktop GUI enables).
  - Alias `GUI-CATCHUP-CLIENT-CRATES`; the iroh `Transport` stays with the Android programme.

### B — client and terminal foundation

- [ ] B1 (THE-3213) enforce read-only observer authorization, isolated observer
      subscription identities, quiet gRPC cleanup, and unchanged session
      activity; connection-owned detach remains open as a separate requirement.
- [ ] B2 (THE-3214) enforce Hello-first decoding and protocol error handling.
- [ ] B3 (THE-3215) add browser WebSocket tickets and scoped authentication.
- [ ] B4 (THE-3216) move key chord and keymap logic into shared UI core.
- [ ] B5 (THE-3217) migrate pairings topic access; schema v125 adds `pairings.allow_topics TEXT NOT NULL DEFAULT '[]'` (parity v119).
- [ ] B6a (THE-3218) split terminal shared state for native client support.
- [ ] B6b (THE-2543) complete terminal shared-state follow-up.
- [ ] B7a (THE-3219) extract the session model and serialization.
- [ ] B7b (THE-3220) complete session model integration.
- [ ] B7c (THE-3221) finish persistence boundary updates.
- [ ] B8 (THE-3222) add control idempotency; schema v126 adds the `control_idempotency` table (parity v120).
- [ ] B9 (THE-3223) split remaining UI component builders.
- [ ] B10 (THE-3224) add native client interaction support.
- [ ] B11 (THE-3225) complete native client behavior parity.
- [ ] B12 (THE-3226) finish client API coverage.
- [ ] B13 (THE-3227) close the shared client foundation.

### C — contracts and inventory

- [ ] C1 (THE-3228) publish and verify the client-neutral API contract and bypass inventory.
- [ ] C2 (THE-3229) complete API contract reconciliation.

### G — graphical client

- [ ] G1 (THE-3230) create the separate GUI workspace and renderer foundation.
- [ ] G2 (THE-3231) implement native desktop shell, frame pacing and help.
- [ ] G3 (THE-3232) complete renderer display-list and image coverage.
- [ ] G4a (THE-3233) add the GUI aggregate gate: Linux lavapipe GPU tests with
      required-adapter failure and CPU pixel comparison, wasm type-check only,
      GUI dependency policy, and Windows MSVC compile coverage. Keep acceptance
      evidence pending until the Linux VM checks pass.
- [ ] G4b (THE-3234) complete GPU surface and rendering behavior.
- [ ] G5 (THE-3236) add GUI session and terminal presentation.
- [ ] G6 (THE-3237) implement sidebar and panel presentation.
- [ ] G7a (THE-3238) move action routing into shared UI core.
- [ ] G7b (THE-3239) complete action dispatch and catalog coverage.
- [ ] G8a (THE-3240) deliver the desktop TUI-mode path.
- [ ] G8b (THE-3241) close desktop GUI parity details.
- [ ] G9 (THE-3242) serve the web client bundle same-origin and complete web product behavior.
- [ ] G10 (THE-2547) deliver Windows after the first Linux and macOS release.
- [ ] G11 (THE-2494) defer mobile product work to a later programme.

### D — daemon-owned session model

- [ ] D1 (THE-3246) define the host `SessionHandle`/`LocalSession` seam.
- [ ] D2a (THE-3247) add daemon `SessionModel` and `session.model` read projection.
- [ ] D2b (THE-3248) add `session/{id}` and interim TUI publishing.
- [ ] D3a (THE-3249) add `session.apply` and operation/revision protocol.
- [ ] D3b (THE-3250) add daemon-owned effects and deadline-based idle expiry.
- [ ] D4 (THE-3252) move remote session mutations and relay wakeups.
- [ ] D5 (THE-3253) make the daemon the headless session owner.
- [ ] D6 (THE-3256) remove `sessions.layout_update` after its compatibility window.

### E — action and web coverage

- [ ] E1 (THE-3243) audit action routes and required catalog capabilities.
- [ ] E8 (THE-3244) complete browser input and clipboard behavior.
- [ ] E9 (THE-3245) verify browser pairing, attach and reconnect.
- [ ] E2 (THE-2509) close the first reused native-client delivery slice.
- [ ] E3 (THE-2510) close the second reused native-client delivery slice.
- [ ] E4 (THE-2507) close the reused GUI delivery slice.
- [ ] E5 (THE-2512) close the reused GUI delivery slice.
- [ ] E6 (THE-2515) close the reused GUI delivery slice.
- [ ] E7 (THE-2518) close the reused GUI delivery slice.
- [ ] E10 (THE-2513) close the final reused action-delivery slice.

### S/R — security reviews and reducer

- [ ] S1 (THE-3235) security review gates the relevant client wave.
- [ ] S2 (THE-3251) security review gates the D wave.
- [ ] S3 (THE-3254) complete the security review for the later session wave.
- [ ] R1 (THE-3255) implement and test the shared session reducer.

### Schema migration rule

Claim schema numbers in landing order, with only one schema slice in flight.
Migrations belong in `crates/thegn-core/src/db_migrate.rs`, not `db_control.rs`;
a daemon restart is required after a schema migration.

## 1. M0 — contract hardening

- [ ] 1.1 Create `crates/thegn-proto` and move `control_wire`, `control`
      (scopes, verbs, `required_scope`), `control_error`, `capability` and
      `term_snapshot` into it. Relay-lease planning (`plan_leases`, which needs
      the store's row type) stays in `thegn-core`. Core re-exports every moved
      module under its original path, so no call site changes. (done on parity `cf3435a3d2`; lands in A2a-A2c).
- [ ] 1.1b Second cut of the same move: the theme palette and roles (the
      agent-glyph resolver stays in core), the `termcaps` tokens, `thread_name`
      (with its thread-name ratchet exemption), and the control DTOs from
      `thegn-svc/src/control/mod.rs`. (done on parity `cf3435a3d2`; lands in A2a-A2c).
- [ ] 1.2 `crates/thegn-core/tests/crate_boundaries.rs`:
      `shared_crates_are_wasm_clean` forbids a database, parser grammars,
      process and OS-call crates, an async runtime, and the non-portable
      workspace crates as direct dependencies of a shared crate. `[lints]
workspace = true` is already enforced for every member; hook landed in A1 with
      an empty `PORTABLE_CRATES`, crates join in A2a+. (done on parity `cf3435a3d2`; lands in A1).
- [ ] 1.3 `wasm32-unknown-unknown` in the flake toolchain targets and a
      `just check-wasm` recipe, called from `check-cross`; the target and empty
      recipe land in A1. `thegn-proto` joins the wasm and macOS/Windows leaf
      lists in A2a. (Skips loudly without the target.) (done on parity `cf3435a3d2`; lands in A1/A2a).
- [ ] 1.4 `thegn-proto` is in the coverage recipe's crate list, in the same
      change as 1.1, so moved code never leaves the 95% gate. (done on parity `cf3435a3d2`; lands in A1/A2a).
- [ ] 1.5 Verify `docs/api/control-v1.json` and the schema test are
      byte-identical after the move. (done on parity `cf3435a3d2`; lands in C1).
- [ ] 1.6 Hello-first decoding: the client requires `Hello` as the first frame
      and reports transport, decode and version errors distinctly from session
      exit. Unit tests in `thegn-proto` for each error. (done on parity `cf3435a3d2`; lands in B2).
- [ ] 1.7 Connection-owned detach: a closing socket detaches only its own
      subscription, so an older same-id connection cannot detach its
      replacement. Daemon session-actor test for the race. (done on parity `cf3435a3d2`; lands in B1).
- [x] 1.8 Read-only observer: an observer attach requires read scope and the
      server rejects input, paste and resize from it; an interactive attach
      still requires write scope. Isolate observer subscription identity,
      clean up quiet gRPC streams, and preserve activity/lease state. Route
      regression tests cover both. (THE-3213 fix-pass evidence: observer
      layout guard bypass, unique subscription cleanup, gRPC cancellation,
      paste refusal/audit and activity/lease regressions).
- [ ] 1.9 Browser WebSocket authentication: a read- or write-scoped HTTP call
      mints a single-use, short-lived ticket; the attach and event WebSocket
      routes accept it in the subprotocol. Add the catalog row, verb, scope,
      route, `API_CALLS` entry and schema snapshot. Tests: reuse rejected,
      expiry rejected, scope carried. (done on parity `cf3435a3d2`; lands in B3).
- [ ] 1.10 Publish the binary frame contract: golden frame bytes for every
      `EventFrame` variant under `docs/api/`, decoded by a `thegn-proto` test,
      plus skew fixtures (unknown tag, truncated frame, missing `Hello`,
      stale delta sequence). (done on parity `cf3435a3d2`; lands in C1).
- [ ] 1.11 Create `crates/thegn-client`: a reconnecting client over the unix
      socket and TCP with attach, events and RPC, reconnect with resnapshot and
      stale-delta discard. Native transport under `src/platform/native.rs`;
      a compiling browser transport stub under `src/platform/web.rs`. Add
      `tokio` ownership for it in `crate_boundaries.rs` and its thread-name and
      platform-cfg ratchet files. (done on parity `cf3435a3d2`; lands in A7).
- [ ] 1.12 Add a headless `attach-dump` example in `thegn-client` and an
      integration test that runs it against an isolated daemon
      (`testenv::IsolatedState`) through the fixture suite. (done on parity `cf3435a3d2`; lands in A7).
- [ ] 1.13 Action route audit: classify every `ACTION_SPECS` id as `Local`,
      `Session`, `Catalog` or `HostOnly` in a checked-in table, and list the
      catalog rows that must exist before M4. (done on parity `cf3435a3d2`; lands in E1).
- [ ] 1.14 Update `docs/superpowers/specs/control-api.md` and
      `docs/help/daemon-and-sessions.md` for the observer scope change, the
      ticket flow and reconnect behaviour. (done on parity `cf3435a3d2`; lands in C1).

## 2. M1 — one attached pane in a desktop window

- [ ] 2.1 B2: create `crates/thegn-ui-core`; move `compositor::Rect`,
      `center.rs`, `render_plan.rs` and `idle_poll.rs` with their tests. Add a
      `Waker` trait; `TerminalWaker` implements it in the host. Add the crate
      to the coverage list. (done on parity `cf3435a3d2`; lands in A5).
- [ ] 2.2 B3: create `crates/thegn-term`; move `emulator.rs`. Flip
      `alacritty_terminal` ownership to `thegn-term` in `crate_boundaries.rs`
      and drop the host's direct dependency in the same commit. (done on parity `cf3435a3d2`; lands in A4b).
- [ ] 2.3 Key and mouse encoder in `thegn-term` (application-cursor, CSI-u,
      bracketed paste, SGR mouse), unit-tested against vectors recorded from
      the TUI's `input::key_bytes`. (done on parity `cf3435a3d2`; lands in A4b).
- [x] 2.4 Create the `gui/` workspace (`exclude` it from the root workspace,
      own `Cargo.lock`, own `deny.toml`) with a test that shared dependency
      versions match the root lock. Extend `crate_boundaries.rs` `members()` to
      read it and add owner rows for `wgpu`, `winit`, `cosmic-text`, `web-sys`. (done on parity `cf3435a3d2`; lands in G1).
      G1 (THE-3230): version parity, root-lock and patch-mirror tests plus
      `just gui-lock-check` in `just lint`; shared-version-vs-root-lock test
      and `wgpu`/`winit`/`cosmic-text`/`web-sys` owner rows are implemented.
      GUI lock regeneration and Linux VM acceptance evidence remain outstanding.
- [ ] 2.5 `gui/thegn-gfx`: device and surface setup, shelf-packed glyph atlas,
      quad and glyph pipelines, retained display lists with sub-range buffer
      writes, the `TextSystem` trait over cosmic-text. (done on parity `cf3435a3d2`; lands in G1).
- [ ] 2.6 `gui/thegn-gfx` terminal grid renderer: glyph cache, run-length
      backgrounds, cursor, procedural box-drawing; consumes `GridSnapshot` and
      row damage. (done on parity `cf3435a3d2`; lands in G1).
- [ ] 2.7 `gui/thegn-gui` desktop shell: winit loop in wait mode, proxy as
      `Waker`, shared `idle_poll` and `render_plan`, attach one session via
      `thegn-client`, keyboard, paste, resize, IME. (done on parity `cf3435a3d2`; lands in G2).
- [ ] 2.8 Renderer tests: display-list goldens (no GPU) and offscreen
      software-adapter image goldens with pinned bundled fonts.
- [ ] 2.9 `just gui-bench-idle` (zero loop iterations and zero presents over a
      quiet window) and `just gui-bench-frame` (encode time for a 200×50
      full-damage pane under 16 ms). Not in `ci`, like the existing benches.
- [ ] 2.11 Frame pacing module: monitor refresh rate (re-read on monitor
      change), budget derived from it, present-mode policy from surface
      capabilities behind `LatencyMode`, one frame of swapchain latency, wake
      coalescing per refresh interval, down-clocking when unfocused or on
      battery, no presents when occluded. Unit tests on the pure pacing policy. (done on parity `cf3435a3d2`; lands in G2). (Linux battery probe: THE-4505.)
- [ ] 2.12 Frame-stats recorder and work-shape tests: zero uploads for an
      unchanged scene, one row's bytes for one dirty row, one instanced draw
      per pipeline per batch, scrolling by transform. Loud report when the
      adapter is software.
- [ ] 2.13 Text quality: linear-space blending on an explicit sRGB surface,
      subpixel positioning for proportional text, pixel-snapped grid glyphs,
      colour emoji.
- [ ] 2.10 Move `platform::qos` to the `thegn-proc` leaf so GUI threads can
      declare a class; GUI threads use `spawn_named`.
- [x] 2.14 Keep the Linux desktop entry's argument-free `Exec=thegn-gui`
      contract aligned with the Nix package assertion, and keep the documented
      macOS staging command executable. Add packaging regression checks for
      both contracts.
- [ ] 2.15 Qualify packaged desktop launch on `build-host-1` and its Linux guest
      from an unrelated working directory, checking bundled fonts/resources
      and connection to the matching daemon. Check Windows artifacts built
      from real target executables and record native launch/named-pipe fixture
      status separately; interactive macOS product smoke remains under
      THE-2496. Record commands, results and remaining validation in the
      THE-2528 handoff.

## 3. M1.5 — web and Android spikes

- [ ] 3.1 Vendor the patched `alacritty_terminal` (or adopt an upstream
      feature) so `thegn-term` checks on wasm32; add it to `nix/source.nix`
      and `[patch.crates-io]` in both workspaces; write `PATCH.md`. (done on parity `cf3435a3d2`; lands in A4a).
- [ ] 3.2 Browser transport in `thegn-client/src/platform/web.rs` using the
      ticket flow from 1.9. (done on parity `cf3435a3d2`; lands in A7).
- [ ] 3.3 Web shell: WebGPU with WebGL2 fallback, single-threaded emulator
      slices, the same pane rendering in a browser. (done on parity `cf3435a3d2`; lands in G8a).
- [ ] 3.4 Android shell: surface recreation across suspend and resume, the same
      pane rendering in an emulator.
- [ ] 3.5 Record the findings and any change of direction (in particular
      whether the cell-diff fallback is needed) in `design.md`.

## 4. M2 — split tree and tabs

- [ ] 4.1 B7: move the model half of `session.rs` (`Session`,
      `WorktreeGroup`, `Tab`, pure mutators) to `thegn-ui-core` with serde;
      persistence and resurrection stay in a host `session_store.rs`.
- [ ] 4.2 R1 (THE-3255): implement `SessionOp` and the shared `apply` reducer
      in `thegn-ui-core`, with unit tests for every operation.
- [ ] 4.2a D1 (THE-3246): implement `add-runtime-session-split` phase 1 on top
      of that seam: `SessionHandle`, `LocalSession`, and the loop's structural
      mutation sites routed through the handle. Lands in A6 and D1
      (THE-3211, THE-3246).
- [ ] 4.3 D2a (THE-3247): daemon `SessionModel` per session bound to main's
      `LayoutBinding`; add `session.model`, and make `sessions.layout` a model
      projection.
- [ ] 4.4 D2b (THE-3248): add the `session/{id}` view topic; daemon-enabled TUI
      seeds and publishes its model as the interim publisher.
- [ ] 4.4a D3a (THE-3249): add `session.apply` with `session_id`,
      `expected_epoch`, `base_rev`, ordered ops and client op id; return `Ack`,
      `Delta` or `NeedsSnapshot`, dedupe accepted operations, advertise
      `session.ops.v1` in daemon `Hello`, and require the client to check the
      advertised features before sending rearrange ops
      (`session.ops.rearrange.v1`). Keep the R12 F4 vocabulary TODO here: define
      the rearrange op boundary, follower snapshot resync for undecodable deltas,
      and late refusal handling for local GUI effects.
- [ ] 4.4b D3b (THE-3250): keep pane spawn/release effects daemon-owned, make a
      lost reply plus authorized retry spawn once, and schedule idle client
      expiry in the event loop's shared earliest-deadline calculation.
- [ ] 4.5 GUI: the dock, the `CenterTree` solver generic over its unit, tabs,
      split borders, per-pane attach and local focus. Lands in D4/D5 (THE-3252, THE-3253).
- [x] 4.6 Extend the `render_plan` tests: a layout delta is `Full`; an
      attached, quiet client is `Skip`.

## 5. M3 — sidebar, panel and status from the daemon

- [ ] 5.1 B5: move the model half of `seg.rs`; `Tok::resolve` takes the palette
      and colour depth; painters stay in the host.
      Lane slice: `Tok::resolve_rgb` now resolves selected-palette tokens to
      portable sRGB bytes, and `Tok::resolve` adapts those bytes to termwiz at
      the host painting edge. The regression `token_rgb_resolution_uses_palette_and_ansi16_ramp_bands`
      checks a selected palette slot and the ANSI16 ramp policy. Moving the
      remaining segment/token model out of `thegn-host` is still open.
- [ ] 5.2 B6: move `element/mod.rs` and `statusbar_fit.rs`; hit spans address
      rows and segment ranges.
- [ ] 5.3 B8: view-model DTOs in `thegn-proto` and `vm_project.rs` in the host,
      with a test that every projected field round-trips through serde.
      THE-2563's serialization contract coverage is present in
      `crates/thegn-proto/src/view.rs`:
      `sidebar_and_status_projection_fixtures_round_trip_every_field` covers
      every sidebar and status DTO field,
      `sidebar_and_status_fixtures_ignore_unknown_and_absent_optional_fields`
      covers unknown fields and absent optional fields, and
      `status_accepting_false_round_trips_as_an_explicit_boolean` covers the
      explicit `false` status value. The remaining host `vm_project.rs`
      projection work keeps this OpenSpec task open.
- [ ] 5.4 `TextMeasure` and the build/fit/paint split for the statusbar and one
      panel section, with a test that the cell measure reproduces today's rows
      byte for byte.
  - [x] Statusbar build/fit/paint boundary and terminal row parity.
  - [ ] One panel section build/fit/paint boundary.
- [ ] 5.5 Hydration scope: replace the `panel/scope.rs` statics on the
      hydration path with an explicit scope value; hydration takes `Waker`.
      THE-2553 implements scoped TUI panel hydration and the Waker adapter for
      model/prefetch workers; path-scoped daemon panel integration and separate
      subscription wake-count coverage remain outstanding.
- [ ] 5.6 The view stream: `ViewSnapshot`/`ViewDelta`/`ViewGone`, the
      subscriber-gated publisher in the daemon, `views.subscribe`, `views.get`
      and `views.fetch` catalog rows, `thegn views tail`.
- [ ] 5.7 A test that no publisher, watcher or poller starts with zero view
      subscribers, and an ARM `just bench-soak-daemon` proof with one native
      `views tail` subscriber on sidebar and panel topics; record database
      descriptors, Git subprocesses and settled activity.
- [ ] 5.8 GUI: sidebar tree, panel accordion and sections, masthead and
      statusbar from view topics, virtualised rows, accesskit roles. The native
      sidebar virtualization slice is implemented in
      `gui/thegn-gui/src/view/sidebar.rs` and
      `gui/thegn-gui/src/a11y/from_app.rs`; its acceptance coverage is
      `long_sidebar_virtualization_keeps_keyboard_menu_and_accessibility_reachable`
      in `gui/thegn-gui/src/view/tests.rs` (bounded row windows across a scroll,
      stable selection and daemon-projected data, scrolled-row context target,
      and off-window accessibility focus/activation). Remaining GUI surfaces
      in this task are still outstanding.
- [ ] 5.9 B9: split the remaining zone builders under
      `add-ui-component-contract` phases 2–3; shrink `test/element-ratchet.txt`.

## 6. M4 — actions, palette and keymap

- [ ] 6.1 B4: neutral `KeyChord`; move `sequence.rs`, the keymap and key tables
      to `thegn-ui-core`; the host converts at its one decode site.
- [x] 6.1a Extract prefix advancement, match completion and failed-prefix reset
      into the shared UI-core decoder; route the host and GUI sequence matchers
      through it, with adapter regressions for reserved chords and rebinds.
- [ ] 6.2 R2: zone reducers — sidebar, then panel, bars, overlays.
- [ ] 6.3 R3: add `route` to `ActionSpec`; `ui_core::dispatch` and the host's
      `run_effects`; two shrink-only ratchets (inline arms, `HostOnly` set)
      wired into `test/ratchet.sh`.
- [ ] 6.4 `actions.list` and `actions.invoke` catalog rows; the catalog rows
      identified by the audit in 1.13.
- [ ] 6.5 GUI: command palette, which-key, rebinds from the `config` topic,
      context menus, mouse and touch hit-testing through the element contract.
- [x] 6.6 `docs/help/native-client.md`; update any help page whose actions
      changed. `just help-ratchet-update` only to shrink. Help registry and page
      links are present; static review confirmed this prose-only update claims
      no new actions. Runtime help ratchets were not run in this no-build lane.

## 7. M5 — web product

- [ ] 7.1 Static bundle serving from a configured directory: the config key,
      its example, generated help, env-overlay coverage and ratchets.
- [x] 7.2a Browser/mobile IME composition through the hidden input: preedit,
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
      THE-2544 verifies the frontend-neutral tap, timeout long-press,
      two-finger scrollback and pinch input path with deterministic fixtures.
      THE-4644 scales the touch thresholds by the window's scale factor, maps a
      one-finger drag to scroll and a long press then drag to selection.
      Packaging, device qualification, soft-keyboard accessory keys and
      safe-area insets remain under THE-2494.
      THE-4642 adds the Paste key and the Android system clipboard; the
      emulator check of both directions and the iOS clipboard are still open.
      THE-4746 lays the Android client out inside the system bar, cutout and
      soft keyboard insets; the API 36 emulator screenshot is still open.
      `mobile/README.md` and the `apk-debug` step build `gui/platform/android`
      as the app; the product decision in THE-3164 is still to be confirmed.
- [ ] 8.3 Adaptive layout: one zone at a time on narrow screens.
      THE-2544 verifies touch navigation between the terminal, sidebar and
      panel when the narrow layout shows one zone at a time.
      THE-5337 hides chrome in a short touch window so that the terminal keeps
      its rows, and adds a More key while the masthead is hidden.
- [ ] 8.4 Emulator and simulator smoke test: pair, type, background, resume and
      resnapshot.

## 8a. TUI mode in the native client (owner request 2026-11-18)

- [ ] 8a.1 A full-window "TUI mode" in the desktop and web client: open a
      session running `thegn` against the same daemon and attach to it
      interactively with the client's chrome hidden, so every TUI action is
      available while the native UI reaches parity. Palette action, masthead
      entry and a `#tui` URL switch; one escape chord back to the native UI. (done on parity `cf3435a3d2`; lands in G2).
- [ ] 8a.2 Verify in a real browser against the demo backend: the TUI's
      chords through the key encoder, mouse reporting, resize, truecolour and
      glyph detection, and a clean return when the TUI exits.

## 8b. One API for every interface (owner decision 2026-11-18)

- [ ] 8b.1 Inventory every place the compositor bypasses the control API
      (database, git, forge, filesystem scans, subprocesses), grouped by zone,
      and seed a shrink-only ratchet (`test/api-bypass-ratchet.txt`) wired into
      `test/ratchet.sh` / `just lint` / `just ratchet-update`. (done on parity `cf3435a3d2`; lands in C1).
- [ ] 8b.2 Host the daemon service in-process behind `ControlApi` for
      `[daemon] enabled = false`, so the disabled mode uses the same interface.
- [x] 8b.3a The TUI draws the status modal's session roster from the sessions
      view stream, preserves selection by session id, and removes its direct
      session-list hydration and periodic re-probe.
- [ ] 8b.3b The TUI draws worktrees from the view stream; delete their
      in-process hydration and ratchet lines. - [x] Worktree rows consume complete sidebar snapshots through the normal
      tree rebuild path (THE-2560).
- [ ] 8b.4 Panel sections, bars and remaining zones move to view topics, one
      zone per change, each deleting its ratchet lines.
- [ ] 8b.5 The TUI's layout goes through the daemon-owned session model
      (`SessionOp`), completing `add-runtime-session-split`.
- [ ] 8b.6 Every action dispatches as a `SessionOp` or a catalog capability
      (worklist: `action-routes.md`); add the missing catalog rows.
- [x] 8b.7 `thegn --connect <origin>`: the TUI against a remote daemon over
      TCP with a scoped token; smoke test against an isolated `thegn serve`.
- [ ] 8b.8 Startup budget: first frame from the last published snapshot;
      `just bench` before/after recorded.
- [ ] 8b.9 THE-2505: route `files-drawer`, `yazi`, `drawer-cycle` and
      `drawer-pick` through the daemon-owned session and pane authority; resolve
      configured occupants, enforce effective isolation at launch, preserve
      client-local focus and detach lifetime; verify desktop and concurrent TUI
      attachments against one worktree on macOS.

## 9. Validation

- [ ] 9.3 THE-2501 reconnect delivery: cover typed-input acknowledgement replay
      once, age expiry notices, transient paste and resize, and keyed mutation
      replay/ambiguous outcomes in native and browser paths; verify against an
      isolated daemon and record receipts in the issue handoff.

- [ ] 9.1 At the end of each milestone, run `just ci` once (includes
      `openspec-validate`) plus the milestone's exit test below.
- [ ] 9.2 Exit tests: M0 — `attach-dump` passes the fixture suite and the
      shared crates check on wasm32. M1 — attach, type and resize in a window;
      idle and frame benches pass. M1.5 — the pane renders in a browser and an
      Android emulator. M2 — a split made in the TUI appears in the GUI. M3 —
      `test/gui/remote-view-fixture.sh` presents the selected daemon sidebar
      row, daemon-owned panel file and actual unavailable CI field through the
      native client with a read-only isolated daemon, while checking the GUI's
      disposable profile for local workspace data and databases. The fixture
      and its receipt/profile regressions are implemented; coordinator native
      execution is still required before this milestone is complete. M4 —
      every action id has a route or a ratchet line. M5 and M6 —
      the smoke tests in 7.3 and 8.4.
- [ ] 9.3 THE-2496 native GUI qualification — the native-host operator builds
      and launches the GUI on Apple silicon at `build-host-1` against an isolated
      native daemon. In the issue handoff, record the exact build revision,
      host and isolated-daemon setup, screenshots, and individual pass/fail
      results for pane opening, focus, keyboard and paste, resize, split
      synchronization with the TUI, reconnection and resnapshot, and desktop
      accessibility. Record failures and unresolved cases. This qualification
      remains unverified until the evidence is recorded.

## THE-2516 — native GUI font picker acceptance handoff

The source-level acceptance contract for local font selection, client config
persistence, refreshed cell and decoration metrics, retained pane scrollback
and selections, unavailable saved-family fallback, and visible bundled-font
identification is recorded in the native-client spec above. Reviewed source
commit `5317545c431c5895bb1785850495a36e04c407d9` against parity baseline
`cf3435a3d21d42fa9ddc5f21ab5e24a9187a2f30`; this fix pass adds the startup
fallback regression and immediate bundled catalog publication.

The original `c72cd0257c` handoff left Mac-hosted proof pending. The parity
baseline records successful GUI/shared tests and clippy. It does not record the
macOS cross checks or the pixel suite as passed. The font-picker source
fixtures and the changes in this fix pass were not executed on a Mac;
coordinator verification remains pending for the normal palette path, actual
cell width and height plus layout, retained scrollback and selection, restart
persistence, and the bundled-only fallback. No platform gate is claimed as
passed by this handoff.
