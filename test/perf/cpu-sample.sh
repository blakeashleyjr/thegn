#!/usr/bin/env bash
# Steady-state / idle CPU harness for thegn.
#
# Launches thegn inside a PTY (via script(1), like test/pty-smoke.sh) in a
# fully isolated environment with a fixture repo of N worktrees, lets it settle,
# then samples the process's CPU (utime+stime from /proc) over a fixed window
# and reports cores-used with a per-thread breakdown. This finally measures the
# steady-state cost the launch→first-frame `just bench` never sees.
#
# It also samples RESOURCE ACCUMULATION — children (zombies counted
# separately), fds by class, thread high-water and the read-syscall rate. CPU was
# the only axis gated here, and the incident that motivated this consumed **zero**
# CPU in the thing that broke the machine: 4,408 unreaped `git-lfs` children took
# the process table to 5,274 entries and I/O pressure `full avg10` to 7.94, while
# the same instance's cores-used looked unremarkable. Counters that only ever grow
# are invisible to a windowed CPU measurement, so they get their own ceilings.
#
# It also reports RESIDENT MEMORY for the host and — when a scenario starts one —
# the pane daemon (THE-2664): the peak over the settled window plus the two
# boundary samples, published as `rss_host_kb` / `rss_daemon_kb`. Memory has its
# own fixed-ceiling knob (`--rss-ceiling`) but no default ceiling, because a
# memory ceiling has to be fixed from a measured number, not an invented one.
#
# Usage:
#   cpu-sample.sh [--scenario idle|idle-remote|steady-workload|soak|soak-daemon] [--bin PATH]
#                 [--worktrees N] [--dirty N] [--settle-ms MS] [--window-ms MS]
#                 [--ceiling CORES] [--record] [--json] [--baseline-dir DIR]
#                 [--wake-ceiling WAKES_PER_S]
#                 [--context-switch-ceiling SWITCHES_PER_S]
#                 [--db-write-ceiling WAL_UPDATES_PER_WINDOW]
#                 [--zombie-ceiling N] [--child-growth-ceiling N]
#                 [--fd-growth-ceiling N] [--thread-growth-ceiling N]
#                 [--syscr-rate-ceiling N] [--db-fd-ceiling N]
#                 [--thread-peak-ceiling N] [--rss-ceiling KB]
#                 [--no-lfs-fixture] [--sample-daemon] [--darwin-resources]
#
# Exit status: 0 ok; 2 over a ceiling (CPU or resource); 1 harness error.
# TG_PERF_DROP_KEYS=1 is a negative control: discard workload keys and verify
# that the input self-check fails. Every workload event needs a dispatch line;
# printable characters must be forwarded to the pane rather than consumed by a keymap.
# TG_PERF_SANDBOX=1 uses sandboxed panes, which share the live thegn.slice ceiling.

set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=test/perf/lib/thread-growth-ceiling.sh disable=SC1091
source "$HERE/lib/thread-growth-ceiling.sh"

# Two sampling backends, because the 0%-idle invariant is the hardest contract
# this project has and "unmeasured on that platform" is not a state it should be
# allowed to sit in:
#
#   linux  — /proc/PID/stat + /proc/PID/task/*/stat. Exact, and the only one
#            that can attribute cores to individual THREADS.
#   darwin — `top -l 2 -s <window> -pid`, whose second sample is CPU% averaged
#            over the interval (validated: ~95% for a spinning process, 0.0% for
#            a sleeping one). Same `cores_total` number, no per-thread breakdown:
#            macOS has no per-thread equivalent short of `sample`(1)/DTrace, and
#            neither survives SIP on an unsigned binary.
#
# Anything else still skips rather than failing with "no such file" noise.
case "$(uname -s)" in
Linux) SAMPLER=proc ;;
Darwin) SAMPLER=top ;;
*)
  echo "cpu-sample: no CPU sampler for $(uname -s) — skipping"
  exit 0
  ;;
esac

# shellcheck source=test/perf/lib/env.sh disable=SC1091
source "$HERE/lib/env.sh"
# shellcheck source=test/perf/lib/rss.sh disable=SC1091
source "$HERE/lib/rss.sh"
# shellcheck source=test/perf/lib/macos-resources.sh disable=SC1091
source "$HERE/lib/macos-resources.sh"
# shellcheck source=test/perf/lib/darwin-resources.sh disable=SC1091
source "$HERE/lib/darwin-resources.sh"
# shellcheck source=test/perf/lib/idle-cpu.sh disable=SC1091
source "$HERE/lib/idle-cpu.sh"
# shellcheck source=test/perf/lib/fixture.sh disable=SC1091
source "$HERE/lib/fixture.sh"
# shellcheck source=test/perf/lib/remote-idle-gate.sh disable=SC1091
source "$HERE/lib/remote-idle-gate.sh"
# Portable `script`/`timeout` wrapping — the util-linux vs BSD split.
# shellcheck source=test/lib/pty.sh disable=SC1091
source "$HERE/../lib/pty.sh"

SCENARIO=idle
BIN="${TG_PERF_BIN:-target/release/thegn}"
WORKTREES="${TG_PERF_WORKTREES:-14}"
DIRTY="${TG_PERF_DIRTY:-4}"
SETTLE_MS=2500
WINDOW_MS=8000 # long enough to average the dashboard's 4s sysinfo cadence
# cores; the encoded 0%-idle guard (FIXED, not baseline-derived). Observed idle
# on the 14-worktree fixture (release) is ~0.056 cores, dominated by the
# pre-warmed dashboard collector; a true event-loop spin regression would be
# 0.5-1.5 cores, far past this. Tighten once the dashboard poll is visibility-gated.
CEILING="$PERF_IDLE_CPU_CEILING"
WAKE_CEILING=""
CONTEXT_SWITCH_CEILING=""
DB_WRITE_CEILING=""
# Resource ceilings. FIXED guards like CEILING, never baseline-derived: a
# regressed baseline must not be able to raise the bar on a leak.
#
# A zombie child is a defect by definition — the process exited and nobody called
# `wait()` — so that ceiling is 0 and is not scenario-dependent. The growth
# ceilings are deltas across the sample window on an already-settled process:
# hydration and lazy opens happen during the settle, so a settled window that
# keeps adding children, fds or threads is accumulating, not warming up. They are
# small rather than zero because the ticker and the sysinfo collector legitimately
# open and close things mid-window.
ZOMBIE_CEILING=0
# Live children legitimately fluctuate — measured 0 -> 2 across a 45s idle window
# as the pane/git helpers come and go — so this is a coarse backstop, not the
# leak signal. ZOMBIE_CEILING is the leak signal: a zombie is never legitimate.
CHILD_GROWTH_CEILING=4
# Measured on a 14-worktree fixture: +2 over an 8s window, +1 over 45s — churn,
# not accumulation (a real leak would scale with the window, not shrink).
FD_GROWTH_CEILING=8
# General host growth is small and remains fixed. The daemon's Tokio pool can
# lazily add one worker per available CPU as pane traffic reaches it, so its
# ceiling is derived from the online CPU count below.
THREAD_GROWTH_CEILING=2
# Absolute ceilings across the window (the incident: 74 descriptors on thegn.db
# and its WAL, threads 53 -> 71 in 10 s). Measured on 2026-10-20 (release,
# 40 worktrees, LFS fixture on): db fds 13, thread peak 51 (alpha.12: 15, 52).
# The thread ceiling sits under the incident's 71 so it would have caught it.
DB_FD_CEILING=16
THREAD_PEAK_CEILING=64
DARWIN_FD_PEAK_CEILING=256
# Resident-memory ceiling, in KiB, applied to the host and to the daemon
# independently. DELIBERATELY EMPTY: every other ceiling here was fixed from a
# measured number, and there is no recorded RSS value yet (THE-2664 reports it
# first). A guessed default would either fail healthy runs or pass a real
# regression, so the gate exists and stays unset until the first `--record` run
# prints `rss_host_kb`; pass `--rss-ceiling KB` to enforce one.
RSS_CEILING=""
LFS_FIXTURE=0
NO_LFS_FIXTURE=0
# Reads per second. The incident sustained 26,063/s from the disk-size walk.
# Measured idle here: ~900/s over a 45s window, ~2,100/s over 8s — the cost is
# front-loaded just after the settle, so the ceiling has to clear the short-window
# case. 5,000 does, and still catches the incident by 5x.
SYSCR_RATE_CEILING=5000
# Idle process starts are forbidden in the soak window. This ceiling is fixed
# by doctrine, not measured from a baseline, and is deliberately not a CLI knob.
SPAWN_RATE_CEILING=0
# One strace recipe for both processes. Every flag is load-bearing:
#   -f                follow forks (git/podman/... are children of thegn)
#   -qq               silence "Process N attached/exited" tracer chatter
#   --seccomp-bpf     only the filtered syscalls stop; idle cost stays ~zero
#   -ttt              epoch timestamps, comparable with the window's `date +%s.%N`
#   -s 4096           NO string truncation: the default 32-char limit turns the
#                     trampoline's long paths into `"..."...`
#   -e signal=none    `-qq` does NOT suppress `--- SIGCHLD ---` lines; this does
#   -e trace=...      execve = the spawn; clone/clone3/fork/vfork give the
#                     pid->parent map that separates pane-shell subtrees (rc files,
#                     prompt hooks) from thegn's own spawns -- see spawn-trace.py
# KNOWN LIMITATION: ptrace neutralises setuid, so `sudo -n podman` (the rootful
# probe) fails under the tracer, rootful podman is cached Absent, and the run
# under-counts the spawns a production (untraced) thegn makes. Rootless
# `podman ps` / `docker ps` are still seen; a green result here is therefore a
# floor, not proof that no setuid helper is ever spawned.
SPAWN_STRACE_FLAGS="-f -qq --seccomp-bpf -ttt -s 4096 -e signal=none -e trace=execve,clone,clone3,fork,vfork"
RECORD=0
JSON_ONLY=0
BASELINE_DIR="$HERE/baselines"
THREAD_GROWTH_CEILING_GIVEN=0
SAMPLE_DAEMON=0
DARWIN_RESOURCES=0

while [ $# -gt 0 ]; do
  case "$1" in
  --scenario)
    SCENARIO="$2"
    shift 2
    ;;
  --bin)
    BIN="$2"
    shift 2
    ;;
  --worktrees)
    WORKTREES="$2"
    shift 2
    ;;
  --dirty)
    DIRTY="$2"
    shift 2
    ;;
  --settle-ms)
    SETTLE_MS="$2"
    shift 2
    ;;
  --window-ms)
    WINDOW_MS="$2"
    shift 2
    ;;
  --ceiling)
    CEILING="$2"
    shift 2
    ;;
  --wake-ceiling)
    WAKE_CEILING="$2"
    shift 2
    ;;
  --context-switch-ceiling)
    CONTEXT_SWITCH_CEILING="$2"
    shift 2
    ;;
  --db-write-ceiling)
    DB_WRITE_CEILING="$2"
    shift 2
    ;;
  --zombie-ceiling)
    ZOMBIE_CEILING="$2"
    shift 2
    ;;
  --child-growth-ceiling)
    CHILD_GROWTH_CEILING="$2"
    shift 2
    ;;
  --fd-growth-ceiling)
    FD_GROWTH_CEILING="$2"
    shift 2
    ;;
  --thread-growth-ceiling)
    THREAD_GROWTH_CEILING="$2"
    THREAD_GROWTH_CEILING_GIVEN=1
    shift 2
    ;;
  --syscr-rate-ceiling)
    SYSCR_RATE_CEILING="$2"
    shift 2
    ;;
  --db-fd-ceiling)
    DB_FD_CEILING="$2"
    shift 2
    ;;
  --thread-peak-ceiling)
    THREAD_PEAK_CEILING="$2"
    shift 2
    ;;
  --rss-ceiling)
    RSS_CEILING="$2"
    shift 2
    ;;
  --no-lfs-fixture)
    LFS_FIXTURE=0
    NO_LFS_FIXTURE=1
    shift
    ;;
  --sample-daemon)
    SAMPLE_DAEMON=1
    shift
    ;;
  --darwin-resources)
    DARWIN_RESOURCES=1
    shift
    ;;
  --record)
    RECORD=1
    shift
    ;;
  --json)
    JSON_ONLY=1
    shift
    ;;
  --baseline-dir)
    BASELINE_DIR="$2"
    shift 2
    ;;
  *)
    echo "cpu-sample: unknown arg: $1" >&2
    exit 1
    ;;
  esac
done

HOST_THREAD_GROWTH_CEILING="$THREAD_GROWTH_CEILING"
for ceiling_name in ZOMBIE_CEILING CHILD_GROWTH_CEILING FD_GROWTH_CEILING \
  THREAD_GROWTH_CEILING SYSCR_RATE_CEILING DB_FD_CEILING THREAD_PEAK_CEILING; do
  ceiling_value="${!ceiling_name}"
  if [[ ! "$ceiling_value" =~ ^[0-9]+$ ]]; then
    echo "FAIL: $ceiling_name must be a non-negative decimal integer" >&2
    exit 1
  fi
done
if [[ ! $WORKTREES =~ ^(0|[1-9][0-9]*)$ ]]; then
  echo 'cpu-sample: --worktrees must be a non-negative decimal count' >&2
  exit 1
fi
case "$RSS_CEILING" in
'' | *[!0-9]*)
  if [ -n "$RSS_CEILING" ]; then
    echo 'cpu-sample: --rss-ceiling must be a non-negative integer in KiB' >&2
    exit 1
  fi
  ;;
esac

# A Tokio worker can be created lazily for each available CPU. Keep that
# allowance on the daemon only; the host retains its fixed +2 default.
DAEMON_THREAD_GROWTH_CEILING="$(perf_thread_growth_ceiling "$SCENARIO" \
  "$THREAD_GROWTH_CEILING_GIVEN" "$THREAD_GROWTH_CEILING")"

SPAWN_ENABLED=0
SPAWN_JSON="null"
SPAWN_FAIL=0
SPAWN_IDLE_GATE=0
if [ "$SCENARIO" = soak ] || [ "$SCENARIO" = soak-daemon ] || [ "$SCENARIO" = idle-remote ]; then
  SPAWN_ENABLED=1
elif [ "$SCENARIO" = idle ] && [ "$WINDOW_MS" -eq 300000 ]; then
  SPAWN_ENABLED=1
fi
if [ "$SCENARIO" = idle ] && [ "$WINDOW_MS" -eq 300000 ]; then SPAWN_IDLE_GATE=1; fi
if [ "$SPAWN_ENABLED" = 1 ]; then
  case "$SAMPLER" in
  top)
    SPAWN_JSON='{"status":"pending","method":"eslogger","count":null,"ceiling":0,"offenders":[]}'
    ;;
  proc)
    if ! command -v strace >/dev/null 2>&1; then
      echo 'FAIL: spawn-rate axis requires strace; re-enter nix develop after the devShell change' >&2
      if [ "$JSON_ONLY" = 1 ]; then
        printf '%s\n' '{"spawn_rate":{"status":"failed","method":"strace","count":null,"ceiling":0,"offenders":[],"error":"strace missing"}}'
      fi
      exit 2
    fi
    STRACE_BIN="$(command -v strace)"
    ;;
  esac
