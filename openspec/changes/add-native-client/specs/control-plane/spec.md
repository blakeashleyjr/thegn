# Control Plane

## ADDED Requirements

### Requirement: Observer attach is a read-only authorization boundary

A session attach in observer mode SHALL require only read scope, and the server
MUST reject input, paste and resize messages arriving on an observer attach
with a `no_scope` error rather than applying them. The first refusal on each
WebSocket stream SHALL be audited, and the stream SHALL remain open.
An interactive attach SHALL continue to require write scope. An observer
attach MUST NOT resize the PTY, alter solicited-output activity, replace an
interactive subscription, or hold a relay lease. Observer subscriptions SHALL
use identities isolated from caller-supplied interactive client ids and SHALL
be removed when their response stream closes, including while the session is
quiet.

The HTTP WebSocket attach SHALL begin with its hello frame followed by its
snapshot. The gRPC attach response SHALL begin with its snapshot; gRPC has no
hello frame in its current response contract.

#### Scenario: A read-scoped client observes a session

- **WHEN** a client holding only read scope attaches to a session as an observer
- **THEN** the attach succeeds and the client receives the snapshot and deltas

#### Scenario: An observer tries input, paste or resize

- **WHEN** an observer attach sends input, paste or resize
- **THEN** the server rejects the message, the PTY receives nothing, and the
  session's geometry is unchanged; the first refusal is audited and the stream
  remains open

#### Scenario: An observer response stream closes while the session is quiet

- **WHEN** a gRPC observer's response stream closes without further PTY output
- **THEN** the daemon removes only that observer subscription

#### Scenario: A read-scoped client requests an interactive attach

- **WHEN** a client holding only read scope requests an interactive attach
- **THEN** the attach is refused with the forbidden error

### Requirement: Detach is owned by the connection

A closing attach connection SHALL detach only the subscription that connection
created. When a client reconnects with a client id that is already attached,
the new connection replaces the old subscription, and the old connection's
later close MUST NOT detach the replacement.

#### Scenario: An old socket closes after its replacement attached

- **WHEN** a client reattaches with the same client id and the earlier socket
  closes afterwards
- **THEN** the newer subscription keeps receiving deltas

### Requirement: An attach stream begins with a hello and fails distinctly

The first frame of every attach and view stream SHALL be `Hello`. A client
library MUST treat a stream whose first frame is anything else as a protocol
error, and MUST report transport failure, decode failure and version mismatch
as distinct outcomes that are never presented as an ordinary session exit.
`Hello` SHALL carry a list of supported protocol features that defaults to
empty, so a client can detect an older daemon without a version bump.

#### Scenario: The connection drops mid-stream

- **WHEN** the transport closes without a `SessionExit` frame
- **THEN** the client reports a transport error and may reconnect, and does not
  report that the session exited

#### Scenario: A stale delta arrives after a reconnect

- **WHEN** a client reconnects, receives a fresh snapshot at sequence N, and
  then sees a delta whose sequence is not greater than N
- **THEN** the client discards that delta

#### Scenario: An older daemon lacks a feature

- **WHEN** a client connects to a daemon whose `Hello` does not list a feature
  the client wants
- **THEN** the client disables the dependent behaviour and stays connected

### Requirement: The binary frame contract is published and fixture-tested

The byte layout of every event frame variant SHALL be pinned by checked-in
fixtures that both the daemon's codec tests and the client library decode. The
fixtures MUST include skew cases: an unknown frame tag, a truncated frame, a
stream with no `Hello`, and a delta with a stale sequence.

#### Scenario: A frame variant changes shape

- **WHEN** a change alters the encoded bytes of an existing frame variant
- **THEN** the fixture test fails until the fixtures and the protocol version or
  feature list are updated together

### Requirement: Browser clients authenticate WebSockets with a single-use ticket

The control API SHALL provide a capability that exchanges a valid bearer token
for a single-use, short-lived ticket carrying the token's scopes, and the attach,
event and view WebSocket routes SHALL accept that ticket in the WebSocket
subprotocol. A ticket MUST be rejected after its first use or after it expires,
and a bearer token MUST NOT be accepted in a URL.

