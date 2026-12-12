# public-share Specification

## Purpose

TBD - created by archiving change bound-public-share-output. Update Purpose after archive.

## Requirements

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