fi
if [ "$SAMPLER" = top ] && [ "$SPAWN_ENABLED" = 1 ] && [ "$SPAWN_IDLE_GATE" != 1 ]; then
  # Endpoint Security collection belongs to the native five-minute idle gate.
  # Short Darwin soak runs keep their CPU/resource measurements independent.
  SPAWN_JSON='{"status":"not_measured","method":"eslogger","count":null,"ceiling":0,"offenders":[]}'
  SPAWN_ENABLED=0
fi

# `soak` is `steady-workload` given room to accumulate: the resource counters are
# deltas, so a leak of one child per diff is only visible if enough diffs happen
# and enough worktrees exist to keep the scan lanes busy. Scenario defaults apply
# only where the caller did not ask for a value, so an explicit flag always wins.
if [ "$SCENARIO" = soak ] || [ "$SCENARIO" = soak-daemon ] || [ "$SCENARIO" = idle-remote ]; then
  if [ "$SCENARIO" != idle-remote ]; then
    [ "$NO_LFS_FIXTURE" = 1 ] || LFS_FIXTURE=1
  fi
  [ "$WORKTREES" = "${TG_PERF_WORKTREES:-14}" ] && WORKTREES=40
  [ "$WINDOW_MS" = 8000 ] && WINDOW_MS=60000
fi

BIN_ABS="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
[ -x "$BIN_ABS" ] || {
  echo "cpu-sample: binary not executable: $BIN_ABS" >&2
  exit 1
}
case "$(basename "$(dirname "$BIN_ABS")")" in
release) BUILD=release ;;
debug) BUILD=debug ;;
*) BUILD=unknown ;;
esac
if { [ -n "$CONTEXT_SWITCH_CEILING" ] || [ -n "$DB_WRITE_CEILING" ]; } && [ "$SAMPLER" != proc ]; then
  echo 'FAIL: context-switch and WAL write gates require Linux procfs' >&2
  exit 1
fi

CLK_TCK="$(getconf CLK_TCK 2>/dev/null || echo 100)"
GIT_SHA="$(git -C "$HERE" rev-parse --short HEAD 2>/dev/null || echo unknown)"

perf_make_tmp
perf_trap_cleanup
PERF_SAMPLER_JOBS=""
PERF_OWNED_DAEMON_PID=""
PERF_SOCK_DIR=""
trap perf_cleanup EXIT
HOST_TAG="$(perf_host_tag)"
OS_TAG="$(uname -s) $(uname -m)"
REPO="$(perf_build_fixture "$WORKTREES" "$DIRTY")"
if [ "$LFS_FIXTURE" = 1 ]; then perf_add_lfs_fixture "$REPO"; fi

command -v script >/dev/null 2>&1 || {
  echo "cpu-sample: script(1) not found" >&2
  exit 1
}

PIDFILE="$PERF_TMP/thegn.pid"
TRACE_UI_FILE="$PERF_TMP/ui.execve"
TRACE_UI_PIDFILE="$PERF_TMP/ui.strace.pid"
# The adaptive settle can extend to SETTLE_CAP_MS (20s), so the run window has to
# cover the cap rather than the requested settle — otherwise thegn exits mid-sample
# on exactly the slow-hydration runs the adaptive settle exists for.
# Total settle is max(SETTLE_MS, 20000): the adaptive loop starts its count at
# SETTLE_MS and only runs while under the 20 s cap, so an explicit --settle-ms
# past the cap is used as-is. Ignoring SETTLE_MS here made any --settle-ms above
# ~20 s exit thegn mid-measurement.
SETTLE_MAX_MS=$((SETTLE_MS > 20000 ? SETTLE_MS : 20000))
# THEGN_BENCH_RUN_MS counts from thegn's OWN start, but the harness's clock also
# carries launch/attach lag, the adaptive settle's whole-second overshoot past the
# cap (it exits at 20.5 s, not 20 s), and per-sample overhead under load. The old
# 1.5 s tail was smaller than that, so thegn self-exited a little before the
# window ended ("thegn exited before the spawn-rate idle window ended") and every
# number from that run under-measured. The harness SIGTERMs thegn when done, so a
# long tail costs nothing; 30 s covers any observed lag with room to spare.
# Includes the paced input phase (~1.7 s for the seventeen-event steady file,
# ~0.7 s for soak-daemon); the 30 s tail absorbs the difference.
KEY_PHASE_MAX_MS=41000
if [ "$SCENARIO" = idle ] || [ "$SCENARIO" = steady-workload ] || [ "$SCENARIO" = soak ] || [ "$SCENARIO" = soak-daemon ]; then
  RUN_MS=$((SETTLE_MAX_MS + 1000 + WINDOW_MS + KEY_PHASE_MAX_MS + 30000))
else
  RUN_MS=$((SETTLE_MAX_MS + 1000 + WINDOW_MS + 30000))
fi
DEADLINE_S=$(((RUN_MS / 1000) + 10)) # hard safety net

# Launch thegn under a PTY (termwiz refuses to start without one); the inner
# shell backgrounds thegn and records its PID so the sampler can find it.
# THEGN_BENCH_RUN_MS makes thegn run the full loop — ticker, hydration, tokio
# pool — then exit cleanly on its own. THEGN_NO_DAEMON: the bench-window exit
# detaches daemon panes — each run would strand a never-reaped session (and its
# daemon) in the bench state dir.
#
# Through `pty_run`/`pty_timeout_bin` rather than `script -qec` + `timeout`
# directly: both are util-linux spellings that BSD/macOS rejects outright
# ("illegal option -- e"), which is how this harness reported "thegn did not
# start" on a Mac when the real failure was its own launch line. `just bench`
# already routes through the same helpers.
# `soak-daemon` is the one scenario that LEAVES the daemon enabled, because the
# daemon is the process the other scenarios structurally cannot see — and it is
# the one that lives for days, so a per-event leak there is the worst kind. It
# is safe to enable only because `perf_make_tmp` now isolates XDG_RUNTIME_DIR;
# without that the daemon socket resolves into the developer's real
# /run/user/<uid> and this would attach to their live session's daemon.
if [ "$SCENARIO" = soak-daemon ] || [ "$SCENARIO" = idle-remote ] || [ "$SAMPLE_DAEMON" = 1 ]; then
  NO_DAEMON=""
else
  NO_DAEMON="THEGN_NO_DAEMON=1"
fi
WORKLOAD=0
if [ "$SCENARIO" = idle ] || [ "$SCENARIO" = steady-workload ] || [ "$SCENARIO" = soak ] || [ "$SCENARIO" = soak-daemon ]; then
  WORKLOAD=1
  FIFO="$PERF_TMP/input.fifo"
  mkfifo "$FIFO"
fi
LOG_ENV=""
if [ "$WORKLOAD" = 1 ]; then
  LOG_ENV=THEGN_LOG=thegn::input=debug
fi
if [ -n "$WAKE_CEILING" ]; then
  if [ "$SCENARIO" = idle-remote ]; then
    LOG_ENV='THEGN_PERF=1 THEGN_PERF_INTERVAL_MS=2000 THEGN_LOG=thegn::perf=debug,thegn::perf::rt=info,thegn::hydrate=debug'
  else
    LOG_ENV='THEGN_PERF=1 THEGN_PERF_INTERVAL_MS=2000 THEGN_LOG=thegn::perf=debug,thegn::hydrate=debug'
  fi
fi

# Resolve and configure the isolated daemon socket before the UI starts: config
# is read once at startup, and the UI must see the same path the harness binds.
DAEMON_LAUNCHER=""
DAEMON_SOCK=""
if [ "$SCENARIO" = soak-daemon ] || [ "$SCENARIO" = idle-remote ] || [ "$SAMPLE_DAEMON" = 1 ]; then
  mkdir -p "$XDG_RUNTIME_DIR/thegn"
  DAEMON_SOCK="$XDG_RUNTIME_DIR/thegn/perf.sock"
  if [ "${#DAEMON_SOCK}" -gt 100 ]; then
    PERF_SOCK_DIR="$(mktemp -d /tmp/tgpd.XXXXXX)"
    chmod 700 "$PERF_SOCK_DIR"
    DAEMON_SOCK="$PERF_SOCK_DIR/d.sock"
  fi
  mkdir -p "$(dirname "$DAEMON_SOCK")"
  chmod 700 "$(dirname "$DAEMON_SOCK")"
  mkdir -p "$XDG_CONFIG_HOME/thegn"
  DAEMON_SOCK_CONFIG="${DAEMON_SOCK//\\/\\\\}"
  DAEMON_SOCK_CONFIG="${DAEMON_SOCK_CONFIG//\"/\\\"}"
  printf '[daemon]\nsocket = "%s"\n' "$DAEMON_SOCK_CONFIG" >"$XDG_CONFIG_HOME/thegn/config.toml"
fi
perf_sandbox_off_default
if [ "$SCENARIO" = idle-remote ]; then
  perf_configure_remote_idle
  SCENARIO_ENV="$PERF_REMOTE_TOKENS PATH=$PERF_REMOTE_PATH"
else
  SCENARIO_ENV=""
fi
if [ "$SCENARIO" = soak ] || [ "$SCENARIO" = soak-daemon ] || [ "$SCENARIO" = idle-remote ]; then
  # The first auto-fetch's per-worktree remote probes belong outside the soak window.
  printf '\n[git]\nauto_fetch = false\n' >>"$XDG_CONFIG_HOME/thegn/config.toml"
fi
perf_seed_fixture_registry "$WORKTREES" "$BIN_ABS" "$REPO"
perf_check_systemd_calls
LOG_FILE="$XDG_STATE_HOME/thegn/logs/thegn.log"
rm -f -- "$LOG_FILE"
# Verify registry adoption in a short instrumented launch so idle measurements
# retain their original no-sink environment.
# Usage switch: TG_PERF_SANDBOX=1 measures sandboxed panes and requires the
# Sandbox-on runs use cgroupfs and fail closed on systemd calls; the harness
# verifies the shim log before reporting a result.
VERIFY_PIDFILE="$PERF_TMP/verify.pid"
printf -v VERIFY_INNER 'cd %q; stty rows 50 cols 200; env THEGN_NO_DAEMON=1 THEGN_BENCH_RUN_MS=30000 THEGN_LOG=thegn::hydrate=debug %q & echo $! > %q; wait' \
  "$REPO" "$BIN_ABS" "$VERIFY_PIDFILE"
TIMEOUT_BIN="$(pty_timeout_bin)"
VERIFY_TIMEOUT_S=$(((SETTLE_MAX_MS / 1000) + 10))
set -m
if [ -n "$TIMEOUT_BIN" ]; then
  # `$0`/`$1` are the bash -c positionals bound by the arguments below.
  # shellcheck disable=SC2016
  "$TIMEOUT_BIN" "${VERIFY_TIMEOUT_S}s" bash -c 'source "$0"; pty_run "$1"' \
    "$HERE/../lib/pty.sh" "$VERIFY_INNER" </dev/null >/dev/null 2>&1 &
else
  # shellcheck disable=SC2016 # $0/$1 expand in the inner bash, not here
  bash -c 'source "$0"; pty_run "$1"' \
    "$HERE/../lib/pty.sh" "$VERIFY_INNER" </dev/null >/dev/null 2>&1 &
fi
VERIFY_LAUNCHER=$!
set +m
perf_track_process_group "$VERIFY_LAUNCHER" "$VERIFY_PIDFILE"
perf_watch_process_group "$VERIFY_LAUNCHER" "$VERIFY_TIMEOUT_S" "$VERIFY_PIDFILE"
EXPECTED_WORKTREES=$((WORKTREES + 1))
WORKTREES_COLLECTED=0
VERIFY_POLLS=$(((SETTLE_MAX_MS + 199) / 200))
for _ in $(seq 1 "$VERIFY_POLLS"); do
  if [ -f "$LOG_FILE" ] && awk -v expected="$EXPECTED_WORKTREES" \
    'index($0, "sidebar status collected") && match($0, "(^|[[:space:]])(worktrees|considered)=" expected "([[:space:]]|$)") { found = 1 } END { exit !found }' \
    "$LOG_FILE"; then
    WORKTREES_COLLECTED="$EXPECTED_WORKTREES"
    break
  fi
  sleep 0.2
done
if [ "$WORKTREES_COLLECTED" != "$EXPECTED_WORKTREES" ]; then
  perf_stop_process_group "$VERIFY_LAUNCHER" "$VERIFY_PIDFILE"
  echo "FAIL: sidebar status did not collect worktrees=$EXPECTED_WORKTREES in $LOG_FILE" >&2
  if [ "$JSON_ONLY" = 1 ]; then
    printf '{"worktrees_collected":{"status":"failed","expected":%s}}\n' "$EXPECTED_WORKTREES"
  fi
  exit 1
fi
# THE-2778 bounds sidebar hydration to two actual scans. The collection log is
# emitted once per hydration and is already enabled by the isolated verify run.
if ! awk '
  index($0, "sidebar status collected") {
    if (match($0, /scanned=[0-9]+/)) {
      n = substr($0, RSTART + 8, RLENGTH - 8) + 0
      if (n > 2) failed = 1
      seen++
    } else {
      failed = 1
    }
  }
  END { if (failed || seen == 0) exit 1 }
' "$LOG_FILE"; then
  perf_stop_process_group "$VERIFY_LAUNCHER" "$VERIFY_PIDFILE"
  echo "FAIL: sidebar hydration scanned more than 2 worktrees or had no scan count in $LOG_FILE" >&2
  exit 1
fi
perf_stop_process_group "$VERIFY_LAUNCHER" "$VERIFY_PIDFILE"
MEASURE_LOG_LINE_START=0
if [ -n "$WAKE_CEILING" ] && [ -f "$LOG_FILE" ]; then
  MEASURE_LOG_LINE_START="$(wc -l <"$LOG_FILE")"
fi
if [ "$SCENARIO" = idle-remote ]; then
  # The fixture registry warm-up starts plugins too; discard its marker so only
  # the measured client can satisfy the resident-plugin admission check.
  rm -f -- "$XDG_STATE_HOME/thegn/plugins/idle-fixture/fixture.pid"
