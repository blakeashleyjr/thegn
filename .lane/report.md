Verdict: done

## Fixed

- `crates/thegn-host/src/monitor/tabs/disk/disk_wire_tests.rs`: `worktrees_heading_reports_saturated_reclaimable_total` calls `worktrees_heading` with three cache-representable target sizes whose sum overflows `u64`, proving the heading displays the saturated total.

## Findings

### Disk board omits the supported fill projection

Severity: medium. `openspec/specs/system-monitor/spec.md:488-493` requires a time-to-full projection when supported by downward free-space history, while `docs/help/system-monitor.md:230-238` says the Disk board does not show it. `monitor.rs:714-718` always selects `DiskView` for Disk; `crates/thegn-host/src/monitor/tabs/disk/view.rs:545-558,600-617` stores no ETA and ignores the section stack containing the legacy projection (`crates/thegn-host/src/monitor/tabs/disk.rs:70-74`). A user opening Disk with sufficient decreasing free-space history therefore sees no projection. Reconcile the shipped board behavior and specification by deciding whether the board should display the projection and aligning the help and spec with that decision.

## Checked

- Reviewed the scoped CPU, disk, and GPU sources, callers and nearby tests, plus `docs/help/system-monitor.md` and the system-monitor and disk-lifecycle OpenSpecs. No other confirmed correctness issue was found.
- The existing helper regression remains in place; the new heading regression uses the existing `DiskWtRow` fields and `Section::Heading` shape. Build and tests were not run, as instructed.
- Ran the requested ratchet script. It printed `ratchets-done` and reported unrelated repository-wide `ERROR` findings, including ignored results in `thegn-proc` and `thegn-svc`, a `thegn-host/src/main.rs` database-open finding, and stale entries in multiple ratchet lists. No allowlists were changed.

## Uncertainty

- `crates/thegn-host/src/monitor/tabs/disk/disk_wire_tests.rs`: compilation and execution of the new regression could not be verified because the lane forbids build and test commands.

## Deliberately not done

- Did not implement the fill projection or edit its help/spec text. The issue's arithmetic fix should preserve the documented current board behavior; the confirmed projection mismatch is recorded as a standalone finding for reconciliation.
- Did not address unrelated ratchet failures because they concern files and ratchet entries outside this issue's scope.
