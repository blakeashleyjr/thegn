# Design

## The decoupling boundary — draw the line at the emulator grid, not the loop

**Stays client-side:** termwiz `BufferedTerminal`/`Surface`/`TerminalWaker`,
`poll_input`, input decoding, terminal caps, the damage-region compositor +
`render_plan::plan`, and **the per-pane vt100 emulator grid** (`emulator.rs`).
This is the load-bearing decision: the client keeps applying pane bytes into a
local grid and composing from it, so a daemon-backed pane tick is
indistinguishable from a local PTY tick (`PaneIo::Stream` already works this way)
and stays a one-rect `Incremental` frame — the work-shape the CI render tests
lock.

**Moves into the daemon:** the structural session model (`Session`/`WorktreeGroup`/`Tab`/`CenterTree` — groups, tabs and pane trees), pane→session-id ownership,
whole-session activity/lease state, and `Session::persist`/`resurrect`
(single-writer; the DB stays a cache, git stays the source of truth). Focus, zoom
and shown group/tab selection remain local presentation state.

**Per-client even after the split:** chrome is _rendered_ client-side from the
streamed model + local view state, so different-sized clients render different
chrome from one session. Focus, zoom, shown group/tab, cursor, selection and
scroll are local.

## Protocol — stream a semantic model, not a framebuffer

Streaming a composed framebuffer would push a whole-screen diff per daemon-side
pane tick and force one geometry — breaking both the render invariants and
multi-geometry clients. Instead the daemon publishes a semantic model and
deltas; pane bytes keep riding the existing per-session `attach` streams.

The protocol is fixed by the GUI catch-up programme (epic THE-3198, slices
D1-D6; the programme's own change is `add-native-client`):

- **Binding.** The daemon holds one `SessionModel` per session, bound to main's
  authenticated `LayoutBinding` (owner, epoch) from
  `crates/thegn-core/src/shared_layout.rs`. `sessions.layout` becomes a read
  projection of that model (D2a).
- **Read and stream.** `session.model` returns a snapshot with its revision; the
  view topic `session/{id}` streams deltas. A daemon-enabled TUI seeds the model
  and publishes it until the daemon owns it outright (D2b).
- **Write.** The new batch RPC envelope for `session.apply` names `session_id`,
  carries `expected_epoch`, `base_rev`, an ordered `SessionOp` list and a client
  op id, and replies `Ack`, `Delta` or `NeedsSnapshot`. This is distinct from
  parity's single-op `OpRequest` and `Reply` (`Ack`/`Delta`); `NeedsSnapshot`
  belongs to parity's `DeltaError`, so the batch envelope must define its own
  stale-revision outcome. The daemon checks `expected_epoch` against the current
  binding and dedupes authorized operations by client op id. The daemon
  advertises `session.ops.v1` and `session.ops.rearrange.v1` in its daemon-to-client
  `Hello.features`; the client checks these features before sending matching
  operations, so no client capability signal is needed. After fetching a fresh
  snapshot, a client passes it to
  `Replica::resync(&mut self, snapshot: Resync)` if it cannot decode a delta (D3a).
- **Reducer.** One shared pure reducer,
  `SessionModel::apply(&mut self, op: &SessionOp)`, runs in the daemon; the
  `SessionOp` vocabulary and reducer land through the shared UI-core work. The
  parity branch's `crates/thegn-ui-core/src/session/op.rs` has single-op
  `OpRequest` and `Reply` types; the new batch RPC envelope wraps ordered ops
  and defines its own response variants. Main's host-local `SessionOp`
  (`crates/thegn-host/src/session.rs`, task 1.4) is the seam the TUI routes
  through until then.
- **Effects.** Pane spawn and release are daemon-only effects of an applied op,
  so a lost reply followed by a retry spawns once. Idle client expiry is a
  deadline in the event loop's shared earliest-deadline calculation, not a
  detached sleeper (D3b).
- **Authority.** Only the pairing that owns the binding may apply; observers
  never mutate. Focus, zoom and the shown group/tab are per-client presentation state and
  never cross the wire.
- **Compatibility.** `sessions.layout_update` stays for one release after
  `session.apply` lands and is removed in D6.

## Carving `run.rs` without a rewrite

The loop reads/writes `session`/`panes` as locals. A `SessionHandle` trait
captures only the ~30 _structural_ mutations; focus, zoom and shown group/tab
selection stay local. A `LocalSession` shim wraps the existing `Session` +
`center.rs` mutators (Phase 1 is behavior-identical, so
`just ci` stays green with no semantic change). The socket-backed `RemoteSession`
is a later drop-in the loop can't distinguish. The loop's thousands of lines that
_read_ `session.active_tab().center` are untouched; only the mutation call sites
are redirected.

## Risks and mitigations

- **0%-idle across the socket:** the relay task pulses the client waker _only_ on
  real damage-producing frames (pane bytes, `session/{id}` deltas);
  heartbeat/lease frames are dropped — the discipline
  `daemon/client.rs::adapt` already follows. CI test: attached-but-quiet remote
  session ⇒ Skip on a spurious wake.
- **Multi-client focus fights:** focus is per client. Only structural ops go
  through `session.apply`; each client keeps its own focus, zoom and shown tab,
  so two clients never fight over them.
- **Read-only main checkout:** unchanged — git already routes through the
  daemon's `GitBackend` seam; moving layout server-side doesn't touch it.
- **DB double-writer:** persistence becomes single-writer (the daemon persists;
  clients stop calling `Session::persist`); the `resurrect` tiered-ordering logic
  moves call site, not logic.
- **Loop blocking on RPC:** `SessionHandle` mutations are fire-and-forget onto
  the relay task with results landing as frames + waker pulse (the
  `enqueue_git_op` pattern); the loop never awaits a socket inline.

## What already shipped (context)

The additive agent-driving surface this generalizes is already in place: local
`thegn attach`, the `wait`/`split` control verbs, per-pane semantic agent-state
core, and the in-app diff viewer. The pane daemon is already the default
(`[daemon] enabled = true`), so center panes already survive UI exit and
warm-reattach at next launch. This change makes the structural session model daemon-owned while focus, zoom
and shown group/tab remain local, so live multi-client attach and a headless
owner become possible.