fi
if [ "$SPAWN_ENABLED" = 1 ] && [ "$SAMPLER" = proc ]; then
  # `$1`/`$@` are the bash -c positionals passed after `$0`, not outer values.
  # shellcheck disable=SC2016
  printf -v INNER \
    'cd %q; stty rows 50 cols 200; env THEGN_BENCH_RUN_MS=%q %s %s %s %q %s -o %q bash -c '\''echo $$ > "$1"; shift; exec "$@"'\'' _ %q %q & echo $! > %q; wait' \
    "$REPO" "$RUN_MS" "$NO_DAEMON" "$LOG_ENV" "$SCENARIO_ENV" "$STRACE_BIN" "$SPAWN_STRACE_FLAGS" "$TRACE_UI_FILE" "$PIDFILE" "$BIN_ABS" "$TRACE_UI_PIDFILE"
else
  if [ "$WORKLOAD" = 1 ]; then
    printf -v INNER \
      'cd %q; stty rows 50 cols 200; env THEGN_BENCH_RUN_MS=%q %s %s %s %q & echo $! > %q; wait' \
      "$REPO" "$RUN_MS" "$NO_DAEMON" "$LOG_ENV" "$SCENARIO_ENV" "$BIN_ABS" "$PIDFILE"
  else
    printf -v INNER \
      'cd %q; stty rows 50 cols 200; env THEGN_BENCH_RUN_MS=%q %s %s %s %q & echo $! > %q; wait' \
      "$REPO" "$RUN_MS" "$NO_DAEMON" "$LOG_ENV" "$SCENARIO_ENV" "$BIN_ABS" "$PIDFILE"
  fi
fi
TIMEOUT_BIN="$(pty_timeout_bin)"
# Single quotes are deliberate: $0/$1 are the INNER bash's positionals, bound by
# the two arguments below, not this shell's. (Same idiom as flood.sh.)
# shellcheck disable=SC2016
set -m
if [ -n "$TIMEOUT_BIN" ]; then
  if [ "$WORKLOAD" = 1 ]; then
    # shellcheck disable=SC2016 # $0/$1 expand in the inner bash, not here
    "$TIMEOUT_BIN" "${DEADLINE_S}s" bash -c 'source "$0"; pty_run "$1"' \
      "$HERE/../lib/pty.sh" "$INNER" < <(cat "$FIFO") >/dev/null 2>&1 &
  else
    # shellcheck disable=SC2016 # $0/$1 expand in the inner bash, not here
    "$TIMEOUT_BIN" "${DEADLINE_S}s" bash -c 'source "$0"; pty_run "$1"' \
      "$HERE/../lib/pty.sh" "$INNER" </dev/null >/dev/null 2>&1 &
  fi
else
  # No timeout binary: the bench window (THEGN_BENCH_RUN_MS) still exits on its
  # own, so we lose only the belt-and-braces deadline.
  if [ "$WORKLOAD" = 1 ]; then
    # shellcheck disable=SC2016 # $0/$1 expand in the inner bash, not here
    bash -c 'source "$0"; pty_run "$1"' "$HERE/../lib/pty.sh" "$INNER" < <(cat "$FIFO") >/dev/null 2>&1 &
  else
    # shellcheck disable=SC2016 # $0/$1 expand in the inner bash, not here
    bash -c 'source "$0"; pty_run "$1"' "$HERE/../lib/pty.sh" "$INNER" </dev/null >/dev/null 2>&1 &
  fi
fi
LAUNCHER=$!
set +m
perf_track_process_group "$LAUNCHER" "$PIDFILE"
perf_watch_process_group "$LAUNCHER" "$DEADLINE_S" "$PIDFILE"
if [ "$WORKLOAD" = 1 ]; then
  exec 3>"$FIFO"
fi

# `soak-daemon` starts an isolated daemon and the workload input opens panes on
# it. Use the configured socket so the UI and daemon resolve the same path.
if [ "$SCENARIO" = soak-daemon ] || [ "$SCENARIO" = idle-remote ] || [ "$SAMPLE_DAEMON" = 1 ]; then
  if [ "$SPAWN_ENABLED" = 1 ] && [ "$SAMPLER" = proc ]; then
    TRACE_DAEMON_FILE="$PERF_TMP/daemon.execve"
    DAEMON_PIDFILE="$PERF_TMP/daemon.pid"
    # The tracer's argv ALSO contains the isolated socket path, so matching argv
    # (find_daemon_pid) would pick up strace -- and strace has 1 child, 0 zombies
    # and 1 thread, passing every ceiling the daemon exists to be held to. Same
    # trampoline as the UI: the daemon records its OWN pid, then exec()s into it.
    # shellcheck disable=SC2016,SC2086
    env $SCENARIO_ENV $LOG_ENV "$STRACE_BIN" $SPAWN_STRACE_FLAGS -o "$TRACE_DAEMON_FILE" \
      bash -c 'echo $$ > "$1"; shift; exec "$@"' _ "$DAEMON_PIDFILE" \
      "$BIN_ABS" daemon --socket "$DAEMON_SOCK" </dev/null >/dev/null 2>&1 &
  else
    DAEMON_PIDFILE=""
    # shellcheck disable=SC2086
    env $SCENARIO_ENV $LOG_ENV "$BIN_ABS" daemon --socket "$DAEMON_SOCK" </dev/null >/dev/null 2>&1 &
  fi
  DAEMON_LAUNCHER=$!
  PERF_OWNED_DAEMON_PID="$DAEMON_LAUNCHER"
  # The socket is the readiness signal; the UI attaches to the same path.
  for _ in $(seq 1 100); do
    [ -S "$DAEMON_SOCK" ] && break
    sleep 0.1
  done
  if [ ! -S "$DAEMON_SOCK" ]; then
    echo "FAIL: pane daemon never bound $DAEMON_SOCK" >&2
    if [ "$JSON_ONLY" = 1 ]; then
      printf '%s\n' '{"input":{"status":"failed","error":"daemon never bound"}}'
    fi
    perf_stop_process_group "$LAUNCHER" "$PIDFILE"
    exec 3>&-
    kill "$DAEMON_LAUNCHER" 2>/dev/null || true
    wait "$DAEMON_LAUNCHER" 2>/dev/null || true
    exit 1
  fi
  DAEMON_READY_EPOCH="$(date +%s.%N)"
fi

# Wait for the PID file (thegn up).
for _ in $(seq 1 100); do
  [ -s "$PIDFILE" ] && break
  sleep 0.05
done
PID="$(cat "$PIDFILE" 2>/dev/null || true)"
if [ -z "$PID" ] || ! kill -0 "$PID" 2>/dev/null; then
  if [ "$SPAWN_ENABLED" = 1 ] && [ "$SAMPLER" = proc ]; then
    echo 'FAIL: spawn-rate UI tracer failed to start thegn' >&2
    if [ "$JSON_ONLY" = 1 ]; then
      printf '%s\n' '{"spawn_rate":{"status":"failed","method":"strace","count":null,"ceiling":0,"offenders":[],"roots":1,"error":"tracer failed to start target"}}'
    fi
  else
    echo "cpu-sample: thegn did not start" >&2
  fi
  perf_stop_process_group "$LAUNCHER" "$PIDFILE"
  if [ "$WORKLOAD" = 1 ]; then exec 3>&-; fi
  if [ -n "$DAEMON_LAUNCHER" ]; then
    kill "$DAEMON_LAUNCHER" 2>/dev/null || true
    wait "$DAEMON_LAUNCHER" 2>/dev/null || true
  fi
  [ "$SPAWN_ENABLED" = 1 ] && exit 2
  exit 1
fi

proc_running() { # true only for a live, non-zombie process
  local state
  kill -0 "$1" 2>/dev/null || return 1
  if [ -r "/proc/$1/stat" ]; then
    state="$(awk '{ s=$0; sub(/^.*\) /,"",s); split(s,a," "); print a[1] }' "/proc/$1/stat" 2>/dev/null || true)"
    [ -n "$state" ] && [ "$state" != Z ]
  else
    # No /proc (macOS): ask ps, and reject a zombie (state starts with Z).
    state="$(ps -o stat= -p "$1" 2>/dev/null | tr -d ' ' || true)"
    [ -n "$state" ] && [ "${state#Z}" = "$state" ]
  fi
}

REMOTE_FIXTURE_STATE=not-applicable
REMOTE_PLUGIN_PIDFILE="$XDG_STATE_HOME/thegn/plugins/idle-fixture/fixture.pid"
if [ "$SCENARIO" = idle-remote ]; then
  REMOTE_FIXTURE_STATE=skipped
  for _ in $(seq 1 100); do
    [ -s "$REMOTE_PLUGIN_PIDFILE" ] && break
    sleep 0.1
  done
  REMOTE_PLUGIN_PID="$(cat "$REMOTE_PLUGIN_PIDFILE" 2>/dev/null || true)"
  if [ -z "$REMOTE_PLUGIN_PID" ] || ! proc_running "$REMOTE_PLUGIN_PID"; then
    echo 'FAIL: remote-idle resident plugin was skipped or exited before measurement' >&2
    SPAWN_FAIL=1
  else
    REMOTE_FIXTURE_STATE=ready
  fi
fi

# --- resource accumulation --------------------------------------------------
# One awk pass over the whole process table rather than a `cat` per pid: this runs
# with ~900 processes live and is called at both ends of the window.
#
# `sub(/^[0-9]+ \(.*\) /)` is deliberately greedy — a comm can contain both spaces
# and parens, so only the LAST ") " is the real delimiter. After it, field 1 is the
# state and field 2 the ppid.
proc_children() { # $1 = pid -> "children zombies"
  awk -v target="$1" '
    FNR == 1 {
      s = $0; sub(/^[0-9]+ \(.*\) /, "", s); split(s, a, " ")
      if (a[2] == target) { c++; if (a[1] == "Z") z++ }
    }
    END { printf "%d %d", c + 0, z + 0 }
  ' /proc/[0-9]*/stat 2>/dev/null || printf '0 0'
}

# fds by class, because "47 fds" says nothing about which subsystem is leaking.
# `thegn.db` is called out by name: the incident held 64 connections to it.
proc_fds() { # $1 = pid -> "total db procfs sock pipe"
  local total=0 db=0 pr=0 sk=0 pi=0 link target
  for link in "/proc/$1/fd"/*; do
    [ -e "$link" ] || continue # glob stays literal if the process vanished
    total=$((total + 1))
    target="$(readlink "$link" 2>/dev/null)" || continue
    case "$target" in
    *thegn.db*) db=$((db + 1)) ;;
    /proc/*) pr=$((pr + 1)) ;;
    socket:*) sk=$((sk + 1)) ;;
    pipe:*) pi=$((pi + 1)) ;;
    esac
  done
  printf '%d %d %d %d %d' "$total" "$db" "$pr" "$sk" "$pi"
}

proc_threads() { # $1 = pid -> live thread count
  local n=0 d
  for d in "/proc/$1/task"/*; do
    [ -e "$d" ] || continue
    n=$((n + 1))
  done
  printf '%d' "$n"
}

# shellcheck source=test/perf/lib/thread-stability.sh disable=SC1091
source "$HERE/lib/thread-stability.sh"

# Read-syscall COUNT, not bytes. The runaway instance had made 4.5 TB of `rchar`
# against 0.6 MB/s of real disk — i.e. it was re-reading the page cache, which
# shows up in the syscall count and not in any I/O-bytes metric.
proc_syscr() { # $1 = pid -> cumulative read syscalls
  awk '/^syscr:/ { print $2; found = 1 } END { if (!found) print 0 }' "/proc/$1/io" 2>/dev/null || echo 0
}

# The pane daemon this run started, or empty.
#
# Matched on OUR isolated socket path appearing in the process's argv — not on
# the name `thegn daemon`, which would also match the developer's live daemon
# and turn this gate into a reading of whatever their session happens to be
# doing. `DAEMON_SOCK` is unique per run, and the UI
# passes the resolved socket path to the daemon it spawns, so the match is exact.
find_daemon_pid() {
  local d
  [ -n "$DAEMON_SOCK" ] || return 1
  for d in /proc/[0-9]*; do
    [ -r "$d/cmdline" ] || continue
    # NUL-separated argv; translate so a plain grep works.
    if tr '\0' ' ' <"$d/cmdline" 2>/dev/null | grep -q -F -- "$DAEMON_SOCK"; then
      printf '%s' "${d##*/}"
      return 0
    fi
  done
  return 1
}

res_sample() { # $1 = pid -> "children zombies fdtotal fddb fdproc fdsock fdpipe threads syscr"
  printf '%s %s %s %s' \
    "$(proc_children "$1")" "$(proc_fds "$1")" "$(proc_threads "$1")" "$(proc_syscr "$1")"
}

# Peak resident memory over the window, sampled once a second rather than
# inferred from the two boundary reads: memory climbs while hydration finishes
# and settles again, so a ceiling that only ever sees the endpoints would miss
# exactly the shape it exists to catch. The loop is bounded by the sample count,
# so a killed run cannot leave it spinning, and it forks (costing the harness
# CPU, never thegn's) rather than touching the target.
rss_peak_sampler() { # $1 = pid, $2 = 1s samples, $3 = file to receive the peak
  local pid="$1" samples="$2" out="$3" peak=0 v i
  for ((i = 0; i < samples; i++)); do
    v="$(proc_rss_kb "$pid")"
    if [ "$v" -gt "$peak" ]; then peak="$v"; fi
    sleep 1
  done
  printf '%s\n' "$peak" >"$out"
}

rss_peak_until() { # $1 = pid, $2 = shared epoch deadline, $3 = output file
  local pid="$1" deadline="$2" out="$3" peak=0 value
  while [ "$(date +%s)" -lt "$deadline" ]; do
    value="$(proc_rss_kb "$pid")"
    case "$value" in '' | *[!0-9]* | 0) return 1 ;; esac
    [ "$value" -le "$peak" ] || peak="$value"
    sleep 0.2
  done
  printf '%s\n' "$peak" >"$out"
}

mac_thread_peak_sampler() { # $1 = pid, $2 = shared epoch deadline, $3 = output file
  local pid="$1" deadline="$2" out="$3" peak=0 value
  while [ "$(date +%s)" -lt "$deadline" ]; do
    value="$(perf_macos_thread_count "$pid")" || return 1
    [ "$value" -le "$peak" ] || peak="$value"
    sleep 0.2
  done
  printf '%s\n' "$peak" >"$out"
}

