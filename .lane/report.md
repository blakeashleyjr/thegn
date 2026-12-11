# THE-107 central gate report

No build or test commands were run in this worktree, as instructed.

## Clippy

- No clippy errors were listed in the supplied gate output. No fix was needed.

## Failing test: `thegn-host::bin/thegn perf_workloads_pty::tests::factors_join_load_threads`

- Cause/attribution: This test and its failing assertion are present unchanged on `tg/lanes-trial` (`crates/thegn-host/src/perf_workloads_pty.rs`, around line 1355). The lane changes are plugin documentation plus a debug log on a `repo_forget` path, neither of which touches the workload implementation or test. This failure is therefore not caused by this lane's changes.
- Fix: No source or assertion change made. The test samples process-wide threads after joining its own load thread. A concurrent workload test leaving another `thegn-wl-log` thread active at the sampling instant is a plausible explanation, but remains unverified because running tests was prohibited.

## New smoke failures

- None were listed.

## Uncertainty

- The central gate output does not establish why the unchanged process-wide thread census found `thegn-wl-log`. A rerun with test concurrency controlled would be needed to distinguish a test interaction from a separate lifecycle bug.
