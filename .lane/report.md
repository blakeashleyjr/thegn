Verdict: done

## Fixed

- `crates/thegn-host/src/monitor/tabs/disk.rs`: the legacy worktree heading used an overflowing `u64` sum; `worktree_reclaimable_total_saturates_on_overflow` proves totals saturate at `u64::MAX`.
- `crates/thegn-host/src/monitor/tabs/disk/view.rs`: switched the panel title to the shared saturating total so both Disk renderers agree.
- `crates/thegn-host/src/monitor/tabs/disk/disk_wire_tests.rs`: added `worktree_reclaimable_total_saturates_on_overflow`, using two target sizes whose mathematical total exceeds `u64::MAX`.

## Findings

None beyond the fixed issue.

## Checked

- Read the scoped CPU, disk, and GPU sources, their callers and nearby tests, `docs/help/system-monitor.md`, and the system-monitor and disk-lifecycle OpenSpecs. No other confirmed correctness issue or documentation mismatch was found.
- `git diff --check` passed. Build and tests were not run, as instructed.
- Ran the requested ratchet script. It printed `ratchets-done` and many `ERROR` lines for unrelated repository-wide findings, including ignored results in `thegn-proc` and `thegn-svc`, a `thegn-host/src/main.rs` database-open finding, and stale entries in multiple ratchet lists. No allowlists were changed.

## Uncertainty

- The new regression test and helper were checked against the existing `DiskWtRow` fields and module visibility, but compilation and execution were not available under the lane's no-build rule.

## Deliberately not done

- Did not change help or OpenSpec wording: the fix only makes the displayed total saturate on an unrepresentable aggregate, preserving the documented reclaimable-byte behavior.
- Did not address unrelated ratchet errors; they concern files and ratchet entries outside this issue's scope.