if [ "$SCENARIO" = idle ] || [ "$SCENARIO" = steady-workload ] || [ "$SCENARIO" = soak ] || [ "$SCENARIO" = soak-daemon ]; then
  # Allow a first frame, then dismiss onboarding before counting dispatcher
  # output: onboarding-consumed keys do not reach the keymap logger.
  KEYS="$HERE/scenarios/steady-workload.keys"
  if [ "$SCENARIO" = soak-daemon ]; then
    KEYS="$HERE/scenarios/soak-daemon.keys"
  fi
  if ! EXPECTED_EVENTS="$(python3 "$HERE/lib/key-events.py" count "$KEYS")"; then
    echo 'FAIL: could not read workload keys' >&2
    if [ "$JSON_ONLY" = 1 ]; then printf '%s\n' '{"input":{"status":"failed"}}'; fi
    perf_stop_process_group "$LAUNCHER" "$PIDFILE"
    exec 3>&-
    if [ -n "$DAEMON_LAUNCHER" ]; then
      "$BIN_ABS" daemon stop >/dev/null 2>&1 || kill "$DAEMON_LAUNCHER" 2>/dev/null || true
      wait "$DAEMON_LAUNCHER" 2>/dev/null || true
    fi
    exit 1
  fi
  if ! EXPECTED_CHARS="$(python3 "$HERE/lib/key-events.py" chars "$KEYS")"; then
    echo 'FAIL: could not read workload keys' >&2
    if [ "$JSON_ONLY" = 1 ]; then printf '%s\n' '{"input":{"status":"failed"}}'; fi
    perf_stop_process_group "$LAUNCHER" "$PIDFILE"
    exec 3>&-
    if [ -n "$DAEMON_LAUNCHER" ]; then
      "$BIN_ABS" daemon stop >/dev/null 2>&1 || kill "$DAEMON_LAUNCHER" 2>/dev/null || true
      wait "$DAEMON_LAUNCHER" 2>/dev/null || true
    fi
    exit 1
  fi
  sleep 3
  printf '\033' >&3
  sleep 0.8
  printf '\033' >&3
  sleep 0.8
  LOG_FILE="$XDG_STATE_HOME/thegn/logs/thegn.log"
  ESC="$(printf '\033')"
  LOG_LINES=0
  [ -f "$LOG_FILE" ] && LOG_LINES="$(wc -l <"$LOG_FILE" | tr -d ' ')"
  KEYS_BYTES="$(wc -c <"$KEYS" | tr -d ' ')"
  if [ "${TG_PERF_DROP_KEYS:-}" = 1 ]; then
    cat "$KEYS" >/dev/null
  elif ! python3 "$HERE/lib/key-events.py" write "$KEYS" 3; then
    echo 'FAIL: could not write keys to the pty master' >&2
    if [ "$JSON_ONLY" = 1 ]; then printf '%s\n' '{"input":{"status":"failed"}}'; fi
    perf_stop_process_group "$LAUNCHER" "$PIDFILE"
    exec 3>&-
    if [ -n "$DAEMON_LAUNCHER" ]; then
      "$BIN_ABS" daemon stop >/dev/null 2>&1 || kill "$DAEMON_LAUNCHER" 2>/dev/null || true
      wait "$DAEMON_LAUNCHER" 2>/dev/null || true
    fi
    exit 1
  fi
  DISPATCH_LINES=0
  MATCHED_LINES=0
  CHAR_FORWARDED=0
  CHAR_OTHER=0
  for _ in $(seq 1 150); do
    if [ -f "$LOG_FILE" ]; then
      NEW_LINES="$(tail -n +$((LOG_LINES + 1)) "$LOG_FILE" | sed "s/${ESC}\\[[0-9;]*[[:alpha:]]//g")"
      DISPATCH_LINES="$(printf '%s\n' "$NEW_LINES" | grep -c 'key dispatch' || true)"
      MATCHED_LINES="$(printf '%s\n' "$NEW_LINES" | grep 'key dispatch' | grep -c 'matched' || true)"
      CHAR_FORWARDED="$(printf '%s\n' "$NEW_LINES" | grep 'key dispatch' | grep -E 'norm_key="?character' | grep -E 'result="?forwarded' | grep -c . || true)"
      CHAR_OTHER="$(printf '%s\n' "$NEW_LINES" | grep 'key dispatch' | grep -E 'norm_key="?character' | grep -Ev 'result="?forwarded' | grep -c . || true)"
    fi
    [ "$DISPATCH_LINES" -ge "$EXPECTED_EVENTS" ] && [ "$CHAR_FORWARDED" -ge "$EXPECTED_CHARS" ] && break
    sleep 0.1
  done
  if [ "$DISPATCH_LINES" -lt "$EXPECTED_EVENTS" ]; then
    echo "FAIL: key injection had no observable effect ($DISPATCH_LINES key dispatch lines; expected $EXPECTED_EVENTS in $LOG_FILE)" >&2
    if [ "$JSON_ONLY" = 1 ]; then
      printf '{"input":{"status":"failed","keys_bytes":%s,"dispatch_lines":%s,"matched":%s,"sessions":null,"forwarded_chars":%s}}\n' "$KEYS_BYTES" "$DISPATCH_LINES" "$MATCHED_LINES" "$CHAR_FORWARDED"
    fi
    perf_stop_process_group "$LAUNCHER" "$PIDFILE"
    exec 3>&-
    if [ -n "$DAEMON_LAUNCHER" ]; then
      "$BIN_ABS" daemon stop >/dev/null 2>&1 || kill "$DAEMON_LAUNCHER" 2>/dev/null || true
      wait "$DAEMON_LAUNCHER" 2>/dev/null || true
    fi
    exit 1
  fi
  if [ "$EXPECTED_CHARS" -gt 0 ] && { ! perf_live_pane_input_ready "$EXPECTED_CHARS" "$CHAR_FORWARDED" || [ "$CHAR_OTHER" -gt 0 ]; }; then
    echo "FAIL: echo keys did not reach the pane ($CHAR_FORWARDED of $EXPECTED_CHARS forwarded, $CHAR_OTHER consumed by a keymap)" >&2
    if [ "$JSON_ONLY" = 1 ]; then
      printf '{"input":{"status":"failed","keys_bytes":%s,"dispatch_lines":%s,"matched":%s,"sessions":null,"forwarded_chars":%s}}\n' "$KEYS_BYTES" "$DISPATCH_LINES" "$MATCHED_LINES" "$CHAR_FORWARDED"
    fi
    perf_stop_process_group "$LAUNCHER" "$PIDFILE"
    exec 3>&-
    if [ -n "$DAEMON_LAUNCHER" ]; then
      "$BIN_ABS" daemon stop >/dev/null 2>&1 || kill "$DAEMON_LAUNCHER" 2>/dev/null || true
      wait "$DAEMON_LAUNCHER" 2>/dev/null || true
    fi
    exit 1
  fi
  if [ "$SCENARIO" = soak-daemon ] && [ "$MATCHED_LINES" -lt 1 ]; then
    echo "FAIL: soak-daemon key injection had no matched dispatch line in $LOG_FILE" >&2
    if [ "$JSON_ONLY" = 1 ]; then
      printf '{"input":{"status":"failed","keys_bytes":%s,"dispatch_lines":%s,"matched":%s,"sessions":null}}\n' "$KEYS_BYTES" "$DISPATCH_LINES" "$MATCHED_LINES"
    fi
    perf_stop_process_group "$LAUNCHER" "$PIDFILE"
    exec 3>&-
    "$BIN_ABS" daemon stop >/dev/null 2>&1 || kill "$DAEMON_LAUNCHER" 2>/dev/null || true
    wait "$DAEMON_LAUNCHER" 2>/dev/null || true
    exit 1
  fi
  SESSION_COUNT=null
  if [ "$SCENARIO" = soak-daemon ]; then
    SESSION_COUNT=0
    for _ in $(seq 1 150); do
      OUT="$("$BIN_ABS" session list --live --json 2>/dev/null || true)"
      SESSION_COUNT="$(python3 -c 'import json,sys; print(len(json.loads(sys.stdin.read())))' <<<"$OUT" 2>/dev/null || printf '0')"
      case "$SESSION_COUNT" in
      '' | *[!0-9]*) SESSION_COUNT=0 ;;
      esac
      [ "$SESSION_COUNT" -ge 1 ] && break
      sleep 0.1
    done
    if [ "$SESSION_COUNT" -lt 1 ]; then
      echo 'FAIL: soak-daemon attached no panes to the harness daemon' >&2
      if [ "$JSON_ONLY" = 1 ]; then
        printf '{"input":{"status":"failed","keys_bytes":%s,"dispatch_lines":%s,"matched":%s,"sessions":0}}\n' "$KEYS_BYTES" "$DISPATCH_LINES" "$MATCHED_LINES"
      fi
      perf_stop_process_group "$LAUNCHER" "$PIDFILE"
      exec 3>&-
      "$BIN_ABS" daemon stop >/dev/null 2>&1 || kill "$DAEMON_LAUNCHER" 2>/dev/null || true
      wait "$DAEMON_LAUNCHER" 2>/dev/null || true
      exit 1
    fi
  fi
  INPUT_JSON="{\"status\":\"ok\",\"keys_bytes\":$KEYS_BYTES,\"dispatch_lines\":$DISPATCH_LINES,\"matched\":$MATCHED_LINES,\"sessions\":$SESSION_COUNT,\"expected_events\":$EXPECTED_EVENTS,\"forwarded_chars\":$CHAR_FORWARDED}"
fi

WINDOW_S="$(awk "BEGIN{print $WINDOW_MS/1000}")"
THREAD_JSON="[]"
THREAD_TABLE=""
# Linux procfs counters are absent on Darwin. The Darwin soak gate reports its
# independently sampled descriptor, thread, and RSS values instead.
RES_JSON="null"
DARWIN_RES_JSON="null"
# RSS is sampled on both platforms. The Linux path uses procfs and the Darwin
# path uses `ps -o rss=` through `proc_rss_kb` below.
RSS_HOST_JSON="null"
RSS_DAEMON_JSON="null"
PERF_LOG_LINE_START=0
SAMPLE_ERROR=""

