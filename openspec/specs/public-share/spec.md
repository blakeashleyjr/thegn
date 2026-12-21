# public-share Specification

## Purpose

TBD - created by archiving change bound-public-share-output. Update Purpose after archive.

## Requirements

### Requirement: Preserve host-supervised lifecycle writes

The host SHALL enqueue share lifecycle state transitions and generation
rebinding as critical database work so queue limits do not discard them. A
failed lifecycle write SHALL emit a warning naming the failed operation. If
startup cannot read persisted shares, it SHALL report that restore was skipped
instead of silently treating the database as empty.

#### Scenario: Lifecycle writes encounter a full queue

- **WHEN** a host-supervised share changes state while the ordinary database
  write queue is full
- **THEN** its lifecycle write remains queued as critical work

#### Scenario: Startup cannot read lifecycle state

- **WHEN** startup opens the database but cannot read the saved share rows
- **THEN** share restore is skipped and a warning explains why

### Requirement: Fence share generations and report committed lifecycle state

The share store SHALL claim `(worktree, local_port)` atomically before a
provider is launched. A claim or transition SHALL only insert an empty key or
update the same generation; a stale generation SHALL not replace or delete a
newer row. The CLI SHALL print a successful sidecar URL only after its `up`
transition commits. Failed teardown verification SHALL retain a retryable
record, and startup SHALL report when the lifecycle database could not be
opened.

Share transitions use the shared state database's SQLite WAL with
`synchronous=NORMAL`. A successful transaction commit is acknowledged by the
running process, but the last acknowledged commits may be lost if the operating
system crashes before a checkpoint. Share lifecycle state therefore does not
claim power-loss durability.

#### Scenario: Two generations race for one canonical share key

- **WHEN** two starts reserve the same worktree and local port concurrently
- **THEN** only one generation inserts the pending row and can proceed
- **AND** the losing generation receives a failed reservation before provider
  launch

#### Scenario: Stale lifecycle work arrives after a newer generation

- **WHEN** a delayed transition or delete targets an older generation
- **THEN** the store leaves the newer generation's row unchanged

#### Scenario: Sidecar exposure succeeds but its state commit fails

- **WHEN** tailscale serve is active but the generation's `up` transaction
  fails
- **THEN** the CLI requests teardown against that sidecar before returning an
  error
- **AND** it retains the pending record when exact target verification or
  teardown is uncertain
- **AND** it prints no successful URL message

### Requirement: Isolate per-share state by canonical ownership identity

The share service SHALL derive each per-share state directory from a
canonical, lossless identity containing the owning repository and worktree,
provider, local port, and generation. The directory component SHALL remain
bounded and include a collision-resistant digest with a safe human-readable
prefix. The service SHALL persist and verify an ownership manifest before
reusing or mutating state and before cleanup. It SHALL refuse stale or
foreign-owned state rather than adopting or deleting it.

#### Scenario: Equivalent path aliases share one identity

- **WHEN** the same worktree is named through a relative path, an absolute
  path, or a symlink alias
- **THEN** those aliases resolve to the same state directory

#### Scenario: Distinct ownership dimensions do not collide

- **WHEN** worktree paths collide under a lossy slug, or the provider, local
  port, repository/worktree identity, or generation differs
- **THEN** the state directories are distinct, including for non-UTF-8 paths
  and distinct Unicode normalization forms supported by the filesystem

#### Scenario: Renamed or stale worktree state is not adopted

- **WHEN** a worktree is renamed or a prior state directory has no valid owner
  manifest
- **THEN** the renamed worktree receives a distinct identity and stale state
  is refused without being overwritten or removed
- **AND** a supported missing worktree is identified through its canonical
  existing parent prefix, including when that parent is named through a
  symlink alias

#### Scenario: Manifest collision and concurrent creation are safe

- **WHEN** a state path contains a manifest for another identity or two
  callers create the same identity concurrently
- **THEN** the foreign manifest is refused and concurrent callers agree on
  one manifest-owned state directory, which is published only after its
  complete owner manifest has been written
- **AND** Git linked-worktree metadata is read with a bounded size and native
  path bytes, including non-UTF-8 common-directory components

