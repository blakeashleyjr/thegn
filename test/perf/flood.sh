#!/usr/bin/env bash
# Input/switch latency under a multi-pane PTY flood ("keystroke during flood").
#
# Launches thegn in a PTY over the worktree fixture (like cpu-sample.sh), starts
# a full-speed output flood, then fires a burst of worktree switches (Alt+Down)
# mid-flood and reads the perf rollup's switch/input/drain/flush percentiles
# from the thegn log. The harness captures script(1)'s typescript so it can
# assert on the rendered output, not just the numbers.
#
# Modes (--mode):
#   seq         `seq` scroll flood in the focused shells of --floods worktrees
#               (the original fixture; pure scroll, no per-byte payload).
#   cat-file    unbounded `cat` loop of a generated big file (default 4 MiB,
#               TG_PERF_CAT_BYTES) in the same worktree-shell layout: heavy
#               output with real byte volume, like a build log dumping away.
#   many-panes  builds --panes panes in the active worktree via Alt+p smart
#               splits — 16 per tab, mirroring the host's
#               MAX_PANES_PER_TAB (handlers/worktree_attach.rs); extra panes
#               spill into Alt+t tabs — floods --floods of them with the same
#               `cat` loop, and leaves the last pane quiet. Record the pane
#               sweep with e.g. `--mode many-panes --panes 16` and
#               `--panes 64`.
#
# Correctness (THE-2662): every mode types a pre-marker plus N echo markers
# (TG_PERF_MARKERS, default 6) into one QUIET pane mid-flood and asserts:
#   (a) the marker file is byte-exact and in order — each command appends one
#       line to $HOME/quiet.log, and the marker text is quoted with no spaces
#       around the redirect, so every realistic dropped-key outcome corrupts
#       a line: a dropped `"` leaves bash waiting for its match (the next
#       command lands inside the string), a dropped `>` or `;` misroutes the
#       echo into the pane or merges it into the line, a dropped Enter
#       concatenates two markers into one corrupted line, and the pre-marker
#       means a truncating `>` always destroys an earlier line. (Residual
#       hole: a lone `>` dropped on the pre-marker itself truncates an empty
#       file and is invisible.) This is the ordering/no-dropped-keys gate for
#       typed input under flood.
#   (b) every marker reached the rendered output stream within its bounded
#       echo wait — quiet-pane output still arrives while flooders saturate
#       the pty readers, and later output cannot mask a missing earlier echo.
# Latency numbers are only reported as passing when both hold; the harness
# exits 1 otherwise. The cat flood's own byte volume is reported (accounted
# pty bytes, per-flooder cat bytes) but not gated: its producer is an
# unbounded loop, so "produced == accounted" has no exact count to hold
# against — the byte-exact gate is the quiet pane's.
#
# p99 reporting: each 2s rollup carries its own windowed percentiles, so a
# lucky quiet rollup can mask a regression. The harness reports BOTH the
# worst (max) per-rollup p99 and the nearest-rank p99 across rollup p99 values.
# The latter is conservative when fewer than 100 rollups exist because it is
# usually the worst interval. Field matching
# is anchored on the preceding space: a bare `input_p99_us=` would also match
# inside `writer_input_p99_us=`, silently reporting the writer's completion
# tail instead of the input→frame latency.
#
# Advisory by default (machine-dependent). `--enforce-budget` additionally
# measures 100 individual quiet-pane key-to-rendered-reply latencies and
# enforces a 50 ms p99 and zero failed frame writes. It requires four distinct
# pane shells and one flooder producing output across the sample window.
#
# Tab switches (Alt+Right = nav-right, next tab) are fired in a second burst
# after the worktree burst. Both feed the same switch_* histograms (the rollup
# records tab and worktree switches together), so the rollup cannot separate them.
#
# Usage: flood.sh [--bin PATH] [--mode seq|cat-file|many-panes] [--panes N]
#                 [--worktrees N] [--floods N] [--switches N] [--tab-switches N]
#                 [--json] [--enforce-budget]
# TG_PERF_MODE/TG_PERF_SETTLE_MS/TG_PERF_MARKERS/TG_PERF_SPLIT_MS/
# TG_PERF_CAT_BYTES tune defaults. TG_PERF_SANDBOX=1 opts into measuring
# sandboxed panes.
#
# Exit status: 0 ok (correctness checks pass; budgets also pass with
# --enforce-budget); 1 harness, correctness, or enforced-budget failure.

set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=test/perf/lib/env.sh disable=SC1091
source "$HERE/lib/env.sh"
# shellcheck source=test/perf/lib/fixture.sh disable=SC1091
source "$HERE/lib/fixture.sh"
# shellcheck source=test/lib/pty.sh disable=SC1091
source "$HERE/../lib/pty.sh"
# shellcheck source=test/perf/lib/marker-ack.sh disable=SC1091
source "$HERE/lib/marker-ack.sh"
# shellcheck source=test/perf/lib/wait-for-text.sh disable=SC1091
source "$HERE/lib/wait-for-text.sh"
# shellcheck source=test/perf/lib/flood-budget.sh disable=SC1091
source "$HERE/lib/flood-budget.sh"

