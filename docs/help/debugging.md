---
id: debugging
title: Debugging thegn
order: 32
---

# Debugging thegn

Use this page as the entry point when thegn itself is behaving strangely. It
also describes the deliberately narrow debugger support for programs running
in thegn panes.

## Start with doctor

```sh
thegn doctor
thegn doctor --json
```

Use `thegn doctor --strict` in a launch preflight. It exits nonzero when no
usable sandbox backend is available for the configured isolation, the effective
sandbox misses its configured isolation floor, a reachable daemon runs a
different version, a live daemon endpoint is found but its version cannot be
verified, an SSH pane has no persistence path for its configured transport, or
a remote launch requires an unavailable resident bridge. Unreachable SSH
targets and daemon identities that cannot be checked are marked unverified.
Mosh persistence requires a local `mosh` client and remote `mosh-server`; if
either is missing, the SSH fallback needs remote `dtach` on the non-interactive
SSH PATH; the doctor hint includes that requirement. An available update
and optional features that are off do not fail strict mode. With `--json`, the
`strict` object lists each violation and its next step, plus daemon and bridge
claim states.

The text report is the first pass for terminal capabilities, the resolved
channel and build, daemon reachability, log sinks, crash reports, and other
local diagnostics. `--json` emits the same kind of report as one
machine-readable object, which is useful when collecting a report in a
script.
The **Headless server posture** section checks keyring-only SecretRefs, file
secret permissions, Sprites model-credential explicitness, live admin-scoped
remote pairings, and the configured TCP bind. Its JSON object is
`headless_posture`; it reports field paths, labels, bind addresses, and full
permission modes only, never secret contents. Missing or uninspectable files
and unavailable pairing data are shown as unknown; an absent state database
means there are no persisted pairings. Unknown checks make the posture
incomplete unless another known finding already determines the result.

The section also checks what a server needs to run work. Each check is an
object in `headless_posture` with `state` (`clear`, `review` or `unknown`),
`detail` and `fix`:

- `no_launch_target`: no local sandbox backend is usable and
  `[sandbox] default_env` does not name a defined environment. Turning the
  sandbox off, or setting `backend = "none"`, counts as choosing the host.
- `no_memory_ceiling`: no memory limit is in force for local launches, because
  none is configured, it was not applied, or this host cannot enforce it.
- `hard_caps_unavailable`: CPU and memory caps cannot be enforced; `detail`
  says which prerequisite is missing.
- `low_fd_soft_limit`: the soft open-file limit is below 4096. Doctor reads its
  own limit, so run it from the same login or service context as the server.

Every row that needs attention in the text report ends with one `fix:` line.

The **local agents** row of the sandbox section says whether agents can run on
this host and why: sandboxed by a named backend, unsandboxed because the
configuration allows it, refused because no backend is usable, or missing an
agent CLI. `doctor --json` carries it as `sandbox.local_agents`, an object with
`state` (`sandboxed`, `unsandboxed`, `refused` or `no-agent-cli`), `can_run` and
`reason`.

The **Execution placement** row shows the current process's cgroup path,
delegated v2 CPU controller, `cpu.max`, `cpu.weight`, and throttling counters on
Linux. On macOS it reports the process nice level instead. The JSON field is
`execution_placement`.
Doctor reads the state database read-only by default and never creates or
migrates it. Its report shows `no database yet`, `not read` with the on-disk
and build schema versions (older databases migrate on the next start; a newer
database means this build is too old), or `unavailable` with an error. Host
sections below may be incomplete when the database cannot be read.
`doctor --json` reports this as `worktree_identity.state_db` (`ok` when read).
The worktree registry section previews stale rows without changing state. Run
`thegn doctor --fix` to remove those rows after review; it waits for the shared
database maintenance lock and reports which unchanged rows it removed. Remote
rows and rows whose Git check fails are kept. A row is never removed while its
checkout directory exists.

Doctor output is designed to be pasted into an issue: the
`host_discovery`/`tailnet` probe prints `***redacted***` where your tailnet
name and control URL would appear, and the row's note names the opt-in. The
peer count, Tailscale-SSH advertisement and client version stay — everything
a triager needs and nothing that identifies you. `thegn doctor --full`
(alias `--unredacted`) prints the tailnet name and control URL verbatim, in
both the text report and `--json`. `thegn doctor bundle` always archives the
redacted view: the bundle is made for sharing.

