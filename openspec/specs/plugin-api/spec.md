# plugin-api Specification

## Purpose

The plugin API is the versioned NDJSON contract between the host and out-of-process plugins (shell scripts or any language): manifest negotiation, request/response framing, lifecycle callbacks and host verbs. It is pinned by a committed JSON-schema snapshot so a wire change without a version bump fails the build, and every new field is additive so older plugins keep working.

## Requirements

### Requirement: The plugin wire is versioned by a committed schema snapshot

The plugin API contract (`plugin_api`) SHALL carry `API_VERSION`, and a committed JSON-schema snapshot of the wire types (`docs/api/plugin-api-<major>.<minor>.json`) MUST match the current types. A change to any wire type without a corresponding version bump and snapshot update MUST fail the test suite. The module is coverage-gated with the rest of `thegn-core`.

#### Scenario: Wire type changes without a bump

- **WHEN** a field is added to a wire type and `API_VERSION` is unchanged
- **THEN** the snapshot test fails and names the version file to regenerate

#### Scenario: Snapshot regenerates on request

- **WHEN** the snapshot test runs with the update environment variable set
- **THEN** it rewrites the snapshot for the current `API_VERSION`

### Requirement: Requests and responses are expressible on the wire

Plugin API v0.2 SHALL add a `RpcResponse` carrying `id` plus either `result` or an `RpcError { code, message, data }`, with `RpcErrorCode` ∈ {`unsupported`, `not_found`, `denied`, `auth`, `rate_limited`, `timeout`, `invalid`, `other`}, and a `Frame` that decodes one NDJSON line as either a message or a response. A bare `{"method": …}` line MUST still decode as a message. `Frame::parse_line` MUST reject a response line that carries both or neither of `result` and `error` (a present `"result": null` counts as a result; `"error": null` does not count as an error).

The native SDK's frame writer SHALL emit each validated frame and its newline
with one `write_all` call and become unusable after any output error. Encoding
errors caused by invalid JSON data SHALL be distinguishable from its size
budget. A late response SHALL leave its request pending until `expire` reports
the request ID. Stopped sessions SHALL receive a distinct denial from a
different-session denial. SDK session activation SHALL reject missing, empty,
oversized, or control-bearing session identities. The SDK's private-state names
SHALL reject its filesystem helper's temporary-file prefixes (`.secret.tmp-`
and `.thegn-tmp-`) and Windows-invalid filename characters and device names.
Browser opener reaping SHALL log wait failures, and failure to start the reaper
SHALL be returned without launching an opener.

#### Scenario: A partial frame write cannot corrupt the next frame

- **WHEN** the output stream fails after writing part of a frame
- **THEN** the SDK reports the write error and refuses later frames on that writer

#### Scenario: An expired response remains observable

- **WHEN** a response arrives at or after its request deadline before `expire`
- **THEN** completion ignores the response and `expire` later reports the request ID

#### Scenario: Response line decodes

- **WHEN** the line `{"id":7,"result":{"ok":true}}` is decoded as a `Frame`
- **THEN** it is a `Response` with id 7 and the given result

#### Scenario: Null result decodes as a successful response

- **WHEN** the line `{"id":7,"result":null}` is decoded as a `Frame`
- **THEN** it is a successful `Response` with id 7 and a present null result

#### Scenario: Legacy message line decodes

- **WHEN** the line `{"method":"manifest"}` is decoded as a `Frame`
- **THEN** it is a `Message` with empty params

### Requirement: A plugin is declared by a loadable spec

`[[plugins]]` SHALL deserialize into a `PluginSpec` that flattens the manifest and adds `command` (argv, never a shell string), `cwd`, `env`, `timeout_secs`, `scopes` (the same scope lattice as control tokens), `mode` (`one_shot` | `resident`) and `enabled`. The spec is additive to v0.1 manifests: every new field has a default.

#### Scenario: Minimal spec parses

