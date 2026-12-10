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
- [ ] 2.3 Acceptance tests: database matrix tests verify stale status, stale
      version, wrong owner/generation, moved candidate, and unknown status
      produce typed conflicts with no row or provenance changes.

## 3. Driver transition fencing

- [ ] 3.1 Route every driver status write through the typed database
      transition; carry forward expected status, row version, claim generation,
      owner, and candidate OID at each step.
- [ ] 3.2 Make claim acquisition and each subsequent transition advance and
      return the row version; treat a stale same-owner write as a conflict.
- [ ] 3.3 Acceptance tests: driver tests cover each legal driver edge and show
      a stale transition cannot overwrite a newer status or commit identity.

## 4. Operator mutation semantics

- [ ] 4.1 Route retry through the shared transition contract; allow only
      `deferred`, `gate_failed`, `gate_error`, `agent_blocked`, and
      `needs_human` to become `queued`.
- [ ] 4.2 Route remove and clear through per-row CAS; retain and report live
      claimed rows, including active work, without an implicit cancel.
- [ ] 4.3 Acceptance tests: exercise every status against retry/remove/clear,
      asserting legal deletion/retry outcomes, claimed-row retention, typed
      conflict, unchanged row provenance, and audit outcome.

## 5. Queue-aware landing fence

- [ ] 5.1 Make CLI and TUI ready-land acquire a fenced land operation and
      atomically validate expected `ready`, row version, candidate OID, result
      OID, and target base before recording `landed`.
- [ ] 5.2 Keep raw `thegn land` visibly distinct and ensure it neither creates
      queue readiness nor reports itself as queue approval.
- [ ] 5.3 Acceptance tests: ready-land tests cover missing/non-ready rows,
      moved candidate/result, concurrent status change, competing land, and a
      separate raw-land invocation.

## 6. Shared surface parity

- [ ] 6.1 Update CLI, TUI, control API, MCP, and plugin mutation adapters to
      advertise and invoke the same legal operations and serialize the same
      typed conflict categories and fields.
- [ ] 6.2 Add a control API reader for merge-queue events using the CLI
      history's event identity fields and ordering.
- [ ] 6.3 Acceptance tests: adapter contract tests compare operation sets,
      retryable statuses, conflict payloads, and event JSON across surfaces;
      assert unauthorized calls do not reach the mutation.

## 7. Auditable operator and driver outcomes

- [ ] 7.1 Record every successful and rejected operator transition and every
      successful driver transition with actor, old/new status, row version,
      candidate/result/target-base OIDs, and typed outcome in the same
      transaction as the row mutation where applicable.
- [ ] 7.2 Expose matching history fields through CLI and control API while
      preserving bounded per-worktree retention and unknown status strings.
- [ ] 7.3 Acceptance tests: verify success and rejection events are atomic,
      ordered, complete, and identical through both readers.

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
