# THE-3589 fix-pass handoff

Base implementation commit: `bc9fb9523c` (`fix(merge-queue): honor drain cancellation and lease boundaries`). This fix-pass is left uncommitted for primary review.

## Decisions

- The cancellation watcher owns a stack `AtomicBool` outside `std::thread::scope`; the spawned fixer borrows it only for the scope. The join panic payload is resumed through a closure so never-type coercion is explicit.
- Once the cancellable fixer has returned and the drain probe is set, the row is persisted as `queued` and the attempt loop exits. The existing post-loop claim finish path releases the claim. This avoids post-cancellation checkout and tip reads while preserving the attempt already consumed by a started fixer.
- SQLite treats a merge lease deadline equal to `now` as expired. Expiry admission/reaping uses `<=`; live-owner checks use `>`.
- An absent queued ref produces no expected OID and no unreadable warning, including where an ordinary checkout file has the same path spelling.
- The OpenSpec records both the exact lease boundary and the absent-ref behavior.

## Regression coverage

Added `fixer_runner_observes_drain_thread_cancellation`, `cancelled_fixer_returns_row_to_queue_and_releases_its_claim`, `missing_queued_ref_with_checkout_path_is_not_reported_as_unreadable`, and `admission_recovers_claim_at_the_exact_expiry_millisecond`.

No build or test command was run under the lane restriction. The required ratchet script completed without `ERROR` output; `git diff --check` passed. The cancellation command uses a finite 3-second runner timeout and asserts the cancellation verdict arrives within 2 seconds. Tests remain for central execution.

## Open limitations

`just agent-context THE-3589` identified `/home/blake/.local/state/thegn/worktrees/88b23253ddb75209374e5d2d180b6b86fa21845ba024b9595109db1fcbf8e6cd/pipeline/THE-3589/`, but creating that directory failed with `Read-only file system`. This repository handoff is the fallback. The AgentMemory CLI has no save command and this session exposes no AgentMemory writer; add an AgentMemory citation for the final commit and source paths after the primary commits the fix-up.

Source paths: `crates/thegn-host/src/merge_driver.rs`, `crates/thegn-host/src/merge_driver_claim_tests.rs`, `crates/thegn-core/src/db_aux.rs`, `crates/thegn-core/src/db_merge_claim_tests.rs`, `crates/thegn-core/src/git_memo.rs`, `crates/thegn-metrics/src/cpu_freq.rs`, and `openspec/specs/merge-queue/spec.md`.