- **WHEN** a `[[plugins]]` entry provides only `id`, `name`, `version`, `api` and `command`
- **THEN** it parses with `mode = one_shot`, `enabled = true`, empty `scopes` and a default timeout

### Requirement: Host calls are a plugin verb

`HostVerb` SHALL include `host.call` carrying a capability id and params, `EventKind` SHALL include `action`, `worktree_changed`, `session_exit`, `notification` and a `custom` kind, and `Contribution` SHALL carry optional `caps` (JSON) and `chord`. Unknown values MUST continue to decode into the existing `Unknown`/default forms so a newer plugin does not break an older host.

#### Scenario: Unknown extension point still negotiates

- **WHEN** a manifest names an extension point this host does not know
- **THEN** the manifest parses with that contribution marked unknown and negotiation rejects only that contribution

#### Scenario: A host call needs its exact declared control capability

- **WHEN** a plugin has the scope required by a host verb but omits the matching `control:<verb>` capability
- **THEN** the host refuses that call before dispatch and records a denied host-call decision

### Requirement: The runtime honours the wire contract

The shipped runtime SHALL speak exactly the v0.2 wire shapes (`RpcMessage`, `RpcResponse`, `RpcError`, callback method names) pinned by the schema snapshot, and the bundled example plugin (`examples/plugins/hello.sh`) SHALL load and register through the real loader + apply path in a test.

#### Scenario: The example plugin round-trips

- **WHEN** the golden test runs `examples/plugins/hello.sh` through `spawn_ndjson` and applies its messages
- **THEN** its `register` and `update` land a renderable view on its statusbar surface

### Requirement: Plugin support facts have one canonical source

The plugin contract SHALL maintain one machine-readable support table covering
every extension point and host verb with its wire version, support state,
required surface capability or control scope, permitted mode, and owner for
reserved work. Loader negotiation, `plugin check`, schema/docs assertions, and
runtime dispatch MUST agree with it. Decoding an enum variant MUST NOT by itself
mark that surface supported.
For host verbs, `modes` lists only modes that may enter live dispatch; reserved
verbs have no permitted modes, even when their wire vocabulary is decodable.

#### Scenario: Reserved PanelSection is declared

- **WHEN** a v0.3 plugin requests `PanelSection` before THE-108 lands
- **THEN** decoding succeeds for compatibility but negotiation rejects the
  contribution with a stable reserved/unsupported diagnostic

#### Scenario: Documentation drifts from the host

- **WHEN** help calls a reserved extension point wired
- **THEN** the contract drift test fails naming that extension point

The typed rejection kind and support state SHALL flow through the shared
admission result consumed by `plugin check`. A rejected contribution makes its
enabled plugin non-startable, including when its manifest also contains an
otherwise accepted contribution.

### Requirement: Non-UI adapter vocabulary stays explicitly deferred

`Automation`, `HarnessAdapter`, `ProgramAdapter`, `CiProvider`, and
`ForgeProvider` SHALL remain wire-compatible but reserved in API 0.6. The host
SHALL reject each contribution before adapter activation, and `plugin check` SHALL
report the unsupported contribution. Their surface capability names SHALL NOT
grant scopes, callbacks, lifecycle, network access, or process-launch authority.
Automation remains owned by the native rule engine; harness plugins await an
open runtime registry; program adapters await a plugin-facing selection and
lifecycle contract; CI and forge providers await dynamic provider selection.
Changing any row to wired requires an owner issue, a defined lifecycle,
resource, and trust boundary, and conformance fixtures.

#### Scenario: A deferred adapter is requested

- **WHEN** a plugin manifest requests any of the five deferred adapter contribution points
- **THEN** decoding preserves the wire value, negotiation records a typed rejected contribution, and `plugin check` reports it unsupported before adapter activation
- **AND** no adapter callback, scope, or adapter-specific resource is started

### Requirement: Adapter dispositions and the capability matrix are generated

