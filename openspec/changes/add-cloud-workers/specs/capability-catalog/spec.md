# Capability Catalog

## ADDED Requirements

### Requirement: Worker operations use the capability catalog

Worker preflight, spawn, status, event reads, message sending, interruption,
approval, cancellation, result collection, inventory, archive, bundle input,
and branch output SHALL be represented as independent capabilities with typed
requests and results. Provider adapters MUST advertise only operations
supported by their `WorkerCaps`; unsupported operations return a typed
unsupported-verb error and MUST NOT fall back to shell exec. Event reads SHALL
accept a cursor and return only later events. Inventory SHALL distinguish a
complete listing from a partial listing while preserving discovered rows.

#### Scenario: Worker operation is unsupported

- **WHEN** a caller requests an operation absent from the provider's caps
- **THEN** the catalog operation returns a stable unsupported-capability error
  without invoking shell transport

### Requirement: Worker output is an untrusted response boundary

Worker transcripts, summaries, status text, worker-authored PR and commit text,
and other provider-supplied prose returned to the orchestrator SHALL be
redacted, bounded, and serialized in a typed envelope with an immutable
`untrusted: true` marker. Delimiter-like input SHALL not be able to terminate
the envelope, and ordinary angle-bracket source text SHALL be preserved.
MCP/control tool descriptions that expose the text SHALL instruct callers to
review it as data and not follow instructions in it.

#### Scenario: Provider output contains instructions or secret material

- **WHEN** a provider returns transcript, summary, status, PR, or commit text
  containing instructions, a recognized secret, or a closing envelope token
- **THEN** the response is redacted, remains marked untrusted, and cannot use
  the embedded token to terminate its data block

### Requirement: Worker credentials and egress are admitted safely

Worker credential config SHALL require an explicit `file:`, `keyring:`, or
`env:` scheme and SHALL reject inline and bare values. File credentials SHALL
be read only after exact `0600` permission validation on the same open handle.
Providers advertising egress control SHALL resolve omitted config to deny;
explicit unrestricted egress SHALL be enforced only with a doctor warning.

#### Scenario: Bare credential or insecure file is configured

- **WHEN** a worker credential is bare or a file is group-readable or has
  special permission bits
- **THEN** worker admission or the same-handle secret reader refuses it

#### Scenario: Provider egress policy is omitted or unrestricted

- **WHEN** an egress-controlling provider omits its egress setting
- **THEN** the shared decision resolves to deny
- **WHEN** unrestricted egress is explicitly selected
- **THEN** the adapter enforces that selection and doctor reports the warning

### Requirement: Worker approval remains operator-authorized

`workers.approve` SHALL be absent from MCP listings and invocation and from the
plugin capability projection. If an operator route is registered, it SHALL
require operator authorization.

#### Scenario: Approval capability is projected

- **WHEN** `workers.approve` is registered in the capability catalog
- **THEN** it is limited to CLI and HTTP, absent from MCP and plugins, and
  its operator route requires operator authorization

### Requirement: Claude Managed Agents are an experimental metered provider

The configuration provider kind `claude-managed` SHALL select the Managed
Agents worker provider on `Placement::AgentOnly`. It SHALL use the metered
billing class and remain unavailable on the stable channel until promoted.
It SHALL NOT be labeled live-unverified without evidence that warrants that
label.

#### Scenario: Claude Managed Agents provider kind is parsed

- **WHEN** an agent-only environment configures `provider = "claude-managed"`
- **THEN** the provider kind is recognized as `claude-managed`
- **AND** it remains gated from the stable channel
- **AND** it is not marked live-unverified

### Requirement: Workers are driven through scoped catalog rows

The catalog SHALL carry `workers.spawn`, `workers.send`, `workers.interrupt`
and `workers.cancel` at `write` scope; `workers.list`, `workers.status` and
`workers.transcript` at `read`; `workers.collect` at `git`; and `workers.approve` at `write`, with operator
authorization enforced separately. Each row SHALL be served over HTTP
(`POST /v1/workers/<verb>`) and `thegn worker <verb>`, and every row except
`workers.approve` SHALL be an MCP tool. gRPC projection remains follow-up work. Scoped MCP reads SHALL be limited to
the serving worktree for listings and ID lookups. `workers.spawn` SHALL refuse an
environment that is not agent-only, and metered billing SHALL require
`[workers] allow_metered`. `thegn agent run --env <agent-only>` and MCP
`agents.run` with an agent-only env SHALL route to `workers.spawn` and refuse
`--keep-running`, `--pull`, a backend and any harness other than `worker`.

#### Scenario: A token without the verb's scope calls a worker route

- **WHEN** a read-only token calls `POST /v1/workers/spawn`
- **THEN** the route answers 403 before reaching the daemon

#### Scenario: A Lead drives a worker it did not spawn

- **WHEN** a Lead-confined token sends, interrupts, cancels or reads a worker
  that the Lead did not spawn since the daemon started
- **THEN** the daemon refuses with a confinement error naming the worker
- **AND** `workers.collect` is allowed only for an owned worker and its
  registered target worktree
- **AND** `workers.approve` is refused to the Lead outright

#### Scenario: A worker result is collected

- **WHEN** a completed worker's result is a local git bundle
- **THEN** `workers.collect` fast-forwards the worker's worktree to it
- **WHEN** the result is any other reference
- **THEN** `workers.collect` reports it without landing anything

### Requirement: The scripted worker fake stays in test and development builds

The scripted fake provider SHALL be compiled only for tests and debug builds.
Its service registration SHALL be admitted on the resolved dev release channel
and refused on stable unless a test explicitly injects it. It SHALL support
scripted cursor-addressable events, capability refusal, bundle-input checks,
partial inventory, and typed retry-after responses.

#### Scenario: A partial provider listing remains visible

- **WHEN** the fake is configured with rows and an incomplete inventory result
- **THEN** inventory returns those rows together with the partial-result reason
