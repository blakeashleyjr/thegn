# Automations

## ADDED Requirements

### Requirement: Trusted rules map normalized typed facts to closed actions

Automation rules SHALL use ordered `when … if … then …` entries from trusted
global or profile configuration. Repository configuration MUST NOT install
persistent automation rules; an attempted repository rule is ignored and its
trust restriction is surfaced. The closed event set SHALL include notification,
agent attention/completion/failure, PR checks/review, merge landed, worktree
idle, disk pressure, session exit, scheduled due, tracker `issue_matched`, and
inbox `inbox_item`. A typed `session_state_changed` event remains planned.

The four baseline catalog actions SHALL be `sessions.open`, `merge.add`,
`notify.push`, and `tools.run`. The shipped closed set additionally includes
`merge.drain`, `pipeline.start`, `lead.wake`, and `autopilot.run`; these
extensions SHALL follow their owning catalog, pipeline, Lead autonomy, and
autopilot contracts. Rule-only actions SHALL remain constrained by configured
rule source and autonomy validation. `inbox_item` content MUST remain untrusted
data, MUST NOT be interpolated into spawn templates, and inbox-derived rules
that read inbox items MUST be capped at review autonomy. `issue_matched` rules
MUST use a valid tracker identity, checked both at live intake and when parsing
fixtures.

Each rule SHALL select exactly one event in `when`, combine its bounded `if`
predicates with AND semantics, and select one action through the single
`then.cap` discriminator. Action parameters SHALL follow a closed,
capability-specific schema. Unsupported actions and parameters MUST be rejected
at validation. Configured agent/tool names MUST resolve against trusted
configuration. Event values MAY fill validated bounded text templates but MUST
NOT select the capability, executable, or shell fragment.

#### Scenario: Repository configuration cannot install a rule

- **WHEN** a repository configuration declares automation rules
- **THEN** those rules are ignored and the trusted-source restriction is
  surfaced

#### Scenario: Overlapping PR refreshes emit one state transition

- **WHEN** the UI and daemon refresh the same PR revision from the same cached
  state during lease handover
- **THEN** only the refresh that wins the cache compare-and-set emits the
  persisted state-change notification and automation fact
- **AND** a later revision can emit its own distinct transition

#### Scenario: Unsupported action is rejected

- **WHEN** a rule names an action outside the supported closed action set
- **THEN** configuration validation reports the unsupported action and does not
  compile the rule

#### Scenario: An automation-caused event cannot recurse

- **WHEN** an event carries automation origin metadata
- **THEN** it remains visible to event consumers but matching automation rules
  are suppressed

### Requirement: Evaluation is pure, deterministic, and preserves ledger semantics

Core evaluation SHALL depend only on rules, the normalized event, supplied
ledger state, and injected evaluation time. It MUST perform no I/O. A matching
rule SHALL produce a bounded rendered action plan and its exact state
transition, or an explicit auditable skip outcome.

Debounce SHALL compare the injected current time with the recorded last-fire
time; a last-fire timestamp later than the injected time after a clock step
backwards MUST NOT suppress evaluation. Once-per-key state SHALL evict the
oldest admitted key when its bounded capacity is exceeded, preserving the
serialized key order as admission order for compatibility; it MUST NOT evict
the lexicographically smallest key. For issue-refresh candidate selection, the
reported overflow count SHALL agree with the selected candidates even when the
old issue input contains duplicate IDs.

Evaluation SHALL apply enabled state, debounce, once-per-key, rule and action
rate limits, template validation, and origin-based loop suppression, yielding
explicit skip reasons for ineligible work. `issue_matched` events SHALL be
limited to validated tracker facts at both live intake and fixture parsing.

#### Scenario: Clock moves backwards past a recorded fire

- **WHEN** the injected evaluation time is earlier than a rule's last-fire
  timestamp
- **THEN** that future timestamp does not trigger the debounce skip

#### Scenario: Once-key storage reaches its bound

- **WHEN** a new key is admitted while the once-key ledger is full
- **THEN** the oldest admitted key is evicted, including when keys were loaded
  from previously serialized ordered state

#### Scenario: Duplicate old issue IDs are present during refresh

- **WHEN** issue-refresh candidates are bounded and the old issue input has
  duplicate IDs
- **THEN** the overflow count and candidate selection use the same deduplicated
  identity set

### Requirement: Admission and runtime execution are durable and bounded

Plan admission SHALL persist throttle state and an initial audit record
transactionally. Runtime execution SHALL use a bounded queue and enforce its
concurrency limit across runtime generations. Reload SHALL drain already
admitted work before the replacement runtime admits new work, and queued events
superseded by reload SHALL be retired and audited. Queue overflow and runtime
closure SHALL be best-effort audited with distinct `queue_overflow` and
`runtime_closed` outcomes, without blocking event producers.

