# Control Plane

## ADDED Requirements

### Requirement: Daemon owns the session model

The daemon SHALL own the session model — the worktree groups, tabs, and each
tab's pane tree with its per-leaf session ids — for each state dir, so the model
survives with zero clients attached. The model MUST be bound to the authenticated
shared-layout binding (`LayoutBinding` owner and epoch in
`crates/thegn-core/src/shared_layout.rs`), and `sessions.layout` MUST be a read
projection of that model rather than a second store. Focus, zoom and the shown
tab are presentation state and MUST stay with each client; the daemon MUST NOT
own them. The model MUST be a semantic structure (not a composed framebuffer):
clients render their own chrome from it at their own geometry. All model
mutation MUST stay off the render loop, preserving the ~0%-idle contract.

#### Scenario: The session model outlives every client

- **WHEN** every UI client of a running daemon detaches
- **THEN** the daemon retains the session model (groups, tabs, pane trees) and a
  later client that attaches sees the same layout, not a fresh one

#### Scenario: The daemon streams a model, not pixels

- **WHEN** a client attaches to the session
- **THEN** the daemon sends a semantic `SessionModel` (worktree groups, tabs, each
  tab's pane tree + per-leaf session id), and the client composes its chrome
  locally against its own row/column geometry

#### Scenario: The layout read verb is a projection of the model

- **WHEN** a client reads `sessions.layout` for a bound session
- **THEN** the reply is derived from the daemon's session model for that binding,
  and a mutation applied through `session.apply` is visible in it

### Requirement: Clients apply layout operations over the control API

The control API SHALL expose layout operations — `session.model` (snapshot),
`session.apply` (an ordered list of structural operations), and the view topic
`session/{id}` (a delta stream) — so a client drives the shared layout without
owning it. A `session.apply` request MUST carry the binding's `expected_epoch`,
the `base_rev` it was built against, the operation list, and a client operation
id, and the daemon MUST reply with exactly one of `Ack`, `Delta` or
`NeedsSnapshot`. The daemon MUST apply a replayed client operation id at most
once. A pairing that does not own the session's binding MUST be refused, and
observer clients MUST NOT mutate layout. Rearrangement operations MUST be refused
unless the client advertised `session.ops.rearrange.v1` in `Hello.features`.
Pane spawn and release effects MUST run only in the daemon, so a retried request
whose reply was lost spawns each pane once. A layout change MUST map to a full
chrome repaint on each client (the sanctioned repaint path), and an idle layout
stream MUST NOT wake an idle client. `sessions.layout_update` MUST remain
available for one release after `session.apply` lands.

#### Scenario: A split in one client appears in another

- **WHEN** an interactive client that owns the binding calls `session.apply` to
  split a pane
- **THEN** the daemon applies it, publishes a delta on `session/{id}`, and every
  attached client repaints its chrome to show the new split

#### Scenario: A stale base revision needs a snapshot

- **WHEN** a client calls `session.apply` with a `base_rev` older than the
  daemon's current revision
- **THEN** the daemon replies `NeedsSnapshot`, applies nothing, and the client
  re-reads `session.model` before retrying

#### Scenario: A replayed client operation id applies once

- **WHEN** a client sends the same `session.apply` request, with the same client
  operation id, twice
- **THEN** the daemon applies the operations once and answers the replay with the
  original outcome

#### Scenario: A pairing that does not own the binding is refused

- **WHEN** a pairing that is not the binding's authenticated owner calls
  `session.apply`
- **THEN** the daemon refuses it and the layout is unchanged

#### Scenario: An observer cannot mutate layout

- **WHEN** an observer client attempts `session.apply`
- **THEN** the daemon rejects it and the layout is unchanged

#### Scenario: Rearrange operations need the rearrange feature

- **WHEN** a client that did not advertise `session.ops.rearrange.v1` sends a
  rearrangement operation in `session.apply`
- **THEN** the daemon refuses the request and the layout is unchanged

#### Scenario: A lost reply and a retry spawn one pane

- **WHEN** a client's `session.apply` adds a pane, the reply is lost, and the
  client retries with the same client operation id
- **THEN** the daemon spawns exactly one pane process for that operation

#### Scenario: An idle layout stream does not wake an idle client

- **WHEN** a client is attached but no layout or pane activity occurs
- **THEN** no frame is delivered that wakes the client's render loop (it stays at
  the 0%-idle Skip decision)

### Requirement: Whole-session attach and detach as a unit

The control API SHALL let a client attach to, and detach from, an entire session
as one unit — all panes and layout — via `attach_session` and `detach_session`.
`attach_session` MUST return the `SessionModel` and establish the per-leaf pane
streams in one call. `detach_session` MUST keep the whole session warm under a
per-session-group relay lease, so the work continues with no client attached and
any later client reattaches the same unit.

#### Scenario: Reattaching restores the whole session

- **WHEN** a client detaches a session and later a client calls `attach_session`
- **THEN** the returned model reproduces the prior groups, tabs and pane trees,
  and every pane reattaches with its scrollback

#### Scenario: Each client keeps its own focus

- **WHEN** two interactive clients are attached to one session and one moves focus
  or switches the shown tab
- **THEN** the other client's focus and shown tab are unchanged, and no focus
  change is published on `session/{id}`
