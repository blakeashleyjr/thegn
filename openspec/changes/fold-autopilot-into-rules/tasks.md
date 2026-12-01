# Tasks

## 1. Implementation

- [x] 1.1 `autopilot.run` action and synthesized `autopilot:<repo>` rule
- [x] 1.2 Route tracker refresh through the normalized `issue_matched` event
      so there is one autopilot intake path
- [x] 1.3 Preserve exact autopilot eligibility policy, `review` ceiling,
      shared budgets, and durable issue claim state
- [x] 1.4 Add deterministic fixture coverage for restart replay, duplicate
      suppression, eligibility, and pending claim persistence
- [x] 1.5 Budgets count autopilot and Lead manual spawns; help and CHANGELOG
      already describe the rule action

## 2. Live verification (THE-2196)

- [ ] 2.1 Coordinator only: verify one live matching issue starts through
      `autopilot:<repo>`, counts against `max_spawns_per_day`, and stops on
      `thegn lead pause`; do not use this local deterministic fixture for
      tracker, provisioning, or workspace mutations
