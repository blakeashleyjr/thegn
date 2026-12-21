# Performance Suite

## Purpose

thegn ships a performance toolkit — a runtime self-profiler, a steady-state
idle harness, micro-benchmarks, a live telemetry overlay, and an in-process
flame-graph profiler — that is entirely free when disabled. Most machine-dependent
benchmarks are excluded from CI; the release flood gate is an explicit exception
on x86_64 Linux and Apple silicon macOS. The render-decision invariants are also
locked as pure unit tests that CI runs.

## Requirements

### Requirement: The five-minute idle benchmark measures native host and daemon resources

The five-minute idle benchmark SHALL sample the thegn host and its isolated
pane daemon over the same settled measurement window. On Darwin it SHALL report
thread and descriptor start, end, and peak counts for each process, and enforce
fixed thread-peak, descriptor-growth, and descriptor-peak ceilings. A required
Darwin sample that is missing, malformed, or belongs to a process that
disappeared SHALL fail the run rather than report zero. Linux SHALL continue to
use its procfs resource sampler.

#### Scenario: Darwin resource samples stay within their ceilings

- **WHEN** a five-minute idle run completes on Darwin with valid host and daemon samples
- **THEN** its JSON reports both processes' thread and descriptor counts over the shared window
- **AND** the run fails with status 2 when a resource ceiling is exceeded

#### Scenario: Darwin cannot provide a required resource sample

- **WHEN** either process disappears or its thread or descriptor output is missing or malformed
- **THEN** the run fails with status 1 and identifies the missing sample in its result

#### Scenario: Linux resource sampling remains procfs-backed

- **WHEN** the five-minute idle benchmark runs on Linux
- **THEN** host and daemon resources continue to be read from procfs

### Requirement: Startup Git healing does not delay the first frame

The interactive host SHALL start its startup Git heal only after the first
terminal frame has been written successfully. The heal SHALL request a model
refresh if it changes repository state after that frame.

#### Scenario: Startup checkout needs healing

- **WHEN** the launch checkout needs the defensive Git heal
- **THEN** the first terminal frame is written before the heal starts
- **AND** the repaired model is refreshed after the heal completes

### Requirement: Daemon idle resources are bounded and recovered after sessions

The default Linux daemon SHALL document its idle process thread bound, including
the main thread, Tokio worker floor, blocking-worker keep-alive, and background
threads outside Tokio. The documented inventory SHALL distinguish idle resources
from per-session resources. After a PTY session exits naturally or is explicitly
killed, its reader/writer threads, PTY descriptors, and child process SHALL return
to the pre-session baseline within a bounded settling interval. Daemon termination
and reader joins SHALL make progress even when ordinary blocking work is queued.

#### Scenario: Idle daemon reaches its documented bound

- **WHEN** the default daemon has completed startup and blocking workers have
  passed their keep-alive interval
- **THEN** its process thread count is within the documented idle bound
- **AND** the inventory identifies the main, Tokio, and daemon-owned background
  thread classes included in that bound

#### Scenario: Session exits naturally

- **WHEN** a live PTY session's child exits naturally
- **THEN** the daemon observes session teardown
- **AND** after bounded settling, thread and fd counts return to their baseline

#### Scenario: Session is explicitly killed

- **WHEN** a live PTY session receives an explicit kill request
- **THEN** the daemon completes process termination and reader cleanup despite
  queued blocking work
- **AND** after bounded settling, thread and fd counts return to their baseline

### Requirement: The runtime self-profiler is free when off

Profiling SHALL be gated (e.g. `THEGN_PERF` / a build feature) so it imposes zero cost when disabled, and when enabled it MUST emit a `thegn::perf` rollup with wake-source and per-subsystem CPU attribution plus a wake-storm warning.

#### Scenario: Disabled imposes no cost

- **WHEN** the profiler is disabled
- **THEN** no profiling subscriber is installed and no per-frame profiling work runs

#### Scenario: Enabled emits a rollup

- **WHEN** the profiler is enabled
- **THEN** a `thegn::perf` rollup with wake-source and per-subsystem CPU
  attribution is produced, warning on a wake storm

### Requirement: In-process profiler reports use the state directory

When the in-process profiler publishes a flamegraph, thegn SHALL write it under
`$XDG_STATE_HOME/thegn/profiles/`. An unset, empty, or relative
`XDG_STATE_HOME` SHALL resolve to `$HOME/.local/state` before appending that
directory, so profiler publication never targets a path relative to the launch
working directory.

