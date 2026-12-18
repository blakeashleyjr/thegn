# Automations

## ADDED Requirements

### Requirement: Automations consume normalized typed events

All rules SHALL consume `AutomationEvent` values with a closed event kind,
stable event ID/key/time, typed optional facts, and optional origin ancestry.
Shipped kinds SHALL cover notification, agent needs-you/finished/failed, PR
checks/review, merge landed, worktree idle, and disk-low facts. Producers MUST
emit at authoritative subsystem chokepoints rather than reconstructing facts by
polling in the evaluator.

An `issue_matched` event SHALL carry issue facts with a non-empty, valid
provider-scoped tracker identity. Live intake and dry-run fixtures MUST reject
missing or empty identities while accepting identities valid under the tracker
identity contract.

#### Scenario: A PR check fact carries its result

- **WHEN** PR hydration observes a checks transition
- **THEN** it emits a `pr_checks` event with the typed check-result field and a
  stable coalescing key

#### Scenario: Overlapping PR refreshes emit one state transition

- **WHEN** the UI and daemon refresh the same PR revision from the same cached
  state during lease handover
- **THEN** only the refresh that wins the cache compare-and-set emits the
  persisted state-change notification and automation fact
- **AND** a later revision can emit its own distinct transition

#### Scenario: Issue matched events require tracker identity

- **WHEN** live intake or a dry-run fixture supplies an `issue_matched` event
- **THEN** missing or empty issue identities are rejected and valid tracker
  identities are accepted

### Requirement: Trusted rules map one event to one catalog action

Ordered global/profile `[[automations.rules]]` entries SHALL use `when`, bounded
AND-combined `if` predicates, and exactly one `then.cap`. Supported actions
SHALL be `sessions.open`, `merge.add`, `notify.push`, and `tools.run`, each with
its closed parameter schema. Event templates MUST NOT select capability IDs,
configured agent/tool names, or shell fragments. Repo-overlay automation tables
MUST be ignored with a surfaced warning.

#### Scenario: Repo persistence is rejected

- **WHEN** `.thegn.toml` declares automation rules
- **THEN** no rule is loaded or executed and the ignored trusted-layer boundary
  is reported

#### Scenario: An unsupported action fails at load

- **WHEN** a rule selects a capability outside the four-action allowlist
- **THEN** config validation rejects the rule before runtime starts

### Requirement: Evaluation is pure, bounded, and auditable

Evaluation SHALL depend only on rules, event, ledger, and injected time. It
SHALL enforce enabled override, debounce, bounded once-per-key state, per-rule
and per-action hourly limits, bounded templates, and origin loop suppression.
If `last_fired_at` is later than the injected current time, evaluation SHALL
continue without treating the rule as debounced, so a backward wall-clock step
does not block the rule until the clock catches up. A full once-per-key ledger
SHALL evict the oldest admitted key, preserving admission order rather than
sorting keys.
Existing SQLite rows retain their serialized key order for eviction until
those keys age out, because the previous ledger format did not preserve
admission order.
Every matched rule SHALL produce either a rendered plan with its exact ledger
transition or an explicit auditable skip reason.

Issue-refresh overflow counting SHALL use the same candidate set and prior-ID
mapping as event intake, including duplicate-ID behavior.

#### Scenario: Origin suppresses recursion

- **WHEN** an event contains automation origin ancestry
- **THEN** a matching rule returns `loop_suppressed` and dispatches nothing

#### Scenario: A retained once key is durable

- **WHEN** a once-per-key rule has already admitted the same stable event key
- **AND** the key remains in its bounded ledger
- **THEN** subsequent evaluation returns `once_per_key`

#### Scenario: A future last-fire timestamp permits evaluation

- **WHEN** a rule's last-fire timestamp is later than the injected current time
- **THEN** debounce does not suppress evaluation

#### Scenario: A full once-key ledger evicts by admission order

- **WHEN** a once-per-key rule admits a new key while its bounded ledger is full
- **THEN** the oldest admitted key is evicted and the new key remains retained

#### Scenario: Issue-refresh overflow matches event intake candidates

- **WHEN** cached and refreshed issue lists contain duplicate IDs
- **THEN** overflow counting uses the same candidate set as event intake

### Requirement: Admission and execution are durable and bounded

Plan admission SHALL transactionally persist throttle/once state and the audit
start row. A bounded event queue and bounded concurrency SHALL dispatch plans
through the existing control seam with configured timeouts. Overflow, skips,
success, failure, and timeout SHALL reach terminal audit outcomes; overflow
MUST NOT block the producing subsystem, and failures SHALL emit an
origin-tagged `automation_failed` notification.

On configuration reload, already admitted actions SHALL finish under the
runtime generation that admitted them. A replacement generation SHALL wait
for that generation to drain before dispatching, preserving the configured
concurrency limit across reloads. Events still waiting for execution admission
under superseded rules SHALL be retired with a terminal audit and MUST NOT
dispatch under those rules.

