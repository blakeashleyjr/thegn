# Runtime session split (the compositor loop stops owning the session)

## Summary

thegn's pane **daemon** already owns the PTYs, so center panes survive a UI exit
and warm-reattach at next launch (tmux semantics, on by default). But the
**structural session model** — the pane-tree layout and groups/tabs — still lives
as locals inside the compositor's event loop (`run.rs`); focus, zoom and shown
group/tab selection are client-local presentation state. The loop _is_ the
session owner; a second UI cannot attach to a running local session's layout,
and the loop cannot run headless. Competitor "herdr" makes the runtime the owner
and every UI (TUI, CLI, SSH) a client: work survives _every_ client closing, and
many clients can attach to one live session at once.

This change moves session ownership behind a seam so the daemon can own it and
the compositor becomes a renderer, delivered in independently-shippable phases
that each keep the render-decision invariants and the ~0%-idle contract green:

1. **`SessionHandle` seam.** A trait covering the loop's structural mutations
   (split/close/add-tab/open-pane, plus `snapshot()`/`subscribe()`). Focus, zoom
   and shown group/tab selection stay local. A `LocalSession` impl wraps today's
   in-loop `Session` behavior-identically; `run.rs`'s ~30 structural-mutation
   sites route through the handle. No semantic change — pure seam.
2. **Semantic session protocol.** The daemon streams a _model_, not a
   framebuffer — each client composes chrome at its own geometry — through the
   `session.model` read verb, the `session/{id}` view topic, the `session.apply`
   write verb (epoch- and revision-checked, deduped by client op id) and
   `attach_session`. `sessions.layout` becomes a projection of the model, and
   `sessions.layout_update` stays for one release.
3. **`RemoteSession`.** A socket-backed `SessionHandle` that sends structural
   mutations through `session.apply`; focus, zoom and shown group/tab selection
   stay local. Its relay task turns layout deltas into loop wakeups (waker pulse
   - chrome damage → a full frame — the sanctioned repaint path). Session
     persistence becomes daemon-owned (single writer; the DB stays a cache).
4. **Whole-session attach + headless owner.** `attach_session`/`detach_session`
   as an atomic unit over per-session-group relay leases; `RemoteSession` becomes
   the default so the daemon owns the session with zero clients attached and the
   compositor loop is a pure client.

## Impact

- Roadmap: `tasks.md` **Group (runtime/client split)** — the keystone joining the
  AI-free shell to the client-agnostic runtime.
- Spec: `control-plane` — ADDED session-model + `session.apply` layout ops +
  whole-session attach.
  `event-loop` — MODIFIED loop-ownership requirement (delegates via `SessionHandle`).
- Code: new `crates/thegn-host/src/session_handle.rs` (`SessionHandle` +
  `LocalSession`/`RemoteSession`); `control_wire::EventFrame` variants
  and the `session.model`/`session.apply` verbs plus the `session/{id}` topic;
  the daemon model bound to `LayoutBinding` in
  `crates/thegn-core/src/shared_layout.rs`; `daemon/service.rs` session-model owner;
  `session.rs` single-writer persist; `run.rs` structural-mutation sites routed
  through the handle. `render_plan` invariant tests extended (delta-induced Full,
  attached-quiet Skip).

## Rationale

The seam is drawn at the per-pane vt100 emulator grid, not the loop: the client
keeps emulation + the damage-region compositor local, so a daemon-backed pane
tick stays a one-rect `Incremental` frame — the exact work-shape the CI render
tests lock. Streaming a _semantic model_ (not pixels) is what lets a phone, an
80×24 SSH client and a 4K terminal each render their own chrome from one session,
and keeps the 0%-idle contract client-local. The additive agent-driving verbs
(`wait`/`split`, local `thegn attach`, per-pane agent state) already shipped; this
change generalizes the daemon's existing PTY persistence to the _whole session_.

## Non-goals

- **Moving emulation server-side.** The per-pane vt100 grid stays client-side;
  moving it would push a full-screen diff per pane tick across the socket and
  break the render invariants.
- **A new transport.** Reuses the existing HTTP/WS control plane + unix socket;
  no new IPC.
- **Shared focus.** Focus, zoom and the shown tab stay per client; only the
  binding's owner applies structural ops, guarded by epoch and revision.
