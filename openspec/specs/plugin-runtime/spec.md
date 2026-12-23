# plugin-runtime Specification

## Purpose

How thegn _runs_ plugins: discovery (`[[plugins]]` + `plugins/*/plugin.toml`), validation (`thegn plugin list|check`), process lifecycle for both modes (one-shot on cadence via `spawn_ndjson`; resident NDJSON sessions with activate/render/deactivate, crash backoff, hot-reload restart), verb application to the core `PluginRuntime` (statusbar segments, notifications, state), and scope-checked `host.call` dispatch through the daemon control socket. The wire contract itself is `plugin-api`; this spec is the runtime that honours it without ever touching the idle loop.

## Requirements

### Requirement: Synthetic preview recordings contain replayable input

When `thegn plugin preview` records a synthetic fixture, it SHALL validate
each converted input with the same `ScriptInput` validation used by replay.
Inputs that replay would reject SHALL be omitted, and a log warning SHALL be
emitted while recording. Non-recording previews SHALL not emit this recording
warning.

#### Scenario: An oversized paste arrives during recording

- **WHEN** a synthetic fixture recording receives a paste larger than 32 KiB
- **THEN** that input is omitted from the trace and the trace remains replayable
- **AND** the preview emits a log warning that the input was skipped

#### Scenario: An unsupported key arrives without recording

- **WHEN** a synthetic fixture preview receives a key that replay validation
  would reject and no recording is active
- **THEN** the preview does not emit a recording warning

### Requirement: Plugins load from config and plugin directories