### Requirement: Bind sidecar ingress operations to the recorded runtime identity

At VPN sidecar creation, the service SHALL persist the exact OCI runtime
context, immutable container ID, owning worktree, placement and generation.
Share up, status and down operations SHALL require that complete identity,
re-read it before mutation, and attest that the runtime resolves the supplied
sidecar name to the recorded container ID. They SHALL NOT probe alternate
runtimes or hosts to find a same-named container. A generation change SHALL
fence in-flight share operations and pending-teardown updates. Remote
placements SHALL remain refused until an authenticated executor can address
the recorded endpoint and placement without relying on ambient engine context.

#### Scenario: Restart reuses the recorded runtime identity

- **WHEN** the service restarts and a share operation addresses an existing
  VPN sidecar
- **THEN** it reads the persisted runtime, container ID, worktree, placement
  and generation before accessing the sidecar
- **AND** it refuses the operation if the recorded identity is incomplete or
  no longer matches

#### Scenario: Same-named target on another runtime or host

- **WHEN** another OCI engine or remote host contains a container with the
  sidecar's supplied name
- **THEN** share commands run only through the recorded runtime context and
  only if that context attests the recorded immutable container ID
- **AND** a mismatch is refused before a share command is sent

### Requirement: Retain and surface unverified sidecar ingress teardown

After every tailscale serve/funnel transition, the share service SHALL verify
the effective ingress state on the recorded sidecar. A teardown SHALL succeed
only after status confirms the requested port absent. If absence cannot be
confirmed, the service SHALL return a typed retryable failure and retain the
port in generation-fenced pending state until a later teardown verifies
absence. `thegn share list` and `thegn doctor` SHALL surface that retry state,
including when the share row is missing. A status reply SHALL have a
recognized JSON shape; blank, malformed, or incomplete status SHALL NOT prove
absence.

#### Scenario: Lost or partial transition response

- **WHEN** an up or down command returns an error or unsuccessful completion
- **THEN** the service reads effective state on the recorded sidecar and
  reconciles only through that identity
- **AND** uncertain exposure remains visible and retryable

#### Scenario: Stale generation cannot clear pending teardown

- **WHEN** an operation captured an earlier sidecar generation and a newer
  generation is recorded before its pending-state update
- **THEN** the old operation cannot mark or clear pending teardown for the new
  generation

### Requirement: Claim a share port before starting its provider

The CLI SHALL atomically claim a persisted `(worktree, local_port)` share key
before starting a provider. Explicit path aliases that resolve to different
persisted worktree strings are distinct keys. A concurrent start that loses the claim SHALL fail without
replacing the winning generation or launching another provider.

#### Scenario: Two starts target the same worktree port

- **WHEN** two `share start` commands concurrently claim the same worktree and
  local port
- **THEN** exactly one pending row is inserted
- **AND** the other command fails before launching its provider
- **AND** the winning row's generation and provider remain unchanged

### Requirement: Reconcile uncertain sidecar serve startup

When the command that starts tailscale serve/funnel returns a transport error
or unsuccessful completion, the share service SHALL read effective ingress
state from the recorded sidecar before reporting the start failure. If ingress
is present, it SHALL request teardown on that same sidecar and verify absence.
If status or teardown cannot confirm absence, the service SHALL return a typed
retryable teardown failure.

#### Scenario: Startup response is lost after ingress takes effect

- **WHEN** the serve command reports a transport error or unsuccessful
  completion but status shows the requested port active
- **THEN** teardown runs against the recorded runtime and immutable sidecar ID
- **AND** the start failure is returned only after status confirms the port is
  absent

#### Scenario: Startup response and status are both unavailable

- **WHEN** the serve command response is lost and the recorded sidecar cannot
  report effective ingress state
- **THEN** startup returns a typed unverified teardown failure so the caller
  retains visible retryable state

### Requirement: Verify the requested Tailscale ingress configuration

Before reporting a sidecar share as started, the service SHALL verify that the
recorded sidecar reports an HTTPS handler for the requested port, that the
handler proxies to the requested local port, and that funnel exposure matches
the requested mode. Private `serve` startup SHALL fail closed if the handler
is unexpectedly public.

