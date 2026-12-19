# Tasks — issue-triggered agent dispatch

Design owner: THE-2720. Implementation is split into follow-up issues after
this contract is reviewed.

## 1. Durable dispatch contract

- [ ] 1.1 Define a versioned trigger envelope for tracker events and manual
      selection, with canonical provider/account/item/event identity.
- [ ] 1.2 Add an idempotent durable inbox and run journal with state transitions,
      effect receipts, policy version, and restart reconciliation.
- [ ] 1.3 Add core policy tests for duplicate/reordered events, unauthorized
      actors, ambiguous mappings, and legal lifecycle transitions (95% core
      line gate).

## 2. Local intake and admission

- [ ] 2.1 Reuse tracker refresh completion to find eligible events without a
      new event-loop timer; keep provider and database work off-loop.
- [ ] 2.2 Resolve repository and configured agent policy from trusted account,
      team/project, and allowlisted label mappings; fail closed on ambiguity.
- [ ] 2.3 Route confirmed Issues-view dispatch through the same policy and
      journal and show the resolved repository and agent before launch.

## 3. Lead and lifecycle

- [ ] 3.1 Give the Lead only scoped dispatch requests backed by the durable
      policy and journal; test that it cannot supply raw commands, credentials,
      unrestricted repository paths, or skip admission.
- [ ] 3.2 Implement two-way status handling with human-change precedence,
      loop suppression, cancellation/hold policy, and provider transition
      capability checks.
- [ ] 3.3 Connect human approval, PR queue outcomes, bounded retry, failure
      classification, restart reconciliation, and preserved worktree recovery.

## 4. Headless trigger intake

- [ ] 4.1 Add opt-in webhook verification and bounded durable inbox admission for
      supported providers; include replay, signature, size, and authorization
      tests.
- [ ] 4.2 Reconcile webhook delivery with polling using shared event identity
      and idempotency; document providers that support polling only.
- [ ] 4.3 Prove multi-instance claims only if the chosen state authority can
      provide atomic uniqueness; otherwise refuse a second active owner.

## 5. Placement and reporting

- [ ] 5.1 Route build/test jobs through configured Sprites/Vercel placements and
      existing sandbox policy, recording revision and job result.
- [ ] 5.2 Report progress, PR URL, and measured cost to the issue and local
      views with opt-in comments, unknown-cost handling, and redaction tests.
- [ ] 5.3 Document actor permissions, secrets, trust boundaries, retention, and
      failure recovery in user help and config reference.

## 6. Validation

- [ ] 6.1 Run the OpenSpec validator and the owning implementation issues'
      provider, lifecycle, security, and integration gates.
- [ ] 6.2 In implementation lanes, run `just ci` after the slice is complete.