#### Scenario: Invalid state-home values use the home-state default

- **WHEN** `XDG_STATE_HOME` is empty or relative while the profiler publishes a report
- **THEN** the report is written under `$HOME/.local/state/thegn/profiles/`

### Requirement: Slow-frame warning on cost-per-frame regressions

The runtime SHALL emit a slow-frame warning when the exact median rank of
observed render durations exceeds `THEGN_FRAME_BUDGET_US` (default 16ms) and
report a render busy ratio. The emitted `render_p50_us` is a histogram bucket
lower bound and may be below the threshold even when the exact median exceeds it.

#### Scenario: Frames exceed the budget

- **WHEN** median render time exceeds the configured frame budget
- **THEN** a slow-frame warning is emitted

### Requirement: Soak output reports host and daemon resident memory

The soak harness SHALL publish peak resident memory for the host and, when the
scenario starts one, the pane daemon, in KiB, naming the OS source. A fixed RSS
ceiling SHALL be enforced only after a measured run fixes its value; the harness
MUST NOT invent a default ceiling.

#### Scenario: RSS is reported

- **WHEN** a soak run samples a procfs-backed host and pane daemon
- **THEN** its JSON includes `rss_host_kb` and `rss_daemon_kb` in KiB

#### Scenario: No measurement fixes the ceiling

- **WHEN** no measured RSS baseline has been recorded
- **THEN** the RSS gate is unset and the run reports the value without failing on it

### Requirement: The soak gates descriptor and thread growth on macOS

The macOS soak SHALL sample numeric open descriptors and live threads for the
host, and for the pane daemon in `soak-daemon`, at the settled window boundaries.
It SHALL sample thread high-water and RSS against the same bounded measurement
window. A row is valid only when the reported PID matches the requested process
and at least one numeric descriptor or thread row was read. Header-only,
pseudo-descriptor-only, and failed reads SHALL fail as harness errors. It SHALL
enforce the configured descriptor-growth and thread-growth ceilings, and SHALL
not report unavailable child, zombie, or read-syscall counters as measured zeros.
These Darwin resource probes SHALL run for `soak` and `soak-daemon`, not the
short `idle` or `steady-workload` scenarios.

#### Scenario: macOS host resources remain bounded

- **WHEN** a soak window completes on macOS
- **THEN** JSON reports host descriptor and thread counts at both boundaries and
  the maximum of the start/end readings and the in-window high-water reading
- **AND** the run exits with a ceiling failure if descriptor or thread growth
  exceeds its configured limit

#### Scenario: macOS daemon resources remain bounded

- **WHEN** `soak-daemon` completes on macOS
- **THEN** JSON reports descriptor and thread counts for the isolated pane daemon
- **AND** the run exits with a ceiling failure if daemon growth exceeds its limits

### Requirement: Benchmarks are opt-in and excluded from CI

The idle harness, micro-benchmarks, and flame-graph profiler SHALL be opt-in tools excluded from `just ci` because they are machine-dependent, while the render-decision invariants MUST be enforced in CI as pure unit tests.

#### Scenario: CI runs invariants but not benches

- **WHEN** `just ci` runs
- **THEN** the render-plan invariant unit tests execute while the wall-clock
  benchmarks do not

### Requirement: Performance measurements disclose their boundaries

Rollups SHALL identify their metric version, elapsed interval and sample counts.
Submission timings MUST remain distinct from successful sink-write completion;
neither SHALL claim physical display or application-response acknowledgement.

#### Scenario: Output is queued behind a slow sink

- **WHEN** a composed frame is queued before its bytes can be written
- **THEN** submission and successful completion are measured independently
- **AND** failed writes and out-of-band output do not count as successful frames

### Requirement: Published release claim runs retain raw measurements

The release claim harness SHALL measure an existing binary without building it,
retain raw launch and harness JSON for every run, and write a manifest and summary.
Its manifest SHALL identify the version/tag, platform class, OS, CPU, terminal,
geometry, worktree counts, cache state, and sample counts. Flood latency
percentiles SHALL disclose their rollup sample counts and be marked insufficient
when fewer than 100 samples were collected.

#### Scenario: Measuring a published release

- **WHEN** the release claim harness runs against a published binary
- **THEN** it reports cold and warm first-frame launches, idle cores, flood
  switch/input latency, and host/daemon RSS for 1, 8, and 32 worktrees