BIN="${TG_PERF_BIN:-target/release/thegn}"
WORKTREES="${TG_PERF_WORKTREES:-8}"
MODE="${TG_PERF_MODE:-seq}"
PANES=16
PANES_GIVEN=0
FLOODS=3        # how many panes/shells run a flood
SWITCHES=60     # Alt+Down burst size, fired mid-flood
TAB_SWITCHES=60 # Alt+Right burst size, fired after the worktree burst
JSON_ONLY=0
ENFORCE_BUDGET=0

while [ $# -gt 0 ]; do
  case "$1" in
  --bin)
    BIN="$2"
    shift 2
    ;;
  --mode)
    MODE="$2"
    shift 2
    ;;
  --panes)
    PANES="$2"
    PANES_GIVEN=1
    shift 2
    ;;
  --worktrees)
    WORKTREES="$2"
    shift 2
    ;;
  --floods)
    FLOODS="$2"
    shift 2
    ;;
  --switches)
    SWITCHES="$2"
    shift 2
    ;;
  --tab-switches)
    TAB_SWITCHES="$2"
    shift 2
    ;;
  --json)
    JSON_ONLY=1
    shift
    ;;
  --enforce-budget)
    ENFORCE_BUDGET=1
    shift
    ;;
  *)
    echo "flood: unknown arg: $1" >&2
    exit 1
    ;;
  esac
done

case "$MODE" in
seq | cat-file | many-panes) ;;
*)
  echo "flood: unknown mode: $MODE (want seq|cat-file|many-panes)" >&2
  exit 1
  ;;
esac
if [ "$PANES_GIVEN" = 1 ] && [ "$MODE" != many-panes ]; then
  echo "flood: --panes requires --mode many-panes" >&2
  exit 1
fi
case "${PANES}" in
'' | *[!0-9]*)
  echo "flood: --panes must be a number, got: $PANES" >&2
  exit 1
  ;;
esac
if [ "$MODE" != many-panes ] && [ "$WORKTREES" -le "$FLOODS" ]; then
  echo "flood: need WORKTREES > FLOODS so the burst lands on a quiet pane" >&2
  exit 1
fi
if [ "$MODE" = many-panes ]; then
  if [ "$PANES" -lt $((FLOODS + 2)) ]; then
    echo "flood: --panes must be >= FLOODS+2 so a quiet pane exists beyond the flooders" >&2
    exit 1
  fi
  if [ "$WORKTREES" -lt 2 ]; then
    echo "flood: many-panes still needs >=2 worktrees for the switch burst" >&2
    exit 1
  fi
fi

if [ "$ENFORCE_BUDGET" = 1 ] && {
  [ "$MODE" != many-panes ] || [ "$PANES" != 4 ] || [ "$FLOODS" != 1 ] ||
    [ "$SWITCHES" != 0 ] || [ "$TAB_SWITCHES" != 0 ]
}; then
  echo "flood: --enforce-budget requires many-panes, 4 panes, 1 flooder, and no switches" >&2
  exit 1
fi

