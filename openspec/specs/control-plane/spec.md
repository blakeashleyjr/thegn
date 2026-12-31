# Control Plane

## Purpose

The control plane lets a headless daemon own the compositor's PTYs and emulator
state so panes survive UI clients detaching, and exposes a scoped-token control
API (HTTP plus an SSE/WebSocket event feed) that CLI verbs, thin clients,
and a mobile companion use to drive, monitor, and reattach to a running
instance. All daemon and API work stays off the render loop, preserving the
~0%-idle contract, and pairing/serve mode plus persistent relay leases keep
remote sessions warm across disconnects.

## Requirements

### Requirement: Voice worker startup failures reach the parent as failures

The native voice worker SHALL emit a bounded `Failed` protocol event when its
startup request is missing, malformed, or disables voice. Startup diagnostics
SHALL NOT include request values, which may contain credentials. The parent
SHALL surface the failure reason through its existing voice session failure
path rather than reporting that the worker exited without a final transcript.

#### Scenario: The voice worker receives an invalid startup request

- **WHEN** the worker cannot decode its request or the request disables voice
- **THEN** it emits a credential-free `Failed` event and the parent reports the
  failure through the voice session status

### Requirement: Zone assignment picker reports every omitted zone

The zone assignment picker SHALL show the true number of zones omitted by its
visible row cap, including zones beyond any hydration display limit. The count
SHALL include only eligible zones after excluding the reserved `-` name used
to unassign a workspace.

#### Scenario: The zone catalog contains more than sixty-four zones

- **WHEN** the picker displays its capped zone list
- **THEN** the `+N more` row counts every zone that is not displayed

### Requirement: HTTP session IDs stay within one URL path segment

The typed HTTP control client SHALL percent-encode a session ID as one path
segment for session-scoped requests. It SHALL refuse an empty ID and the exact
dot-segment IDs `.` and `..` locally, because HTTP stacks may normalize those
segments even when percent-encoded.

#### Scenario: A session ID contains path or query delimiters

- **WHEN** a session-scoped HTTP request uses an ID containing `/`, `?`, `#`,
  or `%`
- **THEN** the client sends that ID as one encoded path segment and preserves
  the verb's intended endpoint

#### Scenario: A session ID is empty or an exact dot segment

- **WHEN** a session-scoped HTTP request uses an empty ID, `.` or `..`
- **THEN** the client refuses locally without sending a request

### Requirement: Client-side surface placement is explicit and pure

The client configuration SHALL declare an optional `host_label` string,
defaulting to empty, and `report_presence`, defaulting to `true`. Setting
`report_presence` to `false` SHALL stop idle and locked presence reports when
the client presence consumer is implemented; this config-only change does not
enforce the opt-out. It SHALL declare per-surface placement for performance
monitoring, media, notifications, clipboard, file opens, appearance, voice and
presence, using the defaults owned by THE-2819. Each placement SHALL be
`server` or `client`; `perf_monitor` MAY additionally be `both`. Consent for
clipboard, notifications and file opens SHALL be independent `ask`, `allow` or
`deny` settings, defaulting to `ask`. An empty file-open root list SHALL permit
no file opens.
Before matching an open path against an approved root, the open implementation
SHALL normalize both paths and resolve symlinks.

The pure scope resolver SHALL select `Local`, `Remote` or `Both` relative to the
client. `Both` SHALL be returned only for `perf_monitor` when the hosts are
known to differ. A same-host or unknown relation SHALL always produce one
target. Scope changes SHALL be visible from the newly reloaded configuration
without restarting the client.

