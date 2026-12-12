# Thread scheduling review (THE-665)

## Findings

- The render/input loop declares `Interactive` in `crates/thegn-host/src/run.rs`.
  Tokio's `thegn-rt` pool start hook records runtime metrics, not QoS. The model
  hydration `spawn_blocking` closure declares `Utility` on every task
  (`crates/thegn-host/src/hydrate.rs`). This is necessary on macOS because
  blocking workers are reused and their thread QoS is reversible. The macOS
  same-worker regression test checks that a second task can change the class
  left by the first task; bridge unavailability prevented running it here.
- The scoped native children in `hydrate::build_panel` (`std::thread::scope`)
  do not explicitly declare QoS. Their effective macOS class is unverified;
  they do not receive a per-thread Linux nice/I/O hint at their spawn sites.
  This is an unresolved coverage gap, not evidence that the children cause
  input delay.
- macOS `pthread_set_qos_class_self_np` accepts a class hint, and the test-only
  readback verifies the declared class. This does not promise efficiency or
  performance-core placement. No release workload or scheduler trace from a
  native macOS machine is available here.
- Linux `Utility`/`Background` adjust nice only on dedicated threads; named
  Tokio runtime pool threads are skipped because an unprivileged thread cannot
  undo the inherited nice increase. `Background` also requests best-effort I/O
  priority. These mechanisms do not set CPU affinity or reserve cores.
- Linux sandbox CPU policy wraps selected pane child workloads: a delegated
  systemd scope may apply `CPUQuota`, with a soft `nice` fallback where
  available. That ceiling applies to the wrapped workload process tree. It
  does not cap the thegn host's event-loop or Tokio threads, and it does not
  establish their affinity. See `crates/thegn-core/src/sandbox_cpucap.rs`.
- The release contention workload is an opt-in fixture, not a result. The
  benchmark protocol still marks release comparisons as not measured. Current
  tooling does not correlate worker-ready-to-running delay with input tails;
  Linux can report per-thread CPU, while the documented macOS benchmark reader
  reports process CPU only.

## Decision

No additional scheduling adjustment is justified by the available evidence.
There are no comparable isolated/competing release runs, no native macOS
measurements, and no worker-ready-to-running boundary correlated with input
latency. This is a measurement conclusion, not a claim that contention is
absent. No pinning, niceness, or runtime-pool default change is warranted from
the current evidence.

For this review, `git diff --check` and `rustfmt --check` passed. The required
Mac bridge check, targeted test, and clippy commands did not reach compilation:
SSH could not resolve `the Mac build host` while shipping the worktree.

## Follow-ups

1. On Linux and native macOS, run the same release binary and interactive
   contention fixture in isolated and competing-load cases. Preserve the host,
   commit, build profile, load, and fixture manifests; compare input cohort
   p95/p99 and switch p95/p99 alongside host/runtime/background per-thread CPU
   and scheduler delay where the platform reader supports it. Record native
   QoS readback on macOS and battery/CPU/throughput outcomes for any adjustment.
2. Add worker-ready and worker-start timestamps with a stable job identifier,
   then correlate those durations with the same input cohorts. The current
   fixture's input timing alone cannot establish that boundary.
3. Decide whether the scoped `hydrate::build_panel` children need declared QoS
   only after those measurements. If changed, repeat the matched release runs
   and retain the input-tail and throughput comparison.

See [the performance benchmark protocol](performance-benchmark-protocol.md)
for the fixture and comparison contract.