Each non-UI adapter point SHALL have exactly one machine-readable disposition
(`adopt`, `defer`, or `remove`) naming its owner issue, declared capability,
host-call scopes, reason, lifecycle and resources, and trust boundary. Only an
`adopt` disposition MAY pair with a wired support row, and a non-adopted
disposition MUST NOT claim host-call scopes, modes, or callbacks. Negotiation
SHALL classify every rejection with a typed kind; a contribution for a
non-wired or unknown point SHALL be classified `Unsupported` with its support
state. The committed schema snapshot SHALL carry the dispositions as
`x-thegn-adapter-dispositions`, and the developer guide's extension-point
matrix (including the API version that introduced each wire name) and
disposition table SHALL be generated from the same tables and drift-gated by
the plugin API wire test.

#### Scenario: A disposition changes without regeneration

- **WHEN** a support row or adapter disposition changes but the developer guide or schema snapshot is not regenerated
- **THEN** the plugin API wire test fails and names the drifted table

#### Scenario: A deferred adapter is checked

- **WHEN** `plugin check` or negotiation sees a contribution for a deferred adapter point
- **THEN** the rejection kind is `Unsupported` with state `reserved` and the reported problem names the point as unsupported

### Requirement: Plugin API v0.3 is additive over v0.2

The API version, committed JSON schema, wire documentation, and host negotiation
SHALL all identify v0.3. New multi-row and theme-slot fields SHALL default so a
v0.2 plugin's single-line view continues to decode, negotiate, serialize, and
render compatibly. Unsupported major/newer requirements SHALL fail with stable
diagnostics.

#### Scenario: v0.2 plugin connects to v0.3 host

- **WHEN** it registers a single-line role-styled view
- **THEN** the host accepts and handles it with the established v0.2 behavior

### Requirement: Exec scope is documented and enforced exactly

Plugin manifests and host calls SHALL treat `read`, `write`, `git`, and `exec`
as independent scopes, with `admin` implying all. A surface capability or plugin
registration MUST NOT grant `exec`; process-launching host capabilities require
the declared `exec` scope in the same central authorization lattice.

#### Scenario: Write-only plugin requests execution

- **WHEN** a plugin granted `write` but not `exec` calls an exec-scoped host
  capability
- **THEN** the host denies and audits the call with the stable permission error

### Requirement: Unimplemented plugin I/O fails explicitly

The `io` host verb SHALL be advertised as `reserved` in the host verb support
matrix and SHALL be refused with an `unsupported` RPC error naming it as
reserved before dispatch, until the host has a bounded implementation that
performs the requested operation. A request MUST NOT produce a success-shaped
response for work that did not occur.
The current host MUST refuse `io` before evaluating its payload or any grants.
`IoRequest::required_capability` is legacy vocabulary and has no live
authorization role while the verb is reserved. Enabling I/O requires THE-536's
bounded target and operation contract, exact egress enforcement through
resolution and redirects, byte, time, and cancellation budgets, and typed
terminal outcomes for performed, denied, unsupported, timed-out, or cancelled
work. Network and command requests are both covered by this requirement.

#### Scenario: An I/O request has no implementation

- **WHEN** a plugin sends an `io` request (network or command)
- **THEN** it receives an `unsupported` RPC error that names the verb as
  reserved and the request performs no operation

### Requirement: Unseeded host values fail explicitly

The `host.value` host verb SHALL be advertised as `reserved` in the host verb
support matrix and SHALL be refused with an `unsupported` RPC error naming it as
reserved before dispatch, until the host seeds the values it answers. A request
MUST NOT receive a success-shaped `null` for a value the host never provides.
The current host MUST refuse the verb before evaluating its payload or any
grants. Activation requires explicit provenance, initialization and refresh
rules, redaction behavior, and an absence policy for every value.

#### Scenario: A plugin reads a host value

- **WHEN** a resident plugin sends a `host.value` request for any key
- **THEN** it receives an `unsupported` RPC error that names the verb as
  reserved

### Requirement: Plugin subprocesses run sandboxed or with explicit trust