if [ "$SAMPLER" = proc ]; then
  # Settle, then capture the process + per-thread baseline at the SAME instant
  # (window start), sleep the window, and diff.
  sleep "$(awk "BEGIN{print $SETTLE_MS/1000}")"

  # ADAPTIVE SETTLE. A fixed 2500ms was not enough and it made the repo's hardest
  # contract report a false failure: on this box, same binary and fixture,
  # cores_total measured 0.334 at settle=2500ms, 0.068 at 6000ms and 0.035 at
  # 12000ms — the last better than the recorded 0.0488 baseline. The cost is
  # unfinished hydration landing inside the window, not idle spin, and a loaded
  # box makes hydration longer so more of it lands there.
  #
  # So wait for quiescence instead of guessing it: poll one-second CPU deltas
  # until one comes in under half the ceiling. Bounded, because a genuine spin
  # would never quiesce and must still be measured rather than waited on forever.
  #
  # `settle_used_ms` is REPORTED, so hydration getting slower stays visible
  # instead of being silently absorbed — this separates "idle costs too much"
  # (this gate) from "startup takes too long" (`just bench`), which is the split
  # the fixed settle was conflating.
  SETTLE_CAP_MS=20000
  QUIESCENT_CORES="$(awk "BEGIN{print $CEILING/2}")"
  SETTLE_USED_MS="$SETTLE_MS"
  while [ "$SETTLE_USED_MS" -lt "$SETTLE_CAP_MS" ]; do
    Q0="$(perf_proc_jiffies "$PID")"
    sleep 1
    Q1="$(perf_proc_jiffies "$PID")"
    SETTLE_USED_MS=$((SETTLE_USED_MS + 1000))
    awk "BEGIN{exit !(($Q1-$Q0)/$CLK_TCK <= $QUIESCENT_CORES)}" && break
  done

  PERF_LOG_LINE_START=0
  if [ -n "$WAKE_CEILING" ] && [ -f "$LOG_FILE" ]; then
    PERF_LOG_LINE_START="$(wc -l <"$LOG_FILE")"
  fi
  # Resources at window start — AFTER the settle, so hydration and the lazy opens
  # it triggers are already accounted and any growth from here is accumulation.
  read -r C0 Z0 FD0 FDDB0 FDPR0 FDSK0 FDPI0 TH0 SR0 <<<"$(res_sample "$PID")"
  # The daemon, when this scenario started one. Sampled on the SAME axes: it is
  # the longest-lived process thegn runs, so it is the one where a per-event
  # leak compounds — and the one every other scenario is blind to.
  if [ -n "${DAEMON_PIDFILE:-}" ]; then
    DPID="$(cat "$DAEMON_PIDFILE" 2>/dev/null || true)"
  else
    DPID="$(find_daemon_pid || true)"
  fi
  # Never sample the wrong process. A tracer wrapper (or anything that is not the
  # thegn binary) here would make every daemon ceiling vacuous.
  if [ -n "$DPID" ]; then
    DCOMM="$(cat "/proc/$DPID/comm" 2>/dev/null || true)"
    if [ "$DCOMM" = strace ] || [ "$DCOMM" != "$(basename "$BIN_ABS" | cut -c1-15)" ]; then
      echo "FAIL: soak-daemon would sample pid $DPID comm='$DCOMM', not the thegn daemon" >&2
      DAEMON_WRONG_PID=1
    fi
  elif [ "$SAMPLE_DAEMON" = 1 ]; then
    echo 'FAIL: requested daemon process was not found for sampling' >&2
    SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}daemon_process_missing"
  fi
  if [ -n "$DPID" ]; then
    # Tokio's multi-thread runtime creates workers lazily as the first pane
    # traffic arrives. The UI has its own quiescence settle, but daemon startup
    # is independent; comparing its first-traffic workers to an earlier count
    # falsely labels pool warm-up as thread growth. Start its growth window only
    # after five equal one-second samples. If it keeps changing for 20 seconds,
    # proceed anyway so a genuine ongoing leak remains visible to the gate.
    if ! perf_wait_thread_count_stable "$DPID" 5 20 1; then
      echo 'note: daemon thread count did not stabilize within 20s; measuring growth from the latest count' >&2
    fi
    read -r DC0 DZ0 DFD0 _ _ _ _ DTH0 _ <<<"$(res_sample "$DPID")"
  fi
  # Per-thread CPU **and** per-thread reads. Both, because they answer different
  # questions and the second one is what settled this investigation: the
  # process-wide counter read 5,000-12,000 reads/s and looked alarming, while
  # per-thread showed 3.6/s on the event loop — the no-blocking-I/O invariant
  # intact — and named the real consumer. Attribution needs the per-thread file;
  # total cost needs the process one, because the process counter RETAINS the
  # reads of threads that have since exited (which is also why the two never
  # reconcile, and why neither alone is enough).
  declare -A T0 TN TR0
  for tid_dir in "/proc/$PID/task"/*; do
    [ -e "$tid_dir" ] || continue # glob stays literal if the process vanished
    tid="${tid_dir##*/}"
    T0[$tid]="$(awk '{ s=$0; sub(/^.*\) /,"",s); split(s,a," "); print a[12]+a[13] }' "/proc/$PID/task/$tid/stat" 2>/dev/null || echo 0)"
    TN[$tid]="$(cat "/proc/$PID/task/$tid/comm" 2>/dev/null || echo '?')"
    TR0[$tid]="$(awk '/^syscr:/ { print $2 }' "/proc/$PID/task/$tid/io" 2>/dev/null || echo 0)"
  done
  if [ "$SPAWN_ENABLED" = 1 ]; then
    TRACE_UI_PID="$(cat "$TRACE_UI_PIDFILE" 2>/dev/null || true)"
    if [ -z "$TRACE_UI_PID" ] || ! proc_running "$TRACE_UI_PID"; then
      echo 'FAIL: spawn-rate UI strace exited before the idle window' >&2
      SPAWN_FAIL=1
    fi
    if { [ "$SCENARIO" = soak-daemon ] || [ "$SCENARIO" = idle-remote ] || [ "$SAMPLE_DAEMON" = 1 ]; } && ! proc_running "${DAEMON_LAUNCHER:-0}"; then
      echo 'FAIL: spawn-rate daemon strace exited before the idle window' >&2
      SPAWN_FAIL=1
    fi
    if { [ "$SCENARIO" = soak-daemon ] || [ "$SAMPLE_DAEMON" = 1 ]; } && {
      [ -z "${DPID:-}" ] || ! proc_running "$DPID"
    }; then
      echo 'FAIL: requested daemon root missing at the spawn window boundary' >&2
      SPAWN_FAIL=1
    fi
  fi
  # Start the measured interval only after setup. Both CPU and RSS use the same
  # monotonic end deadline, so reader latency cannot extend the RSS window.
  MEASURE_START="$(perf_monotonic_seconds)"
  J0="$(perf_proc_jiffies "$PID")" || {
    echo 'FAIL: could not read thegn CPU counter at the sample start' >&2
    SAMPLE_ERROR="linux_cpu_start_sample_missing"
  }
  # Boundary RSS is read alongside the CPU start, after resource and thread setup.
  RSS0="$(proc_rss_kb "$PID")"
  if [ -n "${DPID:-}" ]; then
    DRSS0="$(proc_rss_kb "$DPID")"
  fi
  if [ "$SPAWN_ENABLED" = 1 ]; then SPAWN_START_EPOCH="$(date +%s.%N)"; fi
  MEASURE_END="$(awk -v start="$MEASURE_START" -v seconds="$WINDOW_S" 'BEGIN { printf "%.9f", start+seconds }')"
  perf_rss_sample_until "$PID" "$MEASURE_END" "$PERF_TMP/rss.host.peak" &
  RSS_HOST_JOB=$!
  PERF_SAMPLER_JOBS="$PERF_SAMPLER_JOBS $RSS_HOST_JOB"
  if [ -n "${DPID:-}" ]; then
    perf_rss_sample_until "$DPID" "$MEASURE_END" "$PERF_TMP/rss.daemon.peak" &
    RSS_DAEMON_JOB=$!
    PERF_SAMPLER_JOBS="$PERF_SAMPLER_JOBS $RSS_DAEMON_JOB"
  fi
  IDLE_IO_JSON='null'
  if [ -n "$CONTEXT_SWITCH_CEILING" ] || [ -n "$DB_WRITE_CEILING" ]; then
    python3 "$HERE/idle-io-sample.py" "$PID" "$XDG_STATE_HOME/thegn/thegn.db" "$WINDOW_S" \
      >"$PERF_TMP/idle-io.json" &
    IDLE_IO_JOB=$!
  fi
  sleep "$WINDOW_S"
  if [ "$SPAWN_ENABLED" = 1 ]; then SPAWN_END_EPOCH="$(date +%s.%N)"; fi
  J1="$(perf_proc_jiffies "$PID")" || {
    echo 'FAIL: could not read thegn CPU counter at the sample end' >&2
    SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}linux_cpu_end_sample_missing"
  }
  MEASURE_STOP="$(perf_monotonic_seconds)"
  RSS1="$(proc_rss_kb "$PID")"
  if [ -n "${DPID:-}" ] && [ -d "/proc/$DPID" ]; then
    DRSS1="$(proc_rss_kb "$DPID")"
  fi
  if [ -n "${IDLE_IO_JOB:-}" ]; then
    wait "$IDLE_IO_JOB"
    IDLE_IO_JSON="$(cat "$PERF_TMP/idle-io.json")"
    CONTEXT_SWITCH_RATE="$(python3 -c 'import json,sys; print(json.load(sys.stdin)["context_switches_per_s"])' <<<"$IDLE_IO_JSON")"
    DB_WRITE_COUNT="$(python3 -c 'import json,sys; print(json.load(sys.stdin)["wal_updates"])' <<<"$IDLE_IO_JSON")"
  fi
  # A process that died inside the window measured nothing: its counters read
  # back as zero/negative and would pass every ceiling. Fail every scenario, not
  # only the spawn-rate one.
  if ! proc_running "$PID"; then
    echo 'FAIL: thegn exited before the sample window ended — the numbers below are not a measurement' >&2
    SPAWN_FAIL=1
  fi
  if [ "$SPAWN_ENABLED" = 1 ]; then
    if ! proc_running "$PID"; then
      echo 'FAIL: thegn exited before the spawn-rate idle window ended' >&2
      SPAWN_FAIL=1
    fi
    if [ -z "${TRACE_UI_PID:-}" ] || ! proc_running "$TRACE_UI_PID"; then
      echo 'FAIL: spawn-rate UI strace exited before the idle window ended' >&2
      SPAWN_FAIL=1
    fi
    if { [ "$SCENARIO" = soak-daemon ] || [ "$SCENARIO" = idle-remote ] || [ "$SAMPLE_DAEMON" = 1 ]; } && ! proc_running "${DAEMON_LAUNCHER:-0}"; then
      echo 'FAIL: spawn-rate daemon strace exited before the idle window ended' >&2
      SPAWN_FAIL=1
    fi
    if { [ "$SCENARIO" = soak-daemon ] || [ "$SAMPLE_DAEMON" = 1 ]; } && {
      [ -z "${DPID:-}" ] || ! proc_running "$DPID"
    }; then
      echo 'FAIL: requested daemon root exited before the spawn window ended' >&2
      SPAWN_FAIL=1
    fi
    if [ "$SCENARIO" = idle-remote ] && ! awk -v due="$(awk -v ready="$DAEMON_READY_EPOCH" 'BEGIN { printf "%.9f", ready + 60 }')" \
      -v start="$SPAWN_START_EPOCH" -v end="$SPAWN_END_EPOCH" \
      'BEGIN { exit !(due >= start && due <= end) }'; then
      echo 'FAIL: daemon pipeline reaper first-pass deadline fell outside the measured window' >&2
      SPAWN_FAIL=1
    fi
  fi
  read -r C1 Z1 FD1 FDDB1 FDPR1 FDSK1 FDPI1 TH1 SR1 <<<"$(res_sample "$PID")"
  if [ -n "${DPID:-}" ] && [ -d "/proc/$DPID" ]; then
    read -r DC1 DZ1 DFD1 _ _ _ _ DTH1 _ <<<"$(res_sample "$DPID")"
  fi
  MEASURED_SECONDS="$(awk -v start="$MEASURE_START" -v stop="$MEASURE_STOP" 'BEGIN { printf "%.9f", stop-start }')"
  if [ -n "$J0" ] && [ -n "$J1" ]; then
    CORES_TOTAL="$(perf_proc_cores "$J0" "$J1" "$CLK_TCK" "$MEASURED_SECONDS")"
  else
    CORES_TOTAL="null"
  fi
  SYSCR_RATE="$(awk "BEGIN{printf \"%.1f\", ($SR1-$SR0)/$MEASURED_SECONDS}")"
  # High-water, not end-of-window: a child reaped just before the second sample
  # still happened, and the peak is what sizes the process table.
  CHILD_PEAK=$((C1 > C0 ? C1 : C0))
  ZOMBIE_PEAK=$((Z1 > Z0 ? Z1 : Z0))
  FD_PEAK=$((FD1 > FD0 ? FD1 : FD0))
  THREAD_PEAK=$((TH1 > TH0 ? TH1 : TH0))
  CHILD_GROWTH=$((C1 - C0))
  FD_GROWTH=$((FD1 - FD0))
  THREAD_GROWTH=$((TH1 - TH0))
  RES_JSON="{\"children\":{\"start\":$C0,\"end\":$C1,\"peak\":$CHILD_PEAK},\
\"zombies\":{\"start\":$Z0,\"end\":$Z1,\"peak\":$ZOMBIE_PEAK},\
\"fds\":{\"start\":$FD0,\"end\":$FD1,\"peak\":$FD_PEAK,\
\"db\":{\"start\":$FDDB0,\"end\":$FDDB1},\"procfs\":{\"start\":$FDPR0,\"end\":$FDPR1},\
\"sock\":{\"start\":$FDSK0,\"end\":$FDSK1},\"pipe\":{\"start\":$FDPI0,\"end\":$FDPI1}},\
\"threads\":{\"start\":$TH0,\"end\":$TH1,\"peak\":$THREAD_PEAK},\
\"syscr_per_s\":$SYSCR_RATE,\
\"daemon\":{\"fds\":{\"start\":${DFD0:-null},\"end\":${DFD1:-null}},\
\"threads\":{\"start\":${DTH0:-null},\"end\":${DTH1:-null}}}}"

  # Per-thread deltas. Capture a sorted "comm cores" table for display and a JSON
  # array for the result. Read t1 BEFORE thegn exits (we're still inside the window
  # tail). Done set -e-safe — a vanished tid just contributes nothing.
  THREAD_JSON=""
  READ_TABLE=""
  LOOP_READS_PER_S=0
  for tid in "${!T0[@]}"; do
    t1="$(awk '{ s=$0; sub(/^.*\) /,"",s); split(s,a," "); print a[12]+a[13] }' "/proc/$PID/task/$tid/stat" 2>/dev/null || true)"
    [ -n "$t1" ] || t1="${T0[$tid]}"
    r1="$(awk '/^syscr:/ { print $2 }' "/proc/$PID/task/$tid/io" 2>/dev/null || true)"
    [ -n "$r1" ] || r1="${TR0[$tid]}"
    dr=$((r1 - ${TR0[$tid]}))
    rps="$(awk "BEGIN{printf \"%.1f\", $dr/$WINDOW_S}")"
    # A thread whose tid equals the pid is the process's FIRST thread — the
    # render/input loop. Called out by name because "no blocking I/O on the
    # loop" is a hard invariant, and this is the one number that checks it.
    if [ "$tid" = "$PID" ]; then
      LOOP_READS_PER_S="$rps"
    fi
    [ "$dr" -gt 0 ] && READ_TABLE="$READ_TABLE$rps ${TN[$tid]} (tid $tid)"$'\n'
    dj=$((t1 - ${T0[$tid]}))
    [ "$dj" -gt 0 ] || continue
    c="$(awk "BEGIN{printf \"%.4f\", $dj/($CLK_TCK*$WINDOW_S)}")"
    THREAD_JSON="$THREAD_JSON{\"tid\":$tid,\"comm\":\"${TN[$tid]}\",\"cores\":$c,\"reads_per_s\":$rps},"
    THREAD_TABLE="$THREAD_TABLE$c ${TN[$tid]} (tid $tid)"$'\n'
  done
  THREAD_JSON="[${THREAD_JSON%,}]"
  # Collect the in-window RSS peaks only now: `wait` costs up to one sample, and
  # doing it before the per-thread loop would push that loop's window past the
  # process-level one, inflating every per-thread `cores` it reports. A sampler
  # that could not write (the process vanished, the temp dir went away) leaves
  # the file empty; a missing in-window peak fails the run instead of hiding in
  # the boundary readings.
  if ! wait "$RSS_HOST_JOB" || [ ! -s "$PERF_TMP/rss.host.peak" ]; then
    echo 'FAIL: host RSS sampler did not produce an in-window sample' >&2
    SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}host_rss_window_sample_missing"
    RSS_HOST_SAMPLED=""
  else
    RSS_HOST_SAMPLED="$(cat "$PERF_TMP/rss.host.peak")"
  fi
  perf_forget_sampler_job "$RSS_HOST_JOB"
  if [ -n "${DPID:-}" ]; then
    if ! wait "$RSS_DAEMON_JOB" || [ ! -s "$PERF_TMP/rss.daemon.peak" ]; then
      echo 'FAIL: daemon RSS sampler did not produce an in-window sample' >&2
      SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}daemon_rss_window_sample_missing"
      RSS_DAEMON_SAMPLED=""
    else
      RSS_DAEMON_SAMPLED="$(cat "$PERF_TMP/rss.daemon.peak")"
    fi
    perf_forget_sampler_job "$RSS_DAEMON_JOB"
  fi
  if [ -n "${RSS_HOST_SAMPLED:-}" ]; then
    RSS_HOST_JSON="$(perf_rss_peak_kb "$RSS0" "$RSS1" "$RSS_HOST_SAMPLED")"
  else
    RSS_HOST_JSON=null
  fi
  # Same for the daemon, when one was sampled.
  if [ -n "${DRSS0:-}" ]; then
    if [ -n "${RSS_DAEMON_SAMPLED:-}" ]; then
      RSS_DAEMON_JSON="$(perf_rss_peak_kb "$DRSS0" "$DRSS1" "$RSS_DAEMON_SAMPLED")"
    else
      RSS_DAEMON_JSON=null
    fi
  fi
