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
