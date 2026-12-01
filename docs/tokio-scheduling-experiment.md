# Tokio scheduling attribution experiment (THE-647)

## Current evidence and decision

The base already has opt-in host performance rollups (`THEGN_PERF=1`). Those
rollups include the event loop's active time, input-to-frame and input-to-sink
timing, hydration CPU, and shared background admission queue/service timing.
The Tokio rollup samples worker count, live tasks, global queue depth, worker
park/unpark counts, worker stops, and blocking-thread starts/stops. Runtime
worker starts happen before perf initialization and are not counted. None of
these is a task schedule-delay histogram. No current trace demonstrates that Tokio scheduling
materially contributes to interactive tails. This report records a controlled
unit workload, not a live interactive benchmark or a scheduler fix. Paired
diagnostics-off/on overhead and cross-subsystem event correlation have not yet
been measured.

`Cargo.lock` pins Tokio **1.53.3**. With the currently selected stable API,
`Handle::metrics()` provides worker count, alive task count, and global queue
depth. The installed `on_thread_park`/`on_thread_unpark` hooks count worker idle
transitions; they do not measure runnable wait or task latency. The runtime's
blocking-pool queue depth and per-worker local queues are unstable metrics.
Schedule-latency histograms require both `tokio_unstable` and Tokio's
`schedule-latency` feature. Poll-time histograms require `tokio_unstable` and
explicit runtime-builder enablement; enabling them calls `Instant::now()` twice
per task poll. These are not enabled in the production build. See the versioned
[Tokio 1.53.3 RuntimeMetrics API](https://docs.rs/tokio/1.53.3/tokio/runtime/struct.RuntimeMetrics.html)
and [Builder API](https://docs.rs/tokio/1.53.3/tokio/runtime/struct.Builder.html).

`tokio-metrics` 0.5.2 adds interval deltas and convenient aggregation over the
same Tokio metrics. It does not make unstable measurements stable and would add
a dependency plus its own sampling loop. The existing rollup already runs on
the perf wake, so a minimal probe is the lower-impact candidate if an isolated
unstable build is later approved. No dependency or unstable configuration is
added by this change.

## What a capture can attribute

| Suspected cost               | Existing evidence                                                           | Boundary / limitation                                                                                                                             |
| ---------------------------- | --------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| Tokio queueing               | `global_queue_depth`, `num_alive_tasks`, worker parks/unparks               | Point-in-time queue gauge and idle transitions; no per-task schedule delay or local queue depth.                                                  |
| Blocking admission           | `sched_wait_*` and `sched_service_*`                                        | Shared `sched` admission path only; direct `spawn_blocking` work is excluded. Tokio blocking-pool queue depth is unavailable in the stable build. |
| Synchronous UI work          | `cpu_loop_ms`, active loop time, input-to-frame                             | The host input/render loop is synchronous. A stall inside it is not an async task waiting for a Tokio worker.                                     |
| Hydration / Git / filesystem | `cpu_hydrate_ms`, `cpu_hydrate_child_ms`, subsystem timings                 | Scoped CPU or wall time; child CPU is separate. Blocking I/O wait may appear as wall time without CPU.                                            |
| Terminal sink                | `writer_queue_*`, `writer_write_*`, `writer_completion_*`, `writer_input_*` | Successful sink write/flush completion, not terminal physical paint.                                                                              |
| OS scheduling                | Linux thread census context-switch and CPU deltas where supported           | Not runnable-delay accounting. macOS does not expose the same `/proc` census.                                                                     |
| Useful execution             | Scoped CPU and poll duration, if a separate unstable probe is built         | Current stable rollup has no Tokio poll-duration histogram. Whole-process CPU includes all threads.                                               |

Elapsed host timings use monotonic `Instant` durations within the process.
Existing input-to-sink and hydration timings can be compared within their own
boundaries; they do not share an exported bounded event ID with Tokio tasks, so
the current rollups cannot correlate an individual task wait to an input
cohort. The host's synchronous
input/render loop and its manually built multi-thread runtime are different
execution paths: Tokio scheduling histograms cover spawned async tasks, not
every UI stall, synchronous handler, blocking call, or terminal wait.

## Capture procedure

1. Use the release-profile interactive contention harness and fixed fixture,
   terminal geometry, state directory, duration, and build from
   [the benchmark protocol](performance-benchmark-protocol.md). Record commit,
   OS/kernel, CPU, runtime flags, fixture, and metric sample counts.
2. Capture a diagnostics-off run, then a matched `THEGN_PERF=1` run, randomizing
   order over paired repeats. Keep the same workload and verify identical input
   and frame outcomes. Compare input-to-sink, loop CPU/active time, hydration,
   admission, writer timings, Tokio gauges, and process CPU. This estimates the
   current rollup overhead; it does not estimate the overhead of unstable
   histograms.
3. Run the focused runtime check:

   ```sh
   cargo nextest run -p thegn-host injected_worker_block_is_visible_as_task_enqueue_to_start_wait
   ```

   It occupies a one-worker Tokio runtime for 150 ms
   inside a synchronous task poll, then asserts that a queued async marker's
   externally timed enqueue-to-start wait reflects that block. This is evidence
   of worker unavailability in the synthetic runtime; it is not Tokio's native
   schedule-latency histogram and does not establish an interactive bottleneck.
   For host-boundary attribution, inject synchronous loop, admitted-job, and
   rate-limited-sink delays in the THE-644 harness; expected signals are
   respectively loop active/input-to-frame time, admission wait/service time,
   and writer completion time. Save raw rollups with the run manifest.

4. Do not interpret high live-task count or a nonzero global queue alone as a
   scheduler bottleneck. A scheduler contribution needs repeatable input/sink
   tail movement alongside schedule-delay evidence, with competing loop,
   admission, filesystem/Git, sink, and OS explanations checked.

Diagnostics are opt-in through the existing `THEGN_PERF=1` launch setting and
emit to tracing target `thegn::perf::rt` during existing rollups. Unset `THEGN_PERF` and stop the
test process to clean up; the rollup creates no dedicated timer. Do not enable
`tokio_unstable` or a tracing exporter in the normal release binary for this
capture.

## Follow-ups

- Add bounded known-delay fixtures for synchronous loop, admitted background
  work, and sink delay to the THE-644 release-profile interactive harness, then
  run the attribution matrix. The test above covers only runtime worker
  unavailability; the current interactive harness has no such injection point.
- Record paired diagnostics-off/on overhead and raw manifests on a supported
  host. No overhead numbers or controlled live interactive result are available
  yet; the 150 ms runtime unit fixture is not an overhead comparison.
- If stable evidence implicates async scheduling, build an isolated experiment
  with Tokio 1.53.3 `tokio_unstable`, `schedule-latency`, and opt-in schedule
  plus poll histograms; sample on existing rollups and compare histograms off/on.
  Record compiler/platform restrictions and remove the experiment flags after
  capture. Do not carry unstable flags into production defaults.
- If blocking-pool wait is implicated, use an isolated unstable probe for
  `blocking_queue_depth` or timestamp `spawn_blocking` submission/start directly;
  current `sched_wait_*` does not cover that pool.
- Add OS runnable-delay evidence and physical terminal-paint measurement only
  where the target platform exposes them; current thread census and sink write
  timings do not measure either boundary.