The client SHALL determine the host relation from the control connection. A
unix-socket connection SHALL be `Same` without comparing identities. Network
connections SHALL compare the client's opaque host ID with the daemon's host
ID from its hello frame; equal IDs mean `Same`, unequal IDs mean `Different`,
and a missing ID (including an older daemon's hello) means `Unknown`. A daemon
hello SHALL expose a stable host ID derived from a salted machine ID and a
human-readable host label; the raw machine ID SHALL never leave that host.
Reconnections and active-endpoint changes SHALL recompute the relation.

The config contract and config-key ratchet checklist are tracked in
[OpenSpec change `the-2820-client-scope-config`](../../changes/the-2820-client-scope-config/proposal.md)
for THE-2820.

#### Scenario: Place a surface on the client

- **WHEN** a surface is configured with `client` scope
- **THEN** resolution selects only the local client host

#### Scenario: Run both performance monitors on distinct hosts

- **WHEN** `perf_monitor` uses `both` scope and the host relation is different
- **THEN** resolution selects both local and remote hosts

#### Scenario: Avoid duplicate work when hosts are the same or unknown

- **WHEN** `perf_monitor` uses `both` scope and the host relation is same or unknown
- **THEN** resolution selects only the local client host

#### Scenario: Determine relation from the control transport

- **WHEN** a client uses a unix socket
- **THEN** its relation is `Same` without comparing host IDs
- **WHEN** a client uses TCP, an HTTP origin, or Iroh with both host IDs
- **THEN** equal IDs resolve to `Same` and unequal IDs resolve to `Different`
- **WHEN** a network daemon omits its host ID
- **THEN** the relation is `Unknown` and scope resolution treats it like `Same`

#### Scenario: Reject both for a non-performance surface

- **WHEN** any other surface is configured with `both`
- **THEN** config validation reports an error naming `client.scope.<surface>`

### Requirement: Internal daemon errors have safe client messages

HTTP responses for internal daemon failures SHALL use a concise,
actionable message and MUST NOT expose error chains, debug dumps, SQL, secrets,
or absolute filesystem paths.

#### Scenario: Internal failure reply omits implementation details

- **WHEN** a control request fails because of an internal error containing a
  path or database detail
- **THEN** the reply preserves its internal-error status and code while hiding
  those details and gives a recovery step available to the caller

#### Scenario: Agent launch resolution fails internally

- **WHEN** an agent launch cannot open or resolve its state database, or its
  blocking resolution worker fails
- **THEN** HTTP returns the internal-error status and code with a
  recovery hint, without exposing database paths or the underlying error chain

#### Scenario: A configured tool name is used as an agent

- **WHEN** an agent launch names a configured `[[tools]]` entry
- **THEN** the daemon returns a typed bad-request error explaining that the
  name is a tool and does not report an internal failure

#### Scenario: A control request fails internally

- **WHEN** an HTTP control request returns an internal error
- **THEN** the daemon logs the cause with a request ID and includes that ID in
  the response so the caller can show it to the user

### Requirement: Agent launch values never become vendor CLI options

A daemon agent launch SHALL keep caller-supplied values from being read as
options by the agent CLI. A resume session id that starts with `-` MUST be
refused, as a fork session id already is. A prompt that starts with `-` and is
transported as an argument SHALL be passed with one leading space, so the CLI
reads it as the task text rather than a flag; shell quoting alone stops shell
injection, not option injection. A prompt transported in a `{prompt_file}` file
SHALL keep its exact bytes.

#### Scenario: A flag-shaped resume id is refused

- **WHEN** an agent launch asks to resume `--dangerously-bypass-approvals-and-sandbox`
- **THEN** resolution fails with an invalid resume session id error and no
  command is rendered

#### Scenario: A flag-shaped prompt stays a prompt

- **WHEN** an agent launch's prompt is `--dangerously-skip-permissions`
- **THEN** the rendered command carries it as the single quoted word
  `' --dangerously-skip-permissions'` and never as a bare flag

### Requirement: Expired daemon registry rows are swept in bounded batches

Daemon startup SHALL purge up to 256 rows per state-scope alias whose heartbeat
is older than the discovery TTL, oldest first, before evaluating the bounded
newest-first registry window. The purge MUST use the scope and heartbeat index,
clear the rows' session leases, and leave fresh rows and other scopes untouched.
Repeated starts drain larger stale registries without materializing the full
table or probing expired endpoints.

#### Scenario: Startup drains expired registry rows incrementally

- **WHEN** more than 256 expired rows are registered for the current or legacy
  scope
- **THEN** startup removes at most 256 expired rows for each scope alias,
  clears their leases, and leaves newer rows available for liveness checks

### Requirement: Headless daemon owns PTYs

A long-lived daemon SHALL own the `portable-pty` panes and their emulator state, registering itself in the `daemons` table so that panes survive a UI client detaching, and this MUST NOT alter the event loop's ~0%-idle contract: the loop still blocks on `poll_input(None)` with no polling timeout, and all daemon I/O reaches it off-loop via the tokio mpsc channel plus a `TerminalWaker` pulse.

Daemon routing SHALL be the default for local center-tree panes (`[daemon] enabled = true` by default), with `enabled = false` restoring in-process PTYs. Ephemeral panes — pins, the tool drawer, and the corner overlay — MUST bypass the daemon and use in-process PTYs, since they are not part of any tab's persisted center tree. Explicitly closing a pane or tab MUST kill its daemon session (not detach it into a lease), while quitting the compositor MUST detach center-tree daemon panes so they keep running. When the daemon is unreachable, a spawn MUST degrade to an in-process PTY.

#### Scenario: Pane survives client detach

- **WHEN** the only attached UI client detaches while an agent process keeps writing to a pane
- **THEN** the daemon keeps the PTY and its emulator state alive (the process is not killed) and continues recording its output

#### Scenario: Daemon work stays off the render loop

- **WHEN** the daemon is attached but no pane output, chrome, or geometry change occurs
- **THEN** the UI event loop receives zero wakes from the daemon and the render plan is `Skip`

#### Scenario: Explicit close kills the session

- **WHEN** the user closes a daemon-backed pane or its tab in the compositor
- **THEN** the daemon session and its child process are killed, and no relay lease is opened

#### Scenario: Cold restore cleans up pruned daemon sessions only after acceptance

- **WHEN** a cold workspace restore prunes a daemon-backed group and the host accepts the prepared result
- **THEN** the pruned group's daemon sessions are stopped after the workspace layout is installed
- **WHEN** the host discards the prepared result because another workspace was selected or the target is already open
- **THEN** the pruned group's daemon sessions remain running

#### Scenario: Quit detaches center-tree panes

- **WHEN** the user quits the compositor while daemon-backed center-tree panes are running
- **THEN** those sessions detach and keep running, and relaunching `thegn` warm-reattaches to them

#### Scenario: Terminal loss detaches center-tree panes

- **WHEN** terminal output fails or terminal input reports EOF or EIO because the client terminal disappeared
- **THEN** the compositor persists pane state and detaches daemon-backed center-tree sessions so they remain alive and warm-reattachable

#### Scenario: Newly opened daemon panes are discoverable after a hard client exit

- **WHEN** a daemon-backed pane announces its session during normal operation
- **THEN** the pane-to-session association is persisted so a fresh UI launch warm-reattaches without a prior graceful shutdown

#### Scenario: Ephemeral panes stay in-process

- **WHEN** a pin, tool-drawer, or corner-overlay pane is spawned with the daemon enabled
- **THEN** it runs as an in-process PTY and dies with the compositor, leaving no daemon session behind

#### Scenario: Daemon unreachable degrades in-process

- **WHEN** a pane spawn cannot reach or start the daemon
- **THEN** the pane opens as an in-process PTY and the failure is logged, not surfaced as a dead pane

### Requirement: Warm-reattach to a running session

A client SHALL be able to warm-reattach to a daemon-owned session and MUST receive the current emulator screen as an initial snapshot followed by a live delta stream, and an inbound pane delta MUST mark only the affected pane dirty so the render plan is `Panes` (a bounded pane diff) rather than a chrome recompose.

When an initial reattach fails because the session is gone (expired, reaped, or the daemon restarted — e.g. after a reboot), the pane MUST degrade to a freshly spawned shell showing the persisted scrollback tail and, when a foreground command was recorded, the relaunch overlay — never an error husk or dead pane. To support this, the daemon SHALL report each session's child pid so the compositor's cwd/foreground-command capture works for daemon panes, and scrollback snapshots SHALL be persisted for daemon panes like host panes. The relaunch overlay SHALL render the command with credential-shaped arguments redacted while preserving the recorded shell-ready command for Enter-to-relaunch.

The compositor SHALL treat a session's child pid as a local pid only when it reached the daemon over the local control socket. A pane on a daemon reached over the network SHALL have no local pid, so its cwd and foreground command are not captured from local processes and no local process is signalled for it.

#### Scenario: A network daemon's pid is never used locally

- **WHEN** a pane's daemon is reached over the network, its roster reports a child pid, and the pane's worktree is deleted
- **THEN** the pane reports no local pid and the delete signals no local process group for it

#### Scenario: Reattach restores live screen

- **WHEN** a client reattaches to a session whose agent has been running while detached
- **THEN** the client first renders the daemon's current emulator snapshot and then applies subsequent live deltas

#### Scenario: Streaming output is a pane-only frame

- **WHEN** a pane delta arrives from the daemon with no chrome/geometry change
- **THEN** the render plan resolves to `Panes` and does not recompose chrome

#### Scenario: A lagging attach still receives the session exit

- **WHEN** a session exits while an attached client's frame channel is full because the client has fallen behind
- **THEN** the daemon preserves the terminal `SessionExit` frame until the client drains room for it, regardless of how long the client remains paused, before closing that client's stream, so the client can tell an exit from a lost connection

#### Scenario: Expired session degrades gracefully

- **WHEN** the compositor reattaches a persisted daemon session that no longer exists
- **THEN** the pane opens a fresh shell in the persisted cwd, repaints the persisted scrollback tail, and arms the relaunch overlay for the recorded foreground command

#### Scenario: Relaunch overlay redacts credential arguments

- **WHEN** the recorded foreground command carries a credential-shaped argument such as `--token=…`, a quoted secret value, an authorization header, or URL userinfo
- **THEN** the overlay hides the secret value while still showing the relaunch prompt, and pressing Enter replays the original unredacted command

#### Scenario: Daemon pane state is captured for resurrection

- **WHEN** session state is persisted while daemon-backed panes are running
- **THEN** their cwd, foreground command, and scrollback tail are captured just like in-process panes

#### Scenario: Foreground argv capture is bounded and best effort

- **WHEN** a foreground command is captured from Linux `/proc/<pid>/cmdline`
- **THEN** interior empty argv entries are retained, trailing empty entries may
  be trimmed with NUL padding, and shell replay through `PaneCmd::display` may
  still lose empty entries because it joins argv without shell quoting

On macOS, capture SHALL return only complete NUL-terminated strings and no more
than `argc`; an unterminated final fragment is ignored. Empty `argv[0]` remains
ambiguous with the kernel's padding after the executable path and is not
reliably captured.

### Requirement: Attach streams begin with a protocol greeting

A WebSocket attach stream SHALL expose a `Hello` frame as its first
client-visible frame. The client MUST validate its protocol version before
accepting pane frames. The `Hello` scope list MUST be an array of strings;
unknown scope names MUST be ignored so a newer server can greet an older client
without making the stream undecodable. A malformed scope list MUST be rejected.
The attach pump MUST NOT publish a snapshot or delta ahead of the greeting.
After `Hello`, a warm attach SHALL provide its initial `PaneSnapshot` before
live `PaneDelta` frames.

#### Scenario: Greeting precedes an immediately available snapshot

- **WHEN** the daemon has already produced a warm snapshot by the time the
  client finishes validating `Hello`
- **THEN** the client-visible stream still yields `Hello` first, followed by
  the snapshot

### Requirement: Receiving binary event frames are bounded

The receiving binary event decoder SHALL reject any frame whose payload
exceeds 1 MiB. A truncated, malformed, or oversized binary event message
SHALL fail that stream without panicking or attempting to resynchronize at an
attacker-chosen byte offset. This contract applies to binary event messages
received by control clients, not to HTTP request bodies. HTTP endpoints enforce
their separate body-size limit.

#### Scenario: Oversized binary event message is rejected

- **WHEN** a control client receives a binary event message declaring a
  payload larger than 1 MiB
- **THEN** the receiving decoder returns a typed protocol error and the
  stream is discarded

#### Scenario: Nonempty truncated binary event message is rejected

- **WHEN** a complete-message decoder receives a nonempty binary message with
  fewer bytes than the frame header or declared payload requires
- **THEN** it returns a typed truncated-frame error

#### Scenario: Empty binary event message is rejected

- **WHEN** a complete-message decoder receives an empty binary message
- **THEN** it returns the typed empty-message error

### Requirement: Control API drives a running instance

The daemon SHALL expose a control API (HTTP plus an SSE/WebSocket event
feed) gated by scoped tokens. Implemented `thegn` CLI control verbs (including
open worktree, send-to-terminal, and snapshot) MUST drive a running instance
through this API and degrade gracefully when no daemon is running. The API
transport runs entirely off the render loop and never introduces a polling
timeout. HTTP routes MUST be generated from the `ROUTES` table of the
capability catalog so every route names the capability, verb, and scope it
serves, and the API MUST include `GET /v1/worktrees`. A removed capability id
MUST receive the transport's stable unknown-operation response and MUST NOT
remain discoverable through the catalog or generated schemas.

#### Scenario: CLI verb reaches the live instance

- **WHEN** the user runs a `thegn` send-to-terminal verb against a running
  daemon
- **THEN** the request is authorized by the shared scope table and reaches the
  corresponding live session without blocking the UI render loop

#### Scenario: Scope is enforced

- **WHEN** a client calls a control verb with a token lacking the required scope
- **THEN** the request is rejected without performing the action

#### Scenario: No daemon present

- **WHEN** a `thegn` control verb runs and no daemon is running
- **THEN** the CLI degrades gracefully with a clear message rather than crashing

#### Scenario: Routes are catalog-driven

- **WHEN** the HTTP router is built
- **THEN** every registered route corresponds to exactly one `ROUTES` entry
  whose capability id exists in the catalog

#### Scenario: Removed browser-driving clients fail as unknown

- **WHEN** an older client requests the removed `browser.drive` capability or
  `POST /v1/browser`
- **THEN** it receives the stable unknown-capability or HTTP 404 behavior and
  the operation is absent from the catalog surfaces and generated schema discovery

### Requirement: Untrusted session input and replies are bounded and sanitized

The CLI and MCP session paste paths SHALL refuse text containing the
bracketed-paste end marker in either its 7-bit `ESC[201~` or 8-bit C1
`U+009B` `201~` spelling in both bracketed and unbracketed modes. In bracketed
mode they SHALL pass the payload through the shared paste sanitizer, removing
complete `ESC[200~` start markers and every control character except tab,
newline and carriage return before wrapping it, while leaving unbracketed
paste of other text raw. Control clients SHALL reject a snapshot reply whose
geometry lies outside `1..=MAX_PTY_ROWS` by `1..=MAX_PTY_COLS` before sizing
an emulator, and CLI session fork human output SHALL render daemon-supplied
session identity and lineage through the terminal-safe cell renderer.

#### Scenario: Hostile bracketed paste input

- **WHEN** a CLI or MCP paste payload contains an embedded end marker, or a
  bracketed payload contains a complete start marker or terminal control
  characters
- **THEN** the end marker is refused in either mode, while the bracketed
  payload has the start marker removed and other controls stripped before it
  is wrapped

#### Scenario: Out-of-range snapshot geometry is rejected

- **WHEN** a control snapshot response reports zero rows or columns, or more
  than `MAX_PTY_ROWS` rows or `MAX_PTY_COLS` columns
- **THEN** the client rejects the response without allocating an emulator

#### Scenario: Fork output stays on one terminal-safe line

- **WHEN** a daemon fork reply carries control characters, newlines or bidi
  overrides in the session id or lineage
- **THEN** the human fork output renders them through the terminal-safe cell
  renderer as one printable line

### Requirement: Serve mode pairs thin clients over a pairing URL

`thegn serve` SHALL advertise a pairing URL that desktop, web, or mobile thin clients use to pair and attach over the control API, where each pairing issues a scoped token stored hashed in the `pairings` table, and the pairing/approval prompt MUST render as a chrome overlay (resolving to a `Full` frame) without adding any polling timeout to the event loop.

`thegn doctor` SHALL include host-neutral headless posture findings for
Sprites environments with omitted `model_credentials`, live approved
admin-scoped remote pairings, and a configured non-loopback `[serve].bind`.
The pairing check SHALL ignore codes, pending, revoked, and expired rows.
Its human-readable and JSON reports SHALL include affected environment names,
pairing labels, and bind addresses. Missing or uninspectable credential files
and unavailable pairing data SHALL remain unknown and make the overall posture
incomplete unless a known finding already determines the result. An absent
state database SHALL report an empty pairing set.

The posture report SHALL also flag a host with no usable local backend and no
defined `[sandbox].default_env`, no memory ceiling in force for local launches,
hard resource caps that are unavailable, with the reason, and a soft open-file
limit below 4096. A host launch chosen by configuration SHALL count as a launch
target. Each of these checks SHALL report `clear`, `review` or `unknown`, and an
unknown check SHALL make the overall posture incomplete unless a known finding
already determines the result. Every reviewed or unknown row in the
human-readable report SHALL give one fix.

#### Scenario: Pairing redeem flood is admission-limited

- **WHEN** unauthenticated `POST /v1/pair` requests exceed 10 per second
  (burst 20) or 2 concurrent redeems on one listener state
- **THEN** the excess requests get `429 rate_limited` with `Retry-After` and
  do not read the control store

#### Scenario: Headless Sprites credentials are implicit

- **WHEN** doctor inspects a Sprites provider env whose `model_credentials` was
  omitted
- **THEN** the posture report names that env

#### Scenario: Remote admin pairing remains live

- **WHEN** doctor inspects an approved, unrevoked, unexpired admin-scoped token
- **THEN** the posture report flags its label without exposing its token hash

#### Scenario: TCP listener is exposed beyond loopback

- **WHEN** the configured TCP bind address is not loopback
- **THEN** the posture report shows the bind address as a finding

#### Scenario: Server has nowhere to launch and no ceilings

- **WHEN** no local backend is usable, no default environment is defined, and
  no memory limit is in force
- **THEN** the posture status is `findings` and names `no_launch_target` and
  `no_memory_ceiling`, each with one fix

#### Scenario: A resource probe gives no answer

- **WHEN** the user manager or the open-file limit cannot be read and nothing
  else is flagged
- **THEN** the affected check is `unknown` and the posture status is
  `incomplete`

#### Scenario: Ordinary pairing code redeems and attaches

- **WHEN** a thin client redeems a valid, unexpired pairing URL
- **THEN** it receives a scoped token and attaches to the session over the control API

Phone pairing codes SHALL be redeemed only when the caller has an authenticated
Iroh endpoint identity. A successful phone redemption SHALL copy the code's
device kind and policy to its token, bind that token to the redeeming endpoint,
and leave the token pending approval regardless of `[serve] require_approval`.
TCP and Unix submissions SHALL be refused with HTTP 401 and SHALL leave the
phone code unredeemed. A successful phone redemption returns the existing
`/v1/pair` response fields with `approved: false`, `device_kind`, and a
`device_policy` summary containing the inherited `capability_ids` and
`worktree_count`. The listener SHALL publish the `PairingState::Requested`
frame. Ordinary pairing codes retain their configured approval behavior on
each listener and do not require an Iroh identity; their replies omit the
device-specific fields.

Because a reply can be lost after the code is consumed, the endpoint a phone
token is bound to SHALL be able to redeem the same code again while the code is
unexpired and unrevoked and the token is neither approved nor revoked. The
repeat SHALL atomically replace the parked token's secret, keep its pairing id
and label, and leave exactly one token row for the code. The replaced token
SHALL stop working. Any other repeat SHALL get the generic refusal and change
nothing.

#### Scenario: A phone redeems again after a lost reply

- **WHEN** the same Iroh endpoint redeems its phone code again before the token is approved
- **THEN** it receives a new token for the same parked pairing, and the earlier token no longer works

#### Scenario: Another repeat of a phone code is refused

- **WHEN** a redeemed phone code is presented by a different endpoint, after the code expired, or after its token was approved or revoked
- **THEN** redemption is refused and the existing token is unchanged

#### Scenario: Phone code without an authenticated peer remains usable

- **WHEN** a phone pairing code is redeemed without an authenticated Iroh endpoint identity
- **THEN** redemption is refused and the code remains usable

#### Scenario: Phone code redeemed by an authenticated peer waits for approval

- **WHEN** a phone pairing code is redeemed by an authenticated Iroh endpoint
- **THEN** the resulting token carries the stored device policy, is bound to that endpoint, and remains pending approval

#### Scenario: Revoked pairing is refused

- **WHEN** a client attempts to pair with a revoked or expired pairing token
- **THEN** the attach is refused and no session access is granted

An authenticated stream remains authorized only while its pairing is approved,
unrevoked, and unexpired. The server SHALL recheck expiry while streams are
idle and refuse attach input immediately after revocation. WebSocket streams
close with the policy close code; and SSE terminates its response body.

#### Scenario: Revocation closes established streams

- **WHEN** an operator revokes a pairing with an event or attach stream open
- **THEN** the WebSocket event and attach streams close with a policy code
  within five seconds, SSE streams terminate, and attach input is refused

#### Scenario: Pairing expires during a stream

- **WHEN** a pairing expires while a stream is open
- **THEN** the stream terminates using its transport's authorization behavior
  within five seconds

#### Scenario: A redeemer cannot claim a host-reserved label

- **WHEN** a client redeems a pairing code with a device label the host
  reserves for credentials it mints itself (`lead`, `lead:…`,
  `route-to-host:…`), or with a label over 128 bytes or carrying a control
  character
- **THEN** the redeem is refused as a bad request before the code is
  consumed, and the rejected redemption mints no token

#### Scenario: Approving or revoking an unmatched pairing is refused

- **WHEN** `POST /v1/pairings/{id}/approve` names a pairing that does not exist, or one that is not a live parked token (already approved, revoked, expired, or a pairing code), or `DELETE /v1/pairings/{id}` names a missing or already-revoked pairing
- **THEN** the control API answers 404 for a missing id and 409 for an existing one in the wrong state, stamps nothing, and publishes no pairing lifecycle frame

### Requirement: Persistent relay keeps remote sessions alive across disconnect

When the last client detaches, the daemon SHALL open a lease (recorded in `session_leases`) that keeps the PTY and emulator state warm instead of tearing it down; a client reconnecting within the lease MUST resume the same session state. The default lease policy SHALL be never-reap (`lease_grace_secs = 0` means an infinite lease), so a detached session lives until explicitly killed or the machine restarts; a non-zero `lease_grace_secs` restores the grace-period behavior where expiry reaps the PTY. All lease bookkeeping happens off-loop and MUST NOT add a polling timeout to the event loop.

A daemon started in server mode SHALL remain available without attached clients,
must not idle-exit, and SHALL NOT run relay lease expiry. Its persisted lease
rows SHALL be untimed even when `lease_grace_secs` is non-zero. Provider
reapers and measurement scans SHALL continue on the daemon process without
requiring UI hydration; in-process mode retains compositor-owned scheduling.

#### Scenario: Reconnect resumes warm

- **WHEN** a remote client disconnects and reconnects while its session lease is open
- **THEN** it resumes the same warm emulator state without restarting the process

#### Scenario: Default lease never expires

- **WHEN** all clients detach from a session under the default configuration
- **THEN** the session stays warm indefinitely and is listed by `thegn session list` until explicitly killed or reattached

#### Scenario: Configured local lease expiry reaps the session

- **WHEN** a local pane daemon has non-zero `lease_grace_secs` and no client reconnects before it elapses
- **THEN** the daemon reaps the PTY and releases the lease

#### Scenario: Server mode ignores configured relay grace

- **WHEN** `lease_grace_secs` is non-zero and a server session detaches
- **THEN** its persisted lease has no expiry and the server keeps the session warm

#### Scenario: Local reconnect within the grace period resumes warm

- **WHEN** a local pane daemon has non-zero `lease_grace_secs` and a client reconnects before the session lease expires
- **THEN** it resumes the same warm emulator state without restarting the process

#### Scenario: Local lease expiry reaps the session

- **WHEN** a local pane daemon has non-zero `lease_grace_secs` and no client reconnects before the lease expires
- **THEN** the daemon reaps the PTY and releases the lease

#### Scenario: Empty server remains available and schedules headless maintenance

- **WHEN** a server has no attached clients and no panes
- **THEN** it remains available and continues provider reaping, measurement, and due-reminder evaluation

### Requirement: Queue workers run in the service without a client

The merge-queue driver, the fold actor, the merged-worktree sweep and the
PR-queue driver SHALL be runnable by the daemon service and SHALL make progress
with zero event subscribers and no attached client. A service queue worker MUST
run off the runtime's async workers, MUST NOT require a terminal waker or a UI
channel, and SHALL leave its result where a client that attaches later reads
it: the queue rows, and the notification inbox for settled transitions and
summaries. Publishing to the event feed is best-effort and a feed with no
subscriber MUST NOT stop or fail a worker.

The merge-queue driver and the fold actor both move a target ref, so the
service SHALL run at most one of them per repository at a time, sharing the
slot `merge.drain` holds for its drain; a second request for the same
repository is refused, not queued. The sweep SHALL have its own per-repository
slot. A worker SHALL observe daemon shutdown as cancellation, and a graceful
shutdown SHALL wait a bounded time for running workers.

Every daemon SHALL sweep merged worktrees on its existing maintenance cadence
with no timer of its own: one read of the queue table per pass, and Git only
for a repository that has a local, registered, landed worktree whose grace
period (`on_landed = "expire"`, `merged_ttl_secs`) has elapsed. The pass at
daemon start is skipped. A daemon sweep is never forced. Each pass SHALL read
the service's current configuration, so a reload of `[merge_queue]` applies at
the next pass; the `schedule_due` rules, the armed producers' inputs and each
stage launch follow a reload the same way. Restart-only: scan cadences, the
install gates (`[daemon] headless_producers`, server-mode `[pr_queue]`, the
stage executor's enabled check and permit count), the automation event
subscriber's config, and the stage executor's planner and landing paths.

A daemon started in server mode SHALL arm the PR-queue producer whenever
`[pr_queue] enabled` is on, without `[daemon] headless_producers`, under the
same single-producer lease and automation pause as an opted-in daemon. A local
pane daemon SHALL keep the opt-in, and no other producer kind is armed by
server mode alone.

#### Scenario: A drain finishes with nobody subscribed

- **WHEN** the service drains a repository's merge queue while no client is attached and the event feed has no subscriber
- **THEN** the queued branch lands, its row reads `landed`, and the landing is in the notification inbox

#### Scenario: The fold actor reports headlessly

- **WHEN** the service batch-folds a repository's queued branches with no subscriber
- **THEN** the target advances and one summary notification records how many landed and how many were deferred

#### Scenario: One target-ref worker per repository

- **WHEN** a drain or fold is requested for a repository that already has one running in the service
- **THEN** the request is refused as already running and the queue rows are untouched

#### Scenario: The daemon sweep waits for the grace period

- **WHEN** a landed worktree is still inside `merged_ttl_secs` at a maintenance pass
- **THEN** the pass runs no Git for its repository and the worktree stays

#### Scenario: A reloaded on_landed stops the daemon sweep

- **WHEN** `[merge_queue] on_landed` is reloaded from `expire` to `off` while a landed worktree is past its `merged_ttl_secs`
- **THEN** the daemon's next sweep pass keeps the worktree

#### Scenario: A server drives the PR queue without the opt-in

- **WHEN** `thegn serve` starts with `[pr_queue] enabled = true` and `[daemon] headless_producers = false`
- **THEN** the PR-queue producer is armed and takes the PR-queue lease, and no other producer kind is armed

#### Scenario: A local pane daemon keeps the opt-in

- **WHEN** a local pane daemon starts with `[pr_queue] enabled = true` and `[daemon] headless_producers = false`
- **THEN** no producer is installed and the terminal UI drives the PR queue

### Requirement: Headless producers recover from offline without a client

While connectivity is observed offline, the daemon's tracker, mentions and
inbox producers SHALL skip their normal pass. When the shared recovery probe
interval has elapsed, a tick with something to ask SHALL instead run a reduced
pass over one repository or one account, and a network success SHALL restore
normal polling with no client attached. A tick with nothing to ask MUST NOT
consume the probe: fresh tracker caches, a mentions origin or transport that
would refuse the request, and `command` inbox accounts give it nothing to ask.
Only an answer to a dispatched request is network evidence, and the tracker
probe pass SHALL stop at its first dispatch. A skipped inbox tick MUST NOT
prune account state. These producers MUST NOT probe under a forced offline
mode.

#### Scenario: The tracker alone recovers

- **WHEN** only the tracker producer is armed, three transient failures set the daemon offline, and the probe interval elapses
- **THEN** the next tick refreshes one repository, and its success makes later ticks refresh every due repository

#### Scenario: Forced offline stays silent

- **WHEN** `[network] mode = "offline"` is set
- **THEN** producer ticks make no tracker, mentions or inbox request

### Requirement: Paired read-mostly clients can monitor and lightly control an instance

The control API and event feed SHALL support a read-mostly paired client that
can monitor sessions and activity, stage and commit through the GitBackend
seam, and select among separately issued scoped tokens. No first-party mobile
companion application is shipped or required; the supported phone paths are
ntfy command/push and SSH/mosh as documented. Any future thin client MUST use
the scoped control API with no hard dependency on an AI layer, and read-only
views MUST require only `read`.

#### Scenario: Monitor and receive activity

- **WHEN** a paired client holds a read scope
- **THEN** it can view available session/activity data without any write or AI capability

#### Scenario: Stage and commit from mobile

- **WHEN** a paired client with the appropriate scope stages and commits changes
- **THEN** the operation routes through the GitBackend seam against the worktree, with git remaining the source of truth

#### Scenario: Switch account or scope

- **WHEN** the user switches account or scope in the companion
- **THEN** subsequent control-API calls are authorized under the newly selected scope

### Requirement: PR status and notification push are control verbs

The control API SHALL expose `pr.status` (a read-only projection of the cached per-worktree PR state) and `notify.push` (insert a notification through the same store and routing rules as in-process producers) on HTTP and the typed client, with wire types published in the control schema.

#### Scenario: A script pushes a notification

- **WHEN** an authorized client POSTs `/v1/notify` with a title and body
- **THEN** the note lands in the notification inbox subject to the user's routing rules, and the response carries its stored identity

### Requirement: MCP serves scope-gated state tools

`thegn mcp serve` SHALL expose state tools beside the docs tools, gated by
`--scopes`: each tool maps to one catalog capability claimed on the MCP
surface and is listed/callable only when its `required_scope` is within the
requested set; live data comes from the daemon, with a cache fallback where
honest, and a clean error naming the daemon when live data is required but
unreachable. `MCP_STATE_CAPS` SHALL list exactly the implemented
capabilities. The server SHALL initialize and list tools when the state
directory is read-only; its offline worktree inventory fallback SHALL open the
current database read-only and SHALL label its source as `db-cache`. A read
scope SHALL NOT expose or call write-scoped tools. A tool MAY declare an
argument schema (name, type, required);
when it does, `tools/list` MUST publish that schema as the tool's
`inputSchema`, and a `tools/call` whose arguments do not satisfy it MUST be
rejected with a JSON-RPC "Invalid params" error before any daemon call is
made. Mutating state tools (`required_scope` above `Read`) MUST log an
audit event naming the capability and a redacted view of the call's
arguments; a tool's argument redaction MUST replace any value that can carry
a secret (terminal input bytes, launch environment variables, calendar event
payloads) with a
non-reversible size descriptor rather than omitting the field, so the audit
trail still shows _that_ a value was present and roughly how large it was.
`thegn mcp serve` MAY require an additional, tool-specific opt-in beyond
scope for a capability whose blast radius exceeds its scope tier's other
members; such an opt-in MUST be an explicit flag or config key checked
alongside (never instead of) the scope check, and MUST still deny both
listing and calling the tool when scope is granted but the opt-in is not.

`worktrees.create` SHALL be available through the MCP state surface under Git
scope. If its `env` argument is supplied, or `agent.dispatch` receives
`exec_env`, the name MUST refer to a configured `[env.<name>]` and MUST be in
the owner's `[mcp.serve] allowed_envs` list; the empty default permits no
explicit environment selection. A successful create or dispatch MUST leave
the selected environment pinned to the worktree.

MCP SHALL expose `git.stage` and `git.commit` with the same `git` scope and
control-route authorization used by the control socket. The MCP schema and
router MUST reject malformed argument shapes before forwarding them to the
daemon.

MCP SHALL leave `sessions.detach` and `merge.clear` unexposed while their
capabilities remain cataloged: MCP does not own a session client id to detach,
and clearing a repository's entire merge queue is an operator recovery action.
Each retained gap MUST have a one-line reason in the surface-gap ratchet.

HTTP `merge.clear` SHALL resolve its target to a registered local
worktree before invoking host Git or changing queue rows. An exact registered
remote worktree identifier MUST be refused because it is opaque to host Git,
including when the identifier happens to name a local checkout. An
unregistered target MUST return the control plane's not-found outcome and leave
all merge queue rows unchanged.

#### Scenario: Merge clear refuses remote and unregistered targets

- **WHEN** an HTTP client requests `merge.clear` for an exact remote
  worktree identifier or an unregistered target
- **THEN** the control plane returns not found and does not invoke local Git or
  alter any merge queue row

#### Scenario: A scope-excluded tool is refused

- **WHEN** the server runs with `--scopes` that exclude a tool's required
  scope and a client calls it
- **THEN** the reply is a JSON-RPC error naming the missing scope, and
  `tools/list` did not advertise it

#### Scenario: Git operations use the Git control grant

- **WHEN** an MCP client calls `git.stage` or `git.commit` with `--scopes git`
- **THEN** the request uses the matching control route and is authorized by the
  control socket's Git scope check

#### Scenario: Malformed arguments are rejected before the daemon is called

- **WHEN** a client calls a state tool with arguments that do not satisfy its
  declared schema (missing a required field, or a field of the wrong type)
- **THEN** the reply is a JSON-RPC "Invalid params" error and no daemon call
  occurs

#### Scenario: A mutating tool call is audited

- **WHEN** a client successfully calls a state tool whose required scope is
  above `Read`
- **THEN** an audit event is logged naming the capability, the call's
  redacted arguments, and the outcome, with any argument value that can
  carry a secret replaced by a size descriptor rather than its content

#### Scenario: An opted-in-but-under-scoped tool stays refused

- **WHEN** a tool requires both a scope and an additional opt-in, and the
  server is launched with the opt-in but not the scope
- **THEN** the tool is neither listed nor callable — the opt-in narrows what
  the granted scope covers, it never substitutes for the scope

#### Scenario: A scoped-but-not-opted-in tool stays refused

- **WHEN** a tool requires both a scope and an additional opt-in, and the
  server is launched with the scope but not the opt-in
- **THEN** the tool is neither listed nor callable

#### Scenario: Read-scope MCP serves from a read-only state directory

- **WHEN** `thegn mcp serve --scopes read` initializes in a sandbox with a
  read-only state directory
- **THEN** initialize and `tools/list` succeed, and `worktrees_list` returns
  the daemon inventory or the read-only DB cache with its source label
- **AND** a write-scoped tool is refused

#### Scenario: Read-only state cannot safely join a residual WAL

- **WHEN** a read-scope MCP state lookup encounters a non-empty WAL without
  its shared-memory index in a read-only sandbox
- **THEN** MCP returns a valid JSON-RPC error that identifies the sandbox
  restriction without exposing the database path
- **AND** the message directs the caller to retry through the allowed host or
  daemon path

#### Scenario: A sandbox cannot reach the notification endpoint

- **WHEN** a notification write cannot reach the daemon control endpoint from
  a sandbox
- **THEN** MCP returns a valid JSON-RPC unavailable error that identifies the
  sandbox restriction and directs the caller to retry through the allowed
  host path or start the daemon
- **AND** the error does not expose the private endpoint address
- **AND** authorization and storage failures retain their own error messages

#### Scenario: CLI notification transport fails in a sandbox

- **WHEN** `thegn notify push` cannot reach its daemon notification endpoint
  from a sandbox
- **THEN** the CLI identifies the sandbox restriction and directs the caller
  to retry through the allowed host path or start the daemon
- **AND** authorization and storage failures retain their own diagnostics

### Requirement: The catalog is callable generically

`thegn api list` SHALL print the capability catalog (id, surfaces, required scope); `thegn api schema` SHALL emit the control wire schema; `thegn api call <cap>` SHALL resolve the capability's HTTP route from the route table and perform it over the control socket with JSON parameters and output — with no per-verb client code, so a newly routed verb is immediately callable.

#### Scenario: A newly routed verb needs no client change

- **WHEN** a verb gains a route in the `ROUTES` table
- **THEN** `thegn api call <its id>` performs it without any `thegn api` code change

Generic JSON parameters SHALL fill path placeholders from strings, numbers, or
booleans; null, array, and object path values SHALL be rejected. Remaining
parameters SHALL be percent-encoded query values on `GET` and `DELETE` calls,
and declared query parameters SHALL be encoded on every method. Recognized
query fields with JSON `null` SHALL be omitted where the route treats them as
absent; unsupported fields on strict query routes SHALL be retained for handler
validation, including when their value is null. Other `POST` parameters SHALL
remain in the JSON body.
Query parameter names SHALL be percent-encoded as values are.
An empty, `.` or `..` path value SHALL be rejected.
The daemon's clients SHALL share one implementation of these rules.

### Requirement: The client library covers every routed capability

One route table SHALL list each routed capability with its method, path, path
parameters, request type and reply type.
`API_CALLS`, `ROUTE_TYPES` and the typed `thegn-client` builders SHALL be
generated from that table.
The client library SHALL offer a typed builder for every routed row, including a
typed stream entry point for each streaming route, and a generic call by
capability id that follows the routing rules above.
A generic call to a streaming route SHALL be refused.
A builder whose request and reply DTOs are in the shared wire-type crate SHALL
name them in its signature.
The rows that are still untyped SHALL be pinned and may only shrink.

#### Scenario: A routed row without a typed builder fails

- **WHEN** the set of typed builders differs from the set of routed capabilities
- **THEN** a test fails naming the difference

#### Scenario: A builder's types differ from the route table

- **WHEN** a row names a wire type and its builder does not use it
- **THEN** a test fails unless the row is in the pinned untyped list

### Requirement: Security-relevant OpenSpec fields need a daemon honoured echo

A client open request that sets a security-relevant `OpenSpec` field SHALL be
accepted only when the daemon's `SessionInfo` reply echoes that field in
`honoured`. On a missing echo, every client path that opens a session —
including `thegn api call sessions.open`, MCP generic dispatch, and
`ControlClient::call_raw` — SHALL kill the freshly opened session and refuse
with `daemon-skew` naming the missing fields rather than report the session as
established.

#### Scenario: Generic sessions.open against an older daemon

- **WHEN** `thegn api call sessions.open` sends `secret_env_file_path` to a
  daemon whose open reply has no matching `honoured` entry
- **THEN** the client kills the new session and returns `daemon-skew` naming
  `secret_env_file_path`

#### Scenario: A client library open against an older daemon

- **WHEN** a typed or generic `thegn-client` `sessions.open` sends a
  security-relevant field and the reply does not list it in `honoured`
- **THEN** the client kills the new session and returns its daemon-skew error

### Requirement: A client-composed launch stays on the client's machine

The terminal UI SHALL build an open request from a locally composed launch only for the local control socket.
For any other address it SHALL send no open request and SHALL show the reason in the pane.
For a peer that did not arrive over the local socket, the local pipe or the owner's in-process handle, the server SHALL ignore `already_capped` and SHALL refuse `secret_env_file_path`, in `sessions.open` and in the `new-terminal` action.

#### Scenario: A new pane against a remote server

- **WHEN** the terminal UI opens a new pane while connected to a TCP, HTTP-origin or Iroh address
- **THEN** no request carrying the client's argv, cwd or env is sent
- **AND** the pane shows why the open was refused

#### Scenario: A non-local peer claims its argv is capped

- **WHEN** a non-local peer sends `already_capped: true`
- **THEN** the server applies its own cap as if the field were absent

#### Scenario: A non-local peer names a secret env file

- **WHEN** a non-local peer sends `secret_env_file_path`
- **THEN** the server refuses the open and adopts no file

### Requirement: The control wire schema is pinned

The control API's wire types SHALL derive a JSON schema emitted to `docs/api/control-v1.json`, and a snapshot test SHALL fail on any wire change that does not regenerate the file (`THEGN_UPDATE_SNAPSHOTS=1`).
Every route object in the schema SHALL carry `req` and `reply`, each a `$ref` to a wire type, an `{"inline": shape}` for an ad-hoc shape, or an explicit `null`.
The routes outside the capability catalog (`/health`, `/pair`, `/v1/pair`, `/v1/events/sse`) SHALL appear under `public`.
The number of inline shapes in `ROUTE_TYPES` SHALL be pinned and may only shrink.

#### Scenario: A silent wire change fails

- **WHEN** a control wire type changes shape without the snapshot being regenerated
- **THEN** the snapshot test fails naming the drift

#### Scenario: Lead and worker capabilities publish typed schemas

- **WHEN** an orchestrator reads the control schema for Lead, approval,
  automation or worker capabilities
- **THEN** each request and reply refers to a registered wire DTO, and each
  request accepted by the Lead skill can be constructed from that schema

#### Scenario: Empty control requests reject undeclared fields

- **WHEN** a client calls `producers.status`, `automations.pause` or
  `automations.resume`
- **THEN** the request body is the published empty request DTO and unknown
  fields are rejected
- **AND** malformed Lead request bodies are authorized before the HTTP adapter
  returns its body error

### Requirement: The gRPC transport is retired

The daemon SHALL NOT serve a gRPC transport. The catalog SHALL have no gRPC
surface, `thegn api coverage` SHALL report only the HTTP, CLI, MCP and plugin
columns, and the build SHALL NOT depend on `tonic`. The `prost` dependency of
the content-addressed store's own protobuf encoding is not part of this
transport retirement; dropping it needs a separate owner-approved change.
HTTP over the Unix socket,
TCP or Iroh is the one network transport. Every intended catalog capability
without a surface SHALL appear in `SURFACE_GAPS` with a specific reason and in
the shrink-only gap ratchet; no unclassified gap is allowed.

#### Scenario: Split resolves and inherits the same live target

- **WHEN** a client splits a missing or exited session over HTTP
- **THEN** the request returns `NotFound` and does not open a session; when
  the target is live, the sibling inherits its worktree, cwd and geometry for
  every field the request leaves unset

#### Scenario: The coverage report has no gRPC column

- **WHEN** a client runs `thegn api coverage`
- **THEN** the report lists only the HTTP, CLI, MCP and plugin surfaces

### Requirement: Daemon shutdown is a routed, scoped verb

The control API SHALL expose `POST /v1/daemon/shutdown` (capability
`daemon.shutdown`, admin scope) performing a graceful daemon shutdown, and
`thegn daemon stop` SHALL drive it over the control socket, degrading with a
clear message when no daemon is running. Local owner-protected unix-socket
requests reach it through implicit admin (`[serve] local_admin`) only when the
listener's verified Unix peer effective UID matches the daemon's effective UID.
TCP callers MUST present an admin-scoped token. The CLI SHALL render
listener-supplied errors, reported scopes, socket paths, aggregate failure or
unknown labels and registry endpoints single-line with terminal controls and
line breaks neutralized, and registry discovery SHALL reject endpoints
containing such characters. Startup diagnostic error chains written to stderr
or the startup log SHALL also remain single-line and terminal-safe.

#### Scenario: An operator stops the daemon from the CLI

- **WHEN** `thegn daemon stop` runs against a live daemon
- **THEN** the daemon shuts down gracefully and the command reports it

#### Scenario: The caller disconnects while the daemon is draining

- **WHEN** an authorized `POST /v1/daemon/shutdown` caller disconnects before
  the daemon's sessions have finished draining
- **THEN** the shutdown still runs to completion, and the daemon exits and
  removes its control socket

#### Scenario: A hostile listener cannot forge stop status lines

- **WHEN** a listener answering `thegn daemon stop` returns a refusal
  containing a newline and a forged status line, or a registry/socket path
  contains controls
- **THEN** each status line and the final aggregate failure or unknown verdict
  stays on one line with no terminal-sensitive character

#### Scenario: Registry endpoint with terminal controls is ignored

- **WHEN** the daemon registry has an absolute current-user-owned socket path
  containing a newline or escape sequence
- **THEN** discovery rejects that endpoint instead of connecting to it

#### Scenario: Startup error diagnostics stay single-line

- **WHEN** an error chain written to the startup stderr detail or log contains
  a newline and escape sequence
- **THEN** the logged and stderr detail each render the chain on one line with
  no terminal-sensitive character

#### Scenario: A signal stops the daemon while event streams are open

- **WHEN** the daemon receives SIGTERM or SIGINT while SSE Events
  streams are open
- **THEN** those streams terminate so graceful serving can finish and daemon
  teardown stops all owned sessions
- **AND** the daemon proceeds to session teardown after a bounded connection
  drain even if a peer stops reading before the stream can observe cancellation

#### Scenario: An operator stops a daemon while an upgrade is waiting on its schema lease

- **WHEN** `thegn daemon stop` runs while an older daemon holds the state database on an older schema
- **THEN** registry discovery reads the existing database without migration and can still stop the daemon

#### Scenario: A non-admin token cannot stop the daemon

- **WHEN** a TCP client whose token lacks `admin` calls
  `POST /v1/daemon/shutdown`
- **THEN** the request is rejected before any shutdown begins

### Requirement: The CLI controls the background daemon

`thegn daemon start` SHALL start the pane daemon in the background, or report
the one already running. `thegn daemon status` SHALL report the live daemon's
pid, version, uptime, live session count and last recorded exit, and SHALL exit
non-zero when none is running or when that cannot be determined.
`thegn daemon restart` SHALL stop the daemon and start it again. It SHALL ask
for confirmation when sessions are live or cannot be counted, and SHALL refuse
without a terminal unless `--yes` is given. It SHALL stop nothing when an
endpoint cannot be checked, when the daemon is a `thegn serve`, or when the
command runs in a terminal the daemon hosts.

`thegn agent run` SHALL start the daemon when `[daemon] enabled` is true and no
listener is present. It SHALL refuse and name the reason when `[daemon] enabled`
is false, when `THEGN_NO_DAEMON` is set, or inside a sandbox. It SHALL NOT start
a daemon beside an endpoint it could not check. Every message that reports a
missing daemon to a CLI user SHALL give the same start command.

#### Scenario: Start, then status

- **WHEN** no daemon is running and the user runs `thegn daemon start`, then
  `thegn daemon status`
- **THEN** status reports the started daemon as running and exits zero

#### Scenario: A headless run starts the daemon

- **WHEN** `thegn agent run` finds no daemon and `[daemon] enabled` is true
- **THEN** it starts the daemon and opens the session on it

#### Scenario: A disabled daemon is not started for a headless run

- **WHEN** `thegn agent run` finds no daemon and `[daemon] enabled` is false
- **THEN** it exits non-zero, names that setting, and starts nothing

#### Scenario: Restart would end live sessions

- **WHEN** `thegn daemon restart` runs without `--yes` and without a terminal
  while the daemon hosts a live session
- **THEN** it exits non-zero and the daemon and its sessions keep running

### Requirement: The pairing web-redeem page is served

`GET /pair` SHALL serve a static, fully self-contained HTML page (no external
assets, restrictive CSP) that reads the pairing code from the URL fragment —
so the code never appears in server request logs — redeems it via
`POST /v1/pair`, and shows the minted token exactly once without persisting
it. The page is unauthenticated like `/health`, and the pinned
unauthenticated-route list grows to exactly `/health`, `/pair`, `/v1/pair`.

#### Scenario: The advertised web form works

- **WHEN** a browser opens the `PairingUrl::web_form()` URL
  (`http://host:port/pair#t=tgp1_…`) for a valid unexpired code
- **THEN** the page redeems the code and displays the scoped `tgc1_` token
  once, and the code is absent from the server's request log

#### Scenario: A served browser client takes over the advertised link

- **WHEN** the server also serves a browser bundle and a browser opens the
  `/pair#t=…` URL without `manual=1`
- **THEN** the page forwards the unspent code to `/#pair=…` on the same origin
  without redeeming it, the browser client redeems it with the same
  single-use, scope and approval rules, and the code stays in the fragment

#### Scenario: Without a bundle the token page stays

- **WHEN** no browser bundle is served, or the fragment carries `manual=1`
- **THEN** the page redeems the code itself and shows the token once

#### Scenario: A bad code fails on the page, burning nothing

- **WHEN** the page submits a malformed or already-redeemed code
- **THEN** the redeem is refused with a clear message and no pairing state
  changes

#### Scenario: A redeemer cannot choose a host-reserved label

- **WHEN** `POST /v1/pair` asks for a Lead label (`lead`, `lead:…`) or a
  `route-to-host:` label
- **THEN** the redeem is refused like a bad code, the code is not consumed,
  and no token carrying that label is minted

#### Scenario: Previously redeemed host-reserved labels lose authority

- **WHEN** an approved token redeemed from a pairing code carries a Lead or
  `route-to-host:` label
- **THEN** authentication refuses it, while a host-minted token with that
  label remains valid

### Requirement: Browser-hosted clients are ordinary paired thin clients

A web client SHALL authenticate exactly like every thin client — redeem a
pairing code, hold a scoped bearer token, answer to `required_scope` — with
no cookie/session or second auth mechanism. Cross-origin access SHALL be off
by default and enabled only by an explicit `[serve] cors_origins` allowlist;
a wildcard origin MUST be rejected at config validation.

#### Scenario: A disallowed origin gets no CORS grant

- **WHEN** a browser script from an origin not in `cors_origins` preflights
  a `/v1` request
- **THEN** the response carries no CORS allowance and the browser blocks the
  call, while non-browser clients are unaffected

#### Scenario: The bearer scheme is matched case-insensitively

- **WHEN** a client sends `authorization: bearer <token>` (any letter case of
  the scheme) over HTTP
- **THEN** the token is verified exactly as for `Authorization: Bearer <token>`

#### Scenario: Lead listener confinement and expiry refresh

- **WHEN** a caller authenticates with a bearer token over HTTP
- **THEN** the listener's Lead confinement is applied and an active Lead token
  slides its expiry using the configured Lead token TTL

#### Scenario: An allowed origin drives the API with its token

- **WHEN** an operator lists a GUI's origin in `cors_origins` and the GUI
  presents a paired token
- **THEN** its `/v1` calls succeed under exactly the token's scopes — no new
  policy surface exists for browsers

### Requirement: Serve can mount a configured static browser bundle

`thegn serve` MAY serve public browser assets from `[serve].browser_bundle_dir`.
The empty default SHALL disable static asset serving, except that the server
image MAY supply a packaged bundle through
`THEGN_SERVE_PACKAGED_BROWSER_BUNDLE_DIR`, used only when the configured value
(file or `THEGN_SERVE_BROWSER_BUNDLE_DIR`) is empty. The value `off` SHALL
disable serving even when a packaged bundle is supplied. A
configured path MUST resolve to an existing directory before the TCP listener
starts; an invalid path MUST refuse startup. Static fallback routing MUST leave
the existing control and pairing routes in place, including their existing
authentication requirements.

#### Scenario: A configured bundle serves public assets

- **WHEN** `browser_bundle_dir` points to a bundle containing an index and
  nested asset
- **THEN** the TCP listener serves both assets without a token while `/v1/me`
  continues to require one

#### Scenario: An invalid bundle path refuses serving

- **WHEN** `browser_bundle_dir` names a missing path or a regular file
- **THEN** `thegn serve` exits with a path diagnostic before announcing or
  opening the TCP listener

### Requirement: Mutating control calls emit audit records

Every control invocation whose required scope is anything other than `read`,
and every authentication or scope rejection, SHALL emit one structured audit
record on the tracing target `thegn::control::audit` carrying the caller's
pairing id and label, the capability id, the target resource, and the
outcome. The target resource SHALL be the caller-supplied resource unchanged
when it is at most 256 bytes, and the fixed marker `<oversized>` when it is
longer; it MUST NOT be a truncated prefix. The marker is valid UTF-8 and is
itself within the 256-byte bound, so every transport keeps audit targets
bounded without cutting a URL before the `@` that log redaction relies on to
mask userinfo. Credential material therefore cannot escape redaction through
truncation. This bound applies to refused calls and to successful calls on
every transport. Records MUST never contain a token secret, and emission MUST
be free when no tracing subscriber is installed.

#### Scenario: A commit from a paired phone is attributable

- **WHEN** a paired client with `git` scope performs `git.commit` while a
  tracing subscriber is installed
- **THEN** one audit record is captured naming the pairing id, `git.commit`,
  the worktree, and outcome `ok`

#### Scenario: A refused call is recorded

- **WHEN** a client whose token lacks `write` calls `sessions.input`
- **THEN** the call is rejected and one audit record is captured with outcome
  `no_scope`, containing no secret material

#### Scenario: An oversized resource is replaced rather than truncated

- **WHEN** a client calls any mutating control verb, refused or successful,
  with a target resource longer than 256 bytes, including a URL whose userinfo
  `@` falls past byte 256
- **THEN** the audit record's resource is the fixed marker `<oversized>` and
  the rendered, redacted audit output contains no credential from the target

#### Scenario: A keyed refusal is recorded once

- **WHEN** a read-scoped client sends an `actions.invoke` request with a valid
  `Idempotency-Key` for an action requiring a higher scope
- **THEN** the call is refused before any key is claimed and one audit record
  is captured with capability `actions.invoke`, the action id as resource, and
  outcome `no_scope`

#### Scenario: A body-addressed mutation names its resource on every transport

- **WHEN** a client calls `sessions.record` or `dispatches.set_status` over
  HTTP, or calls `worktrees.create` with a repo, `folders.assign` with
  a worktree, `zones.assign` with a repo, or `tools.run` with a worktree over
  HTTP
- **THEN** the audit record's resource is the session id, dispatch id,
  worktree or repository the request acts on, not empty

#### Scenario: Agent-hook notifications carry their worktree in audit

- **WHEN** a client pushes a notification with source
  `agent-hook:<agent>@<worktree>` over HTTP
- **THEN** the audit record's resource is the worktree; an ordinary push with
  no agent-hook source keeps an empty resource
- **AND** the delimiter is an `@` in the agent-name portion (which cannot
  contain `/` or `\`) followed by an absolute worktree path (a leading `/` or
  `\`, or a Windows drive prefix such as `C:/` or `C:\`), so an agent name
  containing `@` keeps the whole absolute worktree
- **AND** a relative worktree path still splits at the first `@`, so an agent
  name containing `@` followed by a relative path is ambiguous and the worktree
  is taken from the first `@`

### Requirement: Lead control calls are kept in a local log

The daemon SHALL store one row in the local `lead_events` table for every
audited HTTP control call a Lead-confined caller makes, and for every call it
refuses such a caller: the time, the pairing id and label, the capability id,
the bounded resource, the final outcome, the refusal or failure text returned
to the caller, and redacted arguments when the call arrived on the Lead's
listener. A call admitted by the transport and then refused or failed by the
daemon SHALL be stored once, with the later outcome. A keyed call refused before
its handler runs SHALL be stored with an empty resource, never one derived from
the request path. Successful reads and idempotent replays SHALL NOT be stored.
Calls are stored only once the Lead's listener has started. Storing MUST NOT
block or fail the call. The table SHALL keep the newest 10,000 rows.

Stored arguments MUST NOT contain prompts, messages, comment bodies,
environment values, terminal input or unrecognized strings; these become a
digest, a count or a size. `thegn lead log` SHALL print the rows, and the Lead
footer's last action SHALL describe the newest one in plain words without a
capability id, refusal text or arguments.

#### Scenario: A worker spawn is logged and described

- **WHEN** a Lead calls `workers.spawn` for worktree `/w/repo/x` and it succeeds
- **THEN** one row is stored with capability `workers.spawn` and outcome `ok`
- **AND** the Lead footer's last action reads "opened worker x"

#### Scenario: A refusal keeps its text

- **WHEN** a Lead calls `sessions.open` with a raw `argv`
- **THEN** one row is stored with outcome `lead_confined` and the
  `lead-confined:` text the Lead received

#### Scenario: A keyed retry adds no row

- **WHEN** a Lead sends the same `sessions.open` twice with one
  `Idempotency-Key` and the second is answered from the stored reply
- **THEN** only the first call has a row, and the footer's last action names
  its worktree

#### Scenario: Arguments are redacted

- **WHEN** a Lead's call carries a prompt and environment variables
- **THEN** the stored arguments hold a digest of the prompt and the number of
  variables, and neither the prompt text nor any variable name or value

#### Scenario: Other callers are not logged

- **WHEN** a caller that is not Lead-confined opens a session
- **THEN** no `lead_events` row is stored

### Requirement: Sessions record server-side as asciicast

The daemon SHALL record a session's PTY output as an asciicast v2 file on
request — capability `sessions.record` (`Verb::RecordSession`, scope via
`required_scope`, surfaces HTTP/CLI; deliberately not MCP or plugin in
v1) with start, stop and status operations, and CLI
`thegn session record <id> [--stop]`. Recording is owned by the session
actor, so it MUST continue while no client is attached and MUST stop
(finalizing the file) when the session exits. When no recording is active
the tee MUST cost a single null check per output event — no allocation.
Resizes are recorded as asciicast resize events. Files live under the
per-profile recordings directory (directory 0700, files 0600) unless
`[recording] dir` is nonblank, in which case it is the destination: the value
is trimmed and a leading `~` or `~/` SHALL expand to `$HOME`, with the
remainder always resolved beneath that home, so repeated separators after the
`~/` cannot escape it. Files are bounded by a
configured `[recording] max_bytes` cap that finalizes the file rather than
filling the disk, and the control API returns recording status and path —
never file content. A configured `[recording] dir` that starts with `~` SHALL
expand against a real absolute home in native path bytes, keep a
slash-prefixed suffix under that home instead of replacing it, and fall back to
the per-profile directory when no usable home is available — rather than
selecting a filesystem root or an unrelated absolute path. A session being
recorded MUST show a recording indicator in any attached UI.

#### Scenario: A configured directory overrides the profile default

- **WHEN** `[recording] dir` is set to a nonblank path, including a leading
  `~` or `~/`, and a recording starts
- **THEN** the cast file is written there (still 0600 under an 0700
  directory) and the reported path names that directory, not the per-profile
  default

#### Scenario: Recording survives detach

- **WHEN** a recording is started on a daemon session and every client
  detaches while the process keeps writing
- **THEN** the daemon keeps appending output events to the cast file, and the
  file finalizes when recording is stopped or the session exits

#### Scenario: A recording directory stays under home

- **WHEN** `[recording] dir = "~//tmp"` and HOME is a normal absolute path
- **THEN** casts are written under that home, not under `/tmp`

#### Scenario: A tilde without a usable home falls back

- **WHEN** `[recording] dir` starts with `~` but HOME is empty, unset or a
  filesystem root
- **THEN** casts are written under the per-profile recordings directory

#### Scenario: Off means free

- **WHEN** no recording is active on a session
- **THEN** output handling performs only a null check — no timestamping, no
  allocation, no I/O

#### Scenario: Under-scoped record is refused

- **WHEN** a client whose token lacks the required scope calls
  `sessions.record`
- **THEN** the request is rejected and no file is created

#### Scenario: The size cap finalizes, not truncates

- **WHEN** a recording reaches `[recording] max_bytes`
- **THEN** the writer finalizes a valid cast file, recording status reports
  the cap was hit, and the session itself is unaffected

#### Scenario: Recording is visible at the keyboard

- **WHEN** a session is being recorded and a client is attached
- **THEN** the attached UI shows a recording indicator for that session

### Requirement: Default persistence is visible and controllable

The compositor SHALL surface the persistent lifecycle: a statusbar chip MUST indicate when the focused pane is daemon-backed (glyph-degraded per terminal capabilities), the palette SHALL offer a **Detach** action (quit, keep panes running) and a **Quit and kill sessions** action (best-effort kill of daemon sessions, then quit), and on exit with detached sessions the process MUST print how many sessions were kept and how to reattach. Kill dispatch runs off-loop; the chip is chrome and renders on the existing `Full` damage path.

#### Scenario: Statusbar shows persistence

- **WHEN** the focused pane is daemon-backed
- **THEN** the statusbar shows a persistent-session chip (ASCII-degraded when Unicode glyphs are unavailable)

#### Scenario: Quit and kill leaves nothing behind

- **WHEN** the user invokes "Quit and kill sessions"
- **THEN** all daemon-backed sessions belonging to the UI session are killed best-effort and the compositor exits

#### Scenario: A different quit kind gets its own confirmation

- **WHEN** quit confirmation is enabled, a detach confirmation is open, and the confirmation
  handler receives a quit-and-kill request
- **THEN** the kill confirmation is shown before any sessions are killed

#### Scenario: Exit reports kept sessions

- **WHEN** the compositor exits leaving N > 0 detached daemon sessions
- **THEN** it prints a message stating N sessions were kept running and that `thegn` reattaches / `thegn session list` inspects them

### Requirement: Event feeds accept narrowing filters

WebSocket and SSE observer feeds SHALL accept optional event-kind and
session filters applied per connection after the daemon broadcast. Filters MUST
only narrow authorized data, and an unknown kind MUST fail as a bad request
rather than silently matching nothing.

#### Scenario: Observe one session's activity

- **WHEN** a client subscribes to activity for one session
- **THEN** it receives applicable activity for that session and no unrelated
  session-keyed frames

#### Scenario: Unknown kind is rejected

- **WHEN** a client supplies a kind outside the accepted filter vocabulary
- **THEN** subscription fails with a bad-request error naming that kind

### Requirement: Feed loss is signaled only by opt-in

A subscriber that explicitly opts into lag signaling SHALL receive a `Lagged`
frame carrying the missed-event count when its broadcast receiver falls behind.
A subscriber that did not opt in SHALL retain the legacy skip behavior and MUST
NOT receive the additive frame tag.

#### Scenario: Opted-in slow subscriber learns of loss

- **WHEN** its receiver misses events
- **THEN** it receives the missed count and the stream continues

### Requirement: Control errors have stable machine codes

HTTP error bodies SHALL include a stable code from the closed control-error
taxonomy beside the existing human-readable message. Other public transports
SHALL remain projections of that same taxonomy.

#### Scenario: Caller lacks scope

- **WHEN** a request fails authorization
- **THEN** its HTTP body includes `code: "no_scope"` without removing the
  existing error message

#### Scenario: HTTP framework rejects malformed or unknown requests

- **WHEN** an HTTP request has malformed JSON, exceeds the body limit, or
  targets an unknown route
- **THEN** its response keeps the corresponding 400, 413, or 404 status and
  includes a stable `bad_request`, `resource_exhausted`, or `not_found` code

#### Scenario: JSON extractor rejection keeps its diagnostic

- **WHEN** a JSON request is missing its content type or fails schema
  deserialization
- **THEN** its response keeps the framework's 415 or 422 status, includes the
  `bad_request` code, and retains the safe framework diagnostic as its message

### Requirement: CLI tails the observer feed

`thegn events tail` SHALL stream the observer feed with kind and session
filters, use the CLI's standard emitter for human or NDJSON output, and fail
clearly when no daemon is reachable. It MUST wait on stream readiness rather
than poll. Human frame strings MUST neutralize terminal controls and bidi or
invisible formatting characters, including opaque activity and notice payloads.
NDJSON MUST escape terminal-sensitive characters while decoding to the same
frame values received from the daemon.

#### Scenario: Tail activity as NDJSON

- **WHEN** an operator runs `thegn events tail --kinds activity --json`
- **THEN** one JSON value is emitted per received activity event

#### Scenario: Daemon is absent

- **WHEN** the command cannot connect to the daemon
- **THEN** it exits non-zero with a clear diagnostic instead of crashing

### Requirement: Sessions report an activity state and support conditional waits

The daemon SHALL track a per-session activity state — blocked, working, done,
idle — derived from output, attention signals, and process state, published
edge-triggered on the event feed. A `sessions.wait` capability SHALL block
until the session reaches a named condition (exited, idle, blocked, done, or
output matching a regex) or a caller-supplied timeout elapses, reporting which
fired. An idle wait MUST NOT fire on a just-spawned session that has never been
busy, an output-match wait MUST consider retained scrollback at registration
time, and no state transition may be lost between a waiter's registration and
its first level probe.

The HTTP wait verb SHALL require an explicit `condition` object whose `kind`
is one of `exited`, `idle`, `blocked`, `done` or `output_matches`, and SHALL
reject a missing or unrecognized `kind` as invalid. The HTTP split verb
SHALL accept only `right` or `down` for `dir` (an omitted `dir` means
`right`; an empty or unknown string is rejected), require a live target
session, and inherit the target's worktree, cwd, rows, and columns when the
request leaves those fields empty or zero.

#### Scenario: Wait requires an explicit kind

- **WHEN** a caller sends a wait request with a missing, empty or unknown
  `condition.kind`
- **THEN** the request is rejected as invalid, while an explicit `exited` kind
  waits for the session to exit

#### Scenario: Split validates and inherits its live target

- **WHEN** a caller splits a live session with `dir` omitted, an empty cwd, and
  zero rows and columns
- **THEN** the split uses `right` and inherits the target's worktree, cwd, and
  geometry, while an empty or unknown `dir` string or a non-live target is
  rejected

#### Scenario: A split stays in a remote worktree

- **WHEN** a caller splits a session whose worktree resolves to an SSH or
  provider placement
- **THEN** the sibling shell uses that placement's remote transport and
  workdir instead of opening a shell on the daemon host

#### Scenario: Waiting for a worker to finish

- **WHEN** a caller waits on a session with a done condition and a timeout
- **THEN** the call returns when the session reports done, or returns
  unmatched when the timeout elapses first, and says which happened

#### Scenario: A fresh spawn does not satisfy an idle wait

- **WHEN** a caller waits for idle on a session that has produced no activity
  yet
- **THEN** the wait does not fire until the session has been busy and then
  gone quiet

#### Scenario: A blocked agent is observable

- **WHEN** a session's agent asks for input and the attention signal fires
- **THEN** the session's state reads blocked until user input clears it, and
  waiters on blocked are woken

### Requirement: Dead sessions leave readable tombstones

When a session's process exits, the daemon SHALL retain a tombstone — exit
code and final screen — so a late `sessions.wait` or `sessions.snapshot` still
answers instead of returning not-found. The tombstone MUST be recorded before
the session's exit is announced, and a waiter whose session dies mid-wait MUST
receive the exit code the tombstone holds.

#### Scenario: A late poller reads the corpse

- **WHEN** a caller snapshots a session that exited before the call
- **THEN** the response carries the final screen and exit code rather than a
  not-found error

#### Scenario: A mid-wait death reports its exit code

- **WHEN** a session dies while a caller is waiting on it
- **THEN** the wait resolves with the session's exit code, whichever condition
  was being waited on

### Requirement: The status modal shows only live sessions and preserves probe age

The daemon status modal SHALL omit exited-session tombstones from its session
table and live, attached, and warm counts. When a cached session roster is at
least 15 seconds old, its summary SHALL be amber and include its age even when
the roster has no live rows. Attached-client totals SHALL display the full sum
of the roster's individual counts without 32-bit overflow. Non-zero lease-grace
and idle-exit policies below one minute SHALL display seconds rather than `0m`.
The daemon footprint headline total SHALL include the daemon's sampled RSS only
when the footprint table includes the daemon, so the headline total agrees with
the table's total row.

#### Scenario: Stale daemon sample does not inflate the footprint headline

- **WHEN** the status modal renders an absent or stale daemon registry row that
  retains a non-zero sampled RSS while child processes are present
- **THEN** the footprint headline total counts only the compositor and child RSS
  and equals the displayed footprint table's total row

#### Scenario: A stale roster containing only tombstones has no session table

- **WHEN** the modal reopens with a cached roster containing only exited
  sessions and its probe is still pending after 15 seconds
- **THEN** the sessions summary says `none · as of N ago` in amber and no
  session table is shown

#### Scenario: Large attachment totals remain accurate

- **WHEN** two live sessions each report `u32::MAX` attached clients
- **THEN** the modal displays their combined total without wrapping

#### Scenario: Sub-minute daemon policies remain visible

- **WHEN** lease grace and idle exit are configured to distinct non-zero
  durations below one minute
- **THEN** both policy cells show their respective duration in seconds

#### Scenario: A lagged waiter recovers a still-current state or a death

- **WHEN** a waiter's event-feed receiver lags and the skipped frames include
  its session's exit or an awaited activity transition
- **THEN** the waiter re-checks the session before receiving again and
  resolves with the tombstone's exit code, or with the awaited state when the
  actor's current state still satisfies that wait

### Requirement: Issue and dispatch orchestration are catalog capabilities

thegn SHALL expose orchestration operations as capability-catalog rows
projected across the control surfaces: listing and reading tracker issues
(read scope), updating and commenting on issues (write scope), listing the
agent-dispatch roster (read scope), recording and re-statusing dispatches
(write scope), and creating a worktree (git scope) — optionally from an issue
id, deriving the branch from the tracker's branch hint and linking the issue.
Each row MUST be gated by `required_scope`, implemented on each surface or
recorded as an explicit gap, and MUST work with no agent configured (the
operations are plain tracker, git, and roster reads/writes).

#### Scenario: A supervisor enumerates the board and the roster

- **WHEN** a caller with read scope lists issues filtered by status and lists
  dispatches
- **THEN** both return machine-readable rows from the tracker router and the
  durable roster, without spawning anything

Issue branch hints MUST pass local branch-creation name validation. Invalid
hints, including `HEAD`, MUST fall back to the slugified issue number. If that
fallback is also unusable, the operation MUST refuse before creating a branch.

#### Scenario: Creating a worktree from an issue

- **WHEN** a caller with git scope creates a worktree naming an issue id
- **THEN** the branch derives from the tracker's branch hint (with the naming
  fallback), the worktree is registered, and the issue is linked to it

#### Scenario: An unusable issue branch hint

- **WHEN** a tracker returns a branch hint that cannot be created as a local
  branch, including the reserved name `HEAD`
- **THEN** the slugified issue number is used when it is a valid branch name,
  and the operation is refused when no usable seed exists

#### Scenario: A write without write scope is refused

- **WHEN** a caller whose scope set lacks write invokes an issue update or a
  dispatch status change
- **THEN** the operation is refused naming the missing scope, on every surface
  that projects it

### Requirement: The dispatch put verb carries the pipeline columns

The `dispatches.put` payload SHALL accept the pipeline fields — stage, parent
row, session, artifact path — as optional, default-absent fields, and the created
row returned to the caller SHALL include them. No additional verb, capability row
or scope SHALL be introduced for them: one append-only writer carries the whole
row, so no mutable stage field exists on the wire for the system to advance.

#### Scenario: A client written before the fields exist

- **WHEN** a client posts a payload carrying only issue, worktree and agent
- **THEN** the call succeeds unchanged and the created row's pipeline fields are
  absent

#### Scenario: A pipeline dispatch over the control plane

- **WHEN** a client posts a payload including the pipeline fields
- **THEN** the created row is returned carrying every one of them

### Requirement: Stage launch replay is bound to the original open request

The daemon SHALL bind a stage launch id to the complete serialized `sessions.open`
request and authenticated caller identity for the lifetime of its in-memory launch
registry. A repeated id with an identical request and caller MAY replay the original
session; reuse with any changed request field or caller SHALL be refused. The
registry SHALL retain only a digest of the request, not its prompt or environment
contents. When its bounded registry has no slot for a new launch, the daemon SHALL
refuse admission without evicting an unexpired replay record. An automatic stage
advance SHALL reserve registry capacity before creating its child dispatch row; when
capacity is unavailable, the parent remains eligible for a later advance retry. After
the dispatch row has published a session id, a retry after daemon restart SHALL
resolve through that row's current run generation, stage issuer, worktree, and
session id, and SHALL refuse to spawn another session when the published identity
cannot be verified. This recovery does not cover a daemon crash between process
creation and dispatch-row publication.

#### Scenario: A retry repeats the same stage open

- **WHEN** a stage open is retried with the same launch id, request, and caller
- **THEN** the daemon replays the original session without opening a second one

#### Scenario: A full launch registry leaves an automatic advance retryable

- **WHEN** the launch registry has no slot for the next stage
- **THEN** the executor leaves the parent without a reserved child row, and a later
  retry after capacity becomes available may advance that same parent once

#### Scenario: A launch id is reused for a changed stage open

- **WHEN** a request reuses a launch id but changes its caller, row, worktree,
  config, prompt, or other open field
- **THEN** the daemon refuses the request as a launch identity mismatch

#### Scenario: A published stage launch is retried after daemon restart

- **WHEN** a stage request is retried after restart for a row whose run is already
  published
- **THEN** the daemon returns the session only when the row issuer, worktree, and
  live session identity match, and refuses without spawning otherwise

### Requirement: A guarded push command inbox maps signed messages to catalog capabilities

thegn SHALL optionally accept phone-initiated commands through a push command
inbox that is **off by default** and hosted by the daemon process (never the
UI event loop; unavailable — with a reason — when the daemon is disabled).
When `[notifications.push.inbox]` is enabled it MUST require a SecretRef
`inbox_secret` and a non-empty capability `allow` list (enabling without
either is a startup configuration error). The daemon subscribes to the
configured command topic; each message is a versioned JSON envelope
(`v, id, ts, cap, params, mac`) and SHALL be executed only when ALL hold: the
HMAC over the canonical envelope verifies against `inbox_secret`; `ts` is
within the freshness window and `id` has not been seen (replay protection;
a still-fresh id MUST NOT be forgotten to make room, so when the bounded
replay cache is full of fresh ids a new message is refused, failing closed);
`cap` is in the `allow` list; `required_scope(cap)` is within the configured
`scopes` ceiling; and the capability is not admin-scoped (admin capabilities
are refused unconditionally, regardless of config). Execution MUST route
through the same capability-catalog dispatch as the control API — the inbox
is a projection of the one catalog, never a second policy table and never a
shell command. Canonical JSON SHALL sort object keys recursively so equivalent
parameter objects produce the same signed bytes regardless of insertion order.
Failed verification, replays, and refused capabilities SHALL
be dropped with counters visible to doctor/logs; replies to an optional reply
topic MUST be truncated to a fixed size cap and SHALL publish to the configured
outbound ntfy server and token on `reply_topic` explicitly, independently of
any named outbound sinks.

#### Scenario: Replies ignore named outbound sinks

- **WHEN** the inbox has `reply_topic` set and outbound push configures named
  sinks
- **THEN** command replies target the explicit reply topic on the outbound
  ntfy server and token, not a named sink

#### Scenario: A signed, allowlisted read command executes

- **WHEN** the inbox is enabled with `allow = ["worktree.list"]` and a fresh,
  correctly signed envelope for `worktree.list` arrives on the command topic
- **THEN** the capability executes through the catalog dispatch under the
  configured scope ceiling and its truncated result is published to the reply
  topic (when one is configured)

#### Scenario: Tampered, replayed, or unlisted commands are refused

- **WHEN** an envelope arrives with a bad MAC, a stale timestamp, a
  previously seen id, a capability outside the allow list, or an admin-scoped
  capability
- **THEN** nothing executes; the message is dropped and the corresponding
  refusal counter increments

#### Scenario: Off by default means no subscription exists

- **WHEN** `[notifications.push.inbox]` is absent or `enabled = false`
- **THEN** thegn opens no subscription to any command topic and no
  phone-initiated command path exists

#### Scenario: Enabling without a secret is a configuration error

- **WHEN** the inbox is enabled with no `inbox_secret` (or an empty `allow`
  list)
- **THEN** startup surfaces a configuration error naming the missing key, and
  the inbox does not start

#### Scenario: A secret ref that names nothing is a configuration error

- **WHEN** the inbox is enabled with `inbox_secret = "env:"` or `"file:"` (a
  ref prefix with an empty or whitespace-only operand)
- **THEN** `thegn config validate` reports an `inbox_secret` shape error, the
  same as for a raw token, rather than passing and failing later to resolve

### Requirement: Configured-agent opens retain only their effective native identity

For a fresh headless `agent:` open, the daemon SHALL mint a UUID and pass it to
the selected harness only when that harness supports assigned session ids.
Caller-supplied `native_session_id` values MUST NOT become the identity of a
fresh conversation on such a harness. The retained live-session recipe SHALL
record the id passed to the launched harness; if an assignable harness receives
no id, the recipe SHALL leave the native id absent. For harnesses the daemon
cannot assign an id to, a valid caller-supplied native id remains available to
the recipe. Backend selection SHALL be applied before identity assignment and
recipe retention, so the recorded harness and native identity describe the
backend that actually launches.

#### Scenario: Fresh Claude identity is daemon-assigned

- **WHEN** a fresh headless Claude launch includes a caller-supplied native id
- **THEN** the daemon supplies a newly minted UUID when entropy is available,
  and the live recipe records that UUID; if entropy is unavailable, the
  harness receives no assigned id and the recipe records no native id

#### Scenario: Backend selection controls native identity

- **WHEN** an agent role selects a named backend with a different harness
- **THEN** the daemon assigns identity according to that selected harness and
  retains that harness in the live recipe

### Requirement: A live session forks into a new sibling session

The daemon SHALL fork a live session — capability `sessions.fork`
(`Verb::ForkSession`, same required scope as `sessions.open`, non-streaming
surfaces) — by opening a **new** session from the source's retained resolved
spawn recipe: same argv/cwd/env for raw-argv sessions, a freshly re-resolved
composition (command, sandbox, environment) for `agent:`-launched sessions,
with cwd/worktree overridable. The fork MUST be a new process with a new
session id and pid; the source session MUST be unaffected. The daemon SHALL
retain spawn recipes in memory only for the lifetime of the live session —
never persisted to the database or tombstones and never returned over the
API — so forking a dead session fails with a clear error naming
`sessions.open` as the alternative. Resource-cap wrapping MUST be re-applied
to the fork by the daemon regardless of how the source was capped, and the
forked PTY SHALL inherit the source's current rows and columns. When `harness`
is supplied, `session` is a native id from `agent.sessions`; the selected
harness's `FORK` operation is authoritative. If an `agent` is supplied, its
configured provider MUST match that harness, otherwise the request is refused.
When a live configured-agent recipe has no native session id, a live fork MUST
fail before spawning with an error that identifies the source harness and says
its native session id is unavailable.

#### Scenario: Fork re-runs the recipe

- **WHEN** a client forks a live session opened with argv `["npm","run","dev"]`
  in `/w/app`
- **THEN** a new session spawns running `npm run dev` in `/w/app` with a new
  session id and a different pid, and the source session keeps running
  untouched

#### Scenario: Agent launches re-resolve, never replay

- **WHEN** a session opened via an `agent:` launch is forked after the
  agent's credentials were rotated
- **THEN** the fork's environment is composed fresh at fork time (current
  config and credentials), not replayed from the source's spawn

#### Scenario: A dead session cannot fork

- **WHEN** a client forks a session that has exited
- **THEN** the daemon returns an error stating the session has exited and
  that `sessions.open` starts the command anew, and no process spawns

#### Scenario: Recipes never leak

- **WHEN** any control API response describes a session (listing, snapshot,
  fork result)
- **THEN** it never includes the retained env pairs, and the state database
  contains no spawn environment for any session

#### Scenario: Fork preserves a live resize

- **WHEN** a client resizes a live source to 41 rows by 137 columns and forks
  it
- **THEN** the new PTY starts at 41 rows by 137 columns and the source remains
  at its existing size

#### Scenario: Recorded harness selection is authoritative

- **WHEN** a client forks native id `native-1` with `harness=claude` and a
  configured agent whose provider is `codex`
- **THEN** the request is rejected without spawning; with a Claude-configured
  agent, the Claude harness fork command is used while the agent's current
  credentials and sandbox are composed

### Requirement: Forks carry lineage and optional scrollback context

A forked session's environment SHALL carry `THEGN_FORKED_FROM` (the source
session id) beside the standard identity variables, and `SessionInfo` SHALL
expose `forked_from` so listings and UIs can show lineage. When the fork
requests scrollback hand-off, the daemon SHALL write the source's retained
scrollback tail as plain text to an owner-only file under the per-profile
state dir, expose its path as `THEGN_FORK_SCROLLBACK` in the fork's
environment only, and best-effort delete it when the forked session exits.
The forked pane's screen MUST show only output the forked process itself
wrote — the source's output is never replayed into the new emulator.

#### Scenario: The fork can find its parent

- **WHEN** a forked session's process reads its environment
- **THEN** `THEGN_FORKED_FROM` names the source session, and
  `thegn session list --json` shows the fork's `forked_from`

#### Scenario: Scrollback rides a file, not the screen

- **WHEN** a fork is created with scrollback hand-off from a source with
  retained history
- **THEN** the fork's `THEGN_FORK_SCROLLBACK` names a 0600 file containing
  the source's scrollback tail, and the fork's terminal shows only the new
  process's own output

### Requirement: Fork placement and worktree fork compose existing flows

Forking from the CLI (`thegn session fork <id>`) or the UI (`fork-session`
action on the focused pane) SHALL place the fork through the existing adopt
intent — a running compositor grafts it as a split beside the source pane, or
a new tab on request; with no compositor attached the fork simply exists in
the daemon. A worktree fork SHALL first create a new worktree branched from
the source session's worktree via the existing worktree-creation path, then
fork the session with an absolute cwd inside the source worktree remapped
into it; a worktree-creation failure MUST leave the source session and
layout untouched, and a fork failure after worktree creation MUST report the
surviving worktree rather than deleting it. With the daemon disabled, fork
MUST degrade with a clear message that it requires the daemon. The CLI MUST
refuse a relative `--cwd` before contacting the daemon (the daemon, possibly
remote, would resolve it against its own working directory), and MUST refuse
`--fork-worktree` combined with an explicit `--worktree` rather than silently
dropping one.

#### Scenario: Fork lands beside its source

- **WHEN** the user invokes `fork-session` on a focused daemon-backed pane in
  a running compositor
- **THEN** the forked session is grafted as a sibling split beside the source
  pane

#### Scenario: A failed UI fork is reported

- **WHEN** a UI fork request cannot reach the daemon or the daemon refuses it
- **THEN** the compositor shows an alert toast with the failure reason

#### Scenario: Fork into a fresh worktree

- **WHEN** the user forks with worktree fork from a session whose cwd is
  `src/api` inside worktree `feat-x`
- **THEN** a new worktree is branched from `feat-x`, and the fork starts in
  the new worktree's `src/api`

#### Scenario: Relative cwd is refused before daemon contact

- **WHEN** the user runs `thegn session fork s1 --cwd src` or
  `thegn session fork s1 --fork-worktree --cwd src`
- **THEN** the command names `--cwd` in its refusal before contacting the
  daemon, and creates or spawns nothing

#### Scenario: Explicit worktree conflicts with worktree fork

- **WHEN** the user runs
  `thegn session fork s1 --fork-worktree --worktree /x`
- **THEN** the command is refused with a message naming the offending option,
  and nothing is created or spawned

#### Scenario: No daemon, clear answer

- **WHEN** `[daemon] enabled = false` and the user invokes fork
- **THEN** the action fails with a message naming the daemon requirement, and
  nothing spawns

### Requirement: Fork is projected by the complete control catalog

The `sessions.fork` capability SHALL be mapped to `Verb::ForkSession`, use the
same write scope as `sessions.open`, be non-streaming, and have
`SurfaceSet::ALL`. HTTP, CLI, MCP, and plugin generic calls SHALL project
the same catalog row. MCP SHALL expose flat scope-checked arguments for
`session`, optional `harness`, `agent`, `cwd`, and `worktree`, and boolean
`scrollback`, `adopt`, and `tab`; it SHALL NOT accept raw argv or arbitrary env.
The wire request and response SHALL use those fields plus additive optional
`SessionInfo.forked_from`.

#### Scenario: MCP exposes the catalog fork operation

- **WHEN** a caller has the `sessions.open` write scope and lists or invokes
  the MCP state tools
- **THEN** `sessions_fork` is advertised and dispatches the same scope-checked
  operation as the control API

### Requirement: Unix peer credentials reach authorization context

On supported Unix platforms, the listener SHALL retrieve each accepted peer's
effective UID with the native credential API and carry an immutable verified,
mismatched, or unavailable peer result through HTTP and WebSocket
authorization context. A socket path or listener-level locality flag MUST NOT
stand in for authenticated peer identity.

#### Scenario: Credential retrieval succeeds

- **WHEN** a Unix client connects to the local control socket
- **THEN** request authorization receives the peer effective UID captured from
  the accepted stream

### Requirement: Implicit local Admin requires the same authenticated local principal

When `local_admin = true`, implicit Admin SHALL be granted only when a verified
peer effective UID equals the daemon effective UID on Unix, or a verified
named-pipe client SID equals the daemon process user SID on Windows. Windows
named pipes SHALL use a protected DACL restricted to the daemon user and SYSTEM,
and SHALL reject remote clients. Mismatched or unavailable credentials SHALL
require an otherwise valid scoped token or be rejected; they MUST NOT be
silently upgraded. When `local_admin = false`, all peers SHALL use ordinary
token policy regardless of local identity. Credential selection SHALL precede
local peer evaluation: HTTP SHALL select a presented bearer or `x-api-key`
credential, before considering implicit Admin. The private local pairing revoke route SHALL reject any
presented credential, even when the peer matches the daemon identity. These
precedence rules apply to ordinary credentials as well as device credentials.

#### Scenario: Same UID succeeds implicitly

- **WHEN** local Admin is enabled, no credential is presented, and the verified
  peer/daemon UIDs match
- **THEN** the local request receives implicit Admin

#### Scenario: Unknown UID fails closed

- **WHEN** credential retrieval is unavailable and no token is supplied
- **THEN** authorization rejects the request rather than granting Admin

#### Scenario: Same Windows SID succeeds implicitly

- **WHEN** local Admin is enabled, no credential is presented, and the verified
  named-pipe client SID equals the daemon process user SID
- **THEN** the local request receives implicit Admin

#### Scenario: Unknown or mismatched Windows SID fails closed

- **WHEN** named-pipe client identity is unavailable, malformed, or differs
  from the daemon process user SID
- **THEN** authorization requires a valid scoped token or rejects the request

#### Scenario: Local Admin is disabled

- **WHEN** a same-UID peer connects with `local_admin = false`
- **THEN** it must present the ordinary scoped token

### Requirement: Device credentials are verified and policy-checked over HTTP

After a control token's secret is verified, a row with a device kind SHALL
carry a parseable stored device policy and its stored bound peer into the
authorization context. Missing or invalid policy SHALL reject the credential
as unauthorized, including when the request also has a same-UID Unix peer.
Device credentials SHALL take precedence over implicit local Admin when
presented, SHALL never receive implicit local Admin, and SHALL never be Lead-
confined by their label or listener. `AuthCtx::local_admin()` and ordinary
token rows SHALL have no device context. At the HTTP authorization gate, the
required scope SHALL be checked first, followed by the stored device policy.
A policy refusal SHALL return HTTP 403 with the policy refusal text and emit
an audit record with outcome `device_policy` before any handler action. A
missing scope SHALL retain the existing `no_scope` outcome. Device policy
checks the routed verb and the decoded request shape; PTY input length SHALL
include the appended Enter byte. A device credential presented from a local
peer or over TCP SHALL be refused with the text `invalid or revoked token`,
exactly as for an unknown bearer so the daemon does not reveal which bearers
are valid device tokens, emitting one audit record with outcome
`device_policy` before scope is checked, implicit Admin is granted, or any
handler action runs. Ordinary and Lead tokens are unaffected. Session and
worktree target restrictions are specified by M-POL-6. `actions.invoke`, which
authorizes outside the shared gate, SHALL apply the same device policy check
and refusal, both directly and in the durable idempotency middleware before a
key is claimed. A device credential SHALL NOT mint a WebSocket ticket (a
ticket carries no peer to bind). Device `git.*` verbs SHALL be limited to the
worktrees in the device policy, and the cross-worktree `views.*` and `events`
feeds SHALL be refused to device credentials.

#### Scenario: Device policy permits an in-scope HTTP verb

- **WHEN** a device bearer has a valid secret, a parseable stored policy, the
  required scope, and the policy allows the routed verb
- **THEN** HTTP allows the request and authentication loads the policy and
  bound peer into the authorization context

#### Scenario: A policy refusal is returned and audited before dispatch

- **WHEN** a scoped device bearer requests a verb that its policy refuses
- **THEN** HTTP returns 403 with the refusal text, emits one
  `thegn::control::audit` record with outcome `device_policy`, and does not
  invoke the handler action

#### Scenario: Scope remains required for policy-allowed verbs

- **WHEN** a device policy allows a verb but its bearer lacks the required
  scope
- **THEN** HTTP rejects the request with the existing `no_scope` audit
  outcome before checking device policy

#### Scenario: The default phone policy allows identity and session listing

- **WHEN** a phone bearer with read scope requests `me` or `sessions.list`
- **THEN** HTTP allows both requests under the default phone policy

#### Scenario: A phone reads the protocol version

- **WHEN** a phone bearer with read scope requests `hello`, under the default
  policy or a stored policy that allows `me` but predates `hello`
- **THEN** HTTP returns the greeting with `proto`

#### Scenario: The default phone policy refuses session opening, killing and pairing

- **WHEN** a phone bearer with admin scope requests `sessions.open`,
  `sessions.kill`, or pairing issuance
- **THEN** HTTP refuses each request under device policy and dispatches no
  handler action

#### Scenario: Device input limits include Enter

- **WHEN** a phone sends decoded PTY input whose size equals the stored cap
  after Enter is appended
- **THEN** HTTP allows the request, while input one byte above the cap is
  refused before dispatch

#### Scenario: Device policy is missing or corrupt

- **WHEN** a device bearer has no policy or its policy cannot be parsed
- **THEN** HTTP authentication returns the existing unauthorized response,
  even for a same-UID Unix peer

#### Scenario: Device credentials are presented on a local transport

- **WHEN** a device bearer is presented with a matching local peer
- **THEN** the bearer is evaluated as a credential, never as implicit Admin,
  and is refused with a `device_policy` audit record before granting scope

#### Scenario: Tokenless same-UID local access remains available

- **WHEN** a same-UID Unix peer sends no bearer credential
- **THEN** existing implicit local Admin and local-only management behavior
  remain available

### Requirement: Local Admin requires secure socket ownership and modes

With implicit local Admin enabled, startup SHALL verify owner-controlled run
directory/socket ownership and restrictive modes. A hardening failure SHALL be
surfaced by startup/doctor and MUST disable/refuse implicit Admin rather than
continue as a silent best-effort downgrade.

#### Scenario: Socket chmod fails

- **WHEN** the daemon cannot establish the required private socket mode
- **THEN** it refuses or disables implicit local Admin and reports the exact
  remediation

#### Scenario: Owner-owned parent lacks read permission

- **WHEN** a Unix control parent is owned by the daemon user with mode `0300`
- **THEN** startup hardens it to `0700` through a pinned no-follow descriptor
  and verifies the resulting mode

#### Scenario: Owner-owned parent cannot be safely repaired

- **WHEN** a Unix control parent cannot be hardened through a held no-follow
  descriptor, such as an owner-unsearchable directory on macOS
- **THEN** startup refuses the directory instead of chmodding through a
  pathname and reports the exact remediation

### Requirement: Private daemon fallback reclamation probes are bounded

When first-launch startup reclaims private temporary daemon-runtime directories,
socket liveness probes SHALL have a finite deadline while the state allocation
lock is held. A probe timeout or uncertain socket error SHALL preserve the
candidate directory; only a missing or positively refused endpoint may be
treated as stale.

#### Scenario: A fallback socket does not accept promptly

- **WHEN** startup probes a candidate socket whose listener cannot complete a
  connection before the probe deadline
- **THEN** daemon allocation proceeds after the bounded probe and preserves the
  candidate as potentially live

### Requirement: Startup and request probes have bounded waits and owned cleanup

Startup discovery, configured and legacy daemon socket probes, daemon health and
scope checks, Git and Nix metadata probes, SSH and runtime capability probes, and
the bubblewrap availability cache SHALL have finite wait budgets. A timeout or
incomplete daemon discovery MUST preserve an occupied endpoint as unverified and
MUST NOT trigger a duplicate daemon spawn. A daemon child launched by a client
SHALL remain owned by startup until readiness; if it misses the readiness budget,
that attempt SHALL terminate and reap it. Subprocess probe timeouts SHALL retain
a typed timeout outcome and terminate/reap the supervised child before releasing
their admission slot. Shared probe-cache locks MUST NOT be held across filesystem
or subprocess work, and callers MUST bound lock contention.

#### Scenario: Registry discovery is delayed

- **WHEN** registry discovery exceeds its startup budget while the configured
  daemon endpoint is assessed
- **THEN** the endpoint is still assessed, discovery remains inconclusive, and
  startup refuses to spawn a second daemon

#### Scenario: A healthy daemon withholds its scope reply

- **WHEN** a listener answers health but times out on the scope route
- **THEN** startup treats the endpoint as unverified and does not spawn beside it

#### Scenario: A launched daemon misses readiness

- **WHEN** the child launched by a startup attempt does not become ready before
  the readiness deadline
- **THEN** the attempt terminates and reaps that child before returning

### Requirement: Token-required portability mode is explicit

Platforms or filesystems without reliable Unix peer credentials or ownership/
mode enforcement SHALL have a documented token-required mode. That mode SHALL
retain the local socket transport without claiming same-UID authentication.

#### Scenario: Peer credentials are unsupported

- **WHEN** the platform adapter cannot authenticate a peer UID
- **THEN** scoped tokens remain usable and docs/doctor identify that implicit
  Admin is unavailable

### Requirement: Peer authorization is covered and documented

Tests SHALL cover same-UID success, mismatched UID with/without token,
unavailable UID, `local_admin = false`, and permission-hardening failure.
Comments and architecture/configuration docs MUST describe enforced behavior,
not a permissions-only assumption.

#### Scenario: A comment promises same UID

- **WHEN** local-socket authorization is documented as same-UID
- **THEN** the corresponding integration test proves native peer verification

### Requirement: Remote confidentiality has an explicit threat model and decision

The project SHALL persist an architecture decision covering passive observers,
active interception/downgrade, bearer replay, pairing, terminal streams, event
feeds, reverse proxies/tunnels, and certificate/fingerprint ownership. It
SHALL select and document native TLS, a strict trusted termination contract, or
both; each supported topology MUST define which component owns confidentiality
and how the server establishes that topology.

#### Scenario: A deployment chooses a supported topology

- **WHEN** an operator exposes the control plane beyond loopback
- **THEN** documentation and config identify the selected encryption boundary
  and its certificate/fingerprint or trusted-terminator ownership

### Requirement: Plaintext non-loopback exposure fails safe

Loopback SHALL remain the safe default. A plaintext non-loopback listener that
is not behind a server-verifiable supported secure boundary MUST be rejected by
default. If an unsafe escape hatch is retained, it SHALL require an explicit,
clearly named opt-in from a trusted config layer and MUST NOT be enabled by
defaults, repository overlays, or an unrelated bind-address change.

#### Scenario: Bind widening alone is refused

- **WHEN** configuration changes the listener from loopback to `0.0.0.0`
  without selecting a supported secure topology or unsafe opt-in
- **THEN** validation/startup refuses the listener with actionable guidance

#### Scenario: Root-dot localhost stays safe loopback

- **WHEN** a direct loopback listener advertises a root-dot localhost name such
  as `localhost.` or `thegn.localhost.`
- **THEN** validation classifies the advertised host as loopback and accepts
  the plaintext loopback listener

### Requirement: Every TCP control surface shares confidentiality policy

HTTP requests, WebSocket/SSE event and PTY streams, pairing, and advertised
control URLs SHALL derive from the same resolved confidentiality policy. No
surface MAY remain plaintext or advertise an insecure scheme while another
claims the endpoint is secure.

#### Scenario: Secure HTTP implies secure streams

- **WHEN** a secure remote topology is selected
- **THEN** HTTP and WebSocket integration tests all traverse the selected
  encryption boundary and retain scoped token authorization

### Requirement: Pairing and URL handling do not leak bearer material

Pairing and advertised control URLs SHALL encode the actual selected scheme and
topology. Token material MUST NOT be logged or persisted in audit text or
generated deployment artifacts; encryption MUST NOT replace required bearer
scope checks.

#### Scenario: A pairing flow is logged

- **WHEN** pairing creates or displays a secure remote connection
- **THEN** diagnostics may name the endpoint/topology but omit the token and
  persisted URLs contain no reusable bearer credential

### Requirement: Direct Iroh pairing uses the existing scoped control authority

The opt-in direct Iroh control listener SHALL use a dedicated control ALPN,
explicit direct IP socket addresses, and an endpoint ID authenticated by the
Iroh handshake. It SHALL disable relay and address lookup and SHALL serve the
existing control router with implicit local administration disabled. Pairing
SHALL redeem the existing expiring single-use code and every later request
SHALL verify the resulting scoped token against the existing revocation store.
The direct control transport SHALL remain separate from sandbox `ExecReq`
transport and existing SSH/dumbpipe host behavior. A direct pairing redeem reply
SHALL be refused before storage or display when its token is malformed, is a
pairing code rather than a control token, or has an id that does not match
`pairing_id`, or when its `scopes` are not a canonical list from the protocol
scope vocabulary. Direct pairing output SHALL redact credential-shaped tokens
echoed in peer metadata on both human and JSON paths.

#### Scenario: A malformed direct pairing reply is refused

- **WHEN** a peer returns a redeem reply whose token is malformed, is a pairing
  code, or has an id that does not match `pairing_id`, or whose scopes are
  outside the protocol scope vocabulary
- **THEN** redeem refuses the reply without storing or printing its token

#### Scenario: A direct invitation is redeemed and reused

- **WHEN** a peer redeems a valid invitation and then reconnects to the
  invited endpoint ID using its explicit direct addresses
- **THEN** the peer receives only the code's scopes and can make an authorized
  control request over the separate Iroh control ALPN

#### Scenario: Direct control has no implicit local administrator

- **WHEN** a QUIC peer connects to the direct control listener without a
  bearer token
- **THEN** protected routes reject the request even if the listener process
  also owns a local Unix socket that grants same-UID administrator access

#### Scenario: One peer cannot exhaust the direct control listener

- **WHEN** a QUIC peer that knows the public endpoint ID opens many
  connections, opens extra streams, or stalls or idles on an HTTP request head
- **THEN** the listener holds at most four live connections per remote
  endpoint ID (closing extra ones after the handshake), grants one
  bidirectional stream and no unidirectional streams per connection, and
  closes a connection whose request head (including a keep-alive wait) is not
  complete within ten seconds, so other peers can still connect

#### Scenario: Direct pairing is revoked or cannot be redeemed

- **WHEN** a code is expired, already redeemed (except a phone code its bound
  endpoint may still redeem again), or presented to a different endpoint, or a
  redeemed token is revoked
- **THEN** the normal pairing/authentication path refuses it and does not grant
  broader local administrator authority

#### Scenario: Direct pairing does not echo a bearer credential

- **WHEN** a direct peer echoes its bearer token in a pairing reply or `/v1/me`
  metadata field
- **THEN** both human-readable and JSON output replace the credential-shaped
  token instead of printing it, while legitimate metadata stays parseable with
  its original value

#### Scenario: No direct IP path exists

- **WHEN** the invited peer cannot reach an explicit IP socket address
- **THEN** connection fails with a direct-connect error; the client does not
  query an address lookup service or fall back to a relay

### Requirement: Direct Iroh control listener bounds unauthenticated connections

The direct Iroh control listener SHALL admit at most 8 concurrent connections
that have not yet passed credential authentication (a bearer token or
WebSocket ticket) in addition to its per-endpoint and per-peer limits. A
connection SHALL leave that pre-auth pool once one of its requests passes
credential authentication, and SHALL be closed if none does within 5 seconds of
admission. A connection whose endpoint id equals the `bound_peer` of a live
(approved, unrevoked, unexpired) token SHALL bypass the pre-auth pool and its
deadline. Unauthenticated `/health` requests and requests awaiting pairing
approval SHALL NOT promote a connection, so such clients are dropped after 5
seconds and re-dial.

#### Scenario: Free endpoint ids cannot lock out a bound client

- **WHEN** an attacker holds the 8 pre-auth slots with idle connections from
  freshly generated endpoint ids and dials further connections
- **THEN** the further unbound connections are closed with
  `too many unauthenticated connections`, and a client whose endpoint id is the
  `bound_peer` of a live token still connects and is served

#### Scenario: Silent connection hits the pre-auth deadline

- **WHEN** a connection sends no credential-authenticated request for 5 seconds
- **THEN** the listener closes it and frees its pre-auth slot

### Requirement: Direct Iroh control connections multiplex bounded streams

The direct Iroh control listener SHALL accept multiple bidirectional streams
on each authenticated connection and expose each stream as an independent
Axum IO with the connection's authenticated peer identity. It SHALL limit each
endpoint to 32 concurrent connections and each connection to 64 concurrent
bidi streams. The endpoint SHALL advertise the per-connection bidi limit to
QUIC peers, and the listener SHALL enforce the same limit before handing a
stream to Axum. Streams beyond the limit SHALL be refused without delaying the
acceptance of other streams or consuming capacity on another connection.
Closing an Axum IO SHALL close only its QUIC stream and SHALL NOT close sibling
streams on the same connection.
The listener SHALL close a connection after 30 seconds with no active bidi
streams, measuring the idle interval from the transition to zero active
streams without extending it for refused streams, while retaining the existing
five-second deadline for its first stream.

#### Scenario: Concurrent requests share one connection

- **WHEN** a client opens multiple HTTP or WebSocket streams on one direct Iroh
  connection, including while another stream is stalled
- **THEN** the listener accepts each stream independently and preserves the
  same authenticated peer identity on each Axum IO

#### Scenario: One connection exhausts its bidi stream capacity

- **WHEN** 64 bidi streams are active and a peer opens another bidi stream
- **THEN** QUIC refuses additional stream admission on that connection while
  streams on another connection remain admissible

#### Scenario: An unused control connection is closed

- **WHEN** an authenticated connection has no active bidi streams for 30
  seconds, or opens no first stream within five seconds
- **THEN** the listener closes the connection and releases its connection slot

### Requirement: The Iroh control client keeps one persistent session

A control client for an Iroh address SHALL own one Iroh endpoint and at most
one QUIC connection to the daemon. It SHALL connect on its first request, not
when it is constructed, and SHALL carry each HTTP request and each WebSocket on
its own bidirectional stream of that connection, so later requests make no new
handshake. Clones of a client SHALL share the session. When the connection is
closed or a stream cannot be opened on it, the next request SHALL dial again
with the same endpoint identity; a request that was already in flight on the
lost connection SHALL fail and SHALL NOT be replayed. A dial SHALL have its own
time limit, shorter than the default connect timeout. When a dial fails,
expires, or is cancelled by its caller, the client SHALL discard its endpoint,
and the next request SHALL bind a new one with the same endpoint identity. The client SHALL treat a
wall-clock advance that exceeds the monotonic-clock advance by more than five
seconds between uses as a resume from suspend. The client SHALL detect that
clock jump while the session is live, invalidate the old connection before any
concurrent open can reuse it, and dial again with the same endpoint identity.
Existing streams may fail with the closed connection; callers decide whether
to resubscribe or replay.

The client SHALL check the address against the relay policy on every request,
before it binds or dials: an address with a relay under a direct-only policy,
a relay outside a custom policy, or a relay URL that carries credentials SHALL
be refused. Attach streams SHALL have a higher send priority than unary
requests, and unary requests a higher priority than the event subscription.
View subscriptions SHALL use the unary stream priority. The client SHALL
report its endpoint ID, its handshake count, and the selected path kind and
round-trip time of the open connection. Each opened stream SHALL keep its
session alive until that stream finishes, even if the last client handle is
dropped. When a session finishes, its endpoint SHALL be closed gracefully
while the runtime is still active.

`thegn pair direct` SHALL give each saved profile its own persistent client
key, stored in the secret store as `iroh-client-<profile>` and created on
first use, so the daemon sees the same endpoint ID from every process that
uses the profile. A stored key that cannot be decoded or read SHALL be an
error and SHALL NOT be replaced. First-use creation SHALL be serialized across
processes so concurrent callers return the same persisted key. A client that
is given no key SHALL use a key that is stable for the life of that client
only.

#### Scenario: Many requests share one handshake

- **WHEN** a client makes 100 requests, some of them concurrently, to a
  reachable daemon
- **THEN** it completes exactly one QUIC handshake

#### Scenario: The daemon restarts

- **WHEN** the daemon closes its endpoint and comes back at the same address
  with the same identity
- **THEN** the client's next request dials once more, succeeds, and presents
  the same client endpoint ID as before

#### Scenario: A dial gets no answer

- **WHEN** a dial's packets vanish without an error until the dial limit passes
- **THEN** the request fails as a connect timeout, and the next request binds a
  new endpoint that presents the same client endpoint ID

#### Scenario: A caller gives up during a dial

- **WHEN** a caller's own time limit cancels a dial before the dial limit passes
- **THEN** the next request binds a new endpoint that presents the same client
  endpoint ID

#### Scenario: The client machine resumes from suspend

- **WHEN** the wall clock has advanced a minute further than the monotonic
  clock since the client's last request
- **THEN** the next request dials a new connection before it is sent

#### Scenario: The client process restarts

- **WHEN** two client processes use the same saved profile
- **THEN** the daemon authenticates the same endpoint ID for both

### Requirement: Unsafe or incomplete topology is diagnosable

Config validation, startup, and `thegn doctor` SHALL distinguish safe loopback,
supported tunneled/terminated/native-TLS operation, explicit unsafe exposure,
and incomplete/misconfigured secure topology, with actionable recovery. Tests
and architecture/config/CLI/deployment documentation SHALL cover the selected
contract.

#### Scenario: Terminator configuration is incomplete

- **WHEN** config selects trusted TLS termination but cannot establish its
  required peer/header/certificate boundary
- **THEN** startup or doctor fails/surfaces the missing component and does not
  silently classify plaintext traffic as secure

### Requirement: Accepted observer kinds are actually observable

The generic WebSocket, SSE, and CLI observer subscriptions SHALL validate
kind filters against one canonical set containing only frames the observer
broadcast can emit. Pane-attach-only `snapshot` and `delta` kinds MUST NOT be
accepted by generic observer filters. Rejection SHALL use the stable bad-request
taxonomy and identify the supported observer kinds.
The binary WebSocket observer SHALL skip an event that exceeds the wire payload
limit and continue delivering later events on the same subscription.

#### Scenario: Attach frame requested from observer feed

- **WHEN** a client requests `kinds=snapshot` from the generic event endpoint
- **THEN** subscription fails explicitly instead of opening a stream that can
  never match

#### Scenario: Every accepted kind has a producer

- **WHEN** the contract test enumerates the observer kind vocabulary
- **THEN** every name maps to a generic broadcaster producer and every public
  observer transport accepts the same set

### Requirement: Observer bootstrap uses lists and reconciliation

An observer client SHALL bootstrap resource state with the existing list
operations and SHALL re-list after a relevant coarse state-change event or an
opted-in `Lagged` frame. Public documentation MUST state that list and subscribe
are not an atomic snapshot and that clients reconcile idempotently by stable
ids. The generic observer protocol MUST NOT advertise a synthetic state frame
unless one is implemented with defined consistency semantics.

#### Scenario: Client starts observing sessions

- **WHEN** a client needs current sessions plus future changes
- **THEN** it lists sessions, subscribes to applicable observer kinds, and
  reconciles a subsequent re-list when change or lag is signaled

### Requirement: Pane attach retains snapshot and delta semantics

The authenticated session-attach path SHALL continue to deliver an initial pane
snapshot followed by live pane deltas using its attach-specific vocabulary;
clarifying the generic observer contract MUST NOT remove or rename those frames.
Each authenticated transport SHALL call `admit_layout` before attaching and
release that admission after detaching, including when the stream ends or
attachment fails.
Daemon-created session ids SHALL be limited to 256 bytes so pane headers fit the
binary wire protocol. An attach stream SHALL send a successfully encoded and
sent `Hello` before its initial snapshot; if the greeting cannot be sent, the
daemon SHALL close the stream and release its attachment and layout admission.

When a subscriber's bounded frame queue fills and later drains below the
recovery threshold, the daemon SHALL send it a fresh screen snapshot without
waiting for another output chunk.

#### Scenario: Session reattach

- **WHEN** a client attaches to a live daemon-owned session
- **THEN** it receives the current emulator snapshot and then pane deltas on the
  attach path, independent of generic observer filters

#### Scenario: Attach honors layout admission

- **WHEN** a client attaches to a live session
- **THEN** the API admits its layout before attaching and releases the admission
  after the attachment is detached

#### Scenario: A lagged subscriber recovers after output stops

- **WHEN** a subscriber's bounded frame queue fills and it later drains below
  the recovery threshold
- **AND** the session produces no further output
- **THEN** the daemon sends that subscriber a fresh screen snapshot without
  waiting for another output chunk

#### Scenario: Sustained sequence gaps end the pane

- **WHEN** a pane's daemon attach stream repeatedly reports sequence gaps
  throughout the configured `[daemon] stream_gap_window_secs` window
- **THEN** the pane relay backs off between reconnects and ends the pane with a
  stream unstable diagnostic and exit status 254, while the daemon session
  continues running
- **AND** a value of `0` disables the window limit but retains reconnect backoff

### Requirement: A reconnect delivers a missed terminal size

A reconnecting interactive attach SHALL ask the daemon to keep the shared PTY's
size. After the greeting, the client SHALL send one resize with its latest size
if that size differs from the last one the daemon is known to have received, and
MUST NOT send one otherwise. A resize written to a connection that ended before
anything proved its receipt SHALL NOT count as received, and a snapshot at the
same size SHALL NOT count as proof. Repeating a size the daemon is already known
to have received SHALL keep it known. An observer attach MUST NOT send a resize.

#### Scenario: The window is resized while disconnected

- **WHEN** an interactive client changes size after losing its attach stream
- **AND** the stream reconnects
- **THEN** the client sends one resize with its latest size after the greeting

#### Scenario: A resize was lost with the old connection

- **WHEN** the connection ends after a resize was written but before anything
  proved the daemon received it
- **THEN** the client sends its latest size once after the reconnect

#### Scenario: A matching snapshot was already in flight

- **WHEN** a client writes two resizes, the second back to the size of a snapshot
  the daemon sent before it read either
- **AND** the connection ends with no other proof
- **THEN** the client sends its latest size once after the reconnect

#### Scenario: A known size is repeated

- **WHEN** a client writes the size the daemon is already known to have received
- **AND** the connection ends before anything proves that write
- **THEN** the client sends no resize after the reconnect

#### Scenario: The size did not change

- **WHEN** a stream reconnects and the daemon is known to have received the
  client's current size
- **THEN** the client sends no resize, so another client's size stands

### Requirement: Restoration checks absence against its attached daemon

Daemon-backed panes SHALL query the authoritative roster of the daemon used for
the failed attach before opening a fresh replacement. Query errors MUST NOT
authorize replacement, and checking absence MUST NOT start another daemon,
except when the local daemon itself is conclusively gone as described in
"A dead local daemon is replaced once for all of its panes".

#### Scenario: A persisted session was reaped with a deferred fallback

- **WHEN** attachment fails, a deferred fallback is supplied, and the same daemon's successful roster omits the session
- **THEN** restoration resolves the deferred fresh launch configuration once, opens one fresh session, and emits the existing fallback event

#### Scenario: A live session is restored with a deferred fallback

- **WHEN** attachment succeeds, replays the live session snapshot, and a deferred fallback is supplied
- **THEN** restoration does not resolve the deferred fallback or open a replacement launch

#### Scenario: Replacement resolution is cancelled or fails

- **WHEN** the pane closes during deferred replacement resolution, or resolution fails
- **THEN** restoration discards the unresolved replacement and opens no fresh session

#### Scenario: The daemon cannot answer

- **WHEN** attachment or roster access fails without authoritative absence
- **THEN** no fresh shell is opened and recovery retains the exact session identity

### Requirement: A dead local daemon is replaced once for all of its panes

When a pane's local daemon endpoint conclusively has no listener (the socket is
missing or refuses connections), the compositor SHALL start at most one
replacement daemon for that outage, shared by every pane of that daemon and by
every other local daemon lookup in the process, whichever socket path that
lookup starts from. A replacement that failed to start MUST NOT be tried again
until a local daemon has been verified. A session the replacement does not hold
SHALL be treated as absent, and its pane SHALL reopen in place through the
session fallback, keeping its split leaf. Timeouts, incomplete lookups, protocol
errors and permission failures MUST NOT count as a missing listener. A selected
or remote endpoint MUST NOT be restarted or replaced this way.

The compositor SHALL show exactly one status for the outage, as soon as a pane's
loss is confirmed. It SHALL name the daemon and the number of distinct sessions
lost, with the exit reason when the lifecycle records hold one for that daemon
process. The fallback or exit of a pane lost to the outage MUST NOT replace it.

The process ids cached for the dead daemon's sessions SHALL be withdrawn before
any pane waits for the replacement, so that nothing signals a reused id.

#### Scenario: The daemon is killed under a split tab

- **WHEN** the local pane daemon dies while a tab with two daemon-backed panes is open
- **THEN** both leaves stay in place with fresh shells from exactly one new daemon
- **AND** the status line shows one notice, "pane daemon stopped unexpectedly; 2 sessions lost", and no pane is reported as crashed

#### Scenario: Another part of the UI replaces the daemon first

- **WHEN** a lookup other than a pane's finds the previously used local daemon gone and starts the replacement
- **THEN** the panes join that outage, start no second daemon, and show the same notice

#### Scenario: The replacement cannot be started

- **WHEN** the shared restart fails
- **THEN** neither a pane nor another lookup repeats it, and a pane opened fresh by this process continues in-process in the same leaf

#### Scenario: The replacement refuses a session

- **WHEN** the replacement daemon is up but rejects a pane's reopen
- **THEN** the status line still shows the outage and does not report that pane as crashed

#### Scenario: A lookup fails without proof

- **WHEN** a lookup of the local daemon times out and a pane's session is then reaped by that same daemon
- **THEN** no outage is shown and no daemon is started

#### Scenario: The endpoint is remote

- **WHEN** a selected control peer refuses connections
- **THEN** no local daemon is started or restarted, and the pane follows the reconnect policy of its selected peer

#### Scenario: The first attach after launch runs out of retries

- **WHEN** a restored pane, in a sole, split or terminal tab, exhausts its attach budget without authoritative absence
- **THEN** its layout slot, saved session record, remembered command and scrollback survive, including when the layout is saved during the outage, no exit is recorded for it, its worktree's session-end hook does not run, and a later attach reaches the original session without a fresh open

#### Scenario: The first attach is still pending at the startup-shell deadline

- **WHEN** a pane is still attaching its saved session when the startup-shell watchdog deadline passes
- **THEN** the watchdog does not replace the pane, and its deadline counts from the moment the session is reached

#### Scenario: A replacement for an absent session has an unknown outcome

- **WHEN** a session is proven absent and the open of its replacement fails without proof that nothing was started
- **THEN** the absent session's record is not kept, and a split or terminal tab does not retry it

#### Scenario: A saved native session is restored during a provider's failure cooldown

- **WHEN** a pane with a saved session in its worktree's provider sandbox is restored while `exec = "auto"` is backing off from native exec
- **THEN** the pane reattaches over native exec, and panes without a saved session keep using the fallback route

#### Scenario: A split pane's attach is refused immediately and repeatedly

- **WHEN** a split pane's saved session is refused at once three times in a row
- **THEN** automatic retries stop for that tab and the saved session record is kept

### Requirement: Session recovery is bounded and cancellation-aware

After transport loss the relay SHALL retry the exact known session within a
bounded attempt and elapsed-time budget. It MUST retain bounded pending input,
respect backpressure, and stop when the pane is closed or detached.

#### Scenario: A transient outage clears

- **WHEN** two attach attempts fail and a subsequent attempt succeeds within the budget
- **THEN** the same session is reused without a fresh open and pending input is delivered once

#### Scenario: A pane closes during recovery

- **WHEN** the pane owner closes its control channel during attach or backoff
- **THEN** recovery stops promptly and close-versus-detach ownership is respected

### Requirement: Shared layouts bind to live authenticated sessions

The daemon SHALL resolve a shared layout against a live registered workspace,
the authenticated pairing that admitted the client, and the binding owner
before serving a layout read or write. Reads SHALL validate the existing
snapshot's binding and pane-id shape without requiring every stored pane to
remain in the live pane roster. Seed paths SHALL equal the registered workspace
path and every seed pane SHALL identify a live pane in that workspace. Submitted
update panes SHALL also identify live panes in that workspace; client-supplied
ids or paths SHALL not create authority. Layout snapshots and updates SHALL
carry the session identity, a daemon epoch, and a monotonic sequence. A changed
registration, missing owner admission, unknown pane in a seed or submitted
update, or stale epoch/sequence SHALL be rejected without changing the layout.
HTTP attach attempts SHALL acquire layout admission before attaching.
Each admission SHALL have an attempt identity, and cleanup SHALL release only
the identity acquired by that attempt so a stale reconnect cannot remove its
replacement's authority. Cancelling attach setup after admission SHALL
release that attempt's authority.

#### Scenario: A stored layout remains editable after one pane exits

- **WHEN** a pane listed in a live session's stored layout exits
- **THEN** the layout remains readable while its binding is live, and the owner
  can submit an update that removes the exited pane; newly submitted pane ids
  MUST still belong to the bound workspace's live roster

#### Scenario: stale peer update

- **WHEN** a peer submits an update from an older daemon epoch or sequence
- **THEN** the daemon rejects it and the current snapshot remains unchanged

### Requirement: Shared layouts are reachable through scoped control routes

After attaching to a live session, an authenticated client SHALL be able to
read its shared layout with read scope and submit an epoch- and sequence-fenced
update with write scope. The update's session identity SHALL match the session
in the route before the daemon API is called.

#### Scenario: Thin client reconciles a layout after daemon restart

- **WHEN** a client reads a layout after attaching to a restarted daemon
- **THEN** the reply contains the current daemon epoch and sequence for that
  session, allowing the client to replace its stale layout view

#### Scenario: Layout update is scoped and session-bound

- **WHEN** a client without write scope submits a layout update, or the update
  names a different session than the route
- **THEN** the request is rejected before the daemon layout API is called

## Findings

### Snapshot replies still omit a known process exit code (medium)

The tombstone and teardown paths now restore the final screen for a snapshot
that races session exit, but the `PaneSnapshot` wire frame carries no exit-code
field. A caller snapshotting a session that exited with a known code therefore
gets the final screen without the complete screen-and-exit-code contract. Add a
wire-compatible way to deliver the exit code in a separate change and update
the late-poller scenario to verify both values.
