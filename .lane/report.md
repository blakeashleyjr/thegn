# THE-390-S1-S1 gate report

## Gate findings

- **Clippy:** no errors were reported.
- **`thegn-host::bin/thegn perf_workloads_pty::tests::factors_join_load_threads`:** this test and its assertion are present unchanged on `tg/lanes-trial`; neither lane commit changes `crates/thegn-host/src/perf_workloads_pty.rs`. The lane's Git fixture tests do not create a thread named `thegn-wl-log`. The test joins the log worker it starts, then `thread_census::sample_self` scans the process's threads. Under parallel test execution, another workload test can plausibly have a live worker with that same name during the census. This appears unrelated to this lane and was left unchanged. No build or test commands were run, per instruction.
- **New smoke failures:** none listed.

## Lane commits reviewed

- `0c86e78055` — adds the typed panel hunk, submodule preview, and scan APIs, plus fixtures.
- `0c8b7ed264` — adds confirmed process cleanup for panel reads.

## Open uncertainty

The gate output alone cannot confirm which concurrent test held a `thegn-wl-log` thread during the census. The lane does not introduce such a thread or modify the failing test's source.
