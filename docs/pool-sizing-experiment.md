# Pool admission sizing experiment (THE-655)

## Question and outcome

Does saturated background work delay interactive hydration in the host's Tokio
topology? If it does, is the cause the admission cap, the pool size, the worker
count or the keep-alive, and which change fixes it at an acceptable cost?

**Outcome:** in this harness the interactive delay is **queueing in Tokio's
blocking pool**. It is not Git/disk service time and not OS scheduling. The
cause is a sizing relation, not any single constant: the background admission
cap (`sched::BG_PERMITS = 8`) equals the client runtime's blocking pool
(`CLIENT_RUNTIME_MAX_BLOCKING_THREADS = 8`). Admitted background closures can
therefore hold every blocking thread, and a direct `spawn_blocking` hydration
waits behind them in Tokio's FIFO blocking queue. Any configuration that leaves
blocking threads background work cannot reach removes the delay. Worker count
and keep-alive do not affect it.

**No default is changed here.** The evidence comes from a synthetic model of
the topology on one Linux VM, so it justifies a follow-up change scoped
separately, checked on the real host with the THE-644 release contention
harness. It does not justify bundling a default change into this experiment
(see [Decision](#decision)).

## Source facts (revalidated)

The issue text cites 8 workers, 32 blocking threads and a 3-second keep-alive.
The current source differs:

| Fact                            | Value                                                                                               | Source                                                                  |
| ------------------------------- | --------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------- |
| Client runtime async workers    | 4                                                                                                   | `crates/thegn-host/src/main.rs` (`CLIENT_RUNTIME_WORKER_THREADS`)       |
| Client runtime blocking threads | 8                                                                                                   | `crates/thegn-host/src/main.rs` (`CLIENT_RUNTIME_MAX_BLOCKING_THREADS`) |
| Blocking keep-alive             | 45 s                                                                                                | `crates/thegn-host/src/main.rs`, production runtime builder             |
| Thread budget invariant         | workers + blocking ≤ 12 (compile-time assert, unit test and `test/client-runtime-builder-guard.py`) | `crates/thegn-host/src/main.rs`                                         |
| Background admission            | 8 permits, `try_acquire`, refused at capacity, queued and running closures both hold a permit       | `crates/thegn-host/src/sched.rs`                                        |
| Interactive model hydration     | direct `task::spawn_blocking`, outside the permit budget                                            | `crates/thegn-host/src/hydrate.rs` (`spawn_model_hydration`)            |
| Glyph scans                     | separate native pool, cap `clamp(parallelism / 2, 1, 2)`                                            | `crates/thegn-host/src/scan_pool.rs`                                    |

The matrix includes the issue's cited values as configuration `w8b32`.

## Method

The harness `crates/thegn-host/examples/pool_admission_matrix.rs` rebuilds the
topology with configurable sizes. It does not drive the host itself. Git and disk
latency are replaced by fixed blocking sleeps and CPU work by fixed iteration
counts, so every run sees identical input and service time is known.

- **Interactive arrivals:** an event-loop thread submits one hydration every
  40 ms ±25% (deterministic jitter) with a direct `spawn_blocking`. Each one
  runs a 1.5M-iteration CPU loop plus a 10 ms blocking wait and sends its result
  to a sink thread that timestamps arrival.
- **Refresh bursts:** every 200 ms, 10 replaceable submissions through a
  `try_acquire` cap. Three in five are 500 ms blocking waits (network or `gh`
  style). Two in five submit 8 × 20M-iteration glyph scans to the native scan
  pool and block until they finish.
- **Other direct blocking work:** every 50 ms, one 30 ms blocking wait outside
  the cap.
- **Phases:** a cold phase on a fresh runtime, a 4 s idle gap (longer than the
  3 s keep-alive, shorter than 45 s), then a warm phase with the same workload.
  Each phase lasts 3 s and admitted work drains before counters are read.

Each interactive request records:

- submission-to-start (**queue**);
- start-to-end (**exec**, the modelled Git/disk plus CPU service time);
- submission-to-sink (**sink**, the input-to-sink proxy);
- the thread's own scheduler run delay during execution (`schedstat` field 2,
  the **OS delay**);
- how many blocking threads background or direct work occupied at submission
  (**saturated at submit** when that equals the pool size).

Each phase records:

- completed background and direct work, and refusals;
- peak process thread count and runtime thread starts (the churn measure);
- process CPU;
- RSS high-water mark.

| Config  | Workers     | Blocking | Bg permits | Keep-alive | Note                                                               |
| ------- | ----------- | -------- | ---------- | ---------- | ------------------------------------------------------------------ |
| `cur`   | 4           | 8        | 8          | 45 s       | production                                                         |
| `bg6`   | 4           | 8        | 6          | 45 s       | two blocking threads background work cannot reach                  |
| `b16`   | 4           | 16       | 8          | 45 s       | headroom from more blocking threads                                |
| `ka3`   | 4           | 8        | 8          | 3 s        | keep-alive only                                                    |
| `w8b32` | 8           | 32       | 8          | 3 s        | the issue's cited values                                           |
| `wpar`  | parallelism | 8        | 8          | 45 s       | adaptive worker count                                              |
| `lane`  | 4           | 8        | 8          | 45 s       | interactive on one dedicated thread (proxy for a separate runtime) |

CPU allocations were 1, 2 and 4 CPUs via `taskset` (the small, medium and larger
machine proxies). There were 5 repetitions. The configuration order rotates each
repetition, and runs with the same repetition index are paired across
configurations. This gives 7 × 3 × 5 = 105 processes, 210 phase records and
16,590 interactive samples, or 395 samples per cell per phase.

Reproduce:

```sh
scripts/perf/pool-admission-matrix.sh docs/pool-sizing-evidence/linux-2026-12-21 5
python3 scripts/perf/pool_admission_report.py docs/pool-sizing-evidence/linux-2026-12-21
```

Raw evidence is in [`docs/pool-sizing-evidence/linux-2026-12-21/`](pool-sizing-evidence/linux-2026-12-21/):

- `manifest.json`: machine, commit, toolchain, configs, workload;
- `runs.jsonl`: one summary line per process phase, with per-run distributions
  and resource counters;
- `samples.csv`: one row per interactive request.

The run used a release build at `36214796e0` (clean tree), rustc 1.100.1, on a
4-vCPU Intel Xeon VM at 2.30 GHz with 16 GB of memory and Linux 6.18.

## Results

Times are in milliseconds, using nearest-rank percentiles over the pooled
samples of 5 repetitions. Resource columns are medians across repetitions.

### cold phase

| CPUs | config | n   | queue p50/p95/p99 | exec p50/p95 | sink p50/p95/p99 | sat. at submit | queue p95 sat / free | exec OS delay p95 | bg done | bg refused | direct done | threads peak | thread starts | CPU ms | RSS HWM MiB |
| ---- | ------ | --- | ----------------- | ------------ | ---------------- | -------------- | -------------------- | ----------------- | ------- | ---------- | ----------- | ------------ | ------------- | ------ | ----------- |
| 1    | cur    | 395 | 56.1/186.8/200.6  | 12.0/16.4    | 68.3/201.8/215.6 | 57%            | 192.1 / 182.4        | 4.6               | 46      | 104        | 60          | 18           | 12            | 3250   | 3.3         |
| 1    | bg6    | 395 | 0.0/0.0/1.0       | 11.9/15.5    | 11.9/15.5/16.7   | 0%             | - / 0.0              | 3.7               | 38      | 112        | 60          | 18           | 12            | 2600   | 3.3         |
| 1    | b16    | 395 | 0.0/0.0/2.6       | 11.8/15.4    | 11.9/15.5/16.5   | 0%             | - / 0.0              | 3.6               | 46      | 104        | 60          | 20           | 14            | 3300   | 3.3         |
| 1    | ka3    | 395 | 53.9/184.4/198.1  | 12.0/15.8    | 66.9/198.8/211.4 | 58%            | 186.1 / 182.3        | 4.1               | 47      | 103        | 60          | 18           | 12            | 3270   | 3.3         |
| 1    | w8b32  | 395 | 0.0/0.1/1.0       | 11.9/15.4    | 12.0/15.5/16.3   | 0%             | - / 0.1              | 3.4               | 46      | 104        | 60          | 24           | 18            | 3290   | 3.4         |
| 1    | wpar   | 395 | 53.0/190.5/215.3  | 12.0/16.3    | 65.7/205.7/229.4 | 57%            | 197.6 / 163.8        | 4.4               | 45      | 105        | 60          | 15           | 9             | 3290   | 3.3         |
| 1    | lane   | 395 | 0.0/0.0/0.1       | 12.1/15.6    | 12.1/15.7/16.9   | 69%            | 0.0 / 0.0            | 3.7               | 45      | 105        | 60          | 19           | 12            | 3320   | 3.3         |
| 2    | cur    | 395 | 58.6/159.8/186.5  | 11.8/12.5    | 70.8/171.6/198.3 | 59%            | 164.5 / 147.8        | 0.1               | 48      | 102        | 60          | 18           | 8             | 3230   | 3.3         |
| 2    | bg6    | 395 | 0.0/0.1/0.9       | 11.8/12.4    | 11.9/12.8/15.1   | 0%             | - / 0.1              | 0.1               | 38      | 112        | 60          | 18           | 9             | 2600   | 3.3         |
| 2    | b16    | 395 | 0.0/0.1/0.6       | 11.8/12.4    | 11.8/12.5/14.1   | 0%             | - / 0.1              | 0.1               | 48      | 102        | 60          | 20           | 12            | 3290   | 3.3         |
| 2    | ka3    | 395 | 51.1/169.7/186.4  | 11.8/12.5    | 62.8/181.4/198.2 | 60%            | 170.2 / 165.1        | 0.1               | 48      | 102        | 60          | 18           | 9             | 3260   | 3.3         |
| 2    | w8b32  | 395 | 0.0/0.1/0.6       | 11.8/12.5    | 11.9/12.6/14.6   | 0%             | - / 0.1              | 0.1               | 48      | 102        | 60          | 24           | 11            | 3290   | 3.4         |
| 2    | wpar   | 395 | 57.2/164.0/184.1  | 11.8/12.9    | 69.4/175.8/196.0 | 57%            | 168.9 / 146.5        | 0.1               | 48      | 102        | 60          | 16           | 9             | 3240   | 3.3         |
| 2    | lane   | 395 | 0.0/0.0/0.2       | 11.8/12.4    | 11.8/12.6/14.9   | 71%            | 0.0 / 0.1            | 0.1               | 48      | 102        | 60          | 19           | 9             | 3250   | 3.3         |
| 4    | cur    | 395 | 44.9/101.2/132.2  | 11.8/12.5    | 56.8/113.1/144.2 | 59%            | 109.1 / 83.9         | 0.0               | 57      | 93         | 60          | 19           | 9             | 3940   | 3.3         |
| 4    | bg6    | 395 | 0.1/0.2/1.0       | 11.8/12.6    | 12.0/13.0/14.2   | 0%             | - / 0.2              | 0.0               | 42      | 108        | 60          | 19           | 8             | 2940   | 3.3         |
| 4    | b16    | 395 | 0.1/0.1/0.9       | 11.8/12.5    | 11.9/12.8/14.8   | 0%             | - / 0.1              | 0.0               | 57      | 93         | 60          | 21           | 11            | 3980   | 3.3         |
| 4    | ka3    | 395 | 46.1/103.9/126.6  | 11.8/12.5    | 58.8/116.5/138.7 | 58%            | 109.8 / 84.5         | 0.0               | 56      | 94         | 60          | 19           | 10            | 3970   | 3.3         |
| 4    | w8b32  | 395 | 0.1/0.2/3.6       | 11.8/12.8    | 12.0/13.7/16.2   | 0%             | - / 0.2              | 0.0               | 57      | 93         | 60          | 25           | 10            | 3980   | 3.4         |
| 4    | wpar   | 395 | 43.3/96.7/116.2   | 11.8/12.2    | 55.0/108.4/128.1 | 58%            | 100.6 / 79.7         | 0.0               | 57      | 93         | 60          | 19           | 10            | 3970   | 3.3         |
| 4    | lane   | 395 | 0.1/0.2/0.6       | 11.8/13.0    | 12.0/13.1/15.4   | 67%            | 0.1 / 0.2            | 0.0               | 57      | 93         | 60          | 20           | 8             | 3960   | 3.3         |

### warm phase

| CPUs | config | n   | queue p50/p95/p99 | exec p50/p95 | sink p50/p95/p99 | sat. at submit | queue p95 sat / free | exec OS delay p95 | bg done | bg refused | direct done | threads peak | thread starts | CPU ms | RSS HWM MiB |
| ---- | ------ | --- | ----------------- | ------------ | ---------------- | -------------- | -------------------- | ----------------- | ------- | ---------- | ----------- | ------------ | ------------- | ------ | ----------- |
| 1    | cur    | 395 | 54.8/182.0/193.3  | 12.1/15.7    | 67.4/196.0/208.1 | 60%            | 186.2 / 156.9        | 3.9               | 45      | 105        | 60          | 18           | 0             | 3310   | 3.3         |
| 1    | bg6    | 395 | 0.0/0.0/2.7       | 11.9/15.9    | 12.0/16.0/17.2   | 0%             | - / 0.0              | 4.0               | 38      | 112        | 60          | 18           | 0             | 2620   | 3.3         |
| 1    | b16    | 395 | 0.0/0.0/2.0       | 11.9/15.7    | 11.9/15.8/16.9   | 0%             | - / 0.0              | 4.0               | 47      | 103        | 60          | 20           | 0             | 3270   | 3.3         |
| 1    | ka3    | 395 | 53.1/194.5/208.4  | 12.3/15.9    | 65.6/208.3/222.9 | 57%            | 199.0 / 184.7        | 4.1               | 45      | 105        | 60          | 18           | 8             | 3300   | 3.3         |
| 1    | w8b32  | 395 | 0.0/0.0/3.0       | 11.9/15.8    | 11.9/16.0/16.9   | 0%             | - / 0.0              | 3.8               | 46      | 104        | 60          | 24           | 10            | 3280   | 3.4         |
| 1    | wpar   | 395 | 49.8/184.4/205.0  | 12.0/15.9    | 62.4/199.2/219.3 | 54%            | 188.0 / 158.4        | 4.0               | 46      | 104        | 60          | 15           | 0             | 3280   | 3.3         |
| 1    | lane   | 395 | 0.0/0.0/0.1       | 11.9/15.6    | 11.9/15.8/17.0   | 69%            | 0.0 / 0.0            | 3.9               | 46      | 104        | 60          | 19           | 0             | 3310   | 3.3         |
| 2    | cur    | 395 | 57.0/176.8/188.9  | 11.8/13.0    | 68.8/188.6/203.3 | 58%            | 180.8 / 149.8        | 0.1               | 48      | 102        | 60          | 18           | 0             | 3240   | 3.3         |
| 2    | bg6    | 395 | 0.0/0.1/0.2       | 11.8/12.5    | 11.9/12.7/15.0   | 0%             | - / 0.1              | 0.1               | 38      | 112        | 60          | 18           | 0             | 2610   | 3.4         |
| 2    | b16    | 395 | 0.0/0.1/0.3       | 11.8/12.7    | 11.9/12.9/15.4   | 0%             | - / 0.1              | 0.1               | 48      | 102        | 60          | 20           | 0             | 3270   | 3.4         |
| 2    | ka3    | 395 | 56.2/177.9/190.0  | 11.8/13.0    | 68.2/189.6/201.9 | 59%            | 179.8 / 143.4        | 0.1               | 48      | 102        | 60          | 18           | 8             | 3280   | 3.4         |
| 2    | w8b32  | 395 | 0.0/0.1/0.2       | 11.8/12.5    | 11.9/12.6/13.9   | 0%             | - / 0.1              | 0.1               | 48      | 102        | 60          | 24           | 10            | 3330   | 3.5         |
| 2    | wpar   | 395 | 52.1/179.2/193.7  | 11.8/12.7    | 63.9/191.2/205.9 | 58%            | 184.3 / 124.3        | 0.1               | 48      | 102        | 60          | 16           | 0             | 3290   | 3.3         |
| 2    | lane   | 395 | 0.0/0.1/0.4       | 11.8/12.9    | 11.8/12.9/14.2   | 71%            | 0.0 / 0.2            | 0.1               | 48      | 102        | 60          | 19           | 0             | 3290   | 3.3         |
| 4    | cur    | 395 | 46.8/104.2/125.5  | 11.8/12.4    | 59.0/116.1/139.7 | 58%            | 104.5 / 84.2         | 0.0               | 56      | 94         | 60          | 19           | 0             | 3980   | 3.3         |
| 4    | bg6    | 395 | 0.1/0.2/0.9       | 11.8/13.2    | 12.0/13.4/14.7   | 0%             | - / 0.2              | 0.0               | 42      | 108        | 60          | 19           | 0             | 2960   | 3.3         |
| 4    | b16    | 395 | 0.1/0.2/1.4       | 11.8/12.4    | 11.9/12.7/15.3   | 0%             | - / 0.2              | 0.0               | 57      | 93         | 60          | 21           | 0             | 3990   | 3.4         |
| 4    | ka3    | 395 | 45.1/104.3/128.3  | 11.8/12.9    | 57.0/116.4/140.3 | 58%            | 107.2 / 78.6         | 0.0               | 56      | 94         | 60          | 19           | 8             | 3970   | 3.4         |
| 4    | w8b32  | 395 | 0.1/0.2/1.0       | 11.8/12.4    | 12.0/12.7/15.7   | 0%             | - / 0.2              | 0.0               | 57      | 93         | 60          | 25           | 10            | 3970   | 3.5         |
| 4    | wpar   | 395 | 42.8/101.3/117.5  | 11.8/12.4    | 55.3/113.2/129.5 | 58%            | 106.5 / 79.4         | 0.0               | 56      | 94         | 60          | 19           | 0             | 3980   | 3.4         |
| 4    | lane   | 395 | 0.1/0.2/1.7       | 11.8/12.7    | 12.0/13.2/14.4   | 68%            | 0.1 / 0.2            | 0.0               | 57      | 93         | 60          | 20           | 0             | 4000   | 3.4         |

### Paired sink p95 versus `cur` (same CPU set, phase and repetition)

| CPUs | phase | config | median paired delta ms | reps better / total |
| ---- | ----- | ------ | ---------------------- | ------------------- |
| 1    | cold  | bg6    | -187.9                 | 5 / 5               |
| 1    | cold  | b16    | -188.2                 | 5 / 5               |
| 1    | cold  | ka3    | -2.5                   | 4 / 5               |
| 1    | cold  | w8b32  | -187.7                 | 5 / 5               |
| 1    | cold  | wpar   | 4.0                    | 1 / 5               |
| 1    | cold  | lane   | -188.3                 | 5 / 5               |
| 1    | warm  | bg6    | -180.8                 | 5 / 5               |
| 1    | warm  | b16    | -180.4                 | 5 / 5               |
| 1    | warm  | ka3    | 8.7                    | 1 / 5               |
| 1    | warm  | w8b32  | -180.1                 | 5 / 5               |
| 1    | warm  | wpar   | 7.6                    | 2 / 5               |
| 1    | warm  | lane   | -180.0                 | 5 / 5               |
| 2    | cold  | bg6    | -156.9                 | 5 / 5               |
| 2    | cold  | b16    | -157.0                 | 5 / 5               |
| 2    | cold  | ka3    | 16.3                   | 2 / 5               |
| 2    | cold  | w8b32  | -157.1                 | 5 / 5               |
| 2    | cold  | wpar   | 15.2                   | 2 / 5               |
| 2    | cold  | lane   | -156.9                 | 5 / 5               |
| 2    | warm  | bg6    | -176.0                 | 5 / 5               |
| 2    | warm  | b16    | -176.3                 | 5 / 5               |
| 2    | warm  | ka3    | -3.3                   | 3 / 5               |
| 2    | warm  | w8b32  | -176.5                 | 5 / 5               |
| 2    | warm  | wpar   | -2.0                   | 3 / 5               |
| 2    | warm  | lane   | -175.5                 | 5 / 5               |
| 4    | cold  | bg6    | -96.4                  | 5 / 5               |
| 4    | cold  | b16    | -96.5                  | 5 / 5               |
| 4    | cold  | ka3    | 6.6                    | 2 / 5               |
| 4    | cold  | w8b32  | -95.7                  | 5 / 5               |
| 4    | cold  | wpar   | -0.3                   | 3 / 5               |
| 4    | cold  | lane   | -95.9                  | 5 / 5               |
| 4    | warm  | bg6    | -110.5                 | 5 / 5               |
| 4    | warm  | b16    | -109.4                 | 5 / 5               |
| 4    | warm  | ka3    | -6.6                   | 4 / 5               |
| 4    | warm  | w8b32  | -109.6                 | 5 / 5               |
| 4    | warm  | wpar   | -8.8                   | 5 / 5               |
| 4    | warm  | lane   | -110.1                 | 5 / 5               |

## Analysis

**Queue delay, not service or OS scheduling.** With the production sizing,
interactive sink p95 reaches 113–202 ms depending on CPU allocation. Exec p50
stays at 11.8–12.1 ms in every configuration, and the sink tail tracks the queue
tail almost exactly (sink ≈ queue + exec). The thread's own scheduler run delay
during execution is under 0.1 ms p95 with 2 or 4 CPUs and about 3–5 ms p95 with
1 CPU, the same in every configuration. Modelled Git/disk time is therefore
constant, OS scheduling adds a few milliseconds only on one CPU, and the
remaining 90–190 ms is waiting for a blocking thread.

Requests that saw a free pool at submission also queue in `cur` (free p95
84–182 ms). The occupancy counter sees only closures that have started. Admitted
background closures that are still queued sit ahead of the interactive request
in Tokio's FIFO blocking queue, and they take every thread that frees up. So the
cap bounds background concurrency but does not protect interactive admission
while it equals the pool size.

**Headroom removes the delay.** `bg6`, `b16`, `w8b32` and `lane` all bring
interactive queue p95 to 0.2 ms or less and sink p95 to 12.5–16 ms. Each is
better than `cur` in 5 of 5 paired repetitions in every CPU allocation and
phase, by a median of 96–188 ms.

**Worker count and keep-alive are not causes.** `wpar` (1, 2 or 4 async
workers) and `ka3` stay within a few milliseconds of `cur` with no consistent
direction. Async workers do not run blocking closures. Keep-alive changes only
whether the warm phase must re-create threads: `ka3` and `w8b32` start 8–10
runtime threads in the warm phase, against 0 for 45 s keep-alive, with no
latency benefit in exchange. The 45 s keep-alive is justified for churn, and the
issue's 3 s value would add churn.

**Costs.**

- `bg6` costs background throughput under saturation: 17–26% fewer background
  completions (38 against 46 on 1 CPU, 42 against 57 on 4 CPUs) and
  correspondingly less CPU. The refused work is replaceable and its
  periodic or event triggers retry it, but it does land later under sustained
  saturation.
- `b16` keeps background throughput identical, with a peak of 2 more threads in
  this workload and up to 8 more in the worst case. It breaks the 12-thread
  budget the source asserts.
- `w8b32` adds 6 threads at peak and keep-alive churn.
- `lane` adds one long-lived thread and keeps throughput, but it is a runtime
  topology change.

RSS high-water stayed at 3.3–3.5 MiB in every cell. The harness allocates
almost nothing per job, so it cannot show the per-thread glibc arena cost the
45 s keep-alive comment cites. More blocking threads must be assumed to cost
arena RSS in the real host until that is measured there.

**More threads do not increase throughput here.** With 1 or 2 CPUs, `b16` and
`w8b32` completed the same background work as `cur`. The background bound is
the permit cap and the 2-thread scan pool, not the blocking pool size.

## Separate runtimes and CPU affinity

A dedicated interactive runtime or lane (`lane`) removes the measured cause,
because interactive work stops sharing a FIFO queue with admitted background
work. A reservation inside the existing pool (`bg6`) removes it too, with no new
thread, runtime or scheduling primitive. A separate runtime is therefore not
required to address this cause.

CPU affinity or pinning would not help. The delay is a thread-availability
queue, not CPU contention: it appears with 4 CPUs mostly idle, and exec time and
scheduler run delay are unchanged across configurations. Pinning cannot create
a free blocking thread. A priority-aware queue would work but is unnecessary:
admission is already non-blocking, so reserving pool capacity is enough to give
interactive work a thread. Busy spinning stays outside the idle contract.

## Decision

1. **The current cap is not sufficient** for this saturated mix, because
   `BG_PERMITS == CLIENT_RUNTIME_MAX_BLOCKING_THREADS` lets background work fill
   the whole pool. Keep the 4 async workers and the 45 s keep-alive. Adaptive
   worker sizing has no measured benefit.
2. **Recommended follow-up (separate implementation issue, not done here):**
   keep the background cap strictly below the blocking pool, with at least two
   threads reserved. Enforce it the way the thread budget is enforced today (a
   compile-time assertion beside `CLIENT_RUNTIME_MAX_BLOCKING_THREADS`). The
   preferred candidate is `BG_PERMITS = 6` with 8 blocking threads (`bg6`). It
   keeps the 12-thread budget and the idle profile, and it trades 17–26%
   saturated background throughput for removing a 100–190 ms p95 interactive
   queue. `b16` is the alternative if background throughput matters more than
   the thread budget.
3. **Before that change lands,** reproduce the effect on the real host with the
   THE-644 release contention harness and the THE-646 admission counters:
   interactive input-to-sink p95/p99, background completions, thread peak and
   RSS, on Linux and native macOS. A host measurement that shows no queueing
   would make "keep current defaults" the outcome.
4. No priority runtime, CPU pinning or priority queue is warranted by this
   evidence.

## Limitations

- This is a synthetic model of the topology: sleeps stand in for Git, `gh` and
  disk, and fixed loops stand in for CPU. Real background closures vary in
  length, and real hydration is gated to one in flight per generation.
- There is one VM. The 1- and 2-CPU cases are `taskset` allocations on the same
  host (shared caches, no cgroup quota), not separate machines. macOS was not
  measured, and its QoS classes may change OS delay but not pool queueing.
- The occupancy-at-submit split counts started closures only, so it understates
  saturation while background closures are queued.
- RSS and allocator effects are not representative (see Costs).
