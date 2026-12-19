# Performance results

Measured numbers only. Nothing here is a target; targets live in
[performance-benchmark-protocol.md](performance-benchmark-protocol.md). Each
section records the machine, versions and command, so a number can be reproduced
or discarded.

## gix native diff vs Git CLI (THE-673)

### Method

Run `just bench-git-diff` on an otherwise idle machine. The Criterion group uses
a hermetic temporary repository with 2,000 tracked text files and 1,000 modified
files. It checks parity before timing and measures:

| Operation                              | gix/native route                                                | Git CLI route             |
| -------------------------------------- | --------------------------------------------------------------- | ------------------------- |
| Worktree status and dirty-file count   | `GixGit::dirty_and_count`                                       | `CliGit::dirty_and_count` |
| Inline file preview, one modified file | The API currently delegates to the CLI, so no gix timing exists | `CliGit::diff_hunks`      |
| Per-file numstat rows against `HEAD`   | `GixGit::diff_files`                                            | `CliGit::diff_files`      |

The benchmark hides `git` from `PATH` during native status and numstat checks
and samples, so an unexpected native fallback fails instead of being timed as
gix. Numstat is explicitly a warm gix measurement: the parity check primes the
stat-keyed native diff memo before Criterion samples. CLI calls still spawn git
for each iteration. File previews are measured as a CLI baseline because
`diff_hunks` is CLI-backed even when called on `GixGit`; it is not evidence of
native file-preview performance.

Reproduction command:

```sh
cargo bench -p thegn-svc --bench git_hot -- diff_operations \
  --sample-size 20 --measurement-time 5 --warm-up-time 2
```

### Results

No timing results are available yet. The Mac build bridge could not resolve its
configured build host (`the Mac build host`: temporary DNS failure) after the local SSH
configuration was isolated in a private temporary directory. The bridge failed
before shipping the worktree, so the benchmark did not run. Do not infer timings
from this attempt. Rerun the command above through the Mac bridge and add the
host CPU, OS, toolchain, commit, and Criterion output here.

### Recommendation

Keep the current gix native status and numstat paths for now, and keep the Git
CLI fallback. The parity assertions and benchmark make the comparison
reproducible, but a measurement on the target host is still needed before making
a performance claim or considering dependency changes.

## thegn vs tmux vs zellij (THE-2661)

Command: `just perf-compare` (harness in `test/perf/compare/`). Run it on each OS
you intend to claim, in the same terminal, with the machine otherwise idle, then
paste the table and the manifest facts below.

What the columns mean:

- **startup ms**: median over 10 runs after 2 warmups. tmux and zellij: process
  spawn → the pane's `READY` marker visible in the client PTY. thegn: process
  spawn → exit after its first frame (`THEGN_BENCH_FIRST_FRAME_EXIT=1`), the same
  boundary `just bench` uses. These are different boundaries; do not present the
  columns as identical.
- **cat-100MB s / yes 5e7 s**: wall time in one pane from releasing the workload
  to the `DONE` marker appearing in the client PTY. Multiplexers render screen
  state, so this includes their rendering cost.
- **idle %CPU / RSS MB**: summed over the multiplexer processes only (client +
  server, plus the thegn daemon), after a 60 s settle, over a 30 s window, with 1
  and 8 panes. Pane workloads are excluded. RSS is summed per process, so shared
  pages are counted once per process.

Tools run with defaults in an isolated HOME/XDG tree, `TERM=xterm-256color`, a
120×40 PTY, and an identical pane shell (`pane-shell.sh`). Versions are pinned in
`test/perf/compare/pins.json`; the harness refuses a different version unless run
with `--allow-version-drift`, and refuses to skip a missing tool.

No results are recorded yet: the harness was added without a run on the target
machines. Add one subsection per run (date, OS, CPU, terminal, git sha, tool
versions, table) below this line.

## Published release claim runs (THE-2660 / THE-2617)