The **Provider dev-env cache** section prints the host-cache signer name,
closure scope, provider-store/checkpoint sharing scope, and verification state.
`doctor --json` exposes these as `signer`, `closure_scope`, `sharing_scope`,
`selected_store`, `host_cache_admission_state`, and `verification`, plus
`require_sigs` and `require_sigs_explicit`. The `host_cache` setting is
configuration; `host_cache_effective` reports whether the bridge and provider
make that cache available. It never prints public or secret key material.

For an effective host cache, the server offers only paths signed by the
installation key, and the sandbox trusts that public key while leaving Nix's
`require-sigs` check enabled. Nix checks signatures from its configured trusted
keys; the installation-signing policy is the host cache's admission boundary,
not a special Nix rule. Nix also checks downloaded bytes against the NAR hash
from the signed metadata. This applies to input-addressed paths; content
addressing provides its own hash check. The signing key covers every
installation-signed path, and there is no per-worktree closure manifest.

The selected provider store is `/nix/store` and it persists with provider
checkpoints. Because older checkpoints have no authenticated store trust-scope
identity, manual checkpoint restore and warm-spare recycling are refused when
host-cache substitution is configured. This does not establish a per-worktree
boundary for already shared provider stores; doctor reports the broader
closure and sharing scopes. See Nix's [`require-sigs` documentation](https://releases.nixos.org/nix/nix-2.32.3/manual/command-ref/conf-file.html#conf-require-sigs).

`thegn doctor` also lists a "Worktree sandbox pins" section: one line per
pinned worktree as `<path>: <pinned profile> (default <profile>; same|differs)`,
or "none (worktrees inherit the configured profile)" when nothing is pinned. If
the database cannot be read the section says `not read` and why. `doctor --json`
carries the rows as `worktree_sandbox_pins`, an array of `{worktree, pinned,
default, differs, invalid}`; `invalid` marks a stored pin that no longer parses,
and the array is empty when the database cannot be read. See
[[sandbox-profiles]].

`doctor --json` also carries a `stage_worker` object with the same readiness the
text report's worker line prints: `state`, `ready`, `proven`, `backend`,
`reason` (null, or the refusal message when `state` is `sandbox-refused`),
`provider_home` (null, or `{stage, path}`) and `unsafe_full_access` (an array of
`{stage, agent}`). `ready` is true only for a ready worker, and `proven` is
false when containment could not be judged at all (no stages, no worktree, an
unsupported platform or an unsupported backend).

The **Monitor collectors** block lists each system monitor collector and its
discovered health. Collectors that are checked only while their panel is
visible are marked `visible-only (not probed)`. A `denied` row includes a hint:
RAPL Powercap counters use root-only (0400) `energy_uj` files; other denied
readings need privileges thegn does not request, and thegn never escalates or
prompts.

If you choose to grant a group read access to RAPL counters, install a udev rule
manually. For example, create `/etc/udev/rules.d/99-powercap-energy.rules`
with the following rule, replacing `energy` with a group you control and
`/absolute/path/to` with the directory containing `chgrp` and `chmod` on your
system. Both commands must use absolute paths; for example, NixOS users can use
`${pkgs.coreutils}/bin/chgrp` and `${pkgs.coreutils}/bin/chmod` in
`services.udev.extraRules`.

```udev
ACTION=="add", SUBSYSTEM=="powercap", ATTR{energy_uj}=="?*", RUN+="/absolute/path/to/chgrp energy /sys%p/energy_uj", RUN+="/absolute/path/to/chmod 0440 /sys%p/energy_uj"
```

Then reload the rules and re-trigger the powercap devices, or reboot. This is an
optional administrator action; thegn never installs the rule or changes file
permissions.

The report's `db space` line shows the database size, reclaimable space, and
vacuum mode, followed by what happens next: `auto-maintained` for an
incremental database, `converts automatically at the next idle pass` for a
legacy one, `needs N MB free to compact` when the disk is too full to convert,
and `run 'thegn db vacuum'` only when a legacy database is too large to convert
automatically (more than 256 MiB of live data).
The line reads the database read-only, including changes still in its
write-ahead log.