Terminal outcomes SHALL update the audit, bounded retention SHALL be applied,
and action failures SHALL produce origin-tagged failure notifications. A
terminal-persistence failure for one admitted plan MUST NOT prevent other
admitted plans from executing. Lag reconciliation MUST recover retained session
exit facts and MUST preserve unresolved event origins when reconciling exits.
Configured action timeouts SHALL bound execution, and timed-out configured
tools SHALL be stopped.

#### Scenario: Queue overflow does not block its producer

- **WHEN** the bounded automation queue is full
- **THEN** the producer returns without waiting and a queue-overflow audit is
  attempted

#### Scenario: A closed runtime receives an event

- **WHEN** submission finds the runtime channel closed
- **THEN** a best-effort `runtime_closed` audit is attempted, distinct from
  `queue_overflow`

#### Scenario: Runtime reload encounters admitted work

- **WHEN** a runtime generation is replaced while work is admitted or queued
- **THEN** admitted work drains, superseded queued events are retired, and the
  configured concurrency bound remains in force across generations

#### Scenario: One terminal audit write fails

- **WHEN** terminal persistence fails for one admitted plan
- **THEN** other plans admitted for the event remain eligible to execute

#### Scenario: Lag reconciliation observes a retained session exit

- **WHEN** the event receiver lags and reconciliation finds retained exit
  facts
- **THEN** it recovers those facts and preserves origins that cannot be
  resolved

### Requirement: Headless Lead turns are single-flight across processes

At most one headless Lead turn SHALL run at a time across every process sharing
the state database, enforced by a lease in that database. A turn that cannot
take the lease SHALL be refused and recorded on its run. The lease SHALL be
released when the turn ends and SHALL expire shortly after the turn timeout, so
a crashed process cannot block later turns indefinitely. One deadline SHALL
cover lease acquisition, launch preparation and the run: a turn that has lost
its lease or used up its deadline SHALL NOT launch, and a running turn whose
lease is gone SHALL be cancelled. Each turn SHALL mint its token under its own
`lead:wake/<run_id>` label, unique to that turn, and its end SHALL revoke only
that label. A turn that ended without confirming that revocation (a crash, or a
failed revoke) SHALL be recorded in the lease, and the next turn SHALL revoke
that label's token and remove its credential file before taking the lease,
without touching any other turn or tab.

#### Scenario: Another process already runs a turn

- **WHEN** the daemon wakes the Lead while a TUI process's headless turn holds
  the lease
- **THEN** the daemon's turn is refused as already running and the first turn's
  token stays valid

#### Scenario: The holder crashes

- **WHEN** a process dies without releasing the lease
- **THEN** a later turn is admitted once the lease expires, and revokes the
  crashed turn's token and credential file first

#### Scenario: The lease is lost mid-turn

- **WHEN** a running turn's lease expires or is taken over
- **THEN** the turn is cancelled before a successor runs beside it

### Requirement: Spawn budgets and approvals are atomic

Distinct approval decisions competing for one remaining automation spawn slot
SHALL serialize the budget check and consumption so at most one distinct
approval can consume that slot. The owning proposal/approval contract remains
the authority for approval identity and policy.

Automation, the Lead and tracked operator launches (`thegn agent run --track`)
SHALL draw on one lane budget: `[automations] max_concurrent_lanes` and
`max_spawns_per_day`. Opening a later stage of an existing lane MUST NOT consume
a daily spawn and MUST NOT be refused because the daily spawns are used up,
whether the executor, the Lead or a tracked launch opens it. Outside the
executor, a lane SHALL count as existing only when an earlier dispatch row of
the same issue was bound to a session. A limit of `0` SHALL refuse every spawn
by automation or the Lead, including an advance, and SHALL NOT limit the
operator's own launches. A limit refusal SHALL name the configuration key that
caused it.

#### Scenario: Distinct approvals compete for one spawn slot

- **WHEN** distinct valid approvals are processed with one spawn slot
  remaining
- **THEN** at most one approval consumes the slot

#### Scenario: Later stages draw no spawn

- **WHEN** a lane started by automation advances to its next stages after the
  daily spawns are used up
- **THEN** each advance is admitted, the lane counts as one spawn, and a new
  lane is refused naming `[automations] max_spawns_per_day`

#### Scenario: A tracked launch meets the shared cap

- **WHEN** every lane slot is taken and the operator starts a tracked
  `thegn agent run` for a new issue
- **THEN** it is refused before a session opens, its reservation is closed, and
  the refusal names `[automations] max_concurrent_lanes`

#### Scenario: Recording a row does not make a next stage

- **WHEN** a Lead records a dispatch row, with or without a parent, for an issue
  whose rows never had a session, and that row is opened
- **THEN** the open is admitted as a new lane and draws a daily spawn

### Requirement: Session and scheduled facts use the ordinary event path

