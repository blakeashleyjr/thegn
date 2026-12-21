# Automation Rules

## ADDED Requirements

### Requirement: Autopilot as a rule action

thegn SHALL provide a config-origin-only `autopilot.run` action for
`issue_matched` rules, capped at `review` autonomy, and SHALL synthesize an
`autopilot:<repo>` rule for each repo with `[autopilot]` enabled. A Lead-authored
rule naming the action SHALL be refused.

#### Scenario: Lead authors it

- **WHEN** the Lead writes a rule with `autopilot.run`
- **THEN** the write is refused

### Requirement: Budgets cover autopilot

Autopilot runs and the Lead's manual spawns SHALL count against
`max_concurrent_lanes` and `max_spawns_per_day`.
Spawn actions that execute work at `propose`, including `autopilot.run`,
`sessions.open` and `lead.wake`, SHALL count against the applicable budgets.
`pipeline.start` at `propose` only raises an approval request and SHALL NOT
count as a spawn or reserve a lane.

#### Scenario: Limit reached

- **WHEN** the daily spawn limit is used up
- **THEN** the next autopilot run is skipped as `budget`

### Requirement: One issue intake and durable replay

Enabled autopilot policy SHALL be evaluated as a synthesized
`autopilot:<repo>` rule on the normalized `issue_matched` intake. Tracker
refresh SHALL NOT dispatch a second autopilot pickup path. The synthesized
rule SHALL preserve the existing exact trigger label, authenticated
assignee provenance, configured pickup status, per-repo limits and worker
policy. Existing autopilot claims and rule approval ceilings SHALL survive
the fold.
If the headless runner is unavailable, the synthesized rule SHALL be audited
as a typed `unsupported_headless_platform` skip before admission. The once
key, spawn budget, autopilot claim, and attempt count SHALL remain unchanged.

#### Scenario: Trigger replay after restart

- **WHEN** a locally replayed eligible issue event is admitted, then replayed
  after reopening the isolated state database
- **THEN** one `autopilot.run` is scheduled, its audit autonomy is `review`,
  and the replay is skipped by the durable once-per-issue ledger

#### Scenario: Ineligible issue and pending work

- **WHEN** the same fixture lacks the exact trigger label or authenticated
  assignee provenance
- **THEN** no synthesized rule matches, while an existing pending autopilot
  claim remains readable after the runtime restarts

#### Scenario: Cold tracker baseline

- **WHEN** autopilot is enabled before the first issue cache is populated
- **THEN** eligible issues are submitted only to their synthesized autopilot
  rule, without making unrelated `issue_matched` rules fire on the baseline

#### Scenario: Unsupported headless capability does not admit a rule run

- **WHEN** an eligible issue matches an enabled autopilot rule on an unsupported platform
- **THEN** the audit exposes the typed capability code and reason
- **AND** the rule once key, spawn budget, autopilot claim, and attempt count remain unspent

#### Scenario: Retry an unchanged issue after a policy refusal

- **WHEN** an eligible issue is refused by the automation pause or spawn
  budget and remains unchanged at the next tracker refresh
- **THEN** the synthesized autopilot rule is submitted again without
  consuming the issue's once-per-key ledger on the refused attempt

#### Scenario: Matched issue within its configured ceiling

- **WHEN** an enabled repo's synthesized `autopilot:<repo>` rule matches an
  issue and both its autopilot claim limits and shared automation budgets have
  capacity
- **THEN** the issue may be claimed and run at no more than `review` autonomy
- **AND** a budget refusal leaves it unclaimed for a later refresh
- **AND** an issue at `max_attempts` is not automatically claimed again