`thegn doctor` also prints Voice readiness and configuration, including the
state, language, model, native build, live preview and credential status. Its
Document preview renderers block reports containment, where `pdftoppm`,
`pdftotext` and `mmdc` resolve, and whether each would run under `bwrap`.
PDF and Mermaid previews require usable `bwrap` on every platform; otherwise
the renderer is refused and a safe text fallback reports containment as
unavailable. Provider bridge (local artifact)
reports whether the bridge is `none`, unreadable or present with its path, size,
SHA-256 and content-addressed resident path. These checks only read; they do
not start or install anything.
In `--json`, these appear as `voice` (the same object as `thegn voice status --json`),
`preview_renderers` and `resident_bridge`.

For a support archive, run:

```sh
thegn doctor bundle --out /tmp/thegn-bundle.tar.gz
```

The command prints a manifest and writes a local, owner-only (mode 0600) gzip
archive containing the extended doctor report, `config.redacted.toml`, retained crash reports, and
bounded tails of existing `thegn.log`, `thegn-daemon.log`,
`thegn-stderr.log`, and `audit.log` files. Secret scalar values in the
effective config and log text are redacted, including URL userinfo and PEM
private-key blocks. In the config, calendar account URLs, usernames and
command arguments, every `env` value, and the query string of any URL are
also masked. Each log tail is limited to the most recent 500 lines (read from
at most the last 1 MiB, with invalid UTF-8 replaced), and the archive is
created readable by your user only. The
archive also includes the WARN+ diagnostics ring from the current bundle
process.

That ring is deliberately labeled current-process data: `doctor bundle` is a
separate CLI process, so it cannot take a live ring snapshot from an already
running compositor or pane daemon. The bundle likewise does not turn into a
live daemon diagnostic query; retained crash reports and the available log
tails are the cross-process evidence it can include. Review the manifest and
the extracted bundle before sharing it.

When thegn falls back from the pane daemon, a saved-session reattach, an
SSH-over-WebSocket attach or a provider exec attach, the one-time launch notice
ends with a pointer to `thegn doctor bundle`; the pointer is fixed text and
names no file, so no path or secret enters the notice.

## Logs and raw stderr

`THEGN_LOG` uses tracing-style filters and can select a module or target, for
example:

```sh
THEGN_LOG=thegn::frame=debug,thegn::hydrate=debug thegn
```

For the compositor and pane daemon, requesting tracing logs enables their
rotating file sink under the state log directory (`thegn.log` and
`thegn-daemon.log`). A CLI command can also show its filtered tracing output
on stderr. `thegn serve` also writes its filtered tracing output to stderr
when stderr is not a terminal, for example under a container log collector such
as `fly logs`, at WARN unless `[log] level`, `THEGN_LOG_LEVEL` or `THEGN_LOG`
sets a level; `[log] format = "json"` makes those lines JSON. This tracing
stream is separate from raw file-descriptor-2
capture: while the compositor owns the alternate screen, stray writes to
stderr are redirected to `thegn-stderr.log`, with the configured size cap.
The bundle treats those as separate log sinks.

An unclassified startup failure is also appended to `thegn-stderr.log` in the
state log directory, even when tracing is disabled. The terminal keeps
the generic error message and points to that file. Set `THEGN_LOG` to print the
redacted error chain to stderr as well.

The stdio bridge verbs keep stdout and stderr byte-for-byte clean. To capture
their traces, set `THEGN_TRACE_FILE` to an absolute path and request a level
with `THEGN_LOG` or `THEGN_LOG_LEVEL`; the file is append-only, owner-only,
and is not rotated. The file's directory must already exist, be owned by you
and be private (mode 0700), so use something like
`~/.local/state/thegn/trace/` rather than `/tmp` itself. Invalid, relative, or
unopenable paths are ignored.