An enabled plugin whose user-owned `[[plugins]]` configuration does not set
`trusted_native = true` SHALL launch only inside the plugin sandbox: on Linux,
bwrap; on macOS, `sandbox-exec` with a Seatbelt profile generated for that
plugin. The macOS profile SHALL deny by default: file reads, mapping and
process execution only under the plugin's own paths, its state directory,
declared `fs:` paths and read-only system paths that hold no user data; file
writes only under its state directory and `fs:rw:` paths; signals only within
the sandbox; and no sockets unless `network:any`, which grants IP traffic and
name resolution but never Unix-domain sockets. Filesystem capability paths
SHALL be absolute, SHALL NOT be the root path, and SHALL reject explicit `.`
or `..` components. A filesystem grant SHALL NOT overlap a protected directory,
including when that directory does not yet exist; checks SHALL account for
symlinked parents and for both a protected symlink's target and its directory
entry. On Linux bwrap presents the
host read-only; `$HOME`, thegn's own config, state, data and
cache dirs, the agent harness homes, the runtime dir and the daemon
control-socket dirs hidden; host sockets that grant host command authority
hidden behind `/dev/null`, with `fs:` grants and plugin-owned paths refused
when they equal, contain or lie beneath one of those masked sockets; only the
plugin's own directory and program (read-only), its private state directory
(read-write) and the paths named by its `fs:/path` / `fs:rw:/path`
capabilities bound back; a private network
namespace unless it declares `network:any`; and its own PID namespace and
session, dying with its launcher. For a config-declared plugin, a relative
configured `cwd` SHALL resolve against the host working directory; bwrap
SHALL start the plugin in that directory and bind the resolved plugin start
directory read-only, while sandbox-exec SHALL start there without adding a
Seatbelt path grant. Admission and launch SHALL refuse such a plugin, naming the missing
piece and the `trusted_native = true` escape hatch,
when no sandbox backend is usable on the host or when it declares a capability
the sandbox cannot enforce (a
per-destination `network:` target, `process:`, or a kind other than `surface`,
`control`, `host`, `background`, `fs` and `network`). A launch SHALL NOT fall
back to an unsandboxed process. Invalid plugin specifications SHALL retain
their validation diagnostics. A `trusted_native` value from a plugin directory
manifest SHALL NOT grant trust.

#### Scenario: bwrap resolves a relative plugin cwd

- **WHEN** a config-declared sandboxed plugin configures a relative `cwd`
- **THEN** bwrap resolves it against the host working directory and starts the
  plugin in the resolved directory
- **AND** the resolved plugin start directory is bound read-only

#### Scenario: sandbox-exec starts in a relative plugin cwd

- **WHEN** a config-declared sandboxed plugin configures a relative `cwd`
- **THEN** sandbox-exec starts the plugin in that directory resolved against
  the host working directory
- **AND** the relative `cwd` does not become an extra Seatbelt path grant
- **AND** a resolved `cwd` overlapping a hidden control or private directory
  is refused before launch

For sandboxed plugins, manifest environment variables SHALL be applied only
inside the operating-system sandbox. The outer launcher SHALL receive only the
fixed ambient environment allowlist; Linux bwrap and macOS Seatbelt SHALL start
a helper inside containment that applies manifest values before executing the
plugin. Sandboxed manifests SHALL reject `LD_*` and `DYLD_*` environment keys
because they configure dynamic loaders. The repo-targeting Git variables
(`GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_COMMON_DIR`,
`GIT_NAMESPACE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`)
and `SSH_AUTH_SOCK` SHALL be removed from a sandboxed launch even when the
manifest configures them.

Every own path (the effective cwd, plugin directory and resolved program)
SHALL be refused when it overlaps a hidden control or private directory or a
canonical protected file masked by the sandbox. The only private-directory
exception is a discovered directory plugin whose canonical directory is an
immediate child of the canonical `<config>/plugins` directory; only paths
inside that plugin directory may use the exception. A redirected `plugins`
root does not qualify, and the exception does not apply to home, control
directories, protected files or other private directories.

