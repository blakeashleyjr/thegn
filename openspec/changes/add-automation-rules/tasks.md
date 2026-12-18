# Tasks — typed-event automations

## 1. Shipped engine and producers

- [x] 1.1 Normalize typed event facts and evaluate bounded predicates,
      templates, debounce, once-per-key, rate limits, explicit skips, and
      origin loop suppression.
- [x] 1.2 Load trusted configuration rules and reject repository-layer rules;
      dispatch allowlisted catalog actions with typed parameters.
- [x] 1.3 Persist admission state and audit outcomes transactionally, with
      bounded retention.
- [x] 1.4 Dispatch through a bounded queue and concurrency limit with action
      timeouts, overflow auditing, and failure notifications.
- [x] 1.5 Wire shipped notification, agent, PR/review, merge, worktree-idle,
      disk-pressure, session-exit, and scheduled-due producers through the
      ordinary event path.
- [x] 1.6 Provide catalog-backed rule listing and pure fixture evaluation.
- [x] 1.7 Provide audited history through the existing control and CLI
      surfaces, plus persistent runtime enable/disable capability and control
      API support.

## 2. Remaining producers and operator surfaces

- [ ] 2.1 Add the typed `session_state_changed` event and authoritative edge
      producer using the ordinary event envelope, origin suppression, and
      audit path.
- [ ] 2.2 Add explicit named run and dry-run through the capability catalog,
      CLI, and control API with appropriate scopes. Dry-run must not execute.
- [ ] 2.3 Expose per-rule enable/disable overrides through the CLI.
- [ ] 2.4 Add doctor output distinguishing active rules, daemon-dependent
      inert rules, trusted sources, and channel/action restrictions.

## 3. Remaining verification and reconciliation

- [ ] 3.1 Add hermetic end-to-end coverage for one live rule, one pure dry-run,
      repository-layer rejection, loop suppression, and queue-overflow audit.
- [ ] 3.2 Reconcile generated API documentation, help, configuration examples,
      and task status with the final behavior-first contract.
- [ ] 3.3 Validate the completed change before archive.

## 4. Normative scope

- [x] 4.1 Replace the superseded arbitrary-action DSL with the typed-event and
      capability-catalog contract.
- [x] 4.2 Keep schedules as normalized event producers using the ordinary
      runtime, with no catch-up and skip-while-running behavior.