`thegn logs tail` replaces terminal control and formatting characters in each
log line, while `thegn logs tail --json` escapes them, so hostile log messages
cannot drive your terminal. `thegn logs` reads only a regular file at the log
path and refuses a symlink at that leaf (parent directories may be symlinked);
a FIFO, device, directory or leaf symlink there is reported as unreadable
instead of blocking or reading another file. A dangling leaf symlink is
refused rather than treated as a missing log.

`thegn logs tail --run <id>` looks up that process run id in either plain-text
Brand log file, `thegn.log` or `thegn-daemon.log`, and merges matches by
timestamp. Run ids are per-process; this lookup does not correlate a client
session across processes. Without `--run`, `tail` and `count` read `thegn.log`
only. JSON-formatted file sinks are not parsed by this command. A record that
spans several lines (a backtrace or pretty-printed error) is kept whole, so
`--filter` can match its later lines, and an invalid byte from a torn write is
shown as the U+FFFD replacement character instead of failing the command.

`THEGN_SYNC_WRITER=1`, and the stock renderer selected with
`THEGN_RENDERER=termwiz`, make terminal writes wait for completion in FIFO
order on the writer thread. Each wait is capped at three seconds. If a write
times out, the compositor exits with a terminal-writer error and drops queued
bytes; a syscall already blocked in the operating system is not cancelled. Use
these settings only to diagnose rendering problems.

## Performance and profiling

Set `THEGN_PERF=1` before launching the compositor to enable the runtime
`thegn::perf` rollup. It reports wake/render rates, latency, idle and busy
ratios, the hot wake source, PTY throughput, and per-subsystem CPU timing. It
also reports whole-process (`cpu_process_ms`), loop-thread (`cpu_loop_ms`),
scan-pool (`cpu_scan_ms`), reaped-child (`cpu_children_reaped_ms`) and
unattributed (`cpu_unattributed_ms`) CPU. Child CPU is counted when the child
is reaped. Allocator fields report the requested glibc arena cap and whether it
applied, idle and scan-drain trims, released memory, bytes released on macOS,
trim-call time, and drained scan bursts (including throttled ones). The
`malloc_*` counters are cumulative since process start.
`THEGN_MALLOC_ARENA_MAX` sets the glibc arena cap (default 2; 0 = uncapped).
Named worker threads carry `thegn-` names (the Tokio pool is `thegn-rt`), so
`top -H -p <pid>` or `/proc/<pid>/task/*/comm` shows which named thread is busy.
The existing tuning variables are `THEGN_PERF_INTERVAL_MS` and
`THEGN_PERF_WAKE_LIMIT`; `THEGN_PERF_PTY_LIMIT`, `THEGN_FRAME_BUDGET_US`, and
`THEGN_INPUT_BUDGET_US` adjust the related guards. A `THEGN_LOG` filter that
selects `thegn::perf` also enables the accounting.

To watch background measurement and database maintenance, launch with
`THEGN_LOG=info,thegn::measure=debug,thegn::db=debug`. A `planned round` line
from `thegn::measure` names the scan (`scan="loc"` or `scan="disk"`), how many
rows it examined and how many it will walk; with defaults expect at most 2
non-empty `loc` rounds per 15 minutes, and none while nothing changed. Between
sweeps the `thegn-loc-*` threads should show 0 CPU in `top -H`. A `state
retention pass` line from `thegn::db` reports what each bounded retention rule
removed and how long the pass took; a pass that removes nothing is normal.

`input_no_effect_events` counts input keys whose cohort stayed pending while
the loop went idle and was closed by a frame 250 ms or more after the key,
including effects that arrive late from background work. Those keys are
excluded from the input and writer input latency percentiles.

With `THEGN_PERF` enabled, each runtime rollup also writes a thread census to
`thegn::perf::rt`: a summary reports thread and runtime-thread counts plus wake
rates, and up to 12 ranked lines show each thread's id, name, wake rate, CPU
rate (user plus system time), current syscall, its file-descriptor target, and
wait channel. On Linux,
a background thread reads at most 256 entries from `/proc/self/task`; this
bounded read burst runs once per rollup. Other platforms log an empty census.
The rollup also carries `git_spawn_top`, the top source-site, thread, and Git
subcommand combinations behind Git spawns, to show what keeps an idle process
spawning Git. Source labels contain only the Rust file name and line number.