The host SHALL discover plugins from `[[plugins]]` config entries and from `<config_dir>/plugins/<dir>/plugin.toml` files (directory plugins defaulting `cwd` to their own directory and resolving a relative `cwd` against that directory, never against the host's working directory), skip disabled entries, and validate each spec against the host contract (`HostContract::negotiate`): api compatibility, command presence, and contribution acceptance. `thegn plugin list` SHALL print the discovered set with mode/enabled/negotiation status, and `thegn plugin check` SHALL exit non-zero when any enabled spec fails validation, naming the problems.

Plugin IDs SHALL be 1 to 64 ASCII bytes using `[A-Za-z0-9._-]` and SHALL NOT
be `.` or `..`. `thegn plugin check` SHALL report these invalid IDs, while
runtime admission refuses only the invalid plugin and permits valid siblings
to start. Untrusted plugins SHALL receive allowlisted ambient environment
values as OS strings, preserving non-UTF-8 values. The host SHALL set
`THEGN_PLUGIN_STATE_DIR` to the plugin's private state directory; a
`THEGN_PLUGIN_STATE_DIR` entry in a user `[[plugins]]` config entry SHALL be
ignored and overwritten without parsing or resolving its value, including an
unresolved secret reference, while a secret reference for that key in a
directory `plugin.toml` SHALL still be refused without calling the resolver.

An enabled plugin is capability-gated when its manifest declares any
non-surface capability or any scope. The host SHALL refuse to run an enabled
gated plugin unless its user-config `[[plugins]]` entry sets
`trusted_native = true`; a directory plugin's own `plugin.toml` SHALL NOT
grant that trust.

Directory-plugin relative `cwd` values SHALL resolve beneath the canonical
plugin directory and SHALL name a directory; drive-relative, root-relative,
canonical targets outside that directory, and canonical targets that are not
directories SHALL be refused.

If any enabled plugin fails set validation during startup or config reload, no
plugin in that set SHALL start. The status line SHALL show a bounded,
source-free summary naming the first failed plugin manifest and direct the
user to `thegn plugin check` for details.

#### Scenario: A directory plugin is discovered

- **WHEN** `<config_dir>/plugins/hello/plugin.toml` declares a valid v0.3 spec and the config declares none
- **THEN** the loader returns that spec with `cwd` = the plugin directory, and `thegn plugin list` shows it

#### Scenario: An incompatible api fails check

- **WHEN** a spec declares `api = "9.0.0"`
- **THEN** `thegn plugin check` reports the incompatibility and exits non-zero

#### Scenario: A gated directory plugin cannot trust itself

- **WHEN** an enabled directory plugin declares a non-surface capability or
  scope and sets `trusted_native = true` only in its `plugin.toml`
- **THEN** the loader ignores that value and refuses the plugin as untrusted

#### Scenario: A directory plugin cannot escape its directory through cwd

- **WHEN** a directory plugin uses a relative `cwd` that resolves through a
  parent component or symlink outside its canonical plugin directory
- **THEN** launch validation refuses the plugin before creating its sandbox

#### Scenario: A directory plugin cwd names a non-directory

- **WHEN** a directory plugin's relative `cwd` resolves inside its canonical
  plugin directory to a regular file
- **THEN** launch validation refuses the plugin before creating its sandbox

#### Scenario: A user config state-dir entry is overwritten by the host

- **WHEN** a user `[[plugins]]` entry sets `THEGN_PLUGIN_STATE_DIR` to an
  unresolved secret reference
- **THEN** the reference is not resolved, the plugin is not refused for it,
  and the launched plugin receives the host-owned state directory

#### Scenario: A directory manifest state-dir reference is refused

- **WHEN** a directory `plugin.toml` sets `THEGN_PLUGIN_STATE_DIR` to a secret
  reference
- **THEN** launch validation refuses the plugin without calling the secret
  resolver

### Requirement: Trusted-native launches preserve the ambient environment

Trusted-native launches SHALL preserve the complete ambient environment,
including non-UTF-8 names and values, while configured plugin environment
entries override ambient values. The exception is the repo-targeting Git
variables (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_COMMON_DIR`,
`GIT_NAMESPACE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`),
which SHALL be removed from the launch environment whether inherited or
configured so a plugin never acts on thegn's repository.

#### Scenario: Trusted-native environment keeps non-UTF-8 variables

- **WHEN** a trusted-native plugin starts with ambient variables whose names
  or values are not UTF-8
- **THEN** those variables reach the child process and configured entries
  override matching ambient names

#### Scenario: A malformed manifest is refused without showing its source

- **WHEN** an enabled plugin directory contains a malformed `plugin.toml`
- **THEN** startup and config reload keep the set from starting and show a
  bounded status summary naming that manifest and directing the user to
  `thegn plugin check`, without displaying manifest source text

### Requirement: Both plugin modes run without touching the idle loop

Resident plugins SHALL run as one long-lived process each, spoken to over NDJSON (`activate` on start, `render` per their cadence, `deactivate` on shutdown), with stdout parsed on a reader thread that forwards messages over a channel and pulses the terminal waker. One-shot plugins SHALL be executed on their `Interval` cadence by a scheduler thread through `spawn_ndjson`. No plugin work SHALL run on the event loop thread or before the first frame, and an idle session with plugins configured SHALL still make the loop block in `poll_input(None)`.

#### Scenario: A plugin whose cwd is gone is not started

- **WHEN** a plugin's configured or default `cwd` does not exist (for example, its plugin directory was renamed)
- **THEN** the sandbox resolver, `spawn_ndjson`, or the resident session spawn refuses the launch with an error naming the missing working directory, and never starts the program in thegn's own working directory

#### Scenario: A one-shot failure retains the stderr tail

- **WHEN** a one-shot plugin exits non-zero after writing more than 8 KiB of stderr
- **THEN** the error carries the last 8 KiB of stderr, so a fatal message printed last is shown

#### Scenario: A one-shot plugin with a missing executable is disabled

- **WHEN** a one-shot launch cannot find its configured executable or exits
  with code 127
- **THEN** the host disables that plugin until config reload and reports one
  clear notice that the launch exited 127 or could not start
- **AND** `thegn doctor` reports a safe runtime launch failure when available,
  or a statically detected missing configured executable
- **AND** the scheduler does not retry the plugin

#### Scenario: An exit observation error is not a timeout

- **WHEN** the operation that observes a one-shot plugin's exit status returns an error before the run deadline
- **THEN** the run is reported as a protocol error, not as a timeout

#### Scenario: An interrupted exit observation is retried

- **WHEN** observing a one-shot plugin's exit status is interrupted by a signal (`EINTR`) before the run deadline
- **THEN** the observation is retried without failing the run

#### Scenario: A one-shot run deadline expires

- **WHEN** the run deadline expires before the plugin's exit status is observed
- **THEN** the run is reported as a timeout, including when the exit status is unavailable at that deadline

One-shot stdout framing SHALL accept payloads up to and including 1 MiB per
record. LF and CRLF delimiters SHALL not count toward that limit, including
when the delimiter is split across reads. A record whose payload exceeds the
limit SHALL be discarded through its delimiter, and framing SHALL resume at
the next record.

Each one-shot run SHALL accept at most 20,000 non-blank records. Blank or
whitespace-only records SHALL NOT consume that budget and SHALL NOT set
truncation at the cap or at EOF. A non-blank record past the 20,000-record
budget, or an oversized record, SHALL be discarded and SHALL set truncation.

#### Scenario: Resident output wakes the loop

- **WHEN** a resident plugin writes an `update` message while the loop is blocked
- **THEN** the reader thread's channel send + waker pulse wake the loop and the handler applies the verb

#### Scenario: One-shot line limit excludes LF and CRLF delimiters

- **WHEN** a one-shot plugin writes a 1 MiB record followed by LF or CRLF, including a delimiter split across reads
- **THEN** the record is accepted, while a record with a payload one byte larger is discarded and the next record is parsed

#### Scenario: Blank records at the record cap are not truncation

- **WHEN** a one-shot plugin has written exactly 20,000 non-blank records and then writes only blank or whitespace-only records, including trailing whitespace at EOF
- **THEN** blank records do not consume the budget and the run does not report truncation

#### Scenario: Extra non-blank and oversized records are truncation

- **WHEN** a one-shot plugin writes a non-blank record past the 20,000-record budget, or writes a record whose payload exceeds 1 MiB
- **THEN** the excess record is discarded and the run reports truncation

#### Scenario: A crashed resident restarts with backoff

- **WHEN** a resident plugin exits unexpectedly
- **THEN** the host restarts it with capped backoff, and after the cap disables it until config reload, surfacing the state in `thegn plugin list`'s runtime column when attached

#### Scenario: A delayed retry is canceled by disable or shutdown

- **WHEN** a resident restart worker cannot start and its retry is waiting for backoff
- **AND** the plugin is disabled or its host generation shuts down
- **THEN** the retry timer is canceled and cannot enqueue a restart for that plugin

#### Scenario: One plugin's closing process does not delay other restarts

- **WHEN** a resident plugin's restart comes due while its previous process is still closing within the close budget
- **AND** another plugin's restart is due on the same restart worker
- **THEN** the worker defers the first restart on its queue with a short recheck instead of waiting for the release, and the other plugin restarts without waiting behind it

#### Scenario: Admission rechecks a replaced closing identity

- **WHEN** another setup path replaces the supervisor entry for a plugin after its restart was probed
- **AND** the replacement entry is still closing when the respawn worker admits the launch
- **THEN** admission returns a retryable pending result for the current entry without waiting on its close budget
- **AND** the worker keeps servicing other due plugin restarts

#### Scenario: Disable cancels a deferred respawn

- **WHEN** a plugin is disabled after its due respawn has been popped while release cleanup is being checked
- **THEN** the worker does not reinsert that deferred respawn into the queue

### Requirement: Linux plugin shutdown contains every plugin descendant

Linux plugin supervisors SHALL establish kernel-owned containment before the
plugin can execute or fork. On stop, timeout, cancellation, or leader exit,
teardown SHALL terminate every process in that containment within the existing
shutdown deadline. If the required containment cannot be established, plugin
admission SHALL fail before the plugin can execute. Periodic `/proc` snapshots
may support diagnostics, but SHALL NOT be the authority for containment,
identity, or admission. Platforms without this Linux containment remain
governed by their platform tracks.

#### Scenario: Stopping a plugin kills every setsid descendant

- **WHEN** a Linux plugin starts a `setsid` grandchild and plugin stop begins
- **THEN** stop kills the grandchild within the bounded shutdown deadline

#### Scenario: A resident write timeout kills a re-parented setsid descendant

- **WHEN** a Linux plugin starts a `setsid` grandchild, the grandchild is
  re-parented before the first userspace snapshot, and its resident write
  deadline expires
- **THEN** timeout cleanup kills the grandchild within the shared shutdown
  deadline

#### Scenario: A successful leader exit does not release its descendants

- **WHEN** a Linux plugin starts a `setsid` descendant and the plugin leader
  exits successfully before shutdown cleanup
- **THEN** cleanup kills the descendant without signaling an unrelated or
  PID-reused process

#### Scenario: A no-interval initial run retries after worker start failure

- **WHEN** a one-shot plugin has no interval contribution and its initial-run
  worker cannot start
- **THEN** the initial run remains pending and the scheduler retries starting
  it until the worker starts, the plugin is disabled, or the host shuts down

### Requirement: Verbs apply to the negotiated model

Incoming plugin messages SHALL be applied to the core `PluginRuntime`: `register` accepts only negotiated contributions; `update`/`invalidate` maintain the surface view cache and are audited as denied for app (`surface:app`) and row-field (`surface:rowfield`) surfaces, which authorize through their own paths; `notify` lands in the notification store (the NotificationSource surface); `state.get`/`state.set` and the constrained `subscribe` verb behave per the plugin-api spec; reserved verbs such as `emit`, `io`, and `host.value` fail with typed `unsupported` errors before dispatch; junk lines are kept for diagnostics, never crash the host.

Runtime registration SHALL match a contribution's negotiated ID, extension
point, declaration, and granted surface capability. Unmatched or changed
registrations SHALL fail without changing host contribution or surface state.
An identical repeated registration SHALL succeed idempotently without another
audit entry or state change. The reserved `io` and `host.value` verbs SHALL be
refused with the typed `unsupported` RPC error before dispatch.

#### Scenario: A statusbar segment renders

- **WHEN** an accepted `StatusBarSegment` contribution's plugin sends `update` with a view for its surface
- **THEN** the statusbar renders that view via `draw_plugin_view` in the segment's slot on the next frame

#### Scenario: The graphical client draws statusbar segments

- **WHEN** a daemon that advertises `plugins.v1` publishes `plugins` topic segments from a live plugin runtime
- **THEN** the graphical client subscribes to `plugins` and draws each segment's plain text as a status-bar chip, in the topic's order
- **AND** when the bar is too narrow it drops whole segments, the rightmost first and before the usage, inbox and key-lock chips, never cutting a segment mid-text
- **AND** a runtime that is no longer live, or a topic that ends, leaves no segment on the bar
- **AND** a daemon that stops advertising `plugins.v1` or `views.v1` takes its segments with it: the client unfollows `plugins`, drops the last body, and follows again when the feature returns
- **AND** the `plugins` topic carries plain text only, so a segment is drawn in one ambient style; mapping a segment's span slots to the client's colour roles is deferred until the topic carries spans (`PluginSegmentView` in `thegn-proto`)

#### Scenario: The graphical client renders app views

- **WHEN** the graphical client renders an app view
- **THEN** it draws `split`, `weighted_split`, `list`, `text`, `form`, `table`, `tree`, `actions`, `confirm` and `progress` widgets with keyboard focus (Tab order, arrow cursors, Space to select or flip, Enter to activate or submit) and pointer targets
- **AND** any other widget kind, including one a newer plugin adds, a node without a kind, or a node nested past the depth limit, draws as a labelled fallback naming its kind and id while the rest of the view still renders, and no input or size panics the renderer
- **AND** a control is bounded to the widget it is drawn in, and only controls that were actually drawn are focus stops or click targets, so a confirmation whose prompt or button did not fit cannot be accepted
- **AND** a key or click acts only on the view that was last drawn: after a new revision arrives and before it is drawn, input is ignored rather than aimed at a stale control
- **AND** local state (focus, cursors, selection, expansion and form edits) is kept across revisions of one `state_scope` and is dropped when the scope changes, form edits are further keyed by the form's `instance`, and a selection keeps rows hidden by a collapsed branch while dropping rows that no longer exist
- **AND** Backspace removes a whole user-perceived character (an emoji sequence is not left dangling), and an integer field accepts a minus sign only as its first character

#### Scenario: The graphical client opens a plugin app gallery

- **WHEN** the user runs the `gui-plugin-gallery` action (command palette: "Plugin app gallery")
- **THEN** the client opens an overlay that renders the widget gallery fixture through the normal frame, keyboard and pointer path
- **AND** the key and pointer events it produces are shown in the overlay, since the gallery has no plugin to send them to

### Requirement: host.call is scope-checked and dispatched

A `host.call` request SHALL be checked against the plugin's declared `scopes`
using the capability catalog's `required_scope` before dispatch; a failing
check answers `RpcError` with code `denied`. The dispatchable set SHALL be
derived from the catalog — every row listing `Surface::Plugin` except
streaming rows — and dispatched generically through the same
capability-to-route spine `thegn api call` uses, off-loop over the daemon
control socket, so a newly routed catalog verb is callable by plugins with no
per-verb dispatch code. Capabilities outside the derived set answer code
`unsupported`; admin-scoped capabilities MUST remain unreachable by
construction (no admin row lists the plugin surface).

#### Scenario: An unscoped call is denied

- **WHEN** a plugin with `scopes = []` calls `{"cap": "sessions.list"}`
- **THEN** it receives an `RpcResponse` error with code `denied` and the
  audit log records the attempt

#### Scenario: A granted read call answers

- **WHEN** a plugin with the `read` scope calls `worktrees.list` while the
  daemon is up
- **THEN** it receives the worktree list as the `result`

#### Scenario: A newly routed verb needs no plugin-runtime change

- **WHEN** a catalog row listing `Surface::Plugin` gains its control route
- **THEN** a plugin with the required scope can `host.call` it immediately,
  with no new dispatch arm

#### Scenario: Preview denies host calls under inbox and writer pressure

- **WHEN** a live preview receives host-call requests behind an inbox flood or
  while denial replies cannot yet be admitted by the resident writer
- **THEN** it retains each bounded pending request until its denial is admitted
  and resumes when writer capacity returns
- **AND** exhaustion of the bounded request queue closes the session with a
  visible failure instead of silently dropping a request

#### Scenario: Preview transient notes follow arrival order

- **WHEN** a rejected view or dropped event is followed by a valid view before
  the same preview pump
- **THEN** the valid view clears the earlier transient note
- **AND** a later delivery diagnostic remains visible

#### Scenario: A granted git call performs the verb

- **WHEN** a plugin with the `git` scope calls `merge.add` for a worktree
- **THEN** the branch is enqueued exactly as via the HTTP surface, and a
  plugin holding only `read` receives `denied`

### Requirement: Palette actions route to their owning plugin

Accepted `PaletteAction` contributions SHALL appear as command-palette rows keyed `plugin:<plugin>:<contribution>`, listed from loop-owned plugin state (never from config-only palette construction). Invoking a row SHALL send a resident plugin an `on_event` notification with `kind: Action` and the contribution id as `payload.id`, or run a one-shot plugin once off-loop; a disabled plugin's rows SHALL be absent and its invocation refused with a status message.

#### Scenario: A resident action fires an event

- **WHEN** the user picks a resident plugin's palette row
- **THEN** the plugin receives `on_event` with `kind: Action` and `payload.id` naming the contribution

#### Scenario: A one-shot action runs the plugin

- **WHEN** the user picks a one-shot plugin's palette row
- **THEN** the plugin's command runs once off-loop and its messages apply exactly like a scheduled run

### Requirement: A plugin can be an issue provider

A resident plugin with an accepted `IssueProvider` contribution SHALL be bridged onto the issue seam: each `IssueBackend` operation is sent as a `provider.call` request (`{"seam":"issues","op":…,"args":…}`) and the plugin's `RpcResponse` is the operation's result, with `unsupported` errors mapping to the seam's optional-op fall-through and unanswered calls timing out at the plugin's `timeout_secs`. Replies to `get_issue` and `update_issue` SHALL carry the exact issue ID from the corresponding request; the host SHALL reject a reply whose ID differs. Live plugin providers SHALL join every `IssueRouter` composed in the process that owns their resident session, labeled by the contribution's display label. Daemon processes SHALL route only providers enrolled in that daemon process; a UI-owned provider is not implicitly shared across the process boundary. Repo account restrictions SHALL filter plugin providers as well as configured accounts. Daemon reads for an unavailable plugin provider SHALL return bounded `FailedPrecondition`; account-qualified routing SHALL use a routable account key while retaining the contribution label for display. Plugin `issues.update` and `issues.comment` remain refused by the daemon until their write authority is explicitly owned. `CiProvider` and `ForgeProvider` SHALL remain negotiated unsupported (deferred in the plugin-api adapter dispositions) until dynamic provider selection is implemented; the in-tree plugin CI adapter has no production construction path and MUST NOT be described as an accepted runtime surface.

Plugin CI adapters SHALL refuse local worktree paths that are not UTF-8 before
sending a provider call. Workflow rows SHALL be exposed only when their ids
pass the same selector validation used by trigger, and the adapter SHALL keep
at most 256 rows from one reply. These rules bind the in-tree adapter only;
`CiProvider` contributions stay negotiated unsupported and non-selectable via
`[ci] provider` until dynamic provider selection is implemented.

#### Scenario: Plugin CI workflows are safe to display and trigger

- **WHEN** a plugin CI provider returns malformed, untriggerable, or more than
  256 workflow rows
- **THEN** the adapter drops invalid and excess rows before exposing them
- **AND** a non-UTF-8 local worktree path is refused before a provider call

#### Scenario: Plugin issues join the panel feed

- **WHEN** a resident plugin with an `IssueProvider` contribution answers `list_issues`
- **THEN** its issues merge into the router's results beside configured accounts, with provider slug `plugin:<id>`

#### Scenario: A silent plugin degrades, never hangs

- **WHEN** a bridged operation gets no reply within the plugin's timeout
- **THEN** the call returns a classified transport error and a late reply is dropped

#### Scenario: Daemon issue routes include daemon-enrolled plugin providers

- **WHEN** the daemon builds an issue router for a global or repo-scoped request
- **THEN** only providers enrolled in that daemon process join configured accounts
- **AND** a UI-owned provider without a daemon enrollment remains unavailable
- **AND** repo account restrictions apply to the combined account set
- **AND** plugin account-qualified reads use a routable account key while list rows retain the contribution label
- **AND** daemon update and comment requests for plugin providers return `FailedPrecondition`
- **AND** a router retained across plugin replacement refuses to dispatch through its stale generation

#### Scenario: An unavailable plugin provider preserves default C

- **WHEN** a daemon request names a valid plugin provider ID with no live daemon backend
- **THEN** the request returns bounded `FailedPrecondition`, including issue-based worktree creation
- **AND** a wrong account for a live provider remains a distinct invalid-account error

### Requirement: Plugin issue capabilities are declared and enforced locally

An accepted `IssueProvider` contribution MAY carry the issue `caps` object.
Omitted or null caps SHALL mean all false, and unknown cap fields SHALL be
rejected. The host SHALL pass the declaration to `PluginIssueBackend`.
Operations behind a false cap SHALL return typed `Unsupported` without a
`provider.call` round trip. Operations behind a true cap SHALL use the existing
`provider.call` wire (`seam = "issues"`, operation name, serialized args), and
an upstream `unsupported` reply SHALL map to typed `Unsupported` as a second
degradation boundary. The existing five core operations, router composition,
timeouts, and old manifests remain compatible.

#### Scenario: An omitted optional capability fails locally

- **WHEN** an accepted `IssueProvider` omits `caps` and the host requests an optional comment operation
- **THEN** the bridge returns typed `Unsupported` without sending a `provider.call`

#### Scenario: A declared capability forwards through the bridge

- **WHEN** an accepted `IssueProvider` declares `caps.comments = true` and the host requests a comment operation
- **THEN** the bridge sends the existing issues `provider.call` and maps an upstream `unsupported` reply back to typed `Unsupported`

### Requirement: Plugin tracker caps share native conformance

The offline issue conformance suite SHALL cover a plugin bridge with omitted,
false, and true capability declarations using a scripted fixture. It SHALL
prove false-cap local refusal and true-cap forwarding without making a network
request. Standalone `thegn doctor` is not required to start resident plugins;
plugin manifest inventory is a follow-up.

#### Scenario: Plugin capability conformance stays offline

- **WHEN** the conformance suite exercises omitted, false, and true plugin issue capabilities
- **THEN** a scripted fixture proves local refusal and forwarding without network access

### Requirement: A resident plugin can subscribe to the control event feed

A resident plugin that declares an event-feed subscription SHALL receive
control feed events (activity, lease, session-list, exit, pairing) as
`on_event` notifications, gated by the `read` scope, delivered off-loop
through the plugin runtime's existing channel + waker path; pane byte streams
are never delivered this way. An undeclared or under-scoped plugin receives
nothing.

#### Scenario: A subscribed plugin sees an agent transition

- **WHEN** a `read`-scoped resident plugin has declared a feed subscription
  and a session's agent state changes
- **THEN** the plugin receives an `on_event` notification carrying the
  activity event, without any polling and without waking the idle render
  loop for a non-subscriber

### Requirement: Runtime negotiation exposes only wired support

The general plugin host SHALL advertise and accept only extension points whose
canonical support state is wired in that runtime. Separately implemented
adapter surfaces SHALL name their owning subsystem, and reserved points SHALL
decode but be rejected before activation. `plugin list` and `plugin check`
SHALL report the same classification without starting resident plugins.

#### Scenario: Manifest mixes wired and reserved contributions

- **WHEN** a manifest requests a wired statusbar segment and reserved panel
  section
- **THEN** negotiation reports each contribution's real state and does not
  silently activate the reserved section

#### Scenario: An unsupported mode or cadence does not claim a contribution slot

- **WHEN** a contribution is rejected for its mode or cadence before a later
  contribution with the same id, surface, or IssueProvider slot is negotiated
- **THEN** the rejected contribution does not claim that id, surface, or slot,
  so the later contribution is negotiated on its own merits; the loader still
  refuses the plugin spec because it contains a rejected contribution

### Requirement: Contract inspection is side-effect free

Version/support/scope inspection and `plugin check` SHALL validate manifests,
commands, and contribution negotiation without starting a resident plugin or
granting a scope not present in trusted configuration.

#### Scenario: Operator checks an exec-capable plugin

- **WHEN** `thegn plugin check` inspects a manifest requesting `exec`
- **THEN** it reports the requested/granted result but does not execute the
  plugin or any host capability

### Requirement: Resident plugin admission and shutdown preserve bounded ownership

The resident runtime SHALL bound outgoing serialized frames, queued frame count
and queued bytes before admission. A caller SHALL NOT perform OS pipe I/O or wait
for a child while sending a resident callback, response or request. Close control
SHALL remain available when data admission is full.

The application SHALL retain lifecycle task and process/pipe custody across
reloads, cancellation and shutdown. Shutdown SHALL request all sessions before
waiting against one shared absolute deadline outside the compositor loop.
Receipts SHALL distinguish leader reaping, pipe settlement and unproven tree
containment. An unresolved owned resource or owner join failure SHALL NOT be
reported as successful cleanup. Final release SHALL only request termination
through still-owned identity and SHALL NOT block the UI waiting for reaping.
The host's resident-session map SHALL bind each plugin entry to its monotonic
session generation. Admission SHALL reject a generation older than or equal to
the current entry, and replacement or failed-publication cleanup SHALL remove
only the generation it owns.

#### Scenario: Plugin stops reading stdin

- **WHEN** a resident plugin stops consuming stdin and its admission queue fills
- **THEN** subsequent sends fail with a bounded admission error
- **AND** close reaches the owner without acquiring a pipe writer mutex

#### Scenario: Plugin closes stdout but stays alive

- **WHEN** stdout reaches EOF while the leader remains alive
- **THEN** the session closes admission and starts bounded owned cleanup
- **AND** an unbounded child wait cannot prevent termination admission

#### Scenario: Shutdown waiter is cancelled

- **WHEN** a caller cancels a shutdown wait while the owner is still running
- **THEN** the lifecycle JoinHandle remains in supervisor-owned state
- **AND** later shutdown waiters can observe that same owner

#### Scenario: Delayed cleanup from a retired resident

- **WHEN** a newer session generation has replaced a resident plugin
- **AND** a delayed cleanup from the older generation runs
- **THEN** the newer session remains admitted and alive
- **AND** only the older generation can be removed by its cleanup

#### Scenario: Natural exit includes a final provider reply

- **WHEN** a plugin writes a complete provider reply immediately before exiting
- **THEN** the bounded output drain routes the reply to its originating bridge
- **AND** late responses cannot satisfy a replacement session's correlation id

#### Scenario: Callback panics while cleanup drains buffered stdout

- **WHEN** a resident session's callback panics while owned cleanup drains a
  buffered stdout frame or a final partial frame at EOF
- **THEN** the cleanup receipt reports `CallbackPanic` as its reason
- **AND** cleanup stops invoking the callback while continuing owned
  termination, pipe settlement and leader reaping

#### Scenario: Unsettled cleanup diagnostics survive a retry

- **WHEN** an owned cleanup attempt is unsettled and its process is retained
  for a later cleanup retry
- **THEN** the diagnostics from that attempt are carried on the held process
- **AND** the retry receipt includes them alongside any retry diagnostics

#### Scenario: Exit-readiness syscall is unavailable

- **WHEN** Linux `pidfd_open` fails with ENOSYS, EINVAL or EPERM (an old kernel,
  or a seccomp/LSM filter such as a container default profile)
- **THEN** the session keeps SIGCHLD exit readiness
- **AND** the fallback can observe exit when the host permits Tokio's SIGCHLD
  wake path; a syscall filter that blocks its wake socket can still prevent
  waiter notification
- **AND** any other pidfd failure still fails the start through owned cleanup

#### Scenario: Process group cannot be signalled but the leader can

- **WHEN** termination signals the leader but signalling its process group fails
- **THEN** the receipt records the group failure and still reports termination requested
- **AND** cleanup waits for and reaps the signalled leader within the shared deadline

#### Scenario: Windows cancellation keeps failing

- **WHEN** `CancelSynchronousIo` fails for a pipe worker with an error other than ERROR_NOT_FOUND
- **THEN** shutdown records that worker's cancellation error once
- **AND** keeps retrying silently until settlement or the deadline

#### Scenario: Windows cancellation precedes synchronous I/O

- **WHEN** a cancellation request arrives after the pipe worker checks its close latch but before its I/O syscall
- **THEN** shutdown repeats cancellation against that still-owned thread until completion or the deadline
- **AND** ERROR_NOT_FOUND alone is not treated as settlement