#### Scenario: Wrong handler target or exposure

- **WHEN** status reports a missing handler, a different proxy target, or a
  funnel for a private `serve` request
- **THEN** startup is rejected and the service attempts verified teardown on
  the recorded sidecar
- **AND** an unverified teardown remains typed and retryable

### Requirement: Retain unverified exposure after a failed state commit

When a foreground share provider starts but committing its `up` state fails,
the CLI SHALL request verified child teardown. If teardown cannot be verified,
it SHALL retain the generation's saved row as `failed` (without publishing an
uncommitted URL) and return a nonzero error that explains the uncertain
teardown. It SHALL NOT delete the pending row in that case.

#### Scenario: State commit and child teardown both fail

- **WHEN** the provider is running, the `up` row cannot be committed, and child
  teardown reports failure
- **THEN** `share start` exits with an error and retains a `failed` row for the
  same generation with no public URL

#### Scenario: State commit fails but teardown succeeds

- **WHEN** the provider is running, the `up` row cannot be committed, and child
  teardown is verified
- **THEN** `share start` exits with an error and removes only its pending row

### Requirement: Verify foreground share teardown on interrupt and client exit

After a foreground provider startup has returned a running client, when
`share start` is interrupted or its provider client exits without being asked
to, the CLI SHALL remove the generation's saved row only
after child teardown is verified. If teardown cannot be verified, it SHALL keep
the row as `failed` (with any URL it already committed) and exit nonzero. A
client exit that was not requested by an interrupt SHALL exit nonzero even when
teardown is verified.

#### Scenario: Interrupted share whose child cannot be confirmed stopped

- **WHEN** `share start` is interrupted and the child teardown reports failure
  or leaked output readers
- **THEN** `share start` exits with an error and retains a `failed` row for the
  same generation

#### Scenario: Provider client exits on its own

- **WHEN** the provider client exits while `share start` is holding it and no
  interrupt was received
- **THEN** `share start` removes its verified row and exits with an error that
  says the port is no longer shared

Provider startup failures before a running client is returned retain their
existing best-effort cleanup behavior; they may remove the pending row even
when cleanup cannot establish that every process stopped. Foreground teardown
does not use a separate process group, so reaping the direct child and joining
its readers may not stop surviving descendants.

### Requirement: Bound tunnel-client output while preserving URL discovery

Share startup SHALL bound retained output lines and queues, discard oversized
lines, retry interrupted reads, and preserve a valid unterminated URL at EOF.
Readers SHALL continue draining after startup returns. A full diagnostic queue
SHALL NOT discard the separate startup URL signal.

The reader SHALL cap each frame, diagnostic rate, pending diagnostic updates,
and total retained diagnostic bytes. A late valid URL SHALL remain observable
within the bounded URL signal policy. Stop and wait SHALL close a synchronized
update gate once the child has been stopped or exited and reaped, before
joining remaining readers and taking the final output snapshot. Wait SHALL
keep updates open for the full live-child lifetime. Readers that outlive a pipe
join deadline cannot change endpoint state or retained-output counters after
the gate closes. A conflict notification already pending at closure SHALL be
cancelled; a callback already in flight SHALL settle before the final snapshot.

#### Scenario: Output flood precedes the address

- **WHEN** diagnostics fill their bounded queue before a valid URL arrives
- **THEN** URL discovery still succeeds and retained output remains bounded

#### Scenario: Address arrives as readers disconnect

- **WHEN** a valid final address is emitted without a newline at EOF
- **THEN** startup checks the address signal before reporting disconnection

#### Scenario: Provider writes after startup

- **WHEN** startup has returned its URL and the provider continues writing
- **THEN** readers continue consuming its pipes through EOF

#### Scenario: Teardown fences late reader updates

- **WHEN** a reader reports a URL or diagnostic after stop or wait has closed
  the update gate
- **THEN** endpoint state and retained-output counters remain unchanged

### Requirement: Redact credential-bearing share diagnostics

Debug output SHALL omit share arguments, environment values, URL-rule values,
and public addresses. Startup errors SHALL omit raw provider output.

