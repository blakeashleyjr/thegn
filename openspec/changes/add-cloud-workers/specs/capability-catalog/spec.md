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

Worker spawn, status, cancellation, result retrieval, message sending, bundle
input, and branch output SHALL be represented as independent capabilities
with typed requests and results. Provider adapters MUST advertise only
operations supported by their `WorkerCaps`; unsupported
operations return a stable typed error and MUST NOT fall back to shell exec.

#### Scenario: Worker operation is unsupported

- **WHEN** a caller requests an operation absent from the provider's caps
- **THEN** the catalog operation returns a stable unsupported-capability error
  without invoking shell transport

### Requirement: Claude Cloud advertises its worker capabilities

The `claude-cloud` provider SHALL use the `agent-only` placement and included
billing class. It SHALL support worker spawn, message sending, bundle input,
and branch output. It SHALL NOT advertise worker status, cancellation, or
result retrieval until those operations are verified.

#### Scenario: Claude Cloud capabilities are resolved

- **WHEN** the provider kind is `claude-cloud`
- **THEN** its worker capability set contains spawn, send-message, bundle-input,
  and branch-output, and excludes status, cancel, and results
