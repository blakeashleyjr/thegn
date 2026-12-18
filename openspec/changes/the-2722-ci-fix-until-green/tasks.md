# Tasks — CI fix-until-green

## 1. Typed workflow profiles

- [ ] 1.1 Specify the versioned profile schema, supported workflow subset,
      unresolved-feature reporting, trusted approval and digest.
- [ ] 1.2 Add portable fixtures for supported and rejected workflow constructs;
      prove repo-authored workflow data cannot raise policy or add credentials.
- [ ] 1.3 Extend selected job recipes and `thegn job run` to accept only a saved,
      approved profile and preserve the existing input digest and runner fences.

## 2. Repair session and budgets

- [ ] 2.1 Add a durable session/attempt ledger keyed by failure context, head
      SHA, profile digest and PR-queue ownership; recover it across restart.
- [ ] 2.2 Reserve attempt count and maximum compute cost before remote dispatch;
      settle proven receipts and retain ambiguous reservations until reconcile.
- [ ] 2.3 Reuse the PR-queue lease and attempt budget when one live PR row owns
      the worktree; otherwise use a durable worktree-scoped session lease and
      budget. Test stale heads, duplicate events, concurrent fixers, missing
      logs, ambiguous PR ownership and exhausted budgets.
- [ ] 2.4 Connect the agent task to repeated `thegn job run` verification;
      distinguish reproduction pass, code failure, infrastructure hold and
      indeterminate execution without pushing or triggering forge CI.

## 3. CI panel projection

- [ ] 3.1 Add right-panel actions and durable session states for approval,
      reproduction, repair, verification, pass, hold and human review.
- [ ] 3.2 Show pinned source/profile digests, attempt usage, measured or
      estimated runner cost, and bounded receipt/log evidence.
- [ ] 3.3 Keep provider I/O off the event loop and add view-model fixtures for
      every terminal and held state.

## 4. Optional review gate

- [ ] 4.1 Add an opt-in pinned agent-review task and structured verdict consumed
      by the merge queue's normal gate admission.
- [ ] 4.2 Add forge required-check publication only behind an explicit provider
      write capability, with exact repository/ref/head binding and no-op or
      refusal for unsupported providers.
- [ ] 4.3 Test stale review evidence, failed/unavailable reviewers, duplicate
      publication, and merge-queue refusal when required review is absent.

## 5. Qualification

- [ ] 5.1 Exercise cap reservation, attempt exhaustion, restart recovery,
      cancellation and indeterminate runner outcomes with provider fixtures.
- [ ] 5.2 Qualify a supported workflow profile on Sprites and Vercel; record
      resource ceilings, cost evidence, cleanup, and remaining unsupported
      workflow constructs before enabling automatic mode.
