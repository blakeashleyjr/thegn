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

### Requirement: Worker spend and concurrency are bounded

The runtime SHALL refuse a metered spawn that carries no positive budget, with
no ledger row and no provider call. Each worker SHALL carry `budget_usd`,
`max_turns` and `timeout`. A provider advertising `HARD_BUDGET` SHALL receive
the cap at spawn and its `budget_reached` SHALL map to `paused_budget`; for any
other provider thegn SHALL interrupt the worker at its cap (cancel it when the
provider cannot interrupt). Only a budget raise SHALL resume a paused worker.
A raise SHALL be allowed from the CLI and HTTP with write scope, and from MCP
only when `[workers] agents_may_raise_budget = true`. Active workers SHALL hold
slot leases against the env's `max_active` and the global `[workers]
max_active`, taken in the intent's transaction, released on a terminal state
and reclaimed by the reaper. A metered spawn SHALL be refused once today's
(UTC) metered spend reaches `metered_daily_usd`. Worker cost reports SHALL feed
the top bar's cloud spend and budget alerts. Configured `default_budget_usd`
SHALL fill an omitted budget before admission. Cost observations SHALL be
finite, monotone cumulative values; event deltas SHALL be assigned to their
event UTC day. A stale status snapshot SHALL NOT undo a pause recorded by a
newer event. Provider reads SHALL be bounded, and timeouts SHALL be enforced
even when provider reads fail. A terminal row with unresolved cancellation
SHALL retain its slot until cancellation acknowledgement or inventory
reconciliation. Adapters SHALL enforce a supplied `max_turns` or refuse
preflight.

#### Scenario: Every slot is held

- **WHEN** a spawn finds the env or global pool full
- **THEN** it is refused with `capacity_exhausted` naming the workers holding
  the slots, and the provider is not called

#### Scenario: A worker reaches its budget

- **WHEN** reported spend reaches the worker's budget on a provider without a
  server-side cap
- **THEN** thegn interrupts it, it reads `paused_budget` (roster
  `waiting_human`), and raising the budget resumes it

#### Scenario: The process dies holding a slot

- **WHEN** a create's response is lost and the process restarts
- **THEN** reconciliation fails the intent, its slot is released, and a new
  spawn is admitted

#### Scenario: Metered spend reaches the daily cap across workers

- **WHEN** two metered workers' reported spend together reaches
  `metered_daily_usd`
- **THEN** the next metered spawn is refused with `budget_exceeded`

#### Scenario: A stale status arrives with a newer budget pause event

- **WHEN** status reports `running` and the event stream reports
  `budget_reached` in the same poll
- **THEN** the persisted worker remains `paused_budget`

#### Scenario: A cumulative report is replayed or arrives out of order

- **WHEN** an older or duplicate cost report follows a newer cumulative report
- **THEN** the enforcement baseline and total spend do not decrease or double
  count, and event deltas remain assigned to their event UTC day

#### Scenario: A read fails after the worker timeout

- **WHEN** status or events repeatedly fail after the configured deadline
- **THEN** the driver still cancels the worker and continues polling to collect
  final events and cost