#### Scenario: A browser attaches with a ticket

- **WHEN** a browser client mints a ticket over an authenticated HTTP call and
  opens the attach WebSocket presenting it
- **THEN** the attach is authorized with the scopes of the token that minted it

#### Scenario: A ticket is replayed

- **WHEN** a second connection presents a ticket that was already used
- **THEN** the connection is refused with the unauthorized error

### Requirement: The daemon publishes a view model on subscription

The control API SHALL expose a read-scoped view stream that publishes the data a
frontend needs to draw chrome — the session layout, the sidebar tree, panel
sections per worktree, status, pins, and resolved presentation config — as named
topics. Each topic SHALL deliver a snapshot followed by deltas carrying a
revision, and a client whose revision does not match a delta's base revision
MUST resubscribe for a snapshot. Every body MUST fit the wire payload limit;
larger content is paged through a fetch capability.

The daemon MUST run view hydration, file watchers and forge polling for a topic
only while at least one client is subscribed to it. With no view subscriber the
daemon's idle behaviour SHALL be unchanged from a daemon without this feature.

#### Scenario: A client with no repository draws the sidebar

- **WHEN** a paired client on a machine with no checkout and no state database
  subscribes to the `sidebar` topic
- **THEN** it receives a snapshot sufficient to draw the worktree tree and
  receives deltas as worktrees change

#### Scenario: No subscriber means no work

- **WHEN** a daemon has no view subscriber
- **THEN** it starts no hydration task, file watcher or forge poller on behalf
  of the view stream

#### Scenario: Git changes in a live pane refresh subscribed views

- **WHEN** a user commits or checks out a branch in a live pane while the
  sidebar or that worktree's Git panel is subscribed
- **THEN** the daemon publishes the updated Git state and current branch on the
  matching sidebar row without a control API mutation or periodic Git poll

#### Scenario: Git observations are refreshed when watcher coverage resumes

- **WHEN** a worktree loses Git watcher coverage and later regains it
- **THEN** its cached Git observations are discarded before they can answer a
  rebuild, including observations read before a concurrent invalidation

#### Scenario: A client misses a delta

- **WHEN** a delta's base revision differs from the client's current revision
- **THEN** the client resubscribes and replaces its state from the new snapshot

#### Scenario: A client meets an unknown topic or field

- **WHEN** a newer daemon publishes a topic, enum variant or field an older
  client does not know
- **THEN** the client ignores it or degrades that zone, and stays connected

### Requirement: Presentation state stays with each client

View topics SHALL carry shared state only. Per-client presentation state —
zone focus, list selection, scroll position, filter text, the open panel
section, zone widths, overlays, terminal selection and scrollback position —
MUST NOT be published to other clients or stored by the daemon as session
state. Each client SHALL hold its own focus, zoom, shown group and tab, active pane,
list selection, scroll position and filter text; focus and tab selection MUST
NOT be synchronized through the daemon.

#### Scenario: Two clients look at different tabs

- **WHEN** a phone client and a desktop client are attached to one session and
  the phone switches its shown tab
- **THEN** the desktop client's active tab does not change

### Requirement: Terminal geometry has one writer

When several clients attach to one session interactively, the PTY size SHALL be
set by the most recent interactive client to resize it. Other clients MUST
render the grid at the PTY's size within their own pane area rather than
resizing it back.

#### Scenario: A smaller client attaches second

- **WHEN** a phone attaches interactively to a session already shown in a large
  desktop window and resizes the PTY to its own size
- **THEN** the desktop client keeps rendering the grid at the new size and does
  not issue a competing resize until its user interacts with that pane

### Requirement: Every interface uses the same control API

The terminal UI, the graphical client, the web client and the CLI SHALL read
state and perform actions only through the control API and its streams, with
the same calls locally and remotely. A frontend MUST NOT open the state
database, run git, call a forge or issue provider, or spawn a process on its own
behalf. When the daemon is disabled, the same service SHALL be hosted in-process
and reached through the same interface, so that no frontend has a second data
path. The terminal UI SHALL be able to run against a remote daemon over TCP
with a scoped token, using the calls it makes locally. Compositor code that
still bypasses the API SHALL be listed in a shrink-only allowlist.

