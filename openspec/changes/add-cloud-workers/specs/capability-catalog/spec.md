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