BIN_ABS="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
[ -x "$BIN_ABS" ] || {
  echo "flood: binary not executable: $BIN_ABS" >&2
  exit 1
}
case "$BIN_ABS" in
*target/release/*) BUILD=release ;;
*target/debug/*) BUILD=debug ;;
*) BUILD=unknown ;;
esac
GIT_SHA="$(git -C "$HERE" rev-parse --short HEAD 2>/dev/null || echo unknown)"

perf_make_tmp
perf_sandbox_off_default
trap 'perf_flood_cleanup "$?"' EXIT
HOST_TAG="$(perf_host_tag)"
REPO="$(perf_build_fixture "$WORKTREES" 0)"

command -v script >/dev/null 2>&1 || {
  echo "flood: script(1) not found" >&2
  exit 1
}

# Heavy-output fixture: a big file with repeating content for `cat` to dump.
# `yes | head -c` is portable (POSIX yes + -c on BSD/GNU head); the `|| true`
# is not cosmetic — `head -c` closes the pipe and `yes` dies with SIGPIPE,
# which pipefail would otherwise treat as a harness error. Read it back once
# to warm the page cache: the flood should measure the pty path, not a cold
# disk. (`BIG_BYTES` is re-read from the file, so a truncated read is visible.)
BIG=""
BIG_BYTES=0
if [ "$MODE" != seq ]; then
  BIG="$PERF_TMP/flood-cat.bin"
  BIG_BYTES="${TG_PERF_CAT_BYTES:-4194304}"
  if [ "$ENFORCE_BUDGET" = 1 ]; then
    BIG_BYTES=1048576 # sample flood progress in 1 MiB increments
  fi
  yes '0123456789abcdefghij' | head -c "$BIG_BYTES" >"$BIG" || true
  cat "$BIG" >/dev/null
  if [ "$(wc -c <"$BIG")" -ne "$BIG_BYTES" ] || [ "$BIG_BYTES" -le 0 ]; then
    echo "flood: failed to generate the $BIG_BYTES-byte flood file" >&2
    exit 1
  fi
fi
case "$MODE" in
seq) FLOOD_COMMAND='seq 1 100000000' ;;
*) FLOOD_COMMAND="$(perf_flood_file_command "$BIG")" ;;
esac

FLOOD_PROGRESS="$PERF_TMP/flood-progress"
if [ "$ENFORCE_BUDGET" = 1 ]; then
  # Each increment proves another file was consumed by the PTY. It is
  # written by the producer only after cat succeeds.
  FLOOD_COMMAND="$(perf_flood_progress_command "$BIG" "$FLOOD_PROGRESS")"
fi

PIDFILE="$PERF_TMP/thegn.pid"
STATUSFILE="$PERF_TMP/thegn.exit"
TSCRIPT="$PERF_TMP/flood-typescript"
# settle + flood/build + markers + burst + rollup tail. The
# perf interval is forced low so several rollups land inside the window.
# Big-fixture runs need a longer settle (startup hydration of N worktrees),
# or the first typed keys land mid-storm and pollute the input percentiles.
SETTLE_MS="${TG_PERF_SETTLE_MS:-3000}"
MARKERS="${TG_PERF_MARKERS:-6}"
MARKER_ACK_MS=5000
SPLIT_MS="${TG_PERF_SPLIT_MS:-600}" # settle after each Alt+p/Alt+t key
PANES_PER_TAB=16
BURST_GAP_MS=120
FLOOD_READY_TIMEOUT_S="${TG_PERF_FLOOD_READY_TIMEOUT_S:-30}"
# The marker phase's initial settle; per-marker acknowledgments are budgeted
# separately below.
MARKER_MS=500
if [ "$MODE" = many-panes ]; then
  # (PANES−1) keys grow the layout — every pane after the first costs one
  # Alt+p split, and every tab after the first costs one Alt+t instead — so
  # splits + tab creates = PANES−1, each followed by a settle that also
  # covers typing the flood command; +2000 lets the last-started floods ramp
  # before the markers begin.
  BUILD_MS=$(((PANES - 1) * SPLIT_MS + 2000))
  FLOOD_PHASE_MS=0
else
  BUILD_MS=0
  FLOOD_PHASE_MS=$((FLOODS * 800))
fi
READY_PANES=$((FLOODS + 1))
PROBE_MS=0
if [ "$ENFORCE_BUDGET" = 1 ]; then
  READY_PANES=$PANES
  PROBE_MS=30000 # quiet probe readiness, sample deadline and last rollup
fi
RUN_MS=$((SETTLE_MS + BUILD_MS + FLOOD_PHASE_MS + READY_PANES * FLOOD_READY_TIMEOUT_S * 1000 + MARKER_MS + (MARKERS + 1) * MARKER_ACK_MS * 2 + (SWITCHES + TAB_SWITCHES) * BURST_GAP_MS + PROBE_MS + 4000))
DEADLINE_S=$(((RUN_MS / 1000) + 15))
# Precomputed second-valued sleeps: the key loops below fire up to ~64 of them,
# and a fresh awk per sleep would put harness noise inside the measurement.
# BEGIN-only awk never reads stdin (same idiom as the settle sleep below).
SPLIT_S="$(awk "BEGIN{print $SPLIT_MS/1000}")"
BURST_GAP_S="$(awk "BEGIN{print $BURST_GAP_MS/1000}")"

# The child shell expands its own PID, wait status, and exit status.
# shellcheck disable=SC2016
printf -v INNER \
  'cd %q; stty rows 50 cols 200; env TERM=xterm-256color THEGN_SKIP_ONBOARDING=1 THEGN_BENCH_RUN_MS=%q THEGN_PERF=1 THEGN_PERF_INTERVAL_MS=2000 THEGN_LOG=thegn::perf=debug %q </dev/tty & echo $! > %q; wait "$!"; status=$?; printf "%%s\n" "$status" > %q; exit "$status"' \
  "$REPO" "$RUN_MS" "$BIN_ABS" "$PIDFILE" "$STATUSFILE"
# Key injection goes through script(1)'s STDIN (it forwards to the pty
# MASTER). Writing to thegn's /proc fd/0 would hit the pty *slave* — that's
# pane output, not input. A held-open FIFO keeps script from seeing EOF.
FIFO="$PERF_TMP/keys.fifo"
mkfifo "$FIFO"
# `script`/`timeout` are both non-portable (util-linux vs BSD, GNU coreutils
# vs absent) — test/lib/pty.sh resolves both.
TIMEOUT="$(pty_timeout_bin)"
[ -n "$TIMEOUT" ] || {
  echo "flood: no timeout(1)/gtimeout(1) — install coreutils" >&2
  exit 1
}
# Capture script's output directly. Its typescript file may be buffered
# (notably on BSD); polling that file would time the flush as well as the echo.
# shellcheck disable=SC2016 # $0 and $1 are the child bash's positionals.
"$TIMEOUT" "${DEADLINE_S}s" bash -c 'source "$0"; pty_run "$1"' \
  "$HERE/../lib/pty.sh" "$INNER" < <(cat "$FIFO") >"$TSCRIPT" 2>"$PERF_TMP/launcher.err" &
LAUNCHER=$!
perf_track_process_group "$LAUNCHER" "$PIDFILE"
exec 3>"$FIFO"

for _ in $(seq 1 100); do
  [ -s "$PIDFILE" ] && break
  sleep 0.05
done
PID="$(cat "$PIDFILE" 2>/dev/null || true)"
# `kill -0`, not `[ -d /proc/$PID ]`: this harness reads everything else from
# the `thegn::perf` rollup in the log, which is platform-independent, so the
# liveness probe was the ONLY thing pinning it to Linux — and it failed on macOS
# with a misleading "thegn did not start" rather than skipping.
if [ -z "$PID" ] || ! kill -0 "$PID" 2>/dev/null; then
  echo "flood: thegn did not start" >&2
  cat "$PERF_TMP/launcher.err" >&2
  exit 1
fi

keys() { # write raw bytes to the outer pty master via script's stdin
  printf '%s' "$1" >&3 2>/dev/null || true
}

enter() { # send a shell command followed by an actual carriage return
  keys "$(printf '%s\r' "$1")"
}

shell_ready() { # pane label, unique readiness filename
  local pane="$1" ready_name="$2" expected="$PERF_TMP/flood-ready.expected"
  printf 'TG-FLOOD-READY-%s' "$ready_name" >"$expected"
  for _ in $(seq 1 "$FLOOD_READY_TIMEOUT_S"); do
    enter "printf '%s' 'TG-FLOOD-READY-$ready_name' > \"\$HOME/$ready_name\""
    if perf_wait_for_file_match "$HOME/$ready_name" "$expected" 10 0.1; then
      return 0
    fi
  done
  echo "flood: $pane did not acknowledge shell readiness within ${FLOOD_READY_TIMEOUT_S}s" >&2
  return 1
}

distinct_shell_ready() { # pane label, unique readiness filename
  local pane="$1" ready_name="$2" shell_pid
  # Identify the shell itself so a missed split cannot reuse a prior pane.
  for _ in $(seq 1 "$FLOOD_READY_TIMEOUT_S"); do
    enter "printf '%s' \"\$\$\" > \"\$HOME/$ready_name\""
    for _ in $(seq 1 10); do
      if [ -s "$HOME/$ready_name" ]; then
        shell_pid="$(cat "$HOME/$ready_name")"
        if perf_record_pane_shell "$shell_pid" "$pane"; then
          return 0
        fi
      fi
      sleep 0.1
    done
  done
  echo "flood: $pane did not acknowledge a new shell within ${FLOOD_READY_TIMEOUT_S}s" >&2
  return 1
}

flood_start() {
  enter "$FLOOD_COMMAND"
  sleep 0.4
}

sleep "$(awk "BEGIN{print $SETTLE_MS/1000}")"

# THEGN_SKIP_ONBOARDING is set in the launch environment so no setup modal
# can consume the first pane-layout or flood commands.

if [ "$MODE" = many-panes ]; then
  # Build the pane sweep in the ACTIVE worktree. Alt+p smart-splits the
  # focused pane and focuses the new one, so the flood command typed after
  # the settle lands in the pane just created; extra panes beyond the host's
  # per-tab cap spill into Alt+t tabs. Flooders are the first $FLOODS splits;
  # the last-created pane never floods — that is the quiet pane, and focus
  # ends up there. (If the host's per-tab cap changes, the extra Alt+p here
  # hits the "Pane limit reached" status and types the flood into an existing
  # pane, so the run fails its own correctness check loudly.)
  remaining="$PANES"
  built=0
  if [ "$ENFORCE_BUDGET" = 1 ]; then
    distinct_shell_ready "initial pane" "pane-initial" || exit 1
  fi
  while [ "$remaining" -gt 0 ]; do
    if [ "$built" -gt 0 ]; then
      keys $'\x1bt' # Alt+t → new tab in the same worktree, fresh pane focused
      sleep "$SPLIT_S"
    fi
    count=$((remaining < PANES_PER_TAB ? remaining : PANES_PER_TAB))
    for _ in $(seq 1 $((count - 1))); do
      keys $'\x1bp' # Alt+p → smart split; focus lands on the new pane
      sleep "$SPLIT_S"
      built=$((built + 1))
      if [ "$ENFORCE_BUDGET" = 1 ]; then
        distinct_shell_ready "split $built" "pane-$built" || exit 1
      elif [ "$built" -le "$FLOODS" ]; then
        shell_ready "split $built" "pane-$built" || exit 1
      fi
      if [ "$built" -le "$FLOODS" ]; then
        flood_start
      fi
    done
    remaining=$((remaining - count))
  done
else
  # Start a flood in the focused shells of $FLOODS worktrees: type the
  # command, Enter, then Alt+Down to the next worktree. The flood keeps
  # producing in the background after we switch away. The LAST Alt+Down
  # lands on a worktree that never floods — the quiet pane.
  for i in $(seq 1 "$FLOODS"); do
    shell_ready "worktree $i" "worktree-$i" || exit 1
    flood_start
    keys $'\x1b[1;3B' # Alt+Down → nav-down (focus down; next worktree at the edge)
    sleep 0.4
  done
fi

# Mid-flood quiet-pane markers: every command appends one byte-exact line to
# $HOME/quiet.log (the pane shell inherits the harness's isolated HOME) and
# echoes the same marker into the pane, which the typescript must show. The
# file append is an acknowledgment: on a loaded VM, a fixed 500 ms gap can
# overlap shell command handling even when input bytes are intact. Waiting for
# each exact prefix keeps the next command from racing the previous one while
# preserving the exact-history assertion as the dropped-key check.
# pre-marker (TG-QUIET-0) makes the quiet pane non-empty BEFORE the measured
# markers, so a truncating `>` cannot erase a silently-short history, and it
# doubles as the "quiet shell is up" canary — a too-slow landing materialize
# fails the run with 0 markers instead of a mystery. No `grep -q` anywhere
# near this file: it exits at the first match, the upstream pipe dies of
# SIGPIPE, and pipefail turns a PASS into a fail.
sleep 0.5
if [ "$MODE" = many-panes ]; then
  QUIET_PANE="pane-$PANES"
else
  QUIET_PANE="worktree-$((FLOODS + 1))"
fi
if [ "$ENFORCE_BUDGET" = 0 ]; then
  shell_ready "$QUIET_PANE" "quiet-pane" || exit 1
fi
QUIET_LOG="$HOME/quiet.log"
QUIET_EXPECTED="$PERF_TMP/quiet.expected"
QUIET_PREFIX="$PERF_TMP/quiet.prefix"
for i in $(seq 0 "$MARKERS"); do
  printf 'TG-QUIET-%s\n' "$i"
done >"$QUIET_EXPECTED"
: >"$QUIET_PREFIX"
QUIET_DELIVERY_OK=1
ECHO_OK=1
FAILED_MARKER=""
for i in $(seq 0 "$MARKERS"); do
  printf 'TG-QUIET-%s\n' "$i" >>"$QUIET_PREFIX"
  keys "$(perf_quiet_marker_command "$i")"
  if ! perf_wait_for_file_match "$QUIET_LOG" "$QUIET_PREFIX" "$((MARKER_ACK_MS / 100))" 0.1; then
    QUIET_DELIVERY_OK=0
    ECHO_OK=0
    FAILED_MARKER="TG-QUIET-$i"
    break
  elif ! perf_wait_for_text "$TSCRIPT" "TG-RENDER-$i-END" "$((MARKER_ACK_MS / 100))" 0.1; then
    ECHO_OK=0
    FAILED_MARKER="rendered-TG-QUIET-$i"
    break
  fi
done

ECHO_P99_US=""
ECHO_SAMPLES=0
FLOOD_ACTIVE=0
if [ "$ENFORCE_BUDGET" = 1 ] && [ "$ECHO_OK" = 1 ]; then
  # Start the echo fixture after the marker history has landed. The transcript
  # offset prevents older output from satisfying the fixture's ready marker.
  PROBE_OFFSET="$(wc -c <"$TSCRIPT")"
  PROBE_COMMAND="$(perf_flood_probe_command "$HERE/lib/flood_echo.py")"
  enter "$PROBE_COMMAND"
  if PROBE_RESULT="$(python3 -I "$HERE/lib/flood_echo.py" "$TSCRIPT" "$PROBE_OFFSET" "$FLOOD_PROGRESS")"; then
    read -r ECHO_P99_US ECHO_SAMPLES FLOOD_ACTIVE <<<"$PROBE_RESULT"
  fi
fi

# Mid-flood switch burst: the measurement the harness exists for. With a grid
# built, Alt+Down resolves pane-neighbours first, so the first presses may
# move focus inside the grid before escaping to the next worktree — the hops
# are bounded by the grid depth, move focus only (nothing is typed), and the
# rest of the burst is worktree switches like the other modes.
for _ in $(seq 1 "$SWITCHES"); do
  keys $'\x1b[1;3B'
  sleep "$BURST_GAP_S"
done

# Mid-flood tab burst: Alt+Right = nav-right (next tab), same gap as above.
for _ in $(seq 1 "$TAB_SWITCHES"); do
  keys $'\x1b[1;3C'
  sleep "$(awk "BEGIN{print $BURST_GAP_MS/1000}")"
done

if [ "$ENFORCE_BUDGET" = 1 ]; then
  # Wait for a non-deferred writer snapshot after sampling. A deferred rollup
  # retains the writer counters, so its zero fields are not an observation.
  LOG="$XDG_STATE_HOME/thegn/logs/thegn.log"
  POST_WINDOW_LOG_LINES="$(wc -l <"$LOG")"
  FRAME_METRIC_DRAINED=0
  for _ in $(seq 1 300); do
    if [ "$(perf_flood_writer_rollup_values "$LOG" writer_failed_frames "$POST_WINDOW_LOG_LINES" | wc -l | tr -d ' ')" -gt 0 ]; then
      FRAME_METRIC_DRAINED=1
      break
    fi
    sleep 0.1
  done
  kill -TERM "$PID"
  for _ in $(seq 1 100); do
    [ -s "$STATUSFILE" ] && break
    sleep 0.05
  done
fi
exec 3>&-
if ! wait "$LAUNCHER"; then
  cat "$PERF_TMP/launcher.err" >&2
fi
perf_untrack_process_group "$LAUNCHER"
if [ "$ENFORCE_BUDGET" = 1 ] && { [ ! -f "$STATUSFILE" ] || [ "$(cat "$STATUSFILE")" != 0 ]; }; then
  echo "flood: release host did not exit cleanly" >&2
  exit 1
fi

LOG="$XDG_STATE_HOME/thegn/logs/thegn.log"
[ -f "$LOG" ] || {
  echo "flood: no thegn log at $LOG" >&2
  exit 1
}

# The file sink writes plain field=value pairs. Match whole fields on
# perf rollups so writer_input_p99_us cannot satisfy input_p99_us.
extract_all() { # $1 = field name -> every rollup's value, in log order
  perf_flood_rollup_values "$LOG" "$1"
}
extract_writer_all() { # $1 = writer field -> values from successful snapshots only
  perf_flood_writer_rollup_values "$LOG" "$1" 0
}
extract() { # $1 = field name -> max value across rollups (the worst interval)
  extract_all "$1" | sort -rn | sed -n '1p'
}
extract_p99() { # $1 = field name -> nearest-rank p99 across all rollups
  extract_all "$1" | sort -n | awk '{ v[NR] = $1 } END { if (NR > 0) printf "%s", v[int((NR * 99 + 99) / 100)] }'
}
sum_field() { # $1 = field name -> total across rollups
  extract_all "$1" | awk '{ t += $1 } END { printf "%d", t + 0 }'
}
ROLLUPS="$(grep -c 'perf rollup' "$LOG" || true)"
[ "${ROLLUPS:-0}" -gt 0 ] || {
  echo "flood: no perf rollups captured (run too short?)" >&2
  exit 1
}
SWITCH_P50="$(extract switch_p50_us)"
SWITCH_P95="$(extract switch_p95_us)"
SWITCH_P99="$(extract switch_p99_us)"
SWITCH_P99_ALL="$(extract_p99 switch_p99_us)"
SWITCH_SAMPLES_TOTAL="$(sum_field switch_samples)"
INPUT_P50="$(extract input_p50_us)"
INPUT_P95="$(extract input_p95_us)"
INPUT_P99="$(extract input_p99_us)"
INPUT_P99_ALL="$(extract_p99 input_p99_us)"
INPUT_SAMPLES_TOTAL="$(sum_field input_samples)"
DRAIN_P99="$(extract drain_p99_us)"
FLUSH_P99="$(extract flush_p99_us)"
RENDER_P99="$(extract render_p99_us)"
PTY_BPS="$(extract pty_bytes_per_s)"
# Bytes the host accounted across the whole run: Σ pty_bytes_per_s ×
# interval_seconds over every rollup. A floor, not an exact count — the final
# partial interval may never be logged — which is why the cat flood's
# producer is reported, not gated.
PTY_BYTES_TOTAL="$({
  sed 's/\x1b\[[0-9;]*m//g' "$LOG" | awk '/perf rollup/ {
    b = 0; s = 0
    for (i = 1; i <= NF; i++) {
      if ($i ~ /^pty_bytes_per_s=/) { v = $i; sub(/^pty_bytes_per_s=/, "", v); b = v + 0 }
      if ($i ~ /^interval_seconds=/) { v = $i; sub(/^interval_seconds=/, "", v); s = v + 0 }
    }
    t += b * s
  } END { printf "%.0f", t + 0 }'
} || true)"

# --- Correctness: quiet-pane markers -----------------------------------------
QUIET_LINES=0
if [ -f "$QUIET_LOG" ]; then
  QUIET_LINES="$(grep -c '^TG-QUIET-' "$QUIET_LOG" || true)"
fi
QUIET_TOTAL=$((MARKERS + 1)) # markers plus the pre-marker
QUIET_OK=0
if [ "$QUIET_DELIVERY_OK" = 1 ] && [ -f "$QUIET_LOG" ] && cmp -s "$QUIET_LOG" "$QUIET_EXPECTED"; then
  QUIET_OK=1
fi
if [ "$QUIET_OK" != 1 ] && [ -z "$FAILED_MARKER" ]; then
  FAILED_MARKER="$(
    python3 - "$QUIET_LOG" "$QUIET_EXPECTED" <<'PY'
import sys
from pathlib import Path

actual_path, expected_path = map(Path, sys.argv[1:])
actual = actual_path.read_text(encoding="utf-8").splitlines() if actual_path.exists() else []
expected = expected_path.read_text(encoding="utf-8").splitlines()
for index, marker in enumerate(expected):
    if index >= len(actual) or actual[index] != marker:
        print(marker)
        break
else:
    print("extra-or-truncated-history")
PY
  )"
fi
# Keep the advisory host metrics for existing bench callers. The release
# gate uses the measured quiet-pane replies and the writer failure counter.
INPUT_BUDGET_US=50000
SWITCH_BUDGET_US=250000
FRAME_DROP_BUDGET=0
MIN_INPUT_SAMPLES=100
BUDGET_OK=1
[ "${INPUT_P99_ALL:-0}" -le "$INPUT_BUDGET_US" ] || BUDGET_OK=0
[ "${SWITCH_P99_ALL:-0}" -le "$SWITCH_BUDGET_US" ] || BUDGET_OK=0
FAILED_FRAMES_TOTAL="$(extract_writer_all writer_failed_frames | awk '{ t += $1 } END { printf "%d", t + 0 }')"
SUCCESSFUL_FRAMES_TOTAL="$(extract_writer_all writer_frames | awk '{ t += $1 } END { printf "%d", t + 0 }')"
FRAME_METRIC_ROLLUPS="$(extract_writer_all writer_failed_frames | wc -l | tr -d ' ')"
if [ "$ENFORCE_BUDGET" = 1 ]; then
  BUDGET_OK=1
  if [ "$FLOOD_ACTIVE" != 1 ] || [ "${FRAME_METRIC_DRAINED:-0}" != 1 ] ||
    [ "$FRAME_METRIC_ROLLUPS" -eq 0 ] ||
    ! perf_flood_budget_ok "$ECHO_P99_US" "$ECHO_SAMPLES" "$INPUT_BUDGET_US" \
      "$FAILED_FRAMES_TOTAL" "$FRAME_DROP_BUDGET" "$MIN_INPUT_SAMPLES" "$SUCCESSFUL_FRAMES_TOTAL"; then
    BUDGET_OK=0
  fi
fi

PANES_JSON=null
DESC="mode=$MODE"
if [ "$MODE" = many-panes ]; then
  PANES_JSON=$PANES
  DESC="$DESC panes=$PANES"
fi

RESULT="{\"scenario\":\"flood\",\"mode\":\"$MODE\",\"build\":\"$BUILD\",\"panes\":$PANES_JSON,\"worktrees\":$WORKTREES,\"floods\":$FLOODS,\"switches\":$SWITCHES,\"tab_switches\":$TAB_SWITCHES,\"cat_bytes\":$BIG_BYTES,\"quiet_markers\":$MARKERS,\"switch_p50_us\":${SWITCH_P50:-0},\"switch_p95_us\":${SWITCH_P95:-0},\"switch_p99_us\":${SWITCH_P99:-0},\"switch_p99_all_us\":${SWITCH_P99_ALL:-0},\"switch_samples_total\":${SWITCH_SAMPLES_TOTAL:-0},\"input_p50_us\":${INPUT_P50:-0},\"input_p95_us\":${INPUT_P95:-0},\"input_p99_us\":${INPUT_P99:-0},\"input_p99_all_us\":${INPUT_P99_ALL:-0},\"input_samples_total\":${INPUT_SAMPLES_TOTAL:-0},\"drain_p99_us\":${DRAIN_P99:-0},\"flush_p99_us\":${FLUSH_P99:-0},\"render_p99_us\":${RENDER_P99:-0},\"echo_p99_us\":${ECHO_P99_US:-null},\"echo_samples\":$ECHO_SAMPLES,\"flood_active\":$FLOOD_ACTIVE,\"dropped_frames\":$FAILED_FRAMES_TOTAL,\"writer_frames\":$SUCCESSFUL_FRAMES_TOTAL,\"frame_drop_budget\":$FRAME_DROP_BUDGET,\"pty_bytes_per_s\":${PTY_BPS:-0},\"pty_bytes_total\":${PTY_BYTES_TOTAL:-0},\"quiet_ok\":$QUIET_OK,\"echo_ok\":$ECHO_OK,\"budget_ok\":$BUDGET_OK,\"input_budget_us\":$INPUT_BUDGET_US,\"switch_budget_us\":$SWITCH_BUDGET_US,\"rollups\":$ROLLUPS,\"git_sha\":\"$GIT_SHA\",\"host_tag\":\"$HOST_TAG\"}"

if [ "$JSON_ONLY" = 1 ]; then
  printf '%s\n' "$RESULT"
else
  echo "scenario=flood $DESC build=$BUILD worktrees=$WORKTREES floods=$FLOODS switches=$SWITCHES tab_switches=$TAB_SWITCHES (sha=$GIT_SHA host=$HOST_TAG)"
  echo "  switch→frame (worktree+tab)  p50=${SWITCH_P50:-–}us  p95=${SWITCH_P95:-–}us  p99=${SWITCH_P99:-–}us (worst rollup)  samples=${SWITCH_SAMPLES_TOTAL:-0}"
  echo "  input→frame   p50=${INPUT_P50:-–}us  p95=${INPUT_P95:-–}us  p99=${INPUT_P99:-–}us (worst rollup)  samples=${INPUT_SAMPLES_TOTAL:-0}"
  echo "  drain p99=${DRAIN_P99:-–}us  flush p99=${FLUSH_P99:-–}us  render p99=${RENDER_P99:-–}us"
  echo "  pty_bytes_per_s=${PTY_BPS:-0} (worst)  dropped_frames=$FAILED_FRAMES_TOTAL  writer_frames=$SUCCESSFUL_FRAMES_TOTAL  accounted=${PTY_BYTES_TOTAL:-0}B total  cat_bytes/flooder=$BIG_BYTES  rollups=$ROLLUPS"
  if [ "$QUIET_OK" = 1 ]; then
    echo "  quiet pane: $QUIET_LINES/$QUIET_TOTAL lines, byte-exact, in order"
  else
    echo "  quiet pane: $QUIET_LINES/$QUIET_TOTAL lines (want byte-exact, in order); target=$QUIET_PANE failed=${FAILED_MARKER:-history-mismatch}"
    if [ -f "$QUIET_LOG" ]; then
      echo "  quiet pane actual:"
      sed -n '1,12p' "$QUIET_LOG" | sed 's/^/    /'
    else
      echo "  quiet pane actual: marker file missing ($QUIET_LOG)"
    fi
    echo "  quiet pane expected:"
    sed -n '1,12p' "$QUIET_EXPECTED" | sed 's/^/    /'
  fi
  if [ "$ECHO_OK" = 1 ]; then
    echo "  quiet-pane echo reached the rendered stream: yes"
  else
    echo "  quiet-pane echo reached the rendered stream: NO"
  fi
  if [ "$ENFORCE_BUDGET" = 1 ]; then
    echo "  key→rendered reply p99=${ECHO_P99_US:-–}us (budget ${INPUT_BUDGET_US}us), samples=$ECHO_SAMPLES, flood_active=$FLOOD_ACTIVE"
  fi
  if [ "$BUDGET_OK" = 1 ]; then
    echo "  budgets: passed"
  else
    echo "  budgets: failed (failed frames ${FAILED_FRAMES_TOTAL}/${FRAME_DROP_BUDGET}, writer frames ${SUCCESSFUL_FRAMES_TOTAL})"
  fi
fi

if [ "$QUIET_OK" != 1 ] || [ "$ECHO_OK" != 1 ] || { [ "$ENFORCE_BUDGET" = 1 ] && [ "$BUDGET_OK" != 1 ]; }; then
  {
    if [ "$QUIET_OK" != 1 ] || [ "$ECHO_OK" != 1 ]; then
      echo "flood: correctness checks FAILED; target=$QUIET_PANE failed=${FAILED_MARKER:-none}"
    else
      echo "flood: enforced budget FAILED; echo_p99=${ECHO_P99_US:-missing}/$INPUT_BUDGET_US us samples=$ECHO_SAMPLES/$MIN_INPUT_SAMPLES flood_active=$FLOOD_ACTIVE dropped_frames=$FAILED_FRAMES_TOTAL/$FRAME_DROP_BUDGET frame_metric_rollups=$FRAME_METRIC_ROLLUPS/$ROLLUPS"
    fi
    if [ -f "$QUIET_LOG" ]; then
      echo "flood: actual marker history:"
      sed -n '1,12p' "$QUIET_LOG" | sed 's/^/  /'
    else
      echo "flood: actual marker history: file missing ($QUIET_LOG)"
    fi
    echo "flood: expected marker history:"
    sed -n '1,12p' "$QUIET_EXPECTED" | sed 's/^/  /'
  } >&2
  exit 1
fi
