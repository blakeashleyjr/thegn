# Pool admission sizing experiment (THE-655)

## Question and current decision

This issue measures whether background blocking work delays interactive hydration
and whether pool sizing or a separate lane addresses the measured cause. The
harness models the host topology, but it does not execute host async tasks or
production scan scheduling.

**No runtime or default change is supported by this evidence.** The checked-in
raw records were produced by the earlier harness revision and are no longer
valid paired evidence: offered background job classes depended on admission,
and the report did not separate scheduled arrival delay from submit-to-start or
count all blocking occupancy. Treat the earlier latency and throughput tables as
historical only. The corrected harness needs a release rebuild and a fresh matrix
before any sizing conclusion can be made. Those commands were not run in this
lane because its host explicitly forbids build and test workloads.

`bg6` remains a candidate for further measurement. It only reduces background
permit holders; it does not reserve threads against uncapped direct
`spawn_blocking` jobs. No claim is made that two free threads suffice under
direct blocking saturation.

## Source facts

The production runtime currently uses 4 async workers, 8 blocking threads and a
45-second blocking keep-alive (`crates/thegn-host/src/main.rs`). Background
admission uses 8 permits and refuses immediately at capacity
(`crates/thegn-host/src/sched.rs`). Interactive hydration uses direct
`spawn_blocking` (`crates/thegn-host/src/hydrate.rs`). Glyph scans use a separate
native pool whose cap is `clamp(parallelism / 2, 1, 2)` and whose production
workers exit on drain and prioritize active-worktree scans
(`crates/thegn-host/src/scan_pool.rs`).

## Corrected measurement model

The harness uses fixed attempt indices and arrival times for each background
burst and direct job. The I/O or scan class is selected from the attempt index
before admission, so refused attempts do not change later offered classes. Each
run records offered, refused and completed I/O and scan work, and offered and
completed direct work.

Interactive samples record scheduled-arrival-to-submit, submit-to-start,
start-to-end, and submit-to-sink. Submit-to-start includes both pool queueing and
any OS delay before the closure begins; this harness cannot divide those two
components. The scheduler counter covers runnable delay only after the closure
has started, so it does not establish a pure blocking-pool wait duration. Active
blocking work includes interactive, background and direct blocking closures.
The `lane` configuration excludes dedicated-lane work from blocking-pool
occupancy. The report also records queued work at each interactive submission.

Runtime thread starts are reported cumulatively because Tokio workers start
lazily and a phase-local difference would depend on startup scheduling. RSS
includes phase-local sampled `VmRSS` peak and end values; `VmHWM` is named as a
cumulative process high-water mark. These sampled peaks can miss short-lived
changes. No allocation-heavy idle-gap comparison was run, so allocator retention
and keep-alive tradeoffs remain unresolved.

The scan pool in this model is persistent and FIFO. Production workers exit
when drained and prioritize active-worktree scans. At one and two CPUs the
model's scan pool cap is one. The model submits no async workload to Tokio
workers, so it cannot evaluate worker sizing for host async tasks. The matrix
also does not include a direct-saturation case, so it cannot establish headroom
under uncapped blocking contention.

## Reproduction

After rebuilding the harness, run:

```sh
scripts/perf/pool-admission-matrix.sh docs/pool-sizing-evidence/linux-YYYY-MM-DD 5
python3 scripts/perf/pool_admission_report.py docs/pool-sizing-evidence/linux-YYYY-MM-DD
```

The driver captures source revision and dirty status before the build. The
manifest records repetitions, CPU sets, workload and configuration. Run the
matrix on representative constrained allocations and on a real host before
recommending defaults. A same-machine `taskset` sweep is not equivalent to
separate machines or cgroup quotas.

The checked-in directory
[`docs/pool-sizing-evidence/linux-2026-12-21/`](pool-sizing-evidence/linux-2026-12-21/)
contains the earlier 5-repetition run. Its 210 phase records and 16,590
interactive samples are retained as historical data only; its manifest source
revision is `36214796e074afc7638f0d63474c20b067eaac2b`. Do not use it to support a
sizing decision or claim that it matches the corrected input.

## Decision limits and follow-up

The earlier data suggested that reducing background permits or isolating
interactive work can reduce submit-to-start delay in this synthetic mix. The
fixed-input corrections invalidate its paired comparisons, so that observation
is a hypothesis to retest. Even after retesting, results will apply only to the
synthetic blocking mix. Direct jobs can consume all blocking threads, and a
real-host contention run is needed to determine whether a reservation helps
interactive hydration in production.

Worker-count comparisons cannot settle async worker sizing without representative
async load. FIFO scan behavior and persistent scan workers differ from
production. Keep-alive and allocator costs need a bounded allocation and idle-gap
comparison. The recommendation remains unresolved pending refreshed paired
evidence and the existing conditional real-host follow-up with THE-644 and
THE-646. A separate runtime or CPU affinity should be considered only if those
measurements identify a cause that they can address; this lane makes no such
recommendation.
