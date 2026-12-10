# Tasks — fenced merge-queue transitions

Each slice is intended to stay within a few hundred changed lines, land
independently, and include its named acceptance tests. Implement in dependency
order; later slices must use the public typed contract from earlier slices.

## 1. Typed core transition vocabulary

- [ ] 1.1 Add typed operations, expected-row identity, transition result, and
      conflict categories in `thegn-core`; keep persisted unknown statuses
      lossless and distinguish them from known enum values.
- [ ] 1.2 Add the exhaustive pure transition matrix for all eleven known
      statuses, unknown status, and enqueue/re-enqueue, claim/drive, retry,
      remove, clear, and queue-aware land.
- [ ] 1.3 Acceptance tests: table-driven core tests prove every allowed pair
      and every typed rejection, including `agent_blocked` and unknown status.

## 2. Row version and database compare-and-swap

- [ ] 2.1 Add a monotonic row version with a migration that preserves existing
      statuses, claims, commit OIDs, and unknown status strings.
- [ ] 2.2 Implement one transactional database transition entry point that
      checks expected status/version and operation-specific claim/candidate
      fences before mutation.
- [ ] 2.3 Acceptance tests: database matrix tests verify missing and unknown
      rows, all status/operation pairs including `agent_blocked`, stale status, stale
      version, wrong owner/generation, moved candidate, and unknown status
      produce typed conflicts with no row or provenance changes.

## 3. Driver transition fencing

- [ ] 3.1 Route every driver status write through the typed database
      transition; carry forward expected status, row version, claim generation,
      owner, and candidate OID at each step.
- [ ] 3.2 Make claim acquisition and each subsequent transition advance and
      return the row version; treat a stale same-owner write as a conflict.
- [ ] 3.3 Acceptance tests: driver tests cover each legal driver edge and show
      a stale same-owner transition, expired-claim recovery, or moved candidate
      cannot overwrite a newer status or commit identity. Keep the existing
      `expired_claim_recovery_advances_the_generation_and_fences_the_old_owner_write`
      regression.

## 4. Operator mutation semantics

- [ ] 4.1 Route retry through the shared transition contract; allow only
      `deferred`, `gate_failed`, `gate_error`, `agent_blocked`, and
      `needs_human` to become `queued`.
- [ ] 4.2 Route remove and clear through per-row CAS; retain and report live
      claimed rows, including active work, without an implicit cancel.
- [ ] 4.3 Acceptance tests: exercise every status against retry/remove/clear,
      asserting legal deletion/retry outcomes, claimed-row retention, typed
      conflict, unchanged row provenance, and audit outcome. Delete and re-add
      the same status/candidate between observation and mutation to prove stale
      retry, remove, and clear requests cannot target the replacement row.

## 5. Queue-aware landing fence

- [ ] 5.1 Make CLI and TUI ready-land acquire a fenced land operation and
      atomically validate expected `ready`, row version, candidate OID, result
      OID, and target base before recording `landed`.
- [ ] 5.2 Keep raw `thegn land` visibly distinct and ensure it neither creates
      queue readiness nor reports itself as queue approval.
- [ ] 5.3 Acceptance tests: extend
      `record_ready_land_refuses_a_row_changed_after_admission` with a barrier
      before the privileged operation. Cover changed readiness, replacement
      claim, moved candidate/result, competing land, no losing fold/ref advance,
      and a separate raw-land invocation.

## 6. Shared surface parity

- [ ] 6.1 Update CLI, TUI, control API, MCP, and authorized plugin mutation
      adapters to advertise and invoke the same legal operations and serialize
      the same typed conflict categories and fields. Add retry, remove, land,
      clear, and history control routes and the MCP `merge.clear` operation.
      Plugin mutation authority depends on THE-158's non-forgeable daemon
      session authority bound to canonical worktree and branch; preserve the
      current plugin `merge.add` refusal until that dependency exists, and do
      not mark plugin parity complete before it lands.
- [ ] 6.2 Add a control API reader for merge-queue events using the CLI
      history's event identity fields and ordering.
- [ ] 6.3 Acceptance tests: adapter contract tests compare operation sets,
      retryable statuses, conflict payloads, and event JSON across authorized
      surfaces; assert unauthorized calls are denied before any mutation.

## 7. Auditable operator and driver outcomes

- [ ] 7.1 Record every successful and rejected operator transition and every
      successful driver transition with actor, old/new status, row version,
      candidate/result/target-base OIDs, and typed outcome in the same
      transaction as the row mutation where applicable.
- [ ] 7.2 Expose matching history fields through CLI and control API while
      preserving bounded per-worktree retention and unknown status strings.
- [ ] 7.3 Acceptance tests: extend
      `drain_transitions_are_recorded_in_the_audit_trail`, reverse the missing-row
      expectation in `retry_and_remove_of_a_missing_row_record_nothing`, and
      verify event-write rollback. Success and rejection events must be atomic,
      ordered, complete, and identical through CLI and control readers.

## 8. Drain/operator race proof

- [ ] 8.1 Add synchronized race tests for drain versus retry, remove, clear,
      and ready-land using shared database fixtures and barriers.
- [ ] 8.2 Acceptance tests: each race proves one legal winner, a typed stale
      conflict for losers, no lost update or candidate/result provenance, and
      no duplicate fold or target-ref advance.

## 9. Documentation and spec reconciliation

- [ ] 9.1 Update merge-queue help and surface documentation to match the
      transition table and clearly label raw/manual land.
- [ ] 9.2 Archive or supersede earlier partial transition wording only after
      all slices and acceptance tests are delivered.