The live-only view is the **LOOP** overlay in System → Telemetry. Opening that
section enables accounting and rolls it up at its live cadence; it is not a
snapshot that `doctor` or a bundle can reconstruct later.
Its render tail reads the window's sample count: an empty window says `no samples`,
and a window with fewer than 20 frames shows the count and `(sparse)` instead of a p95/p99.

For a flame graph, use the feature-gated in-process profiler: build with the
`profiling` feature, send `SIGUSR2` to the live process to start sampling, and
send it again to stop. Stopping is asynchronous: a background worker builds and
writes the SVG, so the UI never stalls, and the result (success or failure) is
logged on the `thegn::perf` target. Signals sent while a start or dump is in
flight are coalesced (dropped), never queued. Reports go to the state
`profiles` directory (mode 0700) as `flamegraph-<time>-p<pid>-g<generation>.svg`
(mode 0600), written via an exclusive temp file and never overwriting an
existing report. A failed start leaves the profiler idle, so the next signal
retries. The external profiler path is separate and requires profiling thegn as
a child.

## Debugging users' programs

```sh
thegn debug adapters
thegn debug setup
thegn debug path [--adapter <id>]
thegn debug run [--adapter <id>] <program> [args...]
thegn debug attach [--adapter <id>] <pid>
```

`adapters` lists `bugstalker` as the supported default and `dap` as reserved.
`path`, `run`, and `attach` accept `--adapter <id>`; omission selects
`bugstalker`, and explicitly selecting `bugstalker` preserves the same
behavior. Reserved and unknown IDs are refused before resolving or installing
an executable. There is no adapter-selection config key or debugger-specific
feature flag. `setup` installs or verifies the managed BugStalker copy; `path`
reports a resolved binary; `run` starts a program under it; and `attach` joins a
running process. `run` hands the program's arguments to BugStalker after `--`,
so they reach the program even when they look like options; a program name that
itself starts with `-` is refused (name it `./-name`). `attach` takes a positive
process id and refuses `0` or a negative pid before resolving BugStalker. The
host's typed adapter seam plans launch and attach commands
but does not manage debugger session state.

BugStalker sessions are supported only on Linux x86-64. `setup`, `run`, and
`attach` refuse on other hosts. `path` still reports the resolved path and tier,
adds a platform note, and succeeds there. `setup` takes no config and installs
or verifies the managed copy regardless of an override or `bs` on `PATH`.
The contained Cargo install currently has no seeded registry cache, and
`debug setup` has no unsafe-host-install option, so a fresh setup cannot fetch
BugStalker from crates.io. Install `bs` separately and use `path`, `run`, or
`attach` to resolve it from PATH instead.
`path`, `run`, and `attach` use this executable order: the existing
`[managed_tools.bugstalker].path` override, `PATH`, then the managed BugStalker
`0.4.6` pin. When the override wins, its `args` are passed to `bs` before the
program (or the attach flags), for example `args = ["--theme", "none"]`. Run a
session in a thegn pane when the program needs that pane's
sandbox or placement. The command inherits the invoking process context; it
does not create a separate remote placement.

If `thegn debug setup` cannot safely run its managed installer because
containment is unavailable, install the `bs` executable yourself and put it on
`PATH` or set `[managed_tools.bugstalker].path`; `thegn debug run` and
`thegn debug attach` can then use that executable directly.

Overrides and PATH binaries are user-trusted executables and run with the
invoking process's operating-system authority. BugStalker itself is not
separately sandboxed by the debug command.

The System → Debug panel entry is a reserved placeholder. This release has no
DAP transport or credentials/ports, no gdb/lldb pane integration, and no
thegn-managed breakpoints, stepping, stack frames, variables, evaluation, or
launch configurations. `thegn doctor` reports BugStalker's availability and
resolution notes in text mode; launch and attach capabilities are shown by
`thegn doctor --json`. An unresolved or non-file override is reported
unavailable; OS execution policy is enforced by the host when launching. The plugin `DebugAdapter`
extension point and DAP kind are reserved vocabulary; plugin negotiation
rejects the extension point until a separately designed runtime bridge lands.