else
  # darwin: `top -l 2 -s <window>` prints two samples; the SECOND is CPU%
  # averaged over the interval between them, which is the windowed measurement
  # we want (the first is a since-launch average and must be discarded — taking
  # it would fold startup into a steady-state number). The settle happens before
  # top starts, so the interval covers only settled time.
  #
  # /usr/bin/top explicitly: nix profiles on macOS can shadow `top` with procps'
  # Linux build, which has neither `-l` nor these `-stats`.
  if [ "$SPAWN_ENABLED" != 1 ]; then sleep "$(awk "BEGIN{print $SETTLE_MS/1000}")"; fi
  if [ -n "$WAKE_CEILING" ] && [ -f "$LOG_FILE" ]; then
    PERF_LOG_LINE_START="$(wc -l <"$LOG_FILE")"
  fi
  # Sample RSS across the same settled window. proc_rss_kb uses `ps -o rss=`
  # when procfs is unavailable, preserving the harness's peak-over-window
  # semantics on macOS too.
  TOP_INTERVAL="$(awk -v seconds="$WINDOW_S" 'BEGIN { n = int(seconds + 0.5); print (n < 1 ? 1 : n) }')"
  RSS0="$(proc_rss_kb "$PID")"
  if [ "$SPAWN_ENABLED" = 1 ]; then
    DARWIN_SPAWN_FILE="$PERF_TMP/darwin-spawns.jsonl"
    DARWIN_SPAWN_READY="$PERF_TMP/darwin-spawns.ready"
    set +m
    python3 "$HERE/lib/darwin-spawn.py" capture --output "$DARWIN_SPAWN_FILE" \
      --ready "$DARWIN_SPAWN_READY" >"$PERF_TMP/darwin-spawn.out" 2>"$PERF_TMP/darwin-spawn.err" &
    DARWIN_SPAWN_JOB=$!
    perf_register_collector "$DARWIN_SPAWN_JOB"
    for _ in $(seq 1 30); do
      [ -f "$DARWIN_SPAWN_READY" ] && break
      if ! kill -0 "$DARWIN_SPAWN_JOB" 2>/dev/null; then break; fi
      sleep 0.1
    done
    if [ ! -f "$DARWIN_SPAWN_READY" ]; then
      SPAWN_FAIL=1
      SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}darwin_spawn_collector_unavailable"
      SPAWN_JSON='{"status":"failed","method":"eslogger","count":null,"ceiling":0,"offenders":[],"error":"collector unavailable"}'
      SPAWN_ERROR="$(cat "$PERF_TMP/darwin-spawn.err")"
      echo "FAIL: Darwin spawn collector unavailable: ${SPAWN_ERROR:-startup timeout}" >&2
    fi
  fi
  # Keep Darwin's collector alive through settle so pre-existing descendant
  # lineage can be reconstructed before the measured window opens.
  if [ "$SPAWN_ENABLED" = 1 ]; then sleep "$(awk "BEGIN{print $SETTLE_MS/1000}")"; fi
  if ! proc_running "$PID"; then
    echo 'FAIL: Darwin host root missing at the spawn window boundary' >&2
    SPAWN_FAIL=1
    SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}darwin_host_start_missing"
  fi
  if { [ "$SAMPLE_DAEMON" = 1 ] || [ "$SCENARIO" = soak-daemon ]; } && {
    [ -z "${DAEMON_LAUNCHER:-}" ] || ! proc_running "$DAEMON_LAUNCHER"
  }; then
    echo 'FAIL: requested Darwin daemon root missing at the spawn window boundary' >&2
    SPAWN_FAIL=1
    SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}darwin_daemon_start_missing"
  fi
  if [ "$SPAWN_ENABLED" = 1 ]; then
    DARWIN_SEED_ARGS=(--host-pid "$PID")
    [ -z "${DAEMON_LAUNCHER:-}" ] || DARWIN_SEED_ARGS+=(--daemon-pid "$DAEMON_LAUNCHER")
    if ! python3 "$HERE/lib/darwin-spawn.py" seed "${DARWIN_SEED_ARGS[@]}" \
      >"$PERF_TMP/darwin-spawn-seed.json" 2>"$PERF_TMP/darwin-spawn-seed.err"; then
      echo "FAIL: could not seed Darwin descendant lineage: $(cat "$PERF_TMP/darwin-spawn-seed.err")" >&2
      SPAWN_FAIL=1
      SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}darwin_ancestry_seed_missing"
    fi
  fi
  MEASURE_START="$(perf_monotonic_seconds)"
  MEASURE_END="$(awk -v start="$MEASURE_START" -v seconds="$WINDOW_S" 'BEGIN { printf "%.9f", start+seconds }')"
  perf_rss_sample_until "$PID" "$MEASURE_END" "$PERF_TMP/rss.host.peak" &
  RSS_HOST_JOB=$!
  if [ "$DARWIN_RESOURCES" = 1 ]; then
    perf_darwin_resource_sample_until "$PID" "$MEASURE_END" "$PERF_TMP/darwin.host.samples" &
    DARWIN_HOST_JOB=$!
  fi
  if [ "$SAMPLE_DAEMON" = 1 ] || [ "$SCENARIO" = soak-daemon ] || [ "$SCENARIO" = idle-remote ]; then
    if [ -n "${DAEMON_LAUNCHER:-}" ]; then
      DPID="$DAEMON_LAUNCHER"
      DRSS0="$(proc_rss_kb "$DPID")"
      perf_rss_sample_until "$DPID" "$MEASURE_END" "$PERF_TMP/rss.daemon.peak" &
      RSS_DAEMON_JOB=$!
      if [ "$DARWIN_RESOURCES" = 1 ]; then
        perf_darwin_resource_sample_until "$DPID" "$MEASURE_END" "$PERF_TMP/darwin.daemon.samples" &
        DARWIN_DAEMON_JOB=$!
      fi
    else
      SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}daemon_process_missing"
    fi
  fi
  CORES_TOTAL="$(perf_darwin_cores "$PID" "$TOP_INTERVAL")" || CORES_TOTAL=""
  MEASURE_STOP="$(perf_monotonic_seconds)"
  if [ -n "${DARWIN_SPAWN_JOB:-}" ]; then
    kill -TERM "$DARWIN_SPAWN_JOB" 2>/dev/null || true
    if ! wait "$DARWIN_SPAWN_JOB"; then
      SPAWN_FAIL=1
      SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}darwin_spawn_collector_failed"
      SPAWN_JSON='{"status":"failed","method":"eslogger","count":null,"ceiling":0,"offenders":[],"error":"collector failed"}'
      SPAWN_ERROR="$(cat "$PERF_TMP/darwin-spawn.err")"
      echo "FAIL: Darwin spawn collector failed: ${SPAWN_ERROR:-unknown collector failure}" >&2
    elif [ -f "$DARWIN_SPAWN_READY" ]; then
      DARWIN_SPAWN_ARGS=(--input "$DARWIN_SPAWN_FILE" --start "$MEASURE_START"
        --end "$MEASURE_END" --host-pid "$PID" --seed-pids "$PERF_TMP/darwin-spawn-seed.json")
      if [ -n "${DAEMON_LAUNCHER:-}" ]; then
        DARWIN_SPAWN_ARGS+=(--daemon-pid "$DAEMON_LAUNCHER")
      fi
      DARWIN_SPAWN_ARGS+=(--window-seconds 60)
      DARWIN_SUMMARY_STATUS=0
      DARWIN_SPAWN_RESULT="$(python3 "$HERE/lib/darwin-spawn.py" summarize \
        "${DARWIN_SPAWN_ARGS[@]}" 2>"$PERF_TMP/darwin-spawn-summary.err")" || DARWIN_SUMMARY_STATUS=$?
      if [ -z "$DARWIN_SPAWN_RESULT" ] || [ "$DARWIN_SUMMARY_STATUS" -gt 2 ]; then
        SPAWN_FAIL=1
        SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}darwin_spawn_evidence_invalid"
        SPAWN_JSON='{"status":"failed","method":"eslogger","count":null,"ceiling":0,"offenders":[],"error":"invalid collector evidence"}'
        echo "FAIL: Darwin spawn evidence invalid: $(cat "$PERF_TMP/darwin-spawn-summary.err")" >&2
      fi
      if [ -n "${DARWIN_SPAWN_RESULT:-}" ]; then
        SPAWN_JSON="$(python3 -c 'import json,sys; d=json.load(sys.stdin); counts=d["host"]+d["daemon"]; print(json.dumps({"status":d["status"],"method":"eslogger","count":sum(counts),"ceiling":0,"offenders":[],"per_minute":{"host":d["host"],"daemon":d["daemon"]},"gate":d["gate"]},separators=(",",":")))' <<<"$DARWIN_SPAWN_RESULT")"
        SPAWN_COUNT="$(printf '%s' "$SPAWN_JSON" | python3 -c 'import json,sys; print(json.load(sys.stdin)["count"])')"
        if [ "$DARWIN_SUMMARY_STATUS" != 0 ] || [ "$(printf '%s' "$SPAWN_JSON" | python3 -c 'import json,sys; print(str(json.load(sys.stdin)["gate"]).lower())')" != true ]; then
          SPAWN_FAIL=1
          SPAWN_JSON="$(python3 -c 'import json,sys; d=json.load(sys.stdin); d["status"]="failed"; d["error"]="nonzero per-minute spawn count"; print(json.dumps(d,separators=(",",":")))' <<<"$SPAWN_JSON")"
          echo "FAIL: Darwin spawn_rate=$SPAWN_COUNT; every measured minute requires zero host and daemon spawns" >&2
        fi
      fi
    fi
  fi
  RSS1="$(proc_rss_kb "$PID")"
  if [ -n "${RSS_DAEMON_JOB:-}" ]; then
    DRSS1="$(proc_rss_kb "$DPID")"
  fi
  if [ -z "$CORES_TOTAL" ] || ! proc_running "$PID"; then
    echo 'FAIL: Darwin CPU sampler did not observe thegn through the end of the sample window' >&2
    CORES_TOTAL="null"
    SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}darwin_cpu_end_sample_missing"
  fi
  if [ "$SPAWN_ENABLED" = 1 ]; then
    if ! proc_running "$PID"; then
      echo 'FAIL: Darwin host root did not survive the spawn window' >&2
      SPAWN_FAIL=1
      SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}darwin_host_missing"
    fi
    if { [ "$SAMPLE_DAEMON" = 1 ] || [ "$SCENARIO" = soak-daemon ]; } && {
      [ -z "${DAEMON_LAUNCHER:-}" ] || ! proc_running "$DAEMON_LAUNCHER"
    }; then
      echo 'FAIL: requested Darwin daemon root did not survive the spawn window' >&2
      SPAWN_FAIL=1
      SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}darwin_daemon_missing"
    fi
  fi
  if ! wait "$RSS_HOST_JOB" || [ ! -s "$PERF_TMP/rss.host.peak" ]; then
    echo 'FAIL: host RSS sampler did not produce an in-window sample' >&2
    SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}host_rss_window_sample_missing"
    RSS_HOST_SAMPLED=""
  else
    RSS_HOST_SAMPLED="$(cat "$PERF_TMP/rss.host.peak")"
  fi
  if [ -n "$RSS_HOST_SAMPLED" ]; then
    RSS_HOST_JSON="$(perf_rss_peak_kb "$RSS0" "$RSS1" "$RSS_HOST_SAMPLED")"
  else
    RSS_HOST_JSON=null
  fi
  if [ "$DARWIN_RESOURCES" = 1 ]; then
    if ! wait "$DARWIN_HOST_JOB" || [ ! -s "$PERF_TMP/darwin.host.samples" ] ||
      ! DARWIN_HOST_VALUES="$(perf_darwin_resource_peaks "$PERF_TMP/darwin.host.samples")"; then
      echo 'FAIL: Darwin host thread/descriptor window sample missing or malformed' >&2
      SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}host_threads_fds_window_sample_missing"
      DARWIN_HOST_THREADS0=null DARWIN_HOST_FDS0=null DARWIN_HOST_THREADS1=null DARWIN_HOST_FDS1=null
      DARWIN_HOST_THREADS_PEAK=null DARWIN_HOST_FDS_PEAK=null
    else
      read -r DARWIN_HOST_THREADS0 DARWIN_HOST_FDS0 DARWIN_HOST_THREADS1 DARWIN_HOST_FDS1 \
        DARWIN_HOST_THREADS_PEAK DARWIN_HOST_FDS_PEAK <<<"$DARWIN_HOST_VALUES"
    fi
    DARWIN_HOST_JSON="$(perf_darwin_resource_owner_json "$DARWIN_HOST_THREADS0" "$DARWIN_HOST_FDS0" \
      "$DARWIN_HOST_THREADS1" "$DARWIN_HOST_FDS1" "$DARWIN_HOST_THREADS_PEAK" "$DARWIN_HOST_FDS_PEAK")"
    DARWIN_DAEMON_JSON=null
    if [ -n "${DARWIN_DAEMON_JOB:-}" ]; then
      if ! wait "$DARWIN_DAEMON_JOB" || [ ! -s "$PERF_TMP/darwin.daemon.samples" ] ||
        ! DARWIN_DAEMON_VALUES="$(perf_darwin_resource_peaks "$PERF_TMP/darwin.daemon.samples")"; then
        echo 'FAIL: Darwin daemon thread/descriptor window sample missing or malformed' >&2
        SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}daemon_threads_fds_window_sample_missing"
        DARWIN_DAEMON_THREADS0=null DARWIN_DAEMON_FDS0=null DARWIN_DAEMON_THREADS1=null DARWIN_DAEMON_FDS1=null
        DARWIN_DAEMON_THREADS_PEAK=null DARWIN_DAEMON_FDS_PEAK=null
      else
        read -r DARWIN_DAEMON_THREADS0 DARWIN_DAEMON_FDS0 DARWIN_DAEMON_THREADS1 DARWIN_DAEMON_FDS1 \
          DARWIN_DAEMON_THREADS_PEAK DARWIN_DAEMON_FDS_PEAK <<<"$DARWIN_DAEMON_VALUES"
      fi
      DARWIN_DAEMON_JSON="$(perf_darwin_resource_owner_json "$DARWIN_DAEMON_THREADS0" "$DARWIN_DAEMON_FDS0" \
        "$DARWIN_DAEMON_THREADS1" "$DARWIN_DAEMON_FDS1" "$DARWIN_DAEMON_THREADS_PEAK" "$DARWIN_DAEMON_FDS_PEAK")"
    fi
    DARWIN_RES_JSON="$(perf_darwin_resources_json "$DARWIN_HOST_JSON" "$DARWIN_DAEMON_JSON" \
      "$THREAD_PEAK_CEILING" "$FD_GROWTH_CEILING" "$DARWIN_FD_PEAK_CEILING")"
  fi
  if [ -n "${RSS_DAEMON_JOB:-}" ]; then
    if ! wait "$RSS_DAEMON_JOB" || [ ! -s "$PERF_TMP/rss.daemon.peak" ]; then
      echo 'FAIL: daemon RSS sampler did not produce an in-window sample' >&2
      SAMPLE_ERROR="${SAMPLE_ERROR:+$SAMPLE_ERROR,}daemon_rss_window_sample_missing"
      RSS_DAEMON_SAMPLED=""
    else
      RSS_DAEMON_SAMPLED="$(cat "$PERF_TMP/rss.daemon.peak")"
    fi
    if [ -n "$RSS_DAEMON_SAMPLED" ]; then
      RSS_DAEMON_JSON="$(perf_rss_peak_kb "$DRSS0" "$DRSS1" "$RSS_DAEMON_SAMPLED")"
    else
      RSS_DAEMON_JSON=null
    fi
  fi

fi

