# Client capabilities

## ADDED Requirements

### Requirement: UI owns the client performance sampler

The in-process UI SHALL own performance sampling through a typed client capability handle.
The UI SHALL resolve `[client.scope].perf_monitor` against the current config and the host
relation supplied at the point of use. The in-process UI supplies `Same` until THE-2821
provides live connection relation state.

A local sampler SHALL be allocated only after visible demand first appears. Once allocated,
it SHALL park while the monitor is hidden and resume on reopen without starting a second
worker. If the resolved scope no longer selects the client, the UI SHALL request retirement
and retain ownership until the worker exits. A same-host `server` default SHALL share the
existing in-process sampler, so exactly one sampler runs on that host. A distinct-host
remote-only selection SHALL create no local sampler.

Control handlers, daemon modules, and incoming control dispatch SHALL NOT reference the
client capability layer.

#### Scenario: Scope selection

- **WHEN** the client scope is `client` or `both` and the host relation is `Same`, `Unknown`,
  or `Different`
- **THEN** the client may create one local sampler on first visible demand

#### Scenario: Same-host server default

- **WHEN** the client scope is `server` and the host relation is `Same`
- **THEN** the in-process UI reuses its one sampler without creating a second worker

#### Scenario: Distinct-host server scope

- **WHEN** the client scope is `server` and the host relation is `Different` or `Unknown`
- **THEN** the client creates no local sampler

#### Scenario: Hidden and reopened monitor

- **WHEN** a visible monitor is hidden and later reopened
- **THEN** its existing sampler parks while hidden and resumes without spawning another worker

#### Scenario: Scope returns while the worker is retiring

- **WHEN** the resolved scope stops selecting the client and selects it again before the
  sampler worker exits
- **THEN** the UI waits for the old worker to exit and reap before starting another worker
