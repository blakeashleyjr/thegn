# THE-239 gate review

## Reviewer findings

1. **Typed authenticated exit evidence — partially addressed.** The observer no
   longer treats `code=None` as a clean exit. It stamps the exit and parks it
   as unknown, covered by
   `missing_process_code_is_parked_as_unknown_not_treated_as_clean_exit` in
   `crates/thegn-host/src/daemon/pipeline_retry.rs`. The lane also defines
   `TrustedExitCategory`, but `trusted_exit_class` still returns `None`; there
   is no authenticated harness/provider producer or session/run-bound evidence
   channel in this worktree. Thus verified transport retries, precedence among
   conflicting categories, and differentiated 429/auth/cancel/timeout/overload
   behavior remain unimplemented.
2. **Durable retry decision — partially addressed.** Settlement now preserves
   the spent retry count and last class instead of clearing them. The regression
   `retry_budget_survives_settlement_and_resets_on_a_fresh_launch` in
   `crates/thegn-core/src/db_dispatch.rs` covers that change. The database
   decision still does not atomically persist a configured maximum, next
   attempt, evidence provenance, or eligibility/status predicate. Delayed
   retries still use an in-memory sleep, and startup/loss reconciliation does
   not recover a stamped-but-unsettled decision.
3. **Revocable retry reservation — unresolved.** Launch and publication are
   not fenced by an independent reservation token. A human hold during backoff
   and a competing reservation can still race the existing status-based CAS.
4. **Screen classifier trust boundary — addressed.** The broad legacy screen
   matcher returns `ExitHint`, while retry policy accepts only
   `TrustedExitCategory`; screen text is not used by the observer to authorize
   a retry. The screen-injection regressions remain in
   `attacker_controlled_screen_provenance_never_authorizes_retry` in
   `crates/thegn-host/src/daemon/pipeline_retry.rs`.
5. **Typed outcome surfaces — unresolved.** CLI/TUI, API, MCP, plugin events,
   and audit history still expose no shared typed retry outcome. The observer
   records a generic unknown-category note because the typed evidence producer
   is absent.
6. **Observer-path regression coverage — partially addressed.** The existing
   five screen-injection cases are retained, and the missing-code path now has
   a regression. The typed category matrix, on-disk reopen during backoff,
   event-loss recovery, reordered exits, and human-hold launch race are not
   covered. `persisted_prior_generation_exhausts_after_observer_restart` still
   uses one in-memory database and does not demonstrate restart recovery or
   exhaustion.
7. **OpenSpec and delivery — not complete.** The OpenSpec now records the
   absent-process-code behavior and its task as complete. Tasks for the typed
   evidence channel, durable retry decision, and shared reporting remain
   unchecked. No delivery record was advanced while those acceptance criteria
   remain open.

## Gate execution

The supplied output contains review findings and a no-build compile review,
but no compiler diagnostics or failing test output. Per instruction, no
`cargo`, `just`, `nix`, `rustc`, build, or test command was run on this machine.
The supplied reviewer notes report that `git diff --check` passed before this
fix pass; this pass did not rerun it.

## Open questions

- Which authenticated harness/provider result format should supply the typed
  category, and how should it be signed or otherwise authenticated before it
  reaches the daemon observer?
- Which API/wire compatibility policy should govern exposing the shared
  category and retry disposition across all listed surfaces?