#### Scenario: Provider emits a secret before failing

- **WHEN** a client exits during startup after printing credential-bearing output
- **THEN** the returned diagnostic reports failure without copying that output

#### Scenario: Share plan contains a private ticket

- **WHEN** a plan or running share is formatted for diagnostics
- **THEN** its arguments, environment values, and public ticket are redacted

### Requirement: Validate FRP plans before secret resolution and serialization

The existing FRP share planner SHALL validate server address, worktree label, local port, applicable subdomain and subdomain host before resolving token references or serializing configuration. It SHALL reject nonempty raw `extra` entries and zero TCP/UDP remote ports. Diagnostic errors SHALL identify the invalid field without copying its untrusted value or resolved token.

#### Scenario: Invalid web endpoint has no credential side effect

- **WHEN** a web share has an invalid subdomain host or derived DNS label
- **THEN** planning fails before the token resolver runs and before a configuration file or client process is produced

#### Scenario: Invalid fixed port or raw extension is refused

- **WHEN** the local port is zero, a TCP/UDP remote port is zero, or raw extra fields are supplied
- **THEN** planning returns an explicit validation error and produces no launch plan

#### Scenario: Generated worktree labels fit web subdomains and stay distinct

- **WHEN** a worktree name needs fallback or truncation to form a generated
  label for an FRP web share
- **THEN** the label includes a stable suffix derived from the full worktree
  identity and leaves room for the `-65535` port suffix in a DNS label
- **AND** different fallback or truncated worktree identities produce
  different generated labels

### Requirement: Serialize a strict typed FRP document

The planner SHALL serialize server, optional token authentication and one proxy through typed TOML serialization, reparse into the same unknown-field-rejecting types and compare all protected fields before returning the plan. Generated configuration contents SHALL be redacted from plan debug output.

#### Scenario: Token contains TOML syntax and Unicode

- **WHEN** a resolved token contains quotes, backslashes, control characters or Unicode
- **THEN** the reparsed authentication token equals the resolved input and cannot introduce another key or table
- **AND** debug output omits the generated configuration contents

#### Scenario: Existing protocol and endpoint forms remain usable

- **WHEN** a valid HTTP, HTTPS, TCP or UDP configuration is planned
- **THEN** its existing proxy type and applicable port/subdomain fields are retained
- **AND** IPv6 is unbracketed in the FRP server field and bracketed in a derived host-port URL
- **AND** a zero configured virtual-host port retains the existing omitted URL suffix behavior
- **AND** HTTP URLs use `vhost_http_port` (default 80) and HTTPS URLs use `vhost_https_port` (default 443)
- **AND** each protocol omits its own default listener port from the derived URL and includes a nondefault configured port, including HTTP on port 443 when configured
- **AND** a 63-byte worktree label remains accepted for a TCP proxy name

### Requirement: Preserve the supervised share termination grace period

When a supervised Unix share receives TERM, the service SHALL keep the
unreaped leader pinned until the configured grace deadline before sweeping the
process group, even if the leader exits before its descendants. `stop_now`
SHALL continue to kill the process group immediately for host shutdown.

#### Scenario: A descendant completes bounded TERM cleanup after the leader exits

- **WHEN** a process-group stop sends TERM, the leader exits, and a descendant
  runs a bounded TERM handler
- **THEN** the service keeps the process-group identity pinned through the
  grace deadline so the descendant can complete its handler
- **AND** remaining group members are killed before the leader is reaped
- **AND** an immediate stop still skips the grace period

### Requirement: Isolate public-share client credentials and environment

Direct share clients SHALL start with an empty environment and receive only the
typed runtime allowlist plus provider-specific values declared by their plan.
The ambient allowlist SHALL be limited to executable lookup, locale and
temporary-directory settings; host credentials, home directories, IPC sockets,
cloud/runtime connection settings and control-plane variables SHALL NOT pass to
the client. Plan environment and generated credential-file contents SHALL use
redacted, zeroizing secret wrappers where practical, and credential files SHALL
be private and removed during failed-start or normal-stop cleanup.

