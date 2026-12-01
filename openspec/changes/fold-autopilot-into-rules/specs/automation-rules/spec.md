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

#### Scenario: Limit reached

- **WHEN** the daily spawn limit is used up
- **THEN** the next autopilot run is skipped as `budget`

#### Scenario: Matched issue within its configured ceiling

- **WHEN** an enabled repo's synthesized `autopilot:<repo>` rule matches an
  issue and both its autopilot claim limits and shared automation budgets have
  capacity
- **THEN** the issue may be claimed and run at no more than `review` autonomy
- **AND** a budget refusal leaves it unclaimed for a later refresh
- **AND** an issue at `max_attempts` is not automatically claimed again
