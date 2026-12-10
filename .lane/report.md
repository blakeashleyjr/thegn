Verdict: partial

## Changes

- `crates/thegn-host/src/run.rs`: Lifecycle event writes, restore generation rebinds, and restore state updates now use the DB writer's critical queue. Startup warns when it cannot read share rows, and restore write failures are warnings.
- `crates/thegn-host/src/share.rs`: Failed lifecycle upserts and deletes now emit warnings instead of debug messages.
- `openspec/specs/public-share/spec.md`: Added requirements for critical lifecycle writes and visible startup read failures.
- `.lane/commit-msg.txt`: Added the requested Conventional Commit message.

## Tests

No tests were added. Existing coverage relevant to nearby behavior includes:

- `critical_write_evicts_best_effort_and_runs_after_recovery` in `crates/thegn-host/src/db_task.rs`: exercises retained critical jobs across DB open failure.
- `explicit_start_failure_is_never_downgraded` in `crates/thegn-host/src/cmd/share.rs`: checks explicit start stays nonzero under `on_error = warn`.
- `unverified_teardown_after_failed_up_commit_retains_a_failed_row` in `crates/thegn-host/src/cmd/share.rs`: checks the failed-commit teardown tombstone path.

No tests or build commands were run, as instructed.

## Uncertainty

- `crates/thegn-host/src/run.rs:7961-7970`: The `Vec::new()` error branch should infer `Vec<ShareRow>` from the successful `list_shares()` branch; compilation was prohibited, so this was not compiler-verified.
- `crates/thegn-host/src/run.rs:7997-8012, 8019-8027, 8033-8041, 17169-17173`: The critical queue call signatures were checked at their definitions, but the changed closures were not compiled.
- This change only prevents lifecycle jobs from being dropped by the ordinary queue cap and makes DB errors visible in logs. A DB write/commit failure after a queued closure starts is still not retried or surfaced to the user.

## Deliberately not implemented

- The issue's pre-exposure durable reservation for host-supervised shares is still absent; the supervisor still starts exposure before its Up event is persisted.
- Provider/process liveness reconciliation for `share list`, retries for every lifecycle transition, authenticated runtime/placement identity expansion, and injected DB open/write/commit plus crash-transition tests remain outstanding. Those changes need a start/restore acknowledgment protocol and broader schema/provider work; this lane only made the existing queueing path more durable.
- The existing `share list` and `share stop` DB-open failures already return errors in this branch, and explicit CLI `share start` already refuses to downgrade failure under `on_error = warn`, so these were not changed.

## Verification

- `git diff --check` passed.
- The requested lint ratchet script ran to `ratchets-done`; it emitted `ERROR: tracked files match committed ignore rules (THE-718 claim is unavailable):` for the pre-existing tracked `.lane/report.md`. No other ratchet emitted an `ERROR` line. The commit-message file is ignored under `.lane/` as well, but was written as required.