#### Scenario: The terminal UI runs against a remote daemon

- **WHEN** a user starts the terminal UI with a remote origin and a valid token
- **THEN** it draws the same zones and performs the same actions as against a
  local daemon, using only control API calls and streams

#### Scenario: A new direct database read is added to the compositor

- **WHEN** a change adds a database, git or forge call to compositor code
  outside the service implementation
- **THEN** the ratchet fails and points at the control API

#### Scenario: The daemon is disabled

- **WHEN** the terminal UI runs with the daemon disabled
- **THEN** it reaches the same service through the same interface in-process,
  and behaves as it does with a daemon

#### Scenario: Two interfaces show the same worktree

- **WHEN** the terminal UI and the graphical client show the same worktree's
  panel
- **THEN** both render the same published view at the same revision

### Requirement: The service owns the shares and forwards it starts

A share started with `shares.start` and a forward added with `forwards.add`
SHALL be supervised by the service, not by the client that asked. Closing every
client SHALL leave them running, and a daemon that supervises one SHALL NOT
idle-exit. `shares.start` and `forwards.add` SHALL require admin scope;
`shares.stop` and `forwards.remove` SHALL require write scope; a Lead-confined
caller SHALL be refused all four. The verbs SHALL act only on what the service
supervises: `shares.start` SHALL refuse a port that already has a record the
service does not supervise, and `shares.stop` SHALL leave such a record alone.
A share row the service brings up SHALL name the service process as its owner,
so that a terminal UI's restore does not start a second tunnel for it. The
`shares` topic SHALL list a service share from the moment it starts, with its
state, provider and whether the service owns it.

#### Scenario: Every client disconnects

- **WHEN** a client starts a share through `shares.start`, the share comes up,
  and every client then disconnects
- **THEN** the tunnel keeps running, its row stays `up` with the service as
  owner, and the daemon does not idle-exit

#### Scenario: The port belongs to another owner

- **WHEN** `shares.start` names a port whose share row was written by a
  terminal UI or by `thegn share start`
- **THEN** the call is refused with `conflict`, nothing is started and the row
  is unchanged

#### Scenario: The service stops

- **WHEN** a daemon supervising an `up` share shuts down
- **THEN** it stops the tunnel client and removes its forward rows, and the
  share row stays recorded so the next owner's restore brings it back

### Requirement: Plugin status segments are published as a view topic

The service SHALL own the resident plugin runtime and publish a `plugins`
topic (`plugins.v1`) carrying the runtime's per-plugin counters and status-bar
segments in drawing order. The runtime SHALL start from service configuration,
continue while UI clients disconnect, and stop only with service shutdown or a
service configuration restart. It SHALL publish segments in the same bounded
snapshot as counters; the snapshot SHALL stay within its byte bound by
dropping segments before counters. The topic SHALL report whether the
publishing runtime is live and SHALL carry no segments once it is not. The
topic SHALL be user-level, its body SHALL NOT change with the runtime's
heartbeat alone, and its filesystem watcher SHALL exist only while at least
one topic subscriber is attached.

#### Scenario: A plugin updates its status-bar segment

- **WHEN** a resident plugin changes its status-bar text while a client holds
  the `plugins` topic
- **THEN** the client receives a new body with that segment's text

#### Scenario: Plugins start before any UI attaches

- **WHEN** the daemon starts with a resident plugin configured and no UI has
  subscribed to `plugins`
- **THEN** the service starts the plugin, publishes its status segment, and
  continues to publish segment changes after all UI clients disconnect

#### Scenario: The service shuts down

- **WHEN** the service shuts down
- **THEN** the topic reports `live: false`, keeps the last counters and carries
  no segments

#### Scenario: A remote token has no topic grant

- **WHEN** a paired device without `--allow-topic plugins` asks for the topic
- **THEN** it is refused with `forbidden_topic`