WAKE_RATE_MAX="null"
WAKE_ROLLUPS=0
WAKE_SOURCE_TABLE=""
if [ -n "$WAKE_CEILING" ]; then
  WAKE_LOG="$(tail -n +$((PERF_LOG_LINE_START + 1)) "$LOG_FILE")"
  WAKE_STATS="$(printf '%s\n' "$WAKE_LOG" | awk '
    index($0, "perf rollup") && match($0, /wakes_per_s=[0-9.]+/) {
      rate = substr($0, RSTART + 12, RLENGTH - 12) + 0
      if (count == 0 || rate > max) max = rate
      count++
    }
    END { if (count > 0) printf "%d %.3f", count, max; else print "0 0" }
  ')"
  read -r WAKE_ROLLUPS WAKE_RATE_MAX <<<"$WAKE_STATS"
  WAKE_SOURCE_TABLE="$(printf '%s\n' "$WAKE_LOG" | awk '
    index($0, "perf source") && match($0, /source="?[^", ]+/) {
      source = substr($0, RSTART + 7, RLENGTH - 7)
      gsub(/"/, "", source)
      if (match($0, /wakeups_per_s=[0-9.]+/)) {
        rate = substr($0, RSTART + 14, RLENGTH - 14) + 0
        if (!(source in seen) || rate > max[source]) max[source] = rate
        seen[source] = 1
      }
    }
    END { for (source in seen) printf "%s %.3f\n", source, max[source] }
  ')"
  if [ "$WAKE_ROLLUPS" -eq 0 ]; then
    echo 'FAIL: no event-loop wakeup rollup was emitted during the idle window' >&2
    exit 1
  fi
fi

# Every measurement is taken. Stop thegn now instead of waiting out the bench
# window's (deliberately generous) tail, then reap the launcher.
if [ "$SCENARIO" = idle-remote ] && { [ -z "${REMOTE_PLUGIN_PID:-}" ] || ! proc_running "$REMOTE_PLUGIN_PID"; }; then
  echo 'FAIL: remote-idle resident plugin did not remain alive through the measured window' >&2
  REMOTE_FIXTURE_STATE=skipped
fi
THREAD_OWNER_FILE="$PERF_TMP/thread-owners"
if [ "$SCENARIO" = idle-remote ] && [ "$(uname -s)" = Linux ]; then
  : >"$THREAD_OWNER_FILE"
  for process_pair in "host:$PID" "daemon:${DPID:-}"; do
    owner="${process_pair%%:*}"
    process_id="${process_pair#*:}"
    [ -n "$process_id" ] || continue
    for task in "/proc/$process_id/task"/*; do
      [ -d "$task" ] || continue
      printf '%s %s\n' "${task##*/}" "$owner" >>"$THREAD_OWNER_FILE"
    done
  done
fi
if [ "$WORKLOAD" = 1 ]; then
  exec 3>&-
fi
perf_stop_process_group "$LAUNCHER" "$PIDFILE"
if [ -n "$WAKE_CEILING" ] && ! tail -n +$((MEASURE_LOG_LINE_START + 1)) "$LOG_FILE" | awk '
  index($0, "sidebar status collected") {
    if (match($0, /scanned=[0-9]+/)) {
      n = substr($0, RSTART + 8, RLENGTH - 8) + 0
      if (n > 2) failed = 1
      seen++
    } else {
      failed = 1
    }
  }
  END { if (failed || seen == 0) exit 1 }
'; then
  echo 'FAIL: measured sidebar hydration scanned more than 2 worktrees or had no scan count' >&2
  exit 1
fi
# Stop the daemon this run started. It lives in an isolated state dir, so a
# leaked one would not corrupt anything — but it WOULD sit on a socket under a
# temp dir the EXIT trap is about to delete, and outlive every future run.
if [ -n "${DAEMON_LAUNCHER:-}" ]; then
  "$BIN_ABS" daemon stop >/dev/null 2>&1 || kill "$DAEMON_LAUNCHER" 2>/dev/null || true
  wait "$DAEMON_LAUNCHER" 2>/dev/null || true
  PERF_OWNED_DAEMON_PID=""
fi

