# Worker Runtime

## ADDED Requirements

### Requirement: Worker runtime recovery is durable and scope-bound

The service SHALL bind each provider request to the ledger row's environment
and provider account. Provider references SHALL be unique within that scope.
Create intents observed while a create call is in flight SHALL remain eligible
for later inventory reconciliation, and a complete inventory snapshot SHALL
not fail an intent created after its snapshot began. Cancellation intent SHALL
survive provider errors and daemon restart until cancellation succeeds or
inventory confirms the remote is absent.

#### Scenario: A create overlaps a complete inventory snapshot

- **WHEN** a provider create remains in flight while complete inventory omits
  its intent
- **THEN** reconciliation leaves the intent recoverable and the returned
  provider reference is bound and driven

#### Scenario: A runtime is bound to another environment

- **WHEN** a runtime receives a worker row belonging to a different provider
  environment or account
- **THEN** it makes no provider call and does not change the row

#### Scenario: Cancellation is temporarily unavailable

- **WHEN** cancellation fails transiently after the worker reference is known
- **THEN** pending cancellation remains durable and is retried after restart

### Requirement: Event projection and approval state survive replay and retention

The runtime SHALL ingest provider event streams and replay from the durable
list cursor with event-id deduplication. Cursor advancement, event projection,
cost, and approval state SHALL commit atomically. Event retention SHALL NOT
remove provider event identities or unresolved approvals.

#### Scenario: An approval remains open beyond event retention

- **WHEN** old worker events are pruned while an approval is unresolved
- **THEN** the roster remains `waiting_human` and replay does not duplicate the
  request

#### Scenario: A provider disconnects between stream and list replay

- **WHEN** a list replay overlaps streamed events and includes an approval
- **THEN** the durable event log contains each provider event once and the
  approval remains actionable

### Requirement: Cloud roster rows remain owned by the worker lifecycle

Cloud worker roster entries SHALL identify their backend and SHALL NOT be
mutated by local pipeline-session cleanup or stale-session recovery.

#### Scenario: A local stale dispatch and cloud dispatch coexist

- **WHEN** the pipeline reaper scans stale spawning rows
- **THEN** it parks the stale local row and leaves a live cloud worker row in
  its provider-owned state

### Requirement: Provider diagnostics are safe and capabilities are enforced

The service SHALL expose stable worker error codes and safe summaries, never
provider-supplied error prose. Unsupported operations SHALL make zero provider
calls. Spawn-capable providers SHALL support inventory recovery, and completed
workers SHALL be collected before archive when results are supported.

#### Scenario: A provider error contains a secret

- **WHEN** a provider returns an error containing credential-like text
- **THEN** the caller, logs, and ledger expose only a stable code and safe
  summary