#### Scenario: Queue overflow is visible

- **WHEN** a producer submits beyond the bounded runtime queue
- **THEN** it continues without waiting and a `queue_overflow` audit outcome is
  attempted best-effort; persistence errors are logged by the audit worker,
  while failure to start that worker may leave no terminal audit row

#### Scenario: A dead runtime is audited distinctly

- **WHEN** a producer submits after the automation runtime thread has exited
  (the queue is closed)
- **THEN** it continues without waiting, logs at error level, and persists a
  best-effort `dropped` audit with skip reason `runtime_closed` (not
  `queue_overflow`); the audit may be absent if its worker cannot start, and
  persistence errors are logged by the worker

#### Scenario: One persistence failure does not abandon an event's plans

- **WHEN** an event admits several planned actions and writing one action's
  terminal audit row or inbox notification fails
- **THEN** the failure is logged and every remaining planned action still
  executes; an action that cannot run to an outcome is finished `failed`; if
  writing a terminal row itself fails, the stored row may remain `started`,
  and its Lead feed notice is withheld

#### Scenario: A lagged daemon event feed is reconciled

- **WHEN** the daemon event broadcast overruns and the automation subscriber
  skips frames
- **THEN** it reads the live session list and recent daemon exit records,
  recovers exit facts (including exit code and worktree) for retained exits,
  and releases their automation origins; origins absent from both sources
  remain protected as possibly starting sessions, including through the grace
  re-check, until a later exit record or launch failure resolves them

#### Scenario: Approved proposals consume spawn capacity atomically

- **WHEN** an owner approves a stored `propose` pipeline start
- **THEN** the approval consumes one `pipeline.start` spawn slot at `review`
  autonomy in the same transaction that claims the proposal and inserts its
  audit row
- **AND** competing approvals and runtime admissions share one serialized
  budget boundary, so they cannot reserve the same final slot

#### Scenario: Reload retires queued work and drains admitted actions

- **WHEN** a configuration reload disables a rule while one event is executing
  and another event is waiting for an execution slot
- **THEN** the admitted action finishes, the waiting event receives a terminal
  superseded audit, and the replacement runtime dispatches no more than the
  configured number of actions across both generations

### Requirement: Current inspection and pure-test surfaces are cataloged

`automations.list` SHALL report trusted rules, active/inert state, action, and
recent outcome. `automations.test` SHALL evaluate one named rule against a
typed JSON fixture with injected time, returning decisions while opening no
runtime/store and executing no action. A CLI fixture file larger than 64 KiB
SHALL be refused before parsing rather than read without bound. Both SHALL be
capability-catalog entries projected to CLI, HTTP, gRPC, and MCP with their
declared scopes.

#### Scenario: Test never executes

- **WHEN** a matching fixture is passed to `automations test`
- **THEN** output reports the rendered plan and `executed = false`

### Requirement: Session lifecycle facts use the same envelope

The daemon SHALL produce typed `session_state_changed` and `session_exited`
events from authoritative edges, carrying stable session/worktree/origin facts.
Repeated observations without an edge MUST NOT produce duplicate events, and
both kinds SHALL use ordinary evaluation, admission, and auditing.

#### Scenario: A state edge fires once

- **WHEN** a session changes from working to blocked
- **THEN** one typed state-change event enters the ordinary runtime and a
  repeated blocked observation emits nothing

### Requirement: Scheduled work is an ordinary typed producer

A daemon-hosted scheduled-due producer SHALL emit normalized automation events
through the same runtime. It MUST skip rather than catch up slots missed while
the daemon is down, and MUST skip/audit a due occurrence while the same rule is
still running. It MUST NOT dispatch actions directly or implement a parallel
execution path.

#### Scenario: Daemon downtime has no catch-up storm

- **WHEN** a schedule slot passes while the daemon is stopped
- **THEN** startup emits no retroactive due event

### Requirement: Management surfaces reuse catalog and audit policy

The system SHALL add catalog capabilities and appropriately scoped CLI/control
surfaces to read audited history, persist runtime enable/disable overrides, and
explicitly run or dry-run a named rule. Explicit run MUST use the ordinary
admission/execution/origin/audit path; dry-run MUST execute nothing.

#### Scenario: Runtime disable persists

- **WHEN** an authorized operator disables a rule and the daemon restarts
- **THEN** the persisted override remains effective and is visible in list/
  doctor output

### Requirement: Operational state is diagnosable and tested end to end

Doctor SHALL distinguish active rules, daemon-dependent inert rules, trusted
config sources, and channel/action restrictions. Hermetic end-to-end coverage
SHALL exercise one live action, pure dry-run, repo-layer rejection, loop
suppression, and overflow auditing; generated API/help/config artifacts SHALL
match the final surfaces.

#### Scenario: Daemon-dependent rule is inert visibly

- **WHEN** a daemon-dependent producer is configured but unavailable
- **THEN** doctor/list identifies the rule and reason instead of claiming it is
  active