Provider credentials SHALL use a provider-supported non-argv channel. Bore
secrets SHALL use its `BORE_SECRET` environment variable. FRP tokens SHALL be
written only to the private generated client configuration file. A provider
that cannot accept credentials through a supported environment, file, stdin or
file-descriptor channel SHALL fail closed unless a future explicit unsafe mode
is approved. Share diagnostics and debug formatting SHALL not include resolved
credentials.

#### Scenario: Launching a client does not inherit host credentials

- **WHEN** a share client is launched with ambient tracker, model, Git, cloud,
  signing, IPC or control credentials present
- **THEN** its environment contains only typed allowlisted runtime keys and
  provider-specific plan keys
- **AND** captured argv, environment and diagnostic output contain no unrelated
  ambient credential

#### Scenario: Provider credential uses its supported channel

- **WHEN** a Bore client is configured with a secret
- **THEN** its argv contains no secret flag or secret value and the secret is
  supplied through `BORE_SECRET`
- **WHEN** an FRP client is configured with a token
- **THEN** its argv and environment contain no token and the token is present
  only in its private generated configuration file

#### Scenario: A configured credential reference that resolves to nothing fails planning

- **WHEN** Bore `secret` is explicitly set to an `env:` or `file:` reference,
  or FRP `token` is set to a reference other than its default (`env:FRP_TOKEN`),
  and the variable is unset or the file is missing, empty or refused
- **THEN** planning fails with an error naming the provider and field, and no
  client is started without the configured credential
- **AND** an omitted or empty Bore `secret`, or the default FRP reference left
  unset, still means "no credential"

#### Scenario: Legacy secret argv configuration is migrated safely

- **WHEN** legacy Bore `extra_args` contains `--secret`, `--secret=…`, `-s` or
  `-s…`
- **THEN** planning refuses to launch without echoing the supplied value
- **AND** the error directs the operator to the dedicated `secret` setting,
  which resolves to `BORE_SECRET`
- **AND** an installed Bore client must support `BORE_SECRET`; the client is not
  retried with an argv secret if the environment channel is unavailable

#### Scenario: Credential files follow share lifecycle

- **WHEN** a generated provider credential file is needed by the client
- **THEN** it is materialized with private permissions before spawn and removed
  after a failed start or normal stop
- **AND** the serialized plan and cleanup diagnostics redact its contents

### Requirement: Preserve uncertain sidecar teardown during host shutdown

The host SHALL allow only one owner to claim a sidecar serve teardown. It SHALL
not hold the teardown mutex while invoking the blocking sidecar operation. A
failed teardown or worker spawn SHALL retain its plan for an explicit retry. On
host shutdown, a Tailscale share with an uncertain teardown SHALL keep a saved
`stopping` row scoped to its generation and preserve its recorded endpoint, so
startup does not restore it as active or replace another process's row.

#### Scenario: Stop races with sidecar serve startup

- **WHEN** stop arrives while `serve up` is in flight
- **THEN** either the stop worker or the supervisor claims and runs teardown
- **AND** the other path does not run teardown again
- **AND** the teardown mutex remains available while the sidecar command runs

#### Scenario: Host exits during sidecar teardown

- **WHEN** host shutdown occurs before sidecar teardown is confirmed
- **THEN** the saved share row remains in `stopping` state
- **AND** startup does not restore it as an active share

#### Scenario: Host exits through a drop-only path during teardown

- **WHEN** the terminal disconnects while a sidecar teardown is pending
- **THEN** the saved share row remains in `stopping` state
- **AND** startup does not restore it as an active share

#### Scenario: Failed teardown remains retryable

- **WHEN** a sidecar teardown command or teardown-worker spawn fails
- **THEN** the teardown plan remains available for the next explicit Stop
- **AND** only one teardown attempt runs at a time

#### Scenario: Healthy active share keeps its restore intent on quit

- **WHEN** the host exits while a Tailscale share is active and not stopping
- **THEN** its saved `up` row remains available for session restore

#### Scenario: Failed startup without a teardown plan does not create a retry row

- **WHEN** a Tailscale share failed before acquiring a sidecar teardown plan
- **THEN** shutdown does not create a `stopping` row for it