#### Scenario: A surface-only plugin loads sandboxed

- **WHEN** an enabled plugin declares only `surface:*` capabilities, has no
  user-owned native trust opt-in, and the platform sandbox is usable
- **THEN** admission accepts it and it launches under bwrap or sandbox-exec
- **AND** it cannot read a file in `$HOME`, connect to a host listener, or run
  a host binary the sandbox hides

#### Scenario: Plugin environment does not affect the outer launcher

- **WHEN** a sandboxed plugin declares environment variables in its manifest
- **THEN** the bwrap or `sandbox-exec` launcher does not receive those values
- **AND** the plugin receives them only after the sandbox boundary is active
- **AND** a sandboxed manifest with an `LD_*` or `DYLD_*` key is refused by
  specification validation

#### Scenario: A plugin own path cannot re-expose a private directory

- **WHEN** a plugin cwd or program path is inside or contains a hidden private
  directory
- **THEN** the plugin launch is refused before the path is bound read-only

#### Scenario: A directory plugin re-exposes only its own config subtree

- **WHEN** a discovered directory plugin's own path is inside its canonical
  `<config>/plugins/<id>` directory
- **THEN** the path may be bound read-only
- **AND** another private directory remains hidden

#### Scenario: A missing backend refuses with the escape hatch

- **WHEN** no plugin sandbox backend is usable
- **THEN** admission refuses the plugin before any subprocess starts
- **AND** the diagnostic names the missing backend and `trusted_native = true`

#### Scenario: Explicit native trust permits launch

- **WHEN** the user's `[[plugins]]` entry sets `trusted_native = true`
- **THEN** admission may start the plugin unsandboxed with the user's full OS
  authority

### Requirement: Worktree field values resolve only against live worktree identity

The host SHALL project a `WorktreeField` value onto a sidebar row when its key
matches that worktree's path or its currently scanned live branch. The host
MUST NOT use the tab label or other stale row metadata as a branch key. A
detached HEAD has no branch key and SHALL resolve path-keyed values only.

#### Scenario: Detached worktree label matches another worktree's branch

- **WHEN** a detached worktree's tab label matches a live worktree branch
- **AND** a plugin stores a field value under that branch name
- **THEN** the value appears only on the worktree whose live branch matches
- **AND** the detached row receives no value from its tab label

### Requirement: Event verbs have observable direction and delivery semantics

The host SHALL accept `subscribe` only for the host-to-plugin
`thegn.worktree_scanned` event and only for plugins with an accepted
`WorktreeField` contribution. The event carries the changed path and branch;
delivery SHALL be coalesced per plugin and worktree in the bounded resident
writer queue, and queue-full or closed delivery SHALL drop the event. The host
SHALL refuse plugin-to-host `emit` with a typed `unsupported` error until a
host consumer exists. This direction boundary prevents a plugin event from
being fed back as a host event. A `thegn.worktree_scanned` subscription SHALL
belong to the resident session that created it; replacing that session after a
crash SHALL clear its subscriptions.

#### Scenario: An eligible plugin subscribes to a scan event

- **WHEN** a resident plugin with an accepted `WorktreeField` contribution
  sends `subscribe` for `thegn.worktree_scanned`
- **THEN** changed scans are delivered as host-to-plugin `on_event` messages,
  with at most one pending message per plugin and worktree

#### Scenario: Unsupported event verbs have no success-shaped no-op

- **WHEN** a plugin subscribes to another event name, has no eligible field,
  or sends `emit`
- **THEN** the host returns `unsupported` or `denied` and creates no event
  effect

#### Scenario: A respawned session must subscribe again

- **WHEN** a resident session subscribed to `thegn.worktree_scanned` crashes
  and the host replaces it
- **AND** a scan changes a worktree before the replacement subscribes
- **THEN** the replacement receives no event for that scan
- **AND** after the replacement subscribes to `thegn.worktree_scanned`, changed
  scans are delivered to it