Run `test/perf/claim-run.sh BINARY OUTDIR` with an already-built release binary
from a published archive. The script does not build the binary. It measures
cold and warm first-frame launch with 30 Hyperfine runs each, idle cores and
host/daemon RSS at 1, 8 and 32 worktrees, and switch/input latency under the
`perf-flood` workload. It writes the Hyperfine exports, harness JSON and logs,
`manifest.json`, and a paste-ready `summary.md` into `OUTDIR`. Keep every run;
do not select only the fastest result.

Histogram latency values are lower bucket edges, not exact elapsed times. The
flood summary reports the worst per-rollup p50/p95/p99 and the total observed
sample counts. A percentile with fewer than 100 samples is reported as
**insufficient samples**. Do not use a bucket edge as a precise microsecond
measurement or compare it as exact time.

## Run 2026-11-30: v0.1.0-alpha.150 published binaries (THE-2660 / THE-2617)

Binaries are the published release assets, not local builds; archive checksums
match `thegn-v0.1.0-alpha.150-release.json`. The release was still a draft when
measured. The release commit is `b88bde2bb8ff32347d4804dadbb53836438cd7d1`. The
harness scripts came from checkout `7e91e4a26d` plus the harness fixes in the
commit that added this section (see "Harness changes"). Raw JSON, logs and exit
codes for every run are in `test/perf/results/alpha.150/` (`results.json` is
the aggregate; each stage file is kept as the harness wrote it).

### Manifest

| Field              | Linux x86_64                                                  | macOS arm64 (build host)                                      |
| ------------------ | ------------------------------------------------------------- | ------------------------------------------------------------- |
| Archive            | `x86_64-unknown-linux-gnu.tar.gz`                             | `aarch64-apple-darwin.tar.gz`                                 |
| CPU                | AMD Ryzen AI 9 HX 370, 24 logical CPUs                        | Apple M5 Pro, 18 cores                                        |
| RAM                | 93 GiB                                                        | 48 GiB                                                        |
| OS / kernel        | NixOS 26.11, Linux 7.2.15                                     | macOS 26.5.1                                                  |
| Terminal           | `script(1)` pty, no terminal emulator                         | `script(1)` pty, no terminal emulator                         |
| Geometry           | 200x50 (idle, soak, flood); launch uses `script` default size | 200x50 (idle, soak, flood); launch uses `script` default size |
| Worktree count     | launch: 0 seeded; idle/soak: 1, 8, 32; flood: 8 and 32        | same                                                          |
| Cache state        | cold: fresh `XDG_STATE_HOME` per run; warm: reused            | same                                                          |
| Machine load       | shared workstation, load average 10 to 17 throughout          | quiet at start (1.7); flood runs raise it to about 22         |
| Launch samples     | 30 + 30 (3 warmups), hyperfine 2.0.0                          | 30 + 30 (3 warmups), hyperfine 2.0.0                          |
| Idle / soak window | 8 s idle window; 60 s soak-daemon window                      | same                                                          |
| Flood              | `seq` mode, 3 flooders, 30 switches, 6 quiet markers          | same                                                          |

The Linux machine was not quiet: it is a shared workstation and the load average
stayed above 10 for the whole run. Treat Linux latency and CPU figures as
pessimistic and noisy. The macOS host was quiet until the flood runs started.

### Launch to first frame (`THEGN_BENCH_FIRST_FRAME_EXIT=1`)

| Platform     | State | n   | mean ± σ        | median   | min / max        |
| ------------ | ----- | --- | --------------- | -------- | ---------------- |
| Linux x86_64 | cold  | 30  | 361.2 ± 27.0 ms | 365.0 ms | 315.7 / 416.7 ms |
| Linux x86_64 | warm  | 30  | 167.6 ± 18.7 ms | 167.5 ms | 140.8 / 207.8 ms |
| macOS arm64  | cold  | 30  | 93.1 ± 4.8 ms   | 94.4 ms  | 84.5 / 100.4 ms  |
| macOS arm64  | warm  | 30  | 60.3 ± 2.5 ms   | 59.9 ms  | 55.5 / 64.3 ms   |