- **AND** it writes raw JSON and a paste-ready Markdown summary
- **AND** it does not claim histogram lower bucket edges are exact timings

#### Scenario: Flood commands start in a large worktree fixture

- **WHEN** the flood harness launches each flood command
- **THEN** it waits for that pane's command acknowledgment before navigating away
- **AND** it waits for the quiet pane's shell acknowledgment before sending markers
- **AND** it does not report a low-throughput run when a flood command never started

#### Scenario: Flood correctness fails during a claim run

- **WHEN** the bounded flood stage exits nonzero after writing its measurements
- **THEN** the claim run preserves the flood exit status and measurement output
- **AND** it continues to write the manifest and summary with the gate failure
- **AND** it stops the daemon in its isolated state directory on exit

#### Scenario: A claim stage fails

- **WHEN** a preflight or bounded measurement stage exits nonzero
- **THEN** the harness writes `manifest.json` and `summary.md` before exiting
- **AND** both artifacts name the failed stage and preserve the original exit status
- **AND** a completed run marks every nonzero recorded stage as failed in both artifacts

### Requirement: The perf harness isolates agent homes and disables token scans

The perf harness SHALL redirect provider-specific agent home variables into
its temporary tree and SHALL disable usage token rollups in its default config.
An opt-in token-rollup run MAY enable them explicitly with
`TG_PERF_TOKEN_ROLLUPS=1`.

#### Scenario: Ambient agent-home variables are set

