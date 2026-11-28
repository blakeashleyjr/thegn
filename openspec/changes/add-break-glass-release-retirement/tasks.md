# Tasks — break-glass release retirement

- [x] Add a main-only, reviewer-gated manual retirement workflow.
- [x] Require exact typed confirmation and refuse draft/mismatched releases.
- [x] Test confirmation, release-state guards, and tag retention behavior.
- [ ] Configure the `release-retirement` GitHub environment with required
      reviewers and document its owner setup.
- [ ] Add durable cross-run publication-saga reconciliation and exercise
      crash/timeout recovery across both external targets.
