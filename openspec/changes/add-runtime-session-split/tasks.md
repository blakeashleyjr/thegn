# Tasks

Each phase is independently shippable and MUST keep `just ci` green — in
particular the `render_plan::plan` invariant tests and the ~0%-idle contract.

Delivery: slices D1-D6 of the GUI catch-up programme (epic THE-3198), listed
in `add-native-client` tasks §0, with security review S2 (THE-3251) gating the
D wave. D1 (THE-3246) is the precursor slice.

## Phase 1 — `SessionHandle` seam (pure refactor, no behavior change)

- [ ] 1.1 Add `crates/thegn-host/src/session_handle.rs`: `SessionHandle` trait
      (`split`/`close_pane`/`focus`/`focus_move`/`add_tab`/`close_tab`/
      `switch_group`/`switch_tab`/`open_pane`, `snapshot() -> SessionModel`,
      `subscribe()`), plus a `LocalSession` impl wrapping today's `Session` +
      `center.rs` mutators, behavior-identical.
- [ ] 1.2 Route `run.rs`'s ~30 structural-mutation `Action::*` sites through the
      handle; pane _bytes_ stay on the existing `PaneEvent → emulator → dirty_panes`
      path (never through the handle).
- [ ] 1.3 Verify `render_plan` invariant tests unchanged; add a test that a
      handle-routed split still yields a Full frame.
- [x] 1.4 Route TUI split dispatch and stack-member focus through typed
      `SessionOp` variants in the host session model. This is a narrow
      migration seam; the `SessionHandle` extraction and GUI/daemon adapters
      remain in follow-up tasks.

## Phase 2 — Semantic session protocol

- [ ] 2.1 Daemon `SessionModel` per session bound to `LayoutBinding`;
      `session.model` read verb and the `session/{id}` delta topic;
      `sessions.layout` becomes a projection of the model; extend every
      exhaustive frame match (adapters). Lands in D2a (THE-3247).
- [ ] 2.2 `session.apply` (`expected_epoch`, `base_rev`, op list, client op
      id → `Ack`/`Delta`/`NeedsSnapshot`, deduped) and `attach_session`; HTTP
      routes + `Verb`s + scopes + exhaustiveness test; `sessions.layout_update`
      kept one release. Lands in D3a (THE-3249).
- [ ] 2.3 Client + CLI plumbing for the new verbs.

## Phase 3 — `RemoteSession` (daemon owns layout/focus/persist)

- [ ] 3.1 Daemon owns a `SessionModel` per session (`daemon/service.rs`),
      applying `session.apply` and publishing deltas on `session/{id}`; a
      daemon-enabled TUI seeds and publishes its model until then. Lands in
      D2a (THE-3247) and D2b (THE-3248).
- [ ] 3.2 `RemoteSession: SessionHandle` in the host: mutations become
      `session.apply` RPCs; a relay task turns deltas into loop wakeups (waker +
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
- [ ] 4.2 Flip the default `SessionHandle` to `RemoteSession`; the daemon owns
      the session with zero clients; the compositor loop is a pure client.
      Lands in D4 (THE-3252) and D5 (THE-3253).
- [ ] 4.3 Focus, zoom and the shown tab stay per client; only the binding's
      owner applies structural ops, guarded by epoch and revision.

- [ ] 4.4 Remove `sessions.layout_update` one release after `session.apply`.
      Lands in D6 (THE-3256).

## Validation

- [ ] Run `just ci` (pre-PR gate) after each shippable phase.
- [ ] Manual: `just start name=dev`, split/close/focus with the local handle;
      then attach a second client and confirm a split in one shows in the other;
      quit every client and confirm panes keep running and reattach whole.