- **WHEN** the perf harness starts with `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, or
  another supported agent-home variable inherited from the caller
- **THEN** each variable points inside the harness temporary directory
- **AND** no usage scan reads transcripts from the caller's home

#### Scenario: Default idle measurement starts

- **WHEN** the perf harness writes its default configuration
- **THEN** `[usage] token_rollups` is false

#### Scenario: Token rollup measurement is requested

- **WHEN** `TG_PERF_TOKEN_ROLLUPS=1` is set for a perf run
- **THEN** `[usage] token_rollups` is true and the harness can measure that work

### Requirement: Flood correctness checks tolerate slow command handling

The flood harness SHALL wait for each quiet-pane marker's exact file append
before sending the next marker, while retaining the byte-exact history and
rendered-stream correctness gates. It SHALL allow a bounded delay for the
rendered echo to reach the captured PTY transcript after the command is
acknowledged. A failed marker gate SHALL identify the
target pane and first missing or corrupted marker, and include expected and
observed marker history.

#### Scenario: Quiet-pane shell handles commands slowly

- **WHEN** a marker command is delayed but eventually appends its expected line
- **THEN** the harness waits for that append before sending the next marker
- **AND** it still fails if the final history is missing, reordered, or not rendered
- **AND** a delayed transcript echo inside the bounded wait passes

### Requirement: Daemon thread growth excludes initial lazy worker startup

For `soak-daemon`, both process thread baselines SHALL be taken after five equal
one-second readings from the platform's native thread reader, with a bounded
wait. Growth ceilings SHALL gate daemon threads only; host growth is excluded
because daemon startup and pane traffic are the target of this scenario. The
absolute thread high-water ceiling applies to both processes. The daemon growth
ceiling SHALL default to online CPU count and an explicit ceiling MAY override
it.

#### Scenario: Tokio workers start lazily on initial pane traffic

- **WHEN** the daemon adds workers during initial pane traffic and then stabilizes
- **THEN** those startup workers are included in the baseline, not counted as soak growth
- **AND** any growth during the subsequent measurement window remains gated
- **AND** the gate counts daemon threads only, against the online-CPU ceiling

### Requirement: Long soak windows exercise repeated daemon resource churn

During every `soak-daemon` measurement window, the harness SHALL run a bounded
hermetic workload that repeatedly attaches and detaches from a live session,
produces synthetic pane output, and probes remote-environment health. Each
operation SHALL be acknowledged before its cycle is counted. The result SHALL
include completed cycle and per-operation counts. The run SHALL fail if no
cycle completes or the workload exits before the measurement window ends.

#### Scenario: Churn remains active throughout a soak

- **WHEN** the resource window is sampled
- **THEN** attach/detach, synthetic output and remote-environment probes run
  repeatedly during that same window
- **AND** the result reports completed counts for each operation
- **AND** an early workload exit or zero completed cycles is a harness error

Thread high-water values SHALL be sampled during the window, in addition to
the stabilized start and end readings. RSS SHALL include both window boundaries
and positive in-window samples. Missing or invalid peak samples are harness
errors even when no RSS ceiling is configured.

### Requirement: Input and CPU accounting preserve observed work

The earliest pending input observation SHALL survive dispatch and coalescing.
Busy wall time SHALL include synchronous dispatch and exclude blocking poll wait.
Hydration parent and scoped-child thread CPU SHALL be distinguished without
double-counting parent-thread spans or implying subprocess CPU coverage.

#### Scenario: Dispatch continues directly to the next iteration

- **WHEN** a synchronous handler performs work and continues the loop early
- **THEN** its active time is counted, and its earliest pending input remains

#### Scenario: Writer instrumentation is idle

- **WHEN** no existing loop event requires a rollup
- **THEN** writer measurements add no timer or success wake

### Requirement: Large-worktree idle regressions have fixed budgets

The opt-in idle bench SHALL seed 1,000 worktrees in its isolated state directory,
verify that each sidebar hydration scans at most two worktrees, and measure host
CPU and event-loop wakeups over a fixed window against fixed ceilings.

#### Scenario: Idle host starts with 1,000 registered worktrees

- **WHEN** `just bench-idle-many-worktrees` runs
- **THEN** the isolated registry contains all 1,000 fixture worktrees before the
  measured launch
- **AND** sidebar hydration reports no more than two scanned worktrees
- **AND** the fixed CPU and wake-rate budgets are enforced over the idle window
- **AND** no real HOME state is read or written

### Requirement: Idle client budgets are gated by the default idle bench

The default idle bench SHALL sample a settled client for at least one minute
and enforce CPU below 0.02 cores, event-loop wakeups below 20 per second,
client-wide context switches below 20 per second, and at most one observed WAL
metadata update during the sample window.

#### Scenario: Default idle bench measures a settled client

- **WHEN** `just bench-idle` runs on Linux
- **THEN** it samples a settled idle window of at least 60 seconds
- **AND** it fails when any configured CPU, wake, context-switch, or WAL-update
  budget is exceeded

### Requirement: Five-minute idle CPU and RSS measurements are gated

The opt-in five-minute idle bench SHALL launch the release binary against an
isolated fixture with a configurable number of worktrees and idle panes. It
SHALL verify live pane readiness in the measured launch before settling, then
measure CPU and peak host RSS over the same settled 300-second window. It SHALL
use elapsed monotonic time for Linux CPU accounting, fail if a required CPU or
RSS sample is unavailable, enforce the fixed 0.12-core CPU ceiling and the
caller-provided RSS ceiling, and emit exactly one JSON result on stdout even
when a ceiling is exceeded. The existing shorter idle recipe SHALL remain
available to its current callers. Darwin CPU output SHALL require the target in
both `top` samples and use the second sample for the measured interval. The
five-minute recipe SHALL count host and daemon child execs in each of the five
settled minutes. Linux SHALL retain the `strace` trace; Darwin SHALL use
Endpoint Security exec events so short-lived children are observed. Darwin
collection SHALL run in its own process group, prove event delivery before the
window, verify sequence continuity through a delivered post-window event, and
fail closed when coverage is missing, dropped, or truncated. It SHALL seed
existing in-scope descendants and preserve process identity across PID reuse.
Every minute SHALL have zero launches across the measured process trees. Darwin
SHALL report host and daemon minute arrays separately. The gate SHALL apply only
to the exact five-minute idle recipe; shorter Darwin soak runs SHALL not require
Endpoint Security. Linux CPU rates SHALL use the elapsed time around the CPU
counter reads, independently of the explicit five-minute spawn buckets. The
five-minute idle gate SHALL count fixture pane shells launched during the
window, while the legacy soak report SHALL retain its pane-shell subtree
exclusion. Already-open pane descendants SHALL remain in scope on both
platforms. Missing or unavailable collector evidence SHALL fail the run instead
of passing as zero.

#### Scenario: Five-minute idle result respects its configured fixture

- **WHEN** `just bench-idle-5m N RSS_KIB` runs
- **THEN** it launches the release binary with N worktrees and idle panes
- **AND** the measured launch proves pane input reaches a live pane after sidebar adoption
- **AND** it measures a settled 300-second window and applies both ceilings
- **AND** stdout contains one JSON result for that window
- **AND** missing required samples, a missing Darwin end sample, or an exceeded
  ceiling fails the recipe while preserving the one JSON result
- **AND** spawn counts report zero launches in each of the five minutes
- **AND** Darwin reports separate host and daemon minute arrays
- **AND** missing spawn collector evidence fails the recipe while preserving
  the one JSON result

#### Scenario: Darwin evidence or a required process is incomplete

- **WHEN** Endpoint Security emits only collector markers, has a sequence gap,
  ends before a confirmed post-window event, or the host or daemon root exits
  before the window ends
- **THEN** the spawn receipt is failed and the benchmark exits nonzero
- **AND** no missing event is interpreted as a zero-spawn minute

#### Scenario: A pane descendant predates the measurement window

- **WHEN** a host or daemon descendant exists before the collector starts and
  launches a child during one of the five measured minutes
- **THEN** the ancestry seed attributes that child to the correct root
- **AND** that minute fails the zero-spawn gate

### Requirement: Remote-configured idle work has fixed spawn and wake budgets

The opt-in remote idle bench SHALL load fixture-controlled SSH, Sprites, and
Vercel environments plus a launchable resident plugin over a 40-worktree
fixture. It SHALL fail setup if the resident plugin is skipped or exits before
the sample ends. It SHALL measure both the client and an isolated daemon, with
the daemon's first pipeline-reaper deadline inside the measured window. On
Linux, it SHALL fail if any process is spawned during the measured idle window
or if client event-loop wakeups exceed 20 per second. Its output SHALL report
the event-loop rollup, per-thread context-switch-derived rates with thread and
process attribution, wake sources, and the parent thread and command for any
counted spawn.

#### Scenario: Remote environments and a plugin remain idle

- **WHEN** `just bench-idle-remote` runs
- **THEN** the sample uses isolated state, a local SSH stub, loopback provider
  endpoints, and synthetic credentials
- **AND** it confirms the plugin remains alive and traces the client and daemon
- **AND** its measured process spawn rate is zero per minute
- **AND** it enforces the event-loop wake budget and prints per-thread,
  context-switch-derived rates and wake-source attribution

### Requirement: Idle event-loop expiry uses the shared deadline

The client SHALL fold live toast expiry into the event loop's existing earliest
poll deadline. Removing or replacing a toast SHALL remove its obsolete expiry
from that calculation, and a live toast SHALL still expire and repaint at its
deadline. An idle host-heal check SHALL not wake the event loop when no
retryable failed host is eligible for work.

#### Scenario: Toast stack evicts its earliest entry

- **WHEN** a toast is evicted before its expiry
- **THEN** the event loop SHALL have no deadline for that removed toast
- **AND** the remaining live toast deadlines SHALL still be observed

### Requirement: Pane request traces correlate spec work and spawn

When profiling is enabled, each pane-opening request SHALL receive an opaque ID
that remains distinguishable across TUI processes and restarts. The ID SHALL be
carried through spec resolution, the pane bridge, the daemon open request, and
the host spawn path. Request trace events SHALL contain only the request ID,
phase, and timing fields; command arguments, environment values, and credential
identifiers MUST NOT be included. A stale worker completion SHALL retain its
own request ID and MUST NOT be attributed to another request. The optional
control DTO field is telemetry-only and MUST NOT affect launch idempotency.

#### Scenario: Two pane requests complete out of order

- **WHEN** two pane-opening requests overlap and their spec workers complete
  in the opposite order
- **THEN** each completion and spawn phase carries its originating request ID
- **AND** a canceled or stale completion cannot settle the other request
- **AND** each daemon spawn and bridge phase carries the same originating ID

#### Scenario: Pane request trace is enabled

- **WHEN** pane request tracing is enabled
- **THEN** trace fields contain only the opaque ID, phase, and timing
- **AND** no argv, environment value, or credential identifier is emitted

### Requirement: Worktree listing stays responsive with a large registry

The performance suite SHALL provide an end-to-end `wt list --json` benchmark
with 1,600 registered worktrees and a five-second command budget. Fixture
construction SHALL be outside the timed interval.

#### Scenario: Listing 1,600 registered worktrees

- **WHEN** the worktree-list benchmark runs against its isolated 1,600-row registry
- **THEN** `wt list --json` emits at least 1,600 rows within five seconds
