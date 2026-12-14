# Capability Catalog

## ADDED Requirements

### Requirement: Worker operations use the capability catalog

Worker spawn, status, cancellation, result retrieval, message sending, bundle
input, and branch output SHALL be represented as independent capabilities
with typed requests and results. Provider adapters MUST advertise only
operations supported by their `WorkerCaps`; unsupported
operations return a stable typed error and MUST NOT fall back to shell exec.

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
- **THEN** it is limited to operator surfaces, absent from MCP and plugins, and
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
