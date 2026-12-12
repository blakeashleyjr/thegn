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

### Requirement: Claude Cloud dispatch uses an explicit data envelope

The Claude Cloud adapter SHALL dispatch through the installed Claude CLI or the
configured routine `/fire` endpoint. CLI execution SHALL use the configured
Claude profile and remove inherited Git repository environment overrides. Task
brief text SHALL be fenced as untrusted data, and dispatch results SHALL expose
only the returned session id and URL. Routine credentials SHALL resolve from a
`SecretRef` at call time and SHALL NOT be logged.

#### Scenario: Dispatch a Claude Cloud task

- **WHEN** a caller dispatches a rendered task through Claude Cloud
- **THEN** the adapter returns the created session id and URL and maps documented
  provider failures to stable codes with one-line fixes
