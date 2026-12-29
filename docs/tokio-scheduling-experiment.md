# Tokio scheduling attribution experiment (THE-647)

## Current evidence and decision

The existing opt-in host rollups (`THEGN_PERF=1`) report input-to-frame and
input-to-sink histograms, writer timing histograms, hydration CPU, shared
background admission timing, process CPU, and sampled Tokio runtime gauges.
They do not carry per-event IDs or a shared exported monotonic timestamp, so
they cannot join an individual Tokio wait to a particular input, hydration
operation, or writer completion. The current code therefore does not establish
that Tokio scheduling contributes to an interactive tail.

`Cargo.lock` pins Tokio **1.54.1** and the workspace requirement is `tokio = "1"`.
The production host currently uses the stable runtime metrics API and park
hooks. `Handle::metrics()` can report worker count, alive task count, global
queue depth, and, on targets with 64-bit atomics, worker total busy duration,
worker park count, and worker park/unpark count. These are runtime-wide gauges
or interval totals; they do not identify the task or input responsible for an
interactive tail. The park hooks count idle transitions and do not measure
runnable wait.

Tokio 1.54.1's schedule-latency histogram requires `tokio_unstable`, the
`schedule-latency` crate feature, and explicit
`Builder::enable_metrics_schedule_latency_histogram` configuration. Poll-time
histograms also require `tokio_unstable` and explicit builder enablement; their
documented instrumentation calls `Instant::now()` twice per task poll. The
schedule-latency API is available only on supported 64-bit targets. Runtime
metrics additionally expose blocking-pool queue and thread information behind
`tokio_unstable`; stable metrics do not directly measure blocking-pool
admission wait. See the versioned [Tokio 1.54.1 RuntimeMetrics API](https://docs.rs/tokio/1.54.1/tokio/runtime/struct.RuntimeMetrics.html)
and [Builder API](https://docs.rs/tokio/1.54.1/tokio/runtime/struct.Builder.html).

There are two plausible opt-in probe choices:

| Probe                                                 | Coverage                                                                                                                                                                                                           | Cost and boundary                                                                                                                                                                                                                                                                                                                          |
| ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Minimal Tokio runtime-metrics probe                   | Runtime-wide stable gauges and counters; with unstable flags, schedule-latency and poll-time histograms plus blocking-pool and per-worker queue indicators.                                                        | Requires rebuilding Tokio with `tokio_unstable`; schedule latency also needs the crate feature and builder opt-in. Histograms observe runtime tasks, not synchronous host-loop work. Poll histograms add two `Instant::now()` calls per poll.                                                                                              |
| `tokio-metrics` 0.5.2 `RuntimeMonitor`                | Interval deltas over metrics available from the Tokio handle.                                                                                                                                                      | Does not make Tokio unstable measurements stable; it adds a dependency, iterator sampling, and a sampling task. It remains runtime-wide and cannot correlate one input with one task wait.                                                                                                                                                 |
| `tokio-metrics` 0.5.2 `TaskMonitor` / `FutureMonitor` | Explicitly wrapped futures report first-poll delay, scheduled wait, poll duration, slow-poll counts, and long-delay counts. A `FutureMonitor` can isolate a selected future while its parent task is instrumented. | Covers only wrapped tasks/futures, so it misses uninstrumented runtime work. It measures elapsed durations around polls and scheduling; those durations can include OS descheduling or synchronous blocking. Wrapping and per-poll bookkeeping add overhead, which must be measured. It does not require Tokio's unstable runtime metrics. |

The minimal selected-future probe is the narrowest way to associate schedule
wait with a bounded work item without changing every runtime task. `TaskMonitor`
aggregates only the tasks instrumented by that monitor; `RuntimeMonitor` is
useful for interval context but not per-work-item attribution. Neither monitor
is currently a workspace dependency. No dependency, unstable feature, runtime
polling task, or tracing sink is enabled by this experiment in production.
See [`tokio-metrics` 0.5.2 TaskMonitor](https://docs.rs/tokio-metrics/0.5.2/tokio_metrics/struct.TaskMonitor.html),
[`FutureMonitor`](https://docs.rs/tokio-metrics/0.5.2/tokio_metrics/struct.FutureMonitor.html),
[`RuntimeMonitor`](https://docs.rs/tokio-metrics/0.5.2/tokio_metrics/struct.RuntimeMonitor.html),
and [TaskMetrics](https://docs.rs/tokio-metrics/0.5.2/tokio_metrics/struct.TaskMetrics.html).

## Capture design and attribution boundaries

A capture that joins Tokio waits to interactive tails needs a diagnostic-only
event stream in addition to the existing rollups. Each captured input cohort
gets a monotonically increasing `u32` capture ID. Events carry that ID and
`elapsed_ns` from one process-local `Instant` origin. Keep a fixed-capacity ring
(for example, 256 records), overwrite oldest records, and emit no input text,
repository path, or other user payload. The capture records input observation,
selected async work enqueue and start, hydration begin/end, frame enqueue,
writer start, and writer completion. A selected-future scheduling sample uses
the same ID and origin; writer and hydration events retain the input ID only
when the existing flow has that causal association. Missing links must remain
missing rather than being guessed from nearby timestamps.

This bounded event stream is **not implemented in the current worktree**. The
existing `input_*`, `writer_*`, `cpu_hydrate_child_ms`, `cpu_children_reaped_ms`,
and Tokio rollups are independent summaries and cannot be joined after capture.
The capture design therefore describes the minimum additional probe required
before a live interactive attribution can be claimed.

| Suspected cost              | Evidence available now or from the proposed capture                                                                                                                                                                                                                      | Boundary / limitation                                                                                                                                                                                                    |
| --------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Tokio scheduling            | Current `global_queue_depth`, live-task count, worker busy duration and park counters where supported; a selected-future probe can report scheduled wait and long delays.                                                                                                | Runtime gauges are not per-task. Selected-future metrics cover only wrapped futures and do not cover synchronous host input/render work.                                                                                 |
| Blocking-pool wait          | Existing shared `sched_wait_*` measures the application's admission layer. An opt-in direct `spawn_blocking` submission/start pair can measure that operation's elapsed queue/admission delay; unstable Tokio metrics can add blocking-pool depth and thread indicators. | Shared admission is not Tokio's blocking pool. Queue depth alone is not an individual wait measurement.                                                                                                                  |
| Synchronous UI work         | `cpu_loop_ms`, loop active time, input-to-frame and input-to-sink rollups; linked capture events can show an input's host-loop and writer boundaries.                                                                                                                    | The host input/render loop is synchronous. Tokio scheduling histograms do not measure a stall inside it.                                                                                                                 |
| Hydration and panel fan-out | `cpu_hydrate_child_ms` is in-process thread CPU on scoped hydration and panel fan-out threads. `cpu_children_reaped_ms` is separately reaped subprocess CPU. Hydration event spans can provide elapsed wall time for a linked operation.                                 | Thread CPU is not elapsed duration. Wall time can include blocking I/O and OS descheduling. The process aggregate does not identify one operation.                                                                       |
| Writer and terminal sink    | `writer_queue_*`, `writer_write_*`, `writer_completion_*`, and `writer_input_*`; linked events can associate successful writer completion with an input cohort where the flow preserves that ID.                                                                         | A successful sink write/flush is not physical terminal paint. Existing histograms have no event IDs.                                                                                                                     |
| Useful execution            | Existing scoped thread CPU and process CPU; a selected future's poll duration is elapsed wall time around polls.                                                                                                                                                         | Poll duration is not CPU time and can contain blocking or OS descheduling. Process CPU covers all host threads and cannot identify useful task work.                                                                     |
| OS scheduling               | Linux thread census context-switch and CPU deltas where supported.                                                                                                                                                                                                       | These do not establish per-thread runnable delay. macOS does not expose the same `/proc` census, and elapsed wait cannot separate OS runnable delay from other elapsed time without platform-specific scheduler tracing. |

All `Instant` deltas are monotonic within the process, but the current log
timestamps are wall-clock formatted. A joining probe must log the common
`elapsed_ns` alongside any wall-clock timestamp; do not subtract wall-clock
timestamps from monotonic samples. Even with a common origin, scheduling wait
is elapsed time between wake and poll, not proof that a worker was runnable and
descheduled by the OS. Correlate it with worker busy/park indicators, long
polls, blocking-pool admission or queue evidence, and the host-loop and writer
events before attributing a tail.

The host's synchronous input/render loop and its manually built multi-thread
runtime are different execution paths. Tokio scheduling histograms cover
spawned async tasks, not every UI stall, synchronous handler, blocking call, or
terminal wait.

## Paired diagnostics procedure

The existing `perf-flood` and `perf-t3` scripts force `THEGN_PERF=1` and a
`thegn::perf=debug` filter, so they cannot supply the diagnostics-off arm.
The THE-644 unit fixture exercises a tab selector, model builder, and test
writer, but it does not run the compositor and cannot emit compositor runtime
rollups. Use a supported interactive PTY runner with the diagnostic capture
described above, the same release binary, and a fixed tab-switch workload. The
runner must independently timestamp each injected input and observed submitted
frame/sink completion in both arms; compare those independent outcomes with
the linked diagnostic events from the on arm.

1. Fix the commit, release binary, terminal/PTY geometry, fixture, workspace
   count, input sequence, measured window, and settle period. Record OS/kernel,
   CPU, power mode, runtime flags, and the runner's input and frame counts.
2. For the off arm, remove both accounting switches and run the same PTY
   workload. In particular, clear any `THEGN_LOG` filter containing
   `thegn::perf`, because either setting enables accounting:

   ```sh
   env -u THEGN_PERF -u THEGN_LOG -u THEGN_LOG_LEVEL \
     THEGN_BENCH_RUN_MS=30000 ./target/release/thegn
   ```

   The PTY runner should inject the fixed input sequence and record input-to-
   submitted-frame and input-to-sink outcomes outside the process. Save its
   raw timestamps and outcome counts. Do not use rollup summaries from this
   arm because accounting is intentionally off.

3. For the on arm, enable an INFO-capable host file sink and select the perf
   target at INFO. The host writes to
   `$XDG_STATE_HOME/thegn/logs/thegn.log` (defaulting to
   `~/.local/state/thegn/logs/thegn.log`). Use the same independent PTY
   measurements and workload:

   ```sh
   THEGN_PERF=1 THEGN_LOG='info,thegn::perf=info' \
     THEGN_BENCH_RUN_MS=30000 ./target/release/thegn
   ```

   Preserve the raw log and runner timestamps. Report input/frame/sink counts,
   histogram sample counts, and p50/p95/p99 only when their sample thresholds
   in [the benchmark protocol](performance-benchmark-protocol.md) are met.

4. Randomize order within each off/on pair, restore the fixture between runs,
   and repeat the same number of pairs. Report every pair, paired median deltas
   for the independent outcomes, rollup/probe sample counts, and the overhead
   as the on-minus-off delta for those outcomes and process CPU. Include the
   build, OS/kernel, CPU, flags, workload, and unsupported signals with the
   raw output. The on arm's traced sampling and file output are part of the
   measured instrumentation cost.
5. Clear `THEGN_PERF`, `THEGN_LOG`, and `THEGN_LOG_LEVEL` from the environment
   after the on run and before any off run. Stop the host process and retain
   or rotate its log before the next run so the samples do not mix.

No supported-runner paired results, event-linked capture, sample counts, or
overhead measurements are attached to this report. They must be recorded here
from an actual run; no values are inferred from a unit fixture or expected
behavior.

## Controlled worker-delay fixture

`crates/thegn-host/src/perf_rt.rs::injected_worker_block_is_visible_as_task_enqueue_to_start_wait`
occupies a one-worker Tokio runtime with a 150 ms synchronous sleep, then
measures an async marker's enqueue-to-start wall time. It is useful evidence
for worker unavailability in a controlled runtime and does not demonstrate a
production interactive tail. The observation can include OS descheduling, so
it does not separate Tokio queue residence from OS runnable delay. This lane
could not run the fixture because build and test commands are prohibited here.

| Receipt field                      | Result                                                                                              |
| ---------------------------------- | --------------------------------------------------------------------------------------------------- |
| Supported runner / commit          | Not run / not available in this lane                                                                |
| Injected worker delay              | 150 ms (fixture configuration)                                                                      |
| Observed enqueue-to-start duration | Not measured                                                                                        |
| Attribution demonstrated by a run  | Not available; fixture is expected to show worker unavailability, but no observed result is claimed |

## Follow-ups

- Implement the fixed-capacity, ID-linked opt-in event capture and selected-
  future probe before claiming per-input scheduler attribution. Keep production
  defaults free of scheduler polling, exporters, and Tokio unstable features.
- Run the paired interactive PTY procedure above on a supported runner, then
  replace the unavailable-results statements with the full receipt, sample
  counts, paired deltas, and overhead.
- Run the existing 150 ms worker-delay fixture on a supported runner and attach
  its observed duration and receipt. It validates controlled worker
  unavailability only; it does not establish an interactive bottleneck.
- If stable evidence implicates async scheduling, compare the minimal
  Tokio 1.54.1 unstable histogram probe with the selected-future
  `tokio-metrics` probe in an isolated build. Record the compiler/platform
  restrictions and instrumentation overhead; do not carry experimental flags
  into production defaults.
- If blocking-pool wait is implicated, measure `spawn_blocking` submission to
  closure start directly and compare it with unstable blocking-pool indicators.
- Add OS runnable-delay evidence and physical terminal-paint measurement only
  where the target platform exposes those boundaries.