if [ "$SPAWN_ENABLED" = 1 ] && [ "$SAMPLER" = proc ]; then
  TRACE_FILES=("$TRACE_UI_FILE")
  if [ "$SCENARIO" = soak-daemon ] || [ "$SCENARIO" = idle-remote ] || [ "$SAMPLE_DAEMON" = 1 ]; then
    TRACE_FILES+=("$TRACE_DAEMON_FILE")
  fi
  # Opt-in forensics (default behaviour unchanged): TG_PERF_KEEP_TRACE=1 keeps the
  # raw strace files, the window epochs, a full-argv grouping (complete argv,
  # fixture paths normalised, parent process per group) and the isolated state
  # dir (DB + config) in TG_PERF_KEEP_DIR (default $TMPDIR/thegn-perf-trace).
  if [ "${TG_PERF_KEEP_TRACE:-}" = 1 ]; then
    KEEP_DIR="${TG_PERF_KEEP_DIR:-${TMPDIR:-/tmp}/thegn-perf-trace}"
    mkdir -p "$KEEP_DIR"
    cp "${TRACE_FILES[@]}" "$KEEP_DIR/"
    printf '{"start":%s,"end":%s}\n' "$SPAWN_START_EPOCH" "$SPAWN_END_EPOCH" >"$KEEP_DIR/window.json"
    python3 "$HERE/lib/spawn-trace.py" --full-argv --pane-shell "$PERF_PANE_SHELL" "$SPAWN_START_EPOCH" "$SPAWN_END_EPOCH" "${TRACE_FILES[@]}" >"$KEEP_DIR/full-argv.json" 2>"$KEEP_DIR/full-argv.err" || true # best-effort: forensics only
    cp -r "$XDG_STATE_HOME" "$KEEP_DIR/state" 2>/dev/null || true                                                                                                                                              # best-effort: forensics only
    cp -r "$XDG_CONFIG_HOME" "$KEEP_DIR/config" 2>/dev/null || true                                                                                                                                            # best-effort: forensics only
    echo "kept spawn trace + full-argv grouping in $KEEP_DIR" >&2
  fi
  SPAWN_BUCKET_END="$SPAWN_END_EPOCH"
  SPAWN_ARGS=()
  if [ "$SPAWN_IDLE_GATE" = 1 ]; then
    SPAWN_BUCKET_END="$(awk -v start="$SPAWN_START_EPOCH" 'BEGIN { printf "%.9f", start+300 }')"
    SPAWN_ARGS+=(--five-minute-gate --include-pane-shell)
  fi
  SPAWN_ARGS+=(--pane-shell "$PERF_PANE_SHELL")
  SPAWN_RESULT_STATUS=0
  SPAWN_RESULT="$(python3 "$HERE/lib/spawn-trace.py" "${SPAWN_ARGS[@]}" "$SPAWN_START_EPOCH" "$SPAWN_BUCKET_END" "${TRACE_FILES[@]}" 2>"$PERF_TMP/spawn-trace.err")" || SPAWN_RESULT_STATUS=$?
  if [ -n "$SPAWN_RESULT" ] && [ "$SPAWN_RESULT_STATUS" -le 2 ]; then
    SPAWN_JSON="${SPAWN_RESULT%\}} ,\"roots\":${#TRACE_FILES[@]}}"
    SPAWN_COUNT="$(printf '%s' "$SPAWN_RESULT" | python3 -c 'import json,sys; print(json.load(sys.stdin)["count"])')"
    if [ "$SPAWN_IDLE_GATE" = 1 ]; then
      if [ "$SPAWN_RESULT_STATUS" != 0 ]; then
        echo 'FAIL: Linux per-minute spawn evidence is incomplete or nonzero' >&2
        SPAWN_FAIL=1
        SPAWN_JSON="$(printf '%s' "$SPAWN_JSON" | python3 -c 'import json,sys; d=json.load(sys.stdin); d["status"]="failed"; d["error"]="incomplete or nonzero per-minute evidence"; print(json.dumps(d,separators=(",",":")))')"
      fi
    fi
    if [ "$BUILD" != debug ] && [ "$SCENARIO" != idle ] && [ "$SPAWN_COUNT" -gt "$SPAWN_RATE_CEILING" ]; then
      echo "FAIL: spawn_rate=$SPAWN_COUNT exceeds fixed ceiling=$SPAWN_RATE_CEILING" >&2
      SPAWN_FAIL=1
      SPAWN_JSON="$(printf '%s' "$SPAWN_JSON" | python3 -c 'import json,sys; d=json.load(sys.stdin); d["status"]="failed"; d["error"]="ceiling exceeded"; print(json.dumps(d,separators=(",",":")))')"
    fi
  else
    SPAWN_ERROR="$(cat "$PERF_TMP/spawn-trace.err")"
    echo "FAIL: spawn-rate trace invalid: ${SPAWN_ERROR:-unknown parser failure}" >&2
    # The temp dir is deleted on exit; keep the evidence a parser failure needs.
    for f in "${TRACE_FILES[@]}"; do
      cp "$f" "${TMPDIR:-/tmp}/thegn-invalid-$(basename "$f")" 2>/dev/null &&
        echo "  kept invalid trace: ${TMPDIR:-/tmp}/thegn-invalid-$(basename "$f")" >&2
    done
    SPAWN_JSON='{"status":"failed","method":"strace","count":null,"ceiling":0,"offenders":[],"roots":1,"error":"trace invalid"}'
    SPAWN_FAIL=1
  fi
  if [ "$SPAWN_FAIL" != 0 ]; then
    SPAWN_JSON="$(printf '%s' "$SPAWN_JSON" | python3 -c 'import json,sys; d=json.load(sys.stdin); d["status"]="failed"; d["roots"]=d.get("roots", int(sys.argv[1])); d.setdefault("error", "tracer or target exited before window end"); print(json.dumps(d,separators=(",",":")))' "${#TRACE_FILES[@]}")"
  fi
fi

if [ "$SCENARIO" = idle-remote ]; then
  SPAWN_STATUS=unavailable
  if [ "$SPAWN_JSON" != null ]; then
    SPAWN_STATUS="$(printf '%s' "$SPAWN_JSON" | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])')"
  fi
  if ! perf_remote_idle_gate "$SPAWN_STATUS" "${SPAWN_COUNT:-unavailable}" \
    "$WAKE_RATE_MAX" "$WAKE_CEILING" "$REMOTE_FIXTURE_STATE"; then
    SPAWN_FAIL=1
  fi
  if [ -n "${SPAWN_COUNT:-}" ]; then
    SPAWN_ATTRIBUTION_JSON="$(python3 "$HERE/lib/spawn-trace.py" --full-argv --pane-shell "$PERF_PANE_SHELL" \
      "$SPAWN_START_EPOCH" "$SPAWN_END_EPOCH" "${TRACE_FILES[@]}" 2>/dev/null || true)"
  else
    SPAWN_ATTRIBUTION_JSON=""
  fi
fi

INPUT_JSON="${INPUT_JSON:-null}"
perf_check_systemd_calls
RESULT="{\"scenario\":\"$SCENARIO\",\"build\":\"$BUILD\",\"os\":\"$OS_TAG\",\"worktrees\":$WORKTREES,\"worktrees_collected\":$WORKTREES_COLLECTED,\"window_ms\":$WINDOW_MS,\"rss_ceiling_kb\":${RSS_CEILING:-null},\"fd_growth_ceiling\":$FD_GROWTH_CEILING,\"thread_growth_ceiling\":$THREAD_GROWTH_CEILING,\"daemon_thread_growth_ceiling\":$DAEMON_THREAD_GROWTH_CEILING,\"thread_peak_ceiling\":$THREAD_PEAK_CEILING,\"workload_cycles\":${SOAK_CYCLES_COMPLETED:-0},\"settle_used_ms\":${SETTLE_USED_MS:-$SETTLE_MS},\"cores_total\":$CORES_TOTAL,\"rss_host_kb\":$RSS_HOST_JSON,\"rss_daemon_kb\":$RSS_DAEMON_JSON,\"threads\":$THREAD_JSON,\"resources\":$RES_JSON,\"darwin_resources\":$DARWIN_RES_JSON,\"spawn_rate\":$SPAWN_JSON,\"input\":$INPUT_JSON,\"git_sha\":\"$GIT_SHA\",\"host_tag\":\"$HOST_TAG\"}"
RESULT="$(perf_result_with_sample_error "$RESULT" "$SAMPLE_ERROR")"
if [ -n "$WAKE_CEILING" ]; then
  RESULT="${RESULT%\}} ,\"wakes_per_s_max\":$WAKE_RATE_MAX,\"wake_rollups\":$WAKE_ROLLUPS,\"wake_ceiling\":$WAKE_CEILING}"
fi
if [ -n "$CONTEXT_SWITCH_CEILING" ] || [ -n "$DB_WRITE_CEILING" ]; then
  RESULT="${RESULT%\}} ,\"context_switches_per_s\":$CONTEXT_SWITCH_RATE,\"wal_updates\":$DB_WRITE_COUNT}"
fi

BASELINE="$BASELINE_DIR/$HOST_TAG.$SCENARIO.json"
if [ "$RECORD" = 1 ]; then
  mkdir -p "$BASELINE_DIR"
  printf '%s\n' "$RESULT" >"$BASELINE"
fi

if [ "$JSON_ONLY" = 1 ]; then
  perf_emit_result "$RESULT"
else
  echo "scenario=$SCENARIO build=$BUILD worktrees=$WORKTREES window=${WINDOW_MS}ms settle=${SETTLE_USED_MS:-$SETTLE_MS}ms"
  echo "input: $INPUT_JSON"
  echo "binary=$BIN_ABS"
  echo "cores_total=$CORES_TOTAL  (host=$HOST_TAG sha=$GIT_SHA)"
  if [ -n "$WAKE_CEILING" ]; then
    echo "wakes_per_s_max=$WAKE_RATE_MAX rollups=$WAKE_ROLLUPS ceiling=$WAKE_CEILING"
    if [ "$SCENARIO" = idle-remote ] && [ "$(uname -s)" = Linux ]; then
      python3 - "$LOG_FILE" "$MEASURE_LOG_LINE_START" "$THREAD_OWNER_FILE" <<'PY'
import re
import sys

log_path, start_line, owners_path = sys.argv[1:]
fields = re.compile(r'\b(tid|comm|wakes_per_s|cpu_ms_per_s|syscall|fd_target|wchan)=("[^"]*"|[^ ]+)')
owners = {}
with open(owners_path, encoding="utf-8") as owner_file:
    owners = {tid: owner for tid, owner in (line.split() for line in owner_file)}
seen = 0
with open(log_path, encoding="utf-8", errors="replace") as log:
    for line_number, line in enumerate(log, 1):
        if line_number <= int(start_line) or "thread census" not in line or "thread census summary" in line:
            continue
        values = dict(fields.findall(line))
        if "tid" not in values:
            continue
        tid = values["tid"]
        context = owners.get(tid, "ended-before-census-snapshot")
        comm = values.get("comm", "?").strip('"')
        print(
            f"  thread context={context} tid={tid} comm={comm} "
            f"context_switch_derived_wakes_per_s={values.get('wakes_per_s', '?')} "
            f"cpu_ms_per_s={values.get('cpu_ms_per_s', '?')} "
            f"syscall={values.get('syscall', '?')} fd={values.get('fd_target', '?')} "
            f"wchan={values.get('wchan', '?')}"
        )
        seen += 1
if not seen:
    print("  no per-thread context-switch census rows in measured log")
PY
    fi
    if [ -n "$WAKE_SOURCE_TABLE" ]; then
      while read -r source rate; do
        [ -n "$source" ] && echo "  wake-source=$source max_wakeups_per_s=$rate"
      done <<<"$WAKE_SOURCE_TABLE"
    else
      echo "  no attributed wake sources in measured window"
    fi
  fi
  if [ -n "$CONTEXT_SWITCH_CEILING" ] || [ -n "$DB_WRITE_CEILING" ]; then
    echo "context_switches_per_s=$CONTEXT_SWITCH_RATE ceiling=${CONTEXT_SWITCH_CEILING:-unset}; wal_updates=$DB_WRITE_COUNT ceiling=${DB_WRITE_CEILING:-unset}"
  fi
  echo "top threads (cores comm tid):"
  if [ -n "$THREAD_TABLE" ]; then
    printf '%s' "$THREAD_TABLE" | sort -rn | head -8 | sed 's/^/  /'
  else
    echo "  (no per-thread CPU captured)"
  fi
  if [ -n "${READ_TABLE:-}" ]; then
    echo "top threads by reads/s (the process total also counts threads that have since exited):"
    printf '%s' "$READ_TABLE" | sort -rn | head -6 | sed 's/^/  /'
    echo "  event loop (tid $PID): ${LOOP_READS_PER_S}/s"
  fi
  if [ "$RES_JSON" != "null" ]; then
    echo "resources (start -> end, peak):"
    echo "  children=$C0 -> $C1 (peak $CHILD_PEAK)   of which zombies=$Z0 -> $Z1 (peak $ZOMBIE_PEAK)"
    echo "  fds=$FD0 -> $FD1 (peak $FD_PEAK)"
    echo "    db=$FDDB0 -> $FDDB1   procfs=$FDPR0 -> $FDPR1   sock=$FDSK0 -> $FDSK1   pipe=$FDPI0 -> $FDPI1"
    echo "  threads=$TH0 -> $TH1 (peak $THREAD_PEAK)"
    echo "  rss: host peak=${RSS_HOST_JSON} KiB   daemon peak=${RSS_DAEMON_JSON} KiB"
    echo "  ceilings: db fd=$DB_FD_CEILING  thread peak=$THREAD_PEAK_CEILING  rss=${RSS_CEILING:-unset}  lfs fixture=$LFS_FIXTURE"
    echo "  read syscalls=${SYSCR_RATE}/s"
    if [ -n "${DPID:-}" ]; then
      echo "  daemon pid=$DPID comm=${DCOMM:-?}: children=${DC0:-?} -> ${DC1:-?}   zombies=${DZ0:-?} -> ${DZ1:-?}   fds=${DFD0:-?} -> ${DFD1:-?}   threads=${DTH0:-?} -> ${DTH1:-?}"
    elif [ "$SCENARIO" = soak-daemon ] || [ "$SCENARIO" = idle-remote ]; then
      echo "  daemon: NOT FOUND (see the check below)"
    fi
  else
    if [ "$DARWIN_RES_JSON" != "null" ]; then
      echo "resources (Darwin threads and descriptors):"
      python3 -c 'import json,sys; d=json.loads(sys.argv[1]);
for owner in ("host","daemon"):
 x=d.get(owner)
 if x: print("  Darwin %s: threads %s -> %s (peak %s), fds %s -> %s (peak %s)" % (owner,x["threads"]["start"],x["threads"]["end"],x["threads"]["peak"],x["fds"]["start"],x["fds"]["end"],x["fds"]["peak"]))
print("  Darwin ceilings: threads=%s fd_growth=%s fd_peak=%s" % (d["ceilings"]["thread_peak"],d["ceilings"]["fd_growth"],d["ceilings"]["fd_peak"]))' "$DARWIN_RES_JSON"
    else
      echo "resources: not measured on $(uname -s)"
    fi
  fi
  if [ "$SPAWN_ENABLED" = 1 ]; then
    if [ "$SAMPLER" = top ]; then
      echo "spawn rate: status=$(printf '%s' "$SPAWN_JSON" | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])') method=eslogger count=${SPAWN_COUNT:-unavailable} ceiling=$SPAWN_RATE_CEILING"
      printf '%s' "$SPAWN_JSON" | python3 -c 'import json,sys; d=json.load(sys.stdin); [print("  %s per-minute: %s" % (owner, counts)) for owner,counts in d.get("per_minute",{}).items()]'
    elif [ "$SPAWN_JSON" != 'null' ]; then
      echo "spawn rate: status=$(printf '%s' "$SPAWN_JSON" | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])') method=strace count=${SPAWN_COUNT:-unavailable} ceiling=$SPAWN_RATE_CEILING roots=${#TRACE_FILES[@]}"
      printf '%s' "$SPAWN_JSON" | python3 -c 'import json,sys; d=json.load(sys.stdin); print("  per-minute: %s" % d["per_minute"]) if "per_minute" in d else None'
      if [ "$SCENARIO" = idle-remote ]; then
        if [[ ${SPAWN_COUNT:-} =~ ^[0-9]+$ ]]; then
          echo "idle spawns/min: $(awk "BEGIN{printf \"%.3f\", $SPAWN_COUNT*60000/$WINDOW_MS}") (ceiling 0)"
        else
          echo 'idle spawns/min: unavailable (trace failed) (ceiling 0)'
        fi
        if [ -n "${SPAWN_ATTRIBUTION_JSON:-}" ]; then
          python3 -c 'import json,sys; d=json.load(sys.stdin); [print("  spawn-subsystem parent=%s forking-tids=%s argv=%s x%d" % (",".join(g["parents"].keys()),",".join(map(str,g["forking_tids"].keys())),g["argv"],g["count"])) for g in d.get("groups",[]) if not g["argv"].startswith("pane: ")]' <<<"$SPAWN_ATTRIBUTION_JSON"
        elif [ "$SPAWN_STATUS" = measured ]; then
          echo '  spawn-subsystem: none counted'
        else
          echo '  spawn-subsystem: unavailable (trace failed)'
        fi
      fi
      printf '%s' "$SPAWN_JSON" | python3 -c 'import json,sys; d=json.load(sys.stdin); [print("  %s x%d" % (x["command"],x["count"])) for x in d.get("offenders",[])]; [print("  (pane subtree, not counted) %s x%d" % (x["command"],x["count"])) for x in d.get("excluded",[])]'
    fi
  fi
  if [ -f "$BASELINE" ]; then
    BASE_CORES="$(grep -o '"cores_total":[0-9.]*' "$BASELINE" | cut -d: -f2)"
    echo "baseline=$BASE_CORES  delta=$(awk "BEGIN{printf \"%+.4f\", $CORES_TOTAL-$BASE_CORES}")"
  fi
fi

perf_idle_result_status "$SCENARIO" "$BUILD" "$CORES_TOTAL" "$CEILING" "$SAMPLE_ERROR" || exit $?
if [ -n "$RSS_CEILING" ] && [ "$BUILD" != debug ]; then
  perf_check_rss_ceiling rss_host_kb "$RSS_HOST_JSON" "$RSS_CEILING"
  if [ "$SCENARIO" = soak-daemon ] || [ "$SCENARIO" = idle-remote ] || [ "$SAMPLE_DAEMON" = 1 ]; then
    perf_check_rss_ceiling rss_daemon_kb "$RSS_DAEMON_JSON" "$RSS_CEILING"
  fi
fi
if [ -n "$WAKE_CEILING" ] && [ "$BUILD" != debug ]; then
  if awk "BEGIN{exit !($WAKE_RATE_MAX > $WAKE_CEILING)}"; then
    echo "FAIL: idle wakes_per_s_max=$WAKE_RATE_MAX exceeds ceiling=$WAKE_CEILING" >&2
    exit 2
  fi
fi
if [ -n "$CONTEXT_SWITCH_CEILING" ] && [ "$BUILD" != debug ] &&
  awk "BEGIN{exit !($CONTEXT_SWITCH_RATE > $CONTEXT_SWITCH_CEILING)}"; then
  echo "FAIL: client context switches/s=$CONTEXT_SWITCH_RATE exceeds ceiling=$CONTEXT_SWITCH_CEILING" >&2
  exit 2
fi
if [ -n "$DB_WRITE_CEILING" ] && [ "$BUILD" != debug ] && [ "$DB_WRITE_COUNT" -gt "$DB_WRITE_CEILING" ]; then
  echo "FAIL: WAL updates=$DB_WRITE_COUNT exceeds settled-window ceiling=$DB_WRITE_CEILING" >&2
  exit 2
fi

# Resource ceilings. These assert on every procfs scenario, not just `idle`: a
# leak under a workload is still a leak, and `steady-workload` is where the diff
# path — the one that leaked 4,408 children — actually runs.
if [ "$RES_JSON" != "null" ] && [ "$BUILD" != debug ]; then
  if [ -n "$RSS_CEILING" ]; then
    if [[ ! "${RSS_PEAK:-}" =~ ^[0-9]+$ ]] || [ "${RSS_PEAK:-0}" -le 0 ]; then
      echo 'FAIL: host RSS sample is missing or invalid while RSS gating is enabled' >&2
      exit 1
    fi
    if [ "$SCENARIO" = soak-daemon ] && \
      { [[ ! "${RSS_DAEMON_JSON:-}" =~ ^[0-9]+$ ]] || [ "${RSS_DAEMON_JSON:-0}" -le 0 ]; }; then
      echo 'FAIL: daemon RSS sample is missing or invalid while RSS gating is enabled' >&2
      exit 1
    fi
  fi
  RES_FAIL=0
  RES_INVALID=0
  res_check() { # $1 = label, $2 = measured, $3 = ceiling, $4 = why it matters
    local result=0
    perf_ceiling_exceeded "$2" "$3" || result=$?
    if [ "$result" -eq 2 ]; then
      echo "FAIL: invalid $1 measurement or ceiling: '$2' '$3'" >&2
      RES_INVALID=1
    elif [ "$result" -eq 0 ]; then
      echo "FAIL: $1=$2 exceeds ceiling=$3 — $4" >&2
      RES_FAIL=1
    fi
  }
  res_check zombie_peak "$ZOMBIE_PEAK" "$ZOMBIE_CEILING" \
    "a zombie child exited and nobody called wait() (see THE-701, THE-702)"
  res_check child_growth "$CHILD_GROWTH" "$CHILD_GROWTH_CEILING" \
    "children accumulating across a settled window"
  res_check fd_growth "$FD_GROWTH" "$FD_GROWTH_CEILING" \
    "descriptors accumulating across a settled window (db $FDDB0->$FDDB1, procfs $FDPR0->$FDPR1, sock $FDSK0->$FDSK1, pipe $FDPI0->$FDPI1)"
  if [ "$SCENARIO" != soak-daemon ]; then
    res_check thread_growth "$THREAD_GROWTH" "$THREAD_GROWTH_CEILING" \
      "host threads accumulating across a settled window (THE-448 leaks one per launch)"
  fi
  res_check db_fds "$((FDDB0 > FDDB1 ? FDDB0 : FDDB1))" "$DB_FD_CEILING" \
    "thegn.db descriptors (main + WAL + shm) over the absolute ceiling (THE-700: 74 in the incident)"
  res_check thread_peak "$THREAD_PEAK" "$THREAD_PEAK_CEILING" \
    "thread high-water over the absolute ceiling (THE-700)"
  if awk "BEGIN{exit !($SYSCR_RATE > $SYSCR_RATE_CEILING)}"; then
    echo "FAIL: syscr_per_s=$SYSCR_RATE exceeds ceiling=$SYSCR_RATE_CEILING — a scan lane is probably saturated" >&2
    RES_FAIL=1
  fi
  # The daemon, on the same axes. A zombie here is THE-704's signature: the pane
  # reader used to skip its reap when the consumer went away, so a UI detach left
  # the pane's shell unwaited for the life of the daemon.
  if [ -n "${DPID:-}" ] && [ -n "${DC1:-}" ]; then
    res_check daemon_zombies "${DZ1:-0}" "$ZOMBIE_CEILING" \
      "the pane daemon left a child unreaped (THE-704)"
    res_check daemon_child_growth "$((${DC1:-0} - ${DC0:-0}))" "$CHILD_GROWTH_CEILING" \
      "daemon children accumulating across a settled window"
    res_check daemon_fd_growth "$((${DFD1:-0} - ${DFD0:-0}))" "$FD_GROWTH_CEILING" \
      "daemon descriptors accumulating across a settled window"
    res_check daemon_thread_growth "$((${DTH1:-0} - ${DTH0:-0}))" "$DAEMON_THREAD_GROWTH_CEILING" \
      "daemon threads accumulating beyond the online-CPU worker allowance across a settled window"
  elif [ "$SCENARIO" = soak-daemon ] || [ "$SCENARIO" = idle-remote ]; then
    # A gate that silently measures nothing is worse than no gate: this scenario
    # exists ONLY to watch the daemon, so not finding one is a failure of the
    # harness, and saying so beats reporting a clean run.
    echo "FAIL: soak-daemon found no daemon to sample — the scenario measured nothing" >&2
    RES_FAIL=1
  fi
  [ "$SPAWN_FAIL" = 0 ] || RES_FAIL=1
  [ "${DAEMON_WRONG_PID:-0}" = 0 ] || RES_FAIL=1
  [ "$RES_INVALID" = 0 ] || exit 1
  [ "$RES_FAIL" = 0 ] || exit 2
fi

if [ "$DARWIN_RES_JSON" != "null" ] && [ "$BUILD" != debug ]; then
  DARWIN_RES_FAIL=0
  for owner in host daemon; do
    if [ "$owner" = daemon ]; then
      [ -n "${DARWIN_DAEMON_JOB:-}" ] || continue
      thread_peak="${DARWIN_DAEMON_THREADS_PEAK:-0}"
      fd_start="${DARWIN_DAEMON_FDS0:-0}"
      fd_end="${DARWIN_DAEMON_FDS1:-0}"
      fd_peak="${DARWIN_DAEMON_FDS_PEAK:-0}"
    else
      thread_peak="${DARWIN_HOST_THREADS_PEAK:-0}"
      fd_start="${DARWIN_HOST_FDS0:-0}"
      fd_end="${DARWIN_HOST_FDS1:-0}"
      fd_peak="${DARWIN_HOST_FDS_PEAK:-0}"
    fi
    perf_check_darwin_resource_ceilings "$owner" "$thread_peak" "$fd_start" "$fd_end" \
      "$fd_peak" "$THREAD_PEAK_CEILING" "$FD_GROWTH_CEILING" \
      "$DARWIN_FD_PEAK_CEILING" || DARWIN_RES_FAIL=1
  done
  [ "$DARWIN_RES_FAIL" = 0 ] || exit 2
fi

if [ "$SPAWN_FAIL" != 0 ]; then
  exit 2
fi