An earlier aborted Linux attempt (same binary, same stage, 30 runs) measured cold
329.4 ± 48.7 ms (`linux-x86_64-aborted-run0/launch-cold.log`). The Mac aborted
attempt measured cold 94.5 ± 5.9 ms. Cold on Linux is the slowest figure here
and is dominated by the loaded machine plus first-run state creation; it is not
below the 300 ms launch target in `DEVELOPMENT.md`.

### Idle CPU (cores) and host RSS, `idle` scenario (no daemon, `THEGN_NO_DAEMON=1`)

| Platform     | Worktrees | Cores (8 s window)                      | Host RSS (KiB) |
| ------------ | --------- | --------------------------------------- | -------------- |
| Linux x86_64 | 1         | 0.800; extra runs 0.845, 0.799, 0.918 † | 185,508        |
| Linux x86_64 | 8         | 0.980 †                                 | 302,232        |
| Linux x86_64 | 32        | 0.840 †                                 | 329,540        |
| macOS arm64  | 1         | 0.020; extra runs 0.007, 0.008, 0.007   | 88,704         |
| macOS arm64  | 8         | 0.019                                   | 88,752         |
| macOS arm64  | 32        | 0.032                                   | 90,640         |

† These Linux values include the first usage token transcript rollup, which was
triggered during the 8 s sample window. Profiling traced the burst to a scan of
Claude transcript JSONL files; it is not steady idle CPU. Mark these rows for
rerun with the perf harness's default `[usage] token_rollups = false`, and use
`TG_PERF_TOKEN_ROLLUPS=1` only for a separate opt-in rollup measurement:

```sh
TG_PERF_TOKEN_ROLLUPS=1 test/perf/cpu-sample.sh --scenario idle \
  --settle-ms 65000 --window-ms 15000
```

The published figures remain raw evidence, not a valid steady-idle comparison.
The repository's recorded baseline for this scenario on x86_64 is 0.0488 cores.
With the daemon enabled (next table) the same host idles at 0.012 to 0.024 cores.

### Host and daemon RSS, `soak-daemon` scenario (daemon enabled, 60 s window)

| Platform     | Worktrees | Cores  | Host RSS (KiB) | Daemon RSS (KiB) | Harness result                     |
| ------------ | --------- | ------ | -------------- | ---------------- | ---------------------------------- |
| Linux x86_64 | 1         | 0.0122 | 184,536        | 68,860           | exit 2: daemon_child_growth=5 (>4) |
| Linux x86_64 | 8         | 0.0197 | 185,088        | 68,768           | pass                               |
| Linux x86_64 | 32        | 0.0243 | 203,264        | 67,716           | exit 2: spawn_rate=12 (git probes) |
| macOS arm64  | 1         | 0.0120 | 103,376        | 50,704           | pass                               |
| macOS arm64  | 8         | 0.0150 | 103,424        | 51,584           | pass                               |
| macOS arm64  | 32        | 0.0190 | 104,976        | 51,440           | pass                               |

RSS is the resident set of the host and daemon processes at the sample window
boundaries; each soak opens a handful of panes (4 to 5 sessions on Linux), so
daemon RSS includes those panes' scrollback. These are 60-second alpha.150
measurements, not the two-hour THE-3013 soak. The old macOS artifacts predate
Darwin descriptor/thread sampling and contain `resources: null`; they do not
establish that Mac resource ceilings passed. Acceptance evidence remains
pending: run `bash test/perf/cpu-sample.sh --scenario soak-daemon --window-ms
7200000 --rss-ceiling 210000 --json` from the reviewed commit on Mac and Linux, then append the raw
JSON, log, machine manifest, commit, completed workload cycle count, fixed RSS
ceiling, FD and thread readings, and exit status here. Linux also
measures process starts with strace; macOS reports that axis as unsupported.
The Linux exit-2 results are real ceiling breaches, recorded rather than
discarded; one run per cell, so no variance is available.

### Flood: switch and input latency, `pty_bytes_per_s`

