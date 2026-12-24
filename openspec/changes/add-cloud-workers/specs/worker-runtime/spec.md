# Worker Runtime

## ADDED Requirements

### Requirement: Worker runtime recovery is durable and scope-bound

The service SHALL bind each provider request to the ledger row's environment
and provider account. Provider references SHALL be unique within that scope.
Create intents observed while a create call is in flight SHALL remain eligible
for later inventory reconciliation, and a complete inventory snapshot SHALL
not fail an intent created after its snapshot began. Cancellation intent SHALL
survive provider errors and daemon restart until cancellation succeeds or
inventory confirms the remote is absent. Startup recovery SHALL NOT delay the
daemon from accepting control traffic, and its wait on the provider SHALL be
bounded.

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

#### Scenario: A provider is slow while the daemon starts

- **WHEN** the provider's inventory does not answer during startup recovery
- **THEN** the daemon accepts control traffic while recovery runs in the
  background
- **AND** `workers.*` verbs that act on that environment answer `unavailable`
  until its recovery pass ends, while list, status and transcript keep
  answering from the ledger and name the recovering envs in a `recovering`
  field
- **AND** the daemon's idle exit does not fire while a recovery pass runs
- **AND** when the bound expires, recorded workers are driven without the
  inventory and unresolved intents stay recoverable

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

### Requirement: Sessions nothing follows are listed and settled by a person

The ledger SHALL record a session's provider reference, issue, dispatch time
and, when known, branch, and SHALL keep them across daemon restarts.
`thegn agent list` SHALL list every unarchived worker that is live, and SHALL
mark a live worker `orphaned` when no configured provider that reports state
matches its environment, account and provider, `stale` when one does but the row
was not updated for 15 minutes, and a completed worker `uncollected` until its
result is collected. An unreadable ledger SHALL read as unavailable, never as
an empty list.

`thegn worker adopt` SHALL record a session started outside thegn, once per
environment, account and provider reference. `thegn worker archive` SHALL close
only the local record, SHALL require an outcome for a live one, SHALL refuse a
worker a provider follows, and SHALL say that the session was not stopped.
Neither SHALL call a provider.

#### Scenario: A session at a provider without a state read

- **WHEN** a person adopts a Claude Cloud session with its issue and branch
- **THEN** `thegn agent list` shows it as `orphaned` with its id, issue, branch
  and dispatch time, also after the daemon restarts
- **AND** `thegn worker archive <id> --outcome completed` removes it from the
  list and frees its slot

#### Scenario: The same session is adopted twice

- **WHEN** `thegn worker adopt` names a session the ledger already holds
- **THEN** no second row is written and the existing one takes the issue and
  branch that were given

#### Scenario: A local archive of a followed worker

- **WHEN** `thegn worker archive` names a worker its provider reports on
- **THEN** it is refused, nothing changes, and the message names
  `thegn worker cancel`

### Requirement: Provider diagnostics are safe and capabilities are enforced

The service SHALL expose stable worker error codes and safe summaries, never
provider-supplied error prose. Unsupported operations SHALL make zero provider
calls. Spawn-capable providers SHALL support inventory recovery, and completed
workers SHALL be collected before archive when results are supported.

#### Scenario: A provider error contains a secret

- **WHEN** a provider returns an error containing credential-like text
- **THEN** the caller, logs, and ledger expose only a stable code and safe
  summary

### Requirement: Worker activity is logged as structured, redacted lines

