# Tasks

Each phase is independently shippable and MUST keep `just ci` green — in
particular the `render_plan::plan` invariant tests and the ~0%-idle contract.

Delivery: slices D1-D6 of the GUI catch-up programme (epic THE-3198), listed
in `add-native-client` tasks §0, with security review S2 (THE-3251) gating the
D wave. D1 (THE-3246) is the precursor slice.

## Phase 1 — `SessionHandle` seam (pure refactor, no behavior change)

- [x] 1.1 Add `crates/thegn-host/src/session_handle.rs`: `SessionHandle` trait
      (`split`/`close_pane`/`add_tab`/`close_tab`/`open_pane`,
      `snapshot() -> SessionModel`, `subscribe()`), plus a `LocalSession` impl wrapping today's `Session` +
      `center.rs` mutators, behavior-identical. Landed by THE-111;
      `subscribe()` is deferred to Phase 2, where a daemon subscription first
      consumes it.
- [x] 1.2 Route `run.rs`'s ~30 structural-mutation `Action::*` sites through the
      handle; keep focus, zoom and shown group/tab selection local; pane _bytes_
      stay on the existing `PaneEvent → emulator → dirty_panes` path (never
      through the handle). Finished by THE-3246 (click focus, move pane to
      adjacent tab, new tab, promote pin); the remaining free helpers that take
      `&mut Session` are pinned in `test/session-structural-ratchet.txt`.
- [x] 1.3 Verify `render_plan` invariant tests unchanged; add a test that a
      handle-routed split still yields a Full frame
      (`session_handle::tests::handle_routed_split_plans_a_full_frame`).
- [x] 1.5 Add a shrink-only per-file count ratchet on direct structural session
      mutation outside the handle
      (`session_structural_ratchet_tests.rs`, `test/session-structural-ratchet.txt`).
- [x] 1.4 Route TUI split dispatch and stack-member focus through typed
      host-local `SessionOp` variants. The focus variant remains local and is
      never sent through `session.apply`. This is a narrow migration seam; the `SessionHandle` extraction and GUI/daemon adapters
      remain in follow-up tasks.

## Phase 2 — Semantic session protocol

- [ ] 2.1 Daemon `SessionModel` per session bound to `LayoutBinding`;
      `session.model` read verb; `sessions.layout` becomes a projection of the
      model. Lands in D2a (THE-3247).
- [ ] 2.2 `session/{id}` view topic; daemon-enabled TUI seeds and publishes
      its model until the daemon owns it. Lands in D2b (THE-3248).
- [ ] 2.3 `session.apply` batch RPC (`session_id`, `expected_epoch`, `base_rev`,
      ordered operations, client op id; `Ack`/`Delta`/`NeedsSnapshot`); HTTP
      routes + `Verb`s + scopes; retain `sessions.layout_update` for one
      release. Lands in D3a (THE-3249).
- [ ] 2.4 Client + CLI plumbing for the new verbs and advertised daemon features.

## Phase 3 — `RemoteSession` (daemon owns structural state/persist)

- [ ] 3.1 Daemon owns the structural `SessionModel` per session (`daemon/service.rs`),
      applying `session.apply` and publishing deltas on `session/{id}`. Focus,
      zoom and shown group/tab remain client-local.
- [ ] 3.2 `RemoteSession: SessionHandle` in the host: mutations become
      `session.apply` RPCs for structural changes only; focus, zoom and shown
      group/tab selection remain local. Local `FocusPane` is never sent over
      the wire. A relay task turns deltas into loop wakeups (waker +
      chrome damage → Full). Filter heartbeat/lease frames so a quiet stream
      never wakes an idle client. Lands in D4 (THE-3252).
- [ ] 3.3 Move `session.rs` `persist`/`resurrect` behind the daemon (single
      writer; DB stays a cache); clients stop writing layout to SQLite. Pane
      spawn/release are daemon-only effects; a lost reply + retry spawns once.
      Lands in D3b (THE-3250).
- [ ] 3.4 Tests: delta-induced repaint is Full; idle layout stream is Skip
      (extend `idle_attached_daemon_wake_skips`).

## Phase 4 — Whole-session attach + headless owner

- [ ] 4.1 `attach_session`/`detach_session` verbs; extend the relay lease
      machinery (`daemon/mod.rs::lease_loop`) from per-PTY to per-session-group.
      Lands in D4 (THE-3252).
- [ ] 4.2 Flip the default `SessionHandle` to `RemoteSession`; the daemon owns
      the session with zero clients; the compositor loop is a pure client.
      Lands in D4 (THE-3252) and D5 (THE-3253).
- [ ] 4.3 Focus, zoom and shown group/tab selection stay per client; only the
      binding owner applies structural operations, guarded by current epoch and
      revision. Lands in D4/D5 (THE-3252, THE-3253).

- [ ] 4.4 Remove `sessions.layout_update` one release after `session.apply`.
      Lands in D6 (THE-3256).

## Validation

- [ ] Run `just ci` (pre-PR gate) after each shippable phase.
- [ ] Manual: `just start name=dev`, split/close/focus with the local handle;
      then attach a second client and confirm a split in one shows in the other;
      quit every client and confirm panes keep running and reattach whole.
