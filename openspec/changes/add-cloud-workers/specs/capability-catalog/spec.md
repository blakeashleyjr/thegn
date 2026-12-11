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

### Requirement: The scripted worker fake stays in test and development builds

The scripted fake provider SHALL be compiled only for tests and debug builds.
Its service registration SHALL be admitted on the resolved dev release channel
and refused on stable unless a test explicitly injects it. It SHALL support
scripted cursor-addressable events, capability refusal, bundle-input checks,
partial inventory, and typed retry-after responses.

#### Scenario: A partial provider listing remains visible

- **WHEN** the fake is configured with rows and an incomplete inventory result
- **THEN** inventory returns those rows together with the partial-result reason