Percentiles are the worst (max) per-rollup percentile across the run's 2 s
rollups, reported as the histogram's lower bucket edge. Buckets are powers of
two in microseconds: 1024 us means "in the 1.0 to 2.0 ms bucket", not 1.0 ms.
A reported value can therefore be off by up to 2x, and p99 values come from at
most a few dozen samples per rollup. Sample counts are the sums over all
rollups of one run.

Every run is listed. "Gate" is the harness correctness gate (byte-exact, ordered
quiet-pane echo markers and at least one marker rendered); exit 1 means it
failed. Switch sample counts are 63 in every run, below 100, so switch
percentiles are **insufficient samples** and are shown only for transparency.
Input sample counts are 146 to 415 per run, but each rollup holds far fewer, so
input p99 is still an upper-tail estimate from small windows.

Linux x86_64, 8 worktrees:

| Run | Gate | Switch p50 / p95 / p99 (us) | Input p50 / p95 / p99 (us) | Input samples | Rollups | pty bytes/s |
| --- | ---- | --------------------------- | -------------------------- | ------------- | ------- | ----------- |
| r0  | fail | 8192 / 16384 / 16384        | 4096 / 8192 / 16384        | 205           | 26      | 10,605,605  |
| r1  | fail | 8192 / 16384 / 16384        | 4096 / 16384 / 16384       | 201           | 26      | 9,663,807   |
| r2  | fail | 8192 / 16384 / 16384        | 4096 / 16384 / 16384       | 200           | 26      | 9,286,540   |
| r3  | fail | 8192 / 8192 / 8192          | 16384 / 16384 / 16384      | 200           | 26      | 7,683,771   |
| r4  | fail | 16384 / 32768 / 32768       | 8192 / 16384 / 32768       | 199           | 26      | 6,287,846   |
| r5  | fail | 8192 / 16384 / 16384        | 8192 / 16384 / 16384       | 197           | 26      | 7,189,627   |

Linux x86_64, 32 worktrees:

| Run | Gate | Switch p50 / p95 / p99 (us) | Input p50 / p95 / p99 (us) | Input samples | Rollups | pty bytes/s |
| --- | ---- | --------------------------- | -------------------------- | ------------- | ------- | ----------- |
| r1  | pass | 16384 / 32768 / 32768       | 262144 / 262144 / 262144   | 158           | 25      | 3,203       |
| r2  | pass | 8192 / 16384 / 16384        | 262144 / 262144 / 262144   | 146           | 25      | 2,637       |
| r3  | pass | 8192 / 16384 / 16384        | 262144 / 262144 / 262144   | 259           | 25      | 2,628       |
| r4  | pass | 4096 / 8192 / 8192          | 262144 / 262144 / 262144   | 415           | 25      | 2,650       |
| r5  | pass | 4096 / 8192 / 8192          | 262144 / 262144 / 262144   | 329           | 25      | 2,659       |

At 32 worktrees on Linux the flood produced about 2.6 KB/s of pty output, i.e.
essentially no flood, so these rows do not measure latency under load; the
262 ms input bucket is the same value in all five runs and the cause (flooders
not starting, or a stalled reader) was not investigated. Do not cite them as a
flood result.

macOS arm64, 8 worktrees:

| Run | Gate | Switch p50 / p95 / p99 (us) | Input p50 / p95 / p99 (us) | Input samples | Rollups | pty bytes/s |
| --- | ---- | --------------------------- | -------------------------- | ------------- | ------- | ----------- |
| r1  | fail | 1024 / 4096 / 4096          | 16384 / 16384 / 16384      | 199           | 26      | 18,367,166  |
| r2  | fail | 1024 / 1024 / 1024          | 1024 / 8192 / 8192         | 195           | 26      | 11,512,675  |
| r3  | fail | 1024 / 1024 / 1024          | 1024 / 8192 / 8192         | 199           | 26      | 7,584,943   |
| r4  | fail | 1024 / 1024 / 1024          | 1024 / 8192 / 8192         | 194           | 26      | 4,145,874   |
| r5  | fail | 1024 / 2048 / 2048          | 1024 / 8192 / 8192         | 199           | 26      | 2,945,117   |

macOS arm64, 32 worktrees:

| Run | Gate | Switch p50 / p95 / p99 (us) | Input p50 / p95 / p99 (us) | Input samples | Rollups | pty bytes/s |
| --- | ---- | --------------------------- | -------------------------- | ------------- | ------- | ----------- |
| r1  | fail | 1024 / 4096 / 4096          | 1024 / 8192 / 8192         | 197           | 26      | 1,520,184   |
| r2  | fail | 1024 / 2048 / 2048          | 1024 / 8192 / 8192         | 193           | 26      | 1,180,291   |
| r3  | fail | 1024 / 4096 / 4096          | 1024 / 8192 / 8192         | 188           | 26      | 930,204     |
| r4  | fail | 2048 / 4096 / 4096          | 4096 / 4096 / 4096         | 187           | 26      | 895,521     |
| r5  | fail | 1024 / 4096 / 4096          | 1024 / 8192 / 8192         | 182           | 26      | 820,661     |

`pty_bytes_per_s` on macOS falls from 18.4 MB/s to 0.8 MB/s across consecutive
runs. The harness leaked its isolated `thegn daemon` processes after each run
(11 on Linux, 10 on the Mac were still running after the runs and were killed by
hand), so later runs in a series are probably affected by earlier ones. The
trend is not evidence about the product. The `r0` Linux row is the single flood
run `claim-run.sh` itself made.

The correctness gate failed on every 8- and 32-worktree macOS run and on every
8-worktree Linux run (quiet markers not byte-exact or no echo rendered). The
harness prints no further detail and the cause was not investigated, so the
latency rows for failed gates are "reported, not passing" under the harness's own
rule. They are included only because every run is reported.

### What could not be measured, and why

- **Flood latency that passes the correctness gate with real load**: no run
  qualifies. Linux 32-worktree runs pass the gate but did not flood; every other
  run fails the gate.
- **Switch p99 with at least 100 samples**: the harness's default 30 switches
  yield 63 samples per run, so switch percentiles are insufficient on both OSes.
  Raising `--switches` was not done in this run.
- **Daemon RSS with a controlled pane count**: the soak-daemon fixture opens 4 to
  5 panes; no pane-count sweep was run.
- **Idle spawn rate, per-thread CPU and descriptor/thread growth on macOS**: the
  macOS sampler has no strace or per-thread CPU axis (`resources: not measured
on Darwin`).
- **Physical paint latency**: the harness measures submission to the pty, not
  display. No tmux or zellij comparison (THE-2661) was run here.
- **Quiet-machine Linux numbers**: the Linux host was loaded for the whole run.

### Harness changes made to produce these runs

- `claim-run.sh`: cpu-sample ceiling breaches (exit 2) no longer abort the run;
  the exit status is kept in `NAME.exit` and the measurement is retained. Other
  failures still abort. The first two attempts (kept under `*-aborted-*`)
  stopped at the first idle ceiling breach with the old script.
- `claim-run.sh`: reads hyperfine 2.x exports (`measurements`/`summary`) as well
  as 1.x (`times`/`mean`), and prints mean ± sigma. Without this the report
  stage fails on hyperfine 2.0.0.
- `cpu-sample.sh`, `flood.sh`: feed the workload FIFO through `cat` so `script`
  receives a pipe. BSD `script` on macOS exits immediately when its stdin is a
  FIFO, which made `soak-daemon`, `steady-workload` and `flood` fail with
  "thegn did not start" on macOS. Linux does not have that problem, so the Linux
  launch, idle and soak stages and flood `r0` ran with the unpatched scripts;
  Linux flood `r1` to `r5` and every macOS soak and flood run used the patched
  ones.
- `claim-run.sh` still stops at the flood stage when the gate fails, so its own
  `summary.md`/`manifest.json` were renamed `claim-run-failure-*` in each result
  directory; the macOS one records a placeholder checkout commit because the
  harness was copied to a scratch git repo on that host.
- Flood runs beyond `claim-run.sh`'s single run were made with
  `test/perf/flood.sh --worktrees N --json`, five times each at 8 and 32
  worktrees, plus three extra `idle` runs at one worktree.