The daemon SHALL emit `session_exited` facts at the authoritative session exit
edge through the ordinary event envelope and runtime. The remaining
`session_state_changed` producer SHALL emit one event per authoritative state
edge, with stable session, worktree, and origin facts; repeated observations
without a state transition MUST NOT emit duplicates.

Schedule configuration SHALL accept bounded five-field cron expressions and
fixed intervals, with exactly one schedule form for `schedule_due`. Schedules
are daemon producers of ordinary normalized due events, not a separate action
execution path. A daemon restart MUST NOT replay missed slots. A due occurrence
MUST be skipped and audited while that rule already has a live run. The
documented bounded cron/interval syntax is the producer's contract; general
cron/RRULE/timezone orchestration remains external.

#### Scenario: A session state edge is emitted once

- **WHEN** a session changes state
- **THEN** one `session_state_changed` event enters the ordinary runtime and
  repeated observations of that state emit no duplicate

#### Scenario: Missed schedule slots are skipped

- **WHEN** a schedule slot passes while the daemon is stopped
- **THEN** daemon startup emits no retroactive due event

#### Scenario: A schedule becomes due while its prior run is live

- **WHEN** a schedule occurrence is due while the same rule has a live run
- **THEN** the due event is skipped and audited through the ordinary runtime

### Requirement: Operator inspection and management expose their actual scope

The operator surface SHALL support rule listing and pure fixture evaluation.
Fixture evaluation MUST NOT execute actions and SHALL return `executed = false`;
evaluation time SHALL be injected from the request or fixture occurrence time.
The CLI config-fixture path SHALL not open the live automation store and SHALL
refuse fixture files larger than 64 KiB before parsing. Control
`automations.test` SHALL preserve its existing stored-Lead-rule lookup when the
requested name is not a config rule; that lookup MAY access the live store.
Both surfaces MUST preserve pure evaluation and execute no action.

Rule listing SHALL expose active/inert state, action, and recent audited
outcome. CLI and the declared HTTP, gRPC, and MCP projections SHALL describe
their supported list, fixture-test, history, and management fields consistently
with their implemented surface.

Audited history SHALL be available through appropriately scoped catalog, CLI,
and control APIs. The persistent per-rule enable/disable capability currently
applies only to stored Lead rules. Config rules and synthesized autopilot rule
IDs SHALL be rejected by that toggle; config rules remain read-only. A global
pause is separate from per-rule state. The general acceptance criterion for
persistent overrides across trusted config rules remains open until that scope
is resolved and implemented. An explicit run SHALL use ordinary admission,
execution, origin, and audit handling; a dry-run SHALL execute nothing.

#### Scenario: CLI fixture evaluation stays store-free

- **WHEN** an operator evaluates a valid config rule against a fixture with the
  CLI
- **THEN** the CLI evaluates at injected time, reports `executed = false`,
  executes no action, and does not open the live automation store

#### Scenario: Control fixture evaluation resolves a stored Lead rule

- **WHEN** a control `automations.test` request names no config rule but names
  a stored Lead rule
- **THEN** control may read that rule from the store, then evaluates purely and
  reports `executed = false`

#### Scenario: CLI rejects an oversized fixture before parsing

- **WHEN** a fixture file exceeds 64 KiB
- **THEN** the CLI refuses it before parsing

#### Scenario: Config rule toggle is refused

- **WHEN** an operator requests a persistent enable/disable override for a
  trusted config rule or synthesized autopilot ID
- **THEN** the request conflicts or is refused and does not modify that rule

#### Scenario: Lead rule toggle survives restart

- **WHEN** an authorized operator disables a stored Lead rule
- **THEN** the override remains effective after daemon restart and is visible
  in rule inspection

### Requirement: Operational state and documentation agree with behavior

Doctor output SHALL distinguish active rules from daemon-dependent inert
rules, identify trusted configuration sources, and explain channel or action
restrictions. Hermetic end-to-end coverage SHALL exercise one live rule, a pure
dry-run, repository-layer rejection, loop suppression, and queue-overflow
auditing. Generated API documentation, help, configuration examples, and task
status SHALL describe the same shipped contract and remaining work.

#### Scenario: A daemon-dependent rule is reported inert

- **WHEN** a rule depends on a daemon producer that is unavailable
- **THEN** doctor output identifies the rule as inert and explains why

### Requirement: Arming approval descriptions cannot be impersonated by predicate values

The trusted owner-facing description of a Lead rule arming approval SHALL quote
and escape each structural `if` selector value so a literal value cannot
impersonate another selector or summary boundary, SHALL visibly mark truncated
values, and SHALL continue to replace free-text predicates with a fixed
placeholder instead of echoing their content.

#### Scenario: Literal text resembles another selector

- **WHEN** a stored rule selects the literal label `auto and project=core`
- **THEN** the approval description renders it as one quoted label value and
  not as a separate `project` selector
