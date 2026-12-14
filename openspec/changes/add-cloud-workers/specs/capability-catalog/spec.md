# Capability Catalog

## ADDED Requirements

### Requirement: Claude Cloud configuration stays agent-only

The `claude-cloud` env kind SHALL resolve to `agent-only` even when its
placement is omitted (the config default is `local`). An explicitly configured
shell placement (`ssh`, `k8s`, or `provider`) SHALL fail config validation.
The resolved placement SHALL use the shared agent-only transport refusal on
dev and SHALL be removed by the stable channel clamp.

#### Scenario: Claude Cloud placement is omitted

- **WHEN** an env names `provider = "claude-cloud"` and omits placement
- **THEN** it resolves to the shared agent-only placement and shell operations
  receive the worker-only refusal

#### Scenario: Claude Cloud requests a shell placement

- **WHEN** an env names `provider = "claude-cloud"` with `ssh`, `k8s`, or
  `provider` placement
- **THEN** config validation rejects the incompatible placement before it can
  reach a shell transport

#### Scenario: Claude Cloud is loaded on stable

- **WHEN** stable channel config contains a Claude Cloud agent-only env
- **THEN** the env is removed and the `cloud_workers` feature is reported

### Requirement: Claude Cloud dispatch config is validated

Claude Cloud provider config SHALL support the worker dispatch vocabulary and
its repository source, routine requirements, pull-request policy, and positive
polling and concurrency limits. Routine-only values SHALL be required only in
routine dispatch mode. The routine token SHALL be a secret reference; literal
tokens SHALL be refused without appearing in diagnostics. Config validation
SHALL reject unknown enum values, missing routine requirements, invalid secret
references, and zero limits. Final field spellings and enum variants depend on
the THE-2850 S0 dispatch outcome.

#### Scenario: CLI dispatch does not need routine settings

- **WHEN** Claude Cloud dispatch is `cli` and routine-only settings are absent
- **THEN** the config validates

#### Scenario: Routine dispatch requires valid routine settings

- **WHEN** Claude Cloud dispatch is `routine` and a required routine value is
  missing or invalid
- **THEN** config validation rejects the config without echoing any token value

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

### Requirement: Claude Cloud advertises its worker capabilities

The `claude-cloud` provider SHALL use the `agent-only` placement and included
billing class. It SHALL support worker spawn, message sending, bundle input,
and branch output. It SHALL NOT advertise worker status, cancellation, or
result retrieval until those operations are verified.

#### Scenario: Claude Cloud capabilities are resolved

- **WHEN** the provider kind is `claude-cloud`
- **THEN** its worker capability set contains spawn, send-message, bundle-input,
  and branch-output, and excludes status, cancel, and results

### Requirement: Worker results land without forcing the worktree branch

The host-side worker result collector SHALL verify a bundle's recorded base or
fetch only the named remote branch into `refs/thegn/workers/<id>`. It SHALL
advance the checked-out branch only when the worktree is clean and the result
descends from its current `HEAD`. Dirty or diverged results remain in that ref
for later collection. Validation failures after fetch SHALL move fetched objects
to `refs/thegn/workers-rejected/<id>` with a typed reason. Fetch and merge SHALL
disable hooks and SHALL never force a branch update. Bundle artifacts use the
`application/vnd.thegn.git-bundle` media type and a locally staged path URI;
branch artifacts use `application/vnd.thegn.git-branch` with a URI containing
`<remote>#<branch>`.

#### Scenario: A clean descendant result is collected

- **WHEN** a worker result verifies against its recorded base and descends from
  the clean worktree's `HEAD`
- **THEN** the worktree branch is fast-forwarded and the temporary worker ref is
  removed

#### Scenario: A dirty or diverged result is retained

- **WHEN** the worktree is dirty or the result cannot fast-forward its `HEAD`
- **THEN** the branch is unchanged and the result remains in
  `refs/thegn/workers/<id>`

#### Scenario: A worker with an uncollected result is archived

- **WHEN** a worker result ref exists and archival is requested without discard
- **THEN** archival is refused until the result is collected or explicitly
  discarded
