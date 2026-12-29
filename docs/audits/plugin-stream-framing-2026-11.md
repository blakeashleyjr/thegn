# Plugin stream framing: base64 in NDJSON versus an fd side channel (WS10-P2-04)

**Status: decision pending measurement.** The Criterion bench, the Python echo child, and the
standalone probe are present. No benchmark output or evidence capture is available in this worktree,
so this record cannot support a transport decision yet. This lane was prohibited from running any
build or benchmark command; the required Linux measurement remains outstanding.

## Question

Can Plugin API 0.7 carry terminal and exec bytes as base64 inside NDJSON `stream.data` frames, or must a
separate `stream:fd` side channel be built? Frames decode to at most 32 KiB each (`MAX_STREAM_CHUNK_BYTES`),
lines are capped at 1 MiB (`MAX_LINE_BYTES`), and the default stream window is 262144 bytes.

## Decision rule (from the item)

- If the Python echo child is below 20 MB/s, or the added 1-byte echo p99 is above 2 ms, open a 0.8 item
  for `stream:fd` (Unix socketpair; Windows named pipe).
- Otherwise record "base64 only" and close. `stream:fd` stays a reserved, unused manifest capability.

"Added p99" is the framed round-trip p99 minus the raw-pipe p99 for a 1-byte echo. Both absolute numbers
and the difference are recorded.

Targets from the plan: Rust echo at least 100 MB/s; Python at least 20 MB/s; added 1-byte p99 at most 2 ms.
Expected cold start: Python about 30 to 60 ms, Node about 40 to 80 ms, Rust about 2 ms.

## What was built

- `crates/thegn-svc/benches/plugin_framing.rs`: criterion bench (`[[bench]] harness = false`). It is
  self-contained (no plugin API or P1/P2 code) and uses `serde_json` and `base64`. Children: `raw` (`cat`,
  the baseline), `rust` (this bench binary re-executed with `--echo-child`), and `python`
  (`examples/plugins/python/bench_echo.py`, stdlib only, skipped with a message if `python3` is missing).
  Criterion reports serial round-trip timings and decimal-byte throughput. Additional `LATENCY` lines
  contain individually sampled p50/p99 burst completion for 1 B, 1 KiB, 32 KiB and 1 MiB. `PIPELINE`
  lines report sustained pipelined throughput in decimal MB/s, matching the spike's throughput method.
  `COLD` lines report the median of 20 individual spawn-to-first-echo samples. Bursts over 32 KiB are
  split into 32 KiB frames. The writer and reader run concurrently for 32 KiB and larger bursts. Child
  ownership kills and reaps on failed paths; normal completion checks successful exit status.
- `examples/plugins/python/bench_echo.py`: the Python echo child.
- The earlier one-run spike `scripts/spikes/ws10-p2-04.sh` (probe in `scripts/spikes/probes/plugin-framing/`)
  measures the same workloads and writes a verdict. Its release executable is
  `plugin-framing-spike`, as auto-discovered from its package name.

## Reproduction command

Run the spike on a quiet Linux host and preserve its output/evidence directory with this record:
`scripts/spikes/ws10-p2-04.sh <private-evidence-directory>`. It measures all four burst sizes and
emits per-size throughput, p50/p99 latency, cold-start p50, host metadata, and the decision-rule
verdict. The permanent target is `cargo bench -p thegn-svc --bench plugin_framing`; its `PIPELINE`
lines are the canonical sustained throughput values for the decision, while `LATENCY` supplies
individual burst percentiles and `COLD` supplies an individual-sample median. Criterion's own serial
timing groups are supplementary and are not interchangeable with pipelined throughput. Evaluate the
20 MB/s threshold on sustained 32 KiB `PIPELINE` throughput. Evaluate added 1-byte p99 as framed
`LATENCY` `size=1` p99 minus raw `LATENCY` `size=1` p99, separately for Rust and Python. macOS numbers
are advisory and only apply if the W0 Mac is available. No command was run for this lane because
builds and benchmarks were explicitly forbidden.

The standalone probe and runner were introduced by `70fb005f67` (`scripts/spikes/probes/plugin-framing/`
and `scripts/spikes/ws10-p2-04.sh`). No run output or evidence directory was found in this worktree, so
there is no measured output to link yet. If a threshold fires, the specified fallback is to report the
result to the lead and open a separate 0.8 `stream:fd` item; this lane does not implement that channel.

## Results (NOT MEASURED)

Throughput is MB round-tripped per second. Latency is microseconds for one echo.

| Host  | Child                  |  Burst | Throughput (MB/s) |     p50 (µs) |     p99 (µs) |
| ----- | ---------------------- | -----: | ----------------: | -----------: | -----------: |
| Linux | raw pipe               |    1 B |      not measured | not measured | not measured |
| Linux | raw pipe               |  1 KiB |      not measured | not measured | not measured |
| Linux | raw pipe               | 32 KiB |      not measured | not measured | not measured |
| Linux | raw pipe               |  1 MiB |      not measured | not measured | not measured |
| Linux | Rust NDJSON + base64   |    1 B |      not measured | not measured | not measured |
| Linux | Rust NDJSON + base64   |  1 KiB |      not measured | not measured | not measured |
| Linux | Rust NDJSON + base64   | 32 KiB |      not measured | not measured | not measured |
| Linux | Rust NDJSON + base64   |  1 MiB |      not measured | not measured | not measured |
| Linux | Python NDJSON + base64 |    1 B |      not measured | not measured | not measured |
| Linux | Python NDJSON + base64 |  1 KiB |      not measured | not measured | not measured |
| Linux | Python NDJSON + base64 | 32 KiB |      not measured | not measured | not measured |
| Linux | Python NDJSON + base64 |  1 MiB |      not measured | not measured | not measured |

| Host  | Child                  | Cold start p50 (ms) |
| ----- | ---------------------- | ------------------: |
| Linux | raw pipe               |        not measured |
| Linux | Rust NDJSON + base64   |        not measured |
| Linux | Python NDJSON + base64 |        not measured |

Added 1-byte p99 (framed minus raw): Rust not measured; Python not measured. Target: 2000 µs or less.

## Machine

The current worktree host details are recorded for context, but are not benchmark evidence because no
run occurred here.

| Detail         | Value                                        |
| -------------- | -------------------------------------------- |
| Kernel         | Linux 7.3.9, NixOS, x86_64                   |
| CPU model      | AMD Ryzen AI 9 HX 370 w/ Radeon 890M         |
| Logical CPUs   | 24                                           |
| Governor       | Not checked                                  |
| Rust version   | Not checked (running `rustc` was prohibited) |
| Python version | Python 3.12.14                               |
| Quiet machine  | Not established                              |

## Decision

Pending. No decision can be derived until the Linux probe records Python throughput and the framed
minus raw 1-byte p99. Do not treat the expected cold-start figures above as measurements.

## Downstream

- "Base64 only": WS10-P2-03 builds the stream table as specified. `stream:fd` stays reserved.
- "Open stream:fd": WS10-P2-03 still ships base64 first and files a 0.8 item. The side channel is built later.
- Either way, the measured numbers go into the WS10-P2-03 acceptance and the plugin docs.
