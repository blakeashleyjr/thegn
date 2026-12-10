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

### Requirement: Bound tunnel-client output while preserving URL discovery

Share startup SHALL bound retained output lines and queues, discard oversized
lines, retry interrupted reads, and preserve a valid unterminated URL at EOF.
Readers SHALL continue draining after startup returns. A full diagnostic queue
SHALL NOT discard the separate startup URL signal.

#### Scenario: Output flood precedes the address

- **WHEN** diagnostics fill their bounded queue before a valid URL arrives
- **THEN** URL discovery still succeeds and retained output remains bounded

#### Scenario: Address arrives as readers disconnect

- **WHEN** a valid final address is emitted without a newline at EOF
- **THEN** startup checks the address signal before reporting disconnection

#### Scenario: Provider writes after startup

- **WHEN** startup has returned its URL and the provider continues writing
- **THEN** readers continue consuming its pipes through EOF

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
- **AND** a 63-byte worktree label remains accepted for a TCP proxy name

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