The runtime SHALL write one structured log line for every ledger state change
(provider, worker id, from, to) and one for every provider call (provider,
worker id, verb, latency in milliseconds, the HTTP status the outcome implies,
the retry count and the outcome's stable code). No line SHALL carry a prompt,
a sent message, provider output, an approval summary, a transcript body, a
credential or provider error prose.

#### Scenario: A rate-limited poll after three backoffs

- **WHEN** the driver's fourth consecutive poll of a worker is answered with a
  rate limit
- **THEN** the call line names the worker and verb, reports `http_status=429`
  and `retries=3`, and contains no provider text

#### Scenario: A worker with a secret prompt runs to completion

- **WHEN** a worker spawned with a prompt, sent a message, and emitting output
  and an approval request runs to completion
- **THEN** state-change lines record each transition and no log line contains
  the prompt, the message, the output or the approval summary

### Requirement: Idle finished workers are archived by a bounded reaper

A reaper on the hydration cadence SHALL return before any I/O when no
agent-only environment is configured or `[workers] idle_archive_after_secs` is
zero. Otherwise it SHALL archive a worker only when the worker is terminal,
not archived, has no pending cancel, has a provider reference, is bound to no
registered worktree, holds no uncollected result, and its ledger row has been
unchanged for `idle_archive_after_secs`. Each candidate is re-read and
re-decided immediately before its archive call. An unreadable worktree
registry SHALL skip the pass. `thegn env reap --workers` SHALL preview the same
pass, archive only with `--apply` and a typed confirmation or `--yes`, and with
`--unrecorded` list provider workers that have no ledger row without acting on
them.

#### Scenario: A completed worker whose result was never collected

- **WHEN** the reaper runs past `idle_archive_after_secs` for an unbound
  completed worker that was not collected
- **THEN** the worker is kept with reason "uncollected result" and no provider
  call is made for it

#### Scenario: A worker bound to a registered worktree

- **WHEN** an idle, collected worker's worktree is still registered
- **THEN** the worker is kept with reason "bound to a registered worktree"

### Requirement: One worker status model

`thegn worker status --json` and the `workers.status` control method SHALL
serialize the same `WorkerStatusReport` type, built from ledger rows only (no
provider call, no event or transcript body, no provider reference).

#### Scenario: An unresolved create intent

- **WHEN** a worker's create has not returned a provider reference
- **THEN** its status entry reports `unresolved_intent: true` and its stable
  state spelling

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

### Requirement: Codex Cloud follow-ups resume one registered thread

The Codex Cloud transport SHALL invoke `codex exec --cloud --json resume`
with the already-validated thread UUID, using the approved absolute executable
and the worker's trusted Git worktree as its working directory, and send the
follow-up message through stdin. It SHALL stream the JSONL bytes to a new durable
per-turn output file, preserving partial output when the CLI fails. Approval or
user-input requests, interruption, malformed output, and other failed invocations SHALL be returned
as outcomes without retrying the invocation or creating another task.
The transport SHALL classify interruption only from an observed process SIGINT. Each invocation SHALL be bounded by a deadline after which its process group is terminated and a timeout outcome is returned, and stdout SHALL be drained to EOF even after the output file stops accepting writes.
Codex 0.175 may end an interrupted Cloud turn with exit status 1 and no terminal
JSONL event, which is indistinguishable from a generic failure with the same
output; recognizing that Cloud-reported interruption remains blocked upstream.

#### Scenario: A Codex Cloud follow-up hangs

- **WHEN** the CLI runs past the deadline
- **THEN** the transport terminates its process group, preserves streamed bytes, and reports a timeout

#### Scenario: A Codex Cloud follow-up succeeds

- **WHEN** the CLI completes one resume invocation with valid JSONL events
- **THEN** the transport persists the exact streamed bytes and reports completion

#### Scenario: A Codex Cloud follow-up needs interaction or fails

- **WHEN** the CLI reports approval or user input, is interrupted, or returns
  malformed output or an ambiguous failure
- **THEN** the transport preserves all streamed bytes, returns the matching
  non-success outcome, and invokes the CLI exactly once

#### Scenario: A Cloud interruption has no verifiable process signal

- **WHEN** a failed invocation emits no terminal event, or emits a failure
  message containing interruption wording, without an observed SIGINT exit
- **THEN** the transport reports an ambiguous failure because the CLI contract
  does not distinguish that Cloud interruption from a generic failure
