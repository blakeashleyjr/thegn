# Tasks — CI fix-until-green

## 1. Typed workflow profiles

- [ ] 1.1 Specify the versioned profile schema, supported workflow subset,
      unresolved-feature reporting, trusted approval and digest.
- [ ] 1.2 Add portable fixtures for supported and rejected workflow constructs;
      prove repo-authored workflow data cannot raise policy or add credentials;
      hold outdated/mismatched repository, workflow revision, job identity and
      unsupported effective environment mappings.
- [ ] 1.3 Extend selected job recipes and `thegn job run` to accept only a saved,
      approved profile and preserve the existing input digest and runner fences.

## 2. Repair session and budgets

- [ ] 2.1 Add durable session and repository/head aggregate ledgers; aggregate
      attempts and spend across runs, jobs, profiles and PR/standalone owners,
      recover across restart, and implement audited bounded trusted renewal.
- [ ] 2.2 Add authenticated lease-bound host admission that atomically reserves
      per-session and per-head budget before every paid dispatch, retains runner
      credentials on the host, and rejects parallel, stale/lost lease and
      ordinary recipe/shim bypasses while preserving normal job submission.
- [ ] 2.3 Reuse the PR-queue lease and attempt budget for exactly one eligible
      live PR row; otherwise require trusted standalone opt-in and use a durable
      worktree-scoped lease. Preserve legacy `pr_ci_failure` push behavior and
      use a distinct no-push repair prompt. Test `off`, `suggest`, provider
      context match/mismatch and unknown attempt id in both ownership paths.
- [ ] 2.4 Advance snapshots only for verified repair-owned edits/commits under
      the lease and same aggregate budget; invalidate unrelated head/tree
      changes. Test multiple repair attempts with source changes and no forge
      mutation, plus duplicate events, stale heads, missing logs, ambiguous PR
      ownership and sequential failures with different run/job/profile IDs.
- [ ] 2.5 Settle from the authoritative provider ledger, including setup,
      transfer, execution and cleanup. Test paid not-started setup and successful
      exit with pending cleanup retaining commitment, then confirmed settlement.

## 3. CI panel projection

- [ ] 3.1 Add right-panel actions and durable session states for approval,
      reproduction, repair, verification, pass, hold and human review.
- [ ] 3.2 Show pinned source/profile digests, attempt usage, measured or
      estimated runner cost, and bounded receipt/log evidence.
- [ ] 3.3 Keep provider I/O off the event loop and add view-model fixtures for
      every terminal and held state.

## 4. Optional review gate

- [ ] 4.1 Add a separate read-only candidate-review task with trusted verdict
      provenance, exact head/diff binding and revalidation; schedule it for every
      current eligible candidate, including initially green candidates.
- [ ] 4.2 Add forge required-check publication only behind an explicit provider
      write capability, with exact repository/ref/head binding and no-op or
      refusal for unsupported providers.
- [ ] 4.3 Test initially green review scheduling, stale head/diff invalidation,
      failed/unavailable reviewers, duplicate publication, and merge-queue
      refusal when required review is absent.

## 5. Qualification

- [ ] 5.1 Exercise cap reservation, attempt exhaustion, restart recovery,
      cancellation and indeterminate runner outcomes with provider fixtures.
- [ ] 5.2 Qualify a supported workflow profile on Sprites and Vercel; record
      resource ceilings, cost evidence, cleanup, and remaining unsupported
      workflow constructs before enabling automatic mode.
