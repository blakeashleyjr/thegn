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

The control API SHALL expose `session.model` (snapshot), `session.apply` (an
ordered batch of structural operations), and the view topic `session/{id}` (a
delta stream). A `session.apply` request MUST identify its target `session_id`,
carry `expected_epoch`, `base_rev`, an ordered operation list and a client
operation id. The daemon MUST authenticate the caller as the current owner of
the target session's shared-layout binding and MUST compare `expected_epoch`
with that binding's current epoch before accepting the request. A request from
the same authenticated owner with an epoch from a replaced binding MUST be
rejected.

The batch RPC envelope MUST define its own response with `Ack`, `Delta` and
`NeedsSnapshot` outcomes; it is not parity's single-operation `OpRequest` and
`Reply` pair. In parity, `Reply` has `Ack` and `Delta`, while `NeedsSnapshot`
belongs to `DeltaError`. For a new operation, if `base_rev` is older than the
current model revision, the daemon MUST reply `NeedsSnapshot` and apply nothing.
For an authorized replay of an already accepted operation id, the daemon MUST
return that operation's original outcome even if its `base_rev` has since become
stale. The daemon MUST apply an accepted operation at most once.

The daemon MUST advertise supported operation vocabularies, including
`session.ops.v1` and `session.ops.rearrange.v1` when supported, in its
`Hello.features`. `Hello` is daemon-to-client; the client MUST check the
advertised features before sending operations from those vocabularies. If the
daemon does not advertise rearrangement support, it MUST refuse rearrangement
operations. No client capability signal is required. A pairing that does not
own the session's current binding MUST be refused, and observer clients MUST
NOT mutate layout. Pane spawn and release effects MUST run only in the daemon,
so an authorized retry whose reply was lost spawns each pane once. A structural
layout change MUST map to a full chrome repaint on each client, and an idle
layout stream MUST NOT wake an idle client. `sessions.layout_update` MUST remain
available for one release after `session.apply` lands.

The HTTP/WS control surface SHALL scope semantic model access per session:
`session.model` reads a snapshot, `session.apply_layout` applies an ordered
revision-fenced operation batch, and `session.subscribe_layout` streams the
initial model followed by matching `LayoutDelta` and `FocusChanged` frames.
These frames SHALL remain outside the generic observer-kind vocabulary so the
THE-105 shared-roster bootstrap and filter contract remains unchanged.

#### Scenario: A split in one client appears in another

- **WHEN** an interactive client that owns the current binding calls
  `session.apply` to split a pane with the current epoch and revision
- **THEN** the daemon applies it, publishes a delta on `session/{id}`, and every
  attached client repaints its chrome to show the new split

#### Scenario: A new operation with a stale base revision needs a snapshot

- **WHEN** a client calls `session.apply` with a new operation id and a
  `base_rev` older than the daemon's current revision
- **THEN** the daemon replies `NeedsSnapshot`, applies nothing, and the client
  re-reads `session.model` before retrying

#### Scenario: An authorized replay returns its original outcome

- **WHEN** the current binding owner replays an already accepted operation id
  with the same request after the model revision has advanced
- **THEN** the daemon returns the original outcome without applying the
  operation again, even though that request's `base_rev` is stale

#### Scenario: A replaced binding rejects its old epoch

- **WHEN** the same authenticated owner sends `session.apply` for the target
  session using an `expected_epoch` from a binding that has been replaced
- **THEN** the daemon rejects the request and leaves the current layout
  unchanged

#### Scenario: A pairing that does not own the binding is refused

- **WHEN** a pairing that is not the target session's authenticated binding
  owner calls `session.apply`
- **THEN** the daemon refuses it and the layout is unchanged

#### Scenario: An observer cannot mutate layout

- **WHEN** an observer client attempts `session.apply`
- **THEN** the daemon rejects it and the layout is unchanged

#### Scenario: The client checks the daemon's rearrangement advertisement

- **WHEN** the daemon's `Hello.features` does not include
  `session.ops.rearrange.v1`
- **THEN** the client does not send rearrangement operations

#### Scenario: The daemon refuses an unsupported rearrangement operation

- **WHEN** the daemon receives a rearrangement operation it did not advertise
  in `Hello.features`
- **THEN** it refuses the operation and the layout is unchanged

#### Scenario: A lost reply and an authorized retry spawn one pane

- **WHEN** a current binding owner's `session.apply` adds a pane, the reply is
  lost, and the owner retries with the same client operation id
- **THEN** the daemon spawns exactly one pane process for that operation and
  returns the original outcome

#### Scenario: An idle layout stream does not wake an idle client

- **WHEN** a client is attached but no layout or pane activity occurs
- **THEN** no frame is delivered that wakes the client's render loop (it stays at
  the 0%-idle Skip decision)

### Requirement: Whole-session attach and detach as a unit

The control API SHALL let a client attach to, and detach from, an entire session
as one unit — all panes and structural layout — via `attach_session` and `detach_session`.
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
