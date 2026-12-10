# Tasks

## Existing delivered slice

- [x] 1.1 Key legacy undo marks by host-side worktree cache identity and migrate
      only safely attributable rows. Evidence: `undo_marks_are_keyed_by_host_worktree_not_sandbox_path`,
      `remote_locations_with_the_same_sandbox_path_have_separate_marks`, and
      `v120_keeps_registered_host_marks_and_drops_ambiguous_sandbox_marks`.
- [x] 1.2 Require exact full-OID matching and fail closed on mark read errors;
      surface mark write failures. Evidence: `marks_require_full_oid_equality`,
      `undo_plan_database_read_failure_is_a_visible_refusal`,
      `failed_mark_record_is_reported_in_the_result_note`, and
      `reflog_truncation_table_every_byte_offset`.
- [x] 1.3 Add regression coverage and update undo/redo help for the delivered
      mark behavior. Evidence: the tests listed in 1.1 and 1.2 cover host-key
      isolation, exact-OID behavior, and fail-closed reads; `docs/help/git-and-diffs.md`
      documents the delivered mark behavior. Exact event identity and durable
      mutation provenance remain outstanding below.

## Event-based follow-up slices

Every numbered slice is intended to be a small, independently reviewable
change of a few hundred lines plus focused tests. Keep each slice within its
named boundary. Do not start a dependent slice until its prerequisite contract
is available; retain fail-closed behavior at missing seams.

### 2. Canonical execution identity (depends on THE-384)

- [ ] 2.1 Consume the canonical authority/repository/worktree identity and
      generation in undo and redo requests; do not use the worktree cache key
      or `GitLoc::path()` as provenance identity.
- [ ] 2.2 Add host and service tests with two providers, then two SSH hosts,
      sharing in-environment path and OIDs; prove their event lookups are
      isolated. Keep remote reset refusal when the owner cannot be retained
      and generation-verified.

### 3. Event ledger schema and migration

- [ ] 3.1 Add a versioned event and pending-intent schema with operation ID,
      canonical identity, owner session, direction, full before/after OIDs,
      exact reflog event identity, generation, per-identity sequence,
      timestamp, and outcome. Use `migrate_vNEXT` and `verify_vNEXT_schema`;
      the integrator assigns the schema version.
- [ ] 3.2 Add database tests for repeated same-target events, distinct
      identities, chronology, transaction rollback, corrupt/unreadable rows,
      and legacy marks that cannot be upgraded to exact event identity.
- [ ] 3.3 Establish and persist a verified migration boundary for upgraded
      worktrees so older legacy actions remain unavailable while fresh
      post-boundary exact events can be planned. Test migration, restart
      recovery, and the first safe plan; never promote unknown legacy resets.

### 4. Exact event model and planner (depends on THE-383)

- [ ] 4.1 Add typed strict reflog-event and undo/redo provenance models using
      THE-383 framing. Match on full identity, generation, selector/event ID,
      and full before/after OIDs; persist and consume direction directly.
- [ ] 4.2 Add thegn-core unit tests for manual resets before and after a Thegn
      reset to the same SHA, repeated undo/redo cycles to the same OIDs,
      prefix-colliding IDs, malformed/truncated rows, and event ordering.

### 5. Generation-fenced mutation and recovery (depends on THE-372, slices 2–4)

- [ ] 5.1 Implement intent lifecycle transitions independently of Git
      execution: prepared, reset observed, committed, known-not-run, and
      unresolved. Add database/state-machine tests for valid transitions,
      duplicate operation IDs, rollback, and failure before intent durability.
- [ ] 5.2 Wire the local reset path to one generation-fenced transaction that
      verifies the plan, durably writes intent, resets, captures the exact
      reflog event, and commits outcome. Add local failpoint acceptance tests
      before reset, after reset, and before/after event commit.
- [ ] 5.3 Add service acceptance tests for SSH and provider resets using the
      retained owner/generation transaction. Verify a shared path/OID pair
      cannot cross identities; where the owner seam is absent, verify refusal
      occurs before any Git mutation.
- [ ] 5.4 Add restart reconciliation for pending intents using exact event
      identity. Test one exact recoverable reset, a known no-reset failure, and
      ambiguous/multiple matches that remain typed unavailable.

### 6. Plan token and confirmation

- [ ] 6.1 Carry execution identity, generation, observed HEAD, exact event
      boundary, action, and target through planning and confirmation; revalidate
      all fields before apply and invalidate stale confirmations. Add tests for
      changed generation, HEAD, or selector boundary and refusal to apply the
      old target.

### 7. Typed unavailable state and UI projection

- [ ] 7.1 Project database, migration, unresolved-intent, and generation
      failures as typed unavailable/stale state through host results and the
      existing UI. Add tests proving these paths never plan from an
      empty/default event set and that unavailable provenance after a reset is
      visible to the user.

### 8. Expiry reconciliation and bounded chronology

- [ ] 8.1 Reconcile ledger events against strict live reflog records and prune
      only after proving exact event expiry/rotation and absence of pending
      recovery references. Keep bounds based on live chronology rather than
      target-SHA deduplication. Add tests for expiry/rotation, interleaved
      manual resets, and events retained while live.
- [ ] 8.2 Add capacity tests for retained live events and repeated targets,
      proving chronology is not lost to a row cap or target deduplication.

### 9. Documentation and integration

- [ ] 9.1 Update the existing undo/redo help page with the user-visible
      unavailable and recovery states; do not add an action or help page.
- [ ] 9.2 Run `just ci` after the implementation slices are integrated,
      including OpenSpec validation and the relevant crate test suites.

## Current lane boundary

The delivered slice is host-keyed SHA marks only. Exact reflog-event identity,
authority generations, intent recovery, confirmation tokens, typed migration
recovery, and expiry-safe capacity remain open. Do not mark these tasks complete
until the corresponding code and regression evidence land. The current v120
migration drops ambiguous sandbox-path marks but retains host-keyed legacy SHA
marks; it does not make those marks exact events or define a fresh safe planning
boundary for upgraded worktrees.
