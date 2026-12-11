#!/usr/bin/env bash
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=test/perf/lib/flood-budget.sh disable=SC1091
source "$HERE/flood-budget.sh"

assert_passes() {
  local name="$1"
  shift
  if ! perf_flood_budget_ok "$@"; then
    echo "FAIL: $name should pass" >&2
    exit 1
  fi
}

assert_fails() {
  local name="$1"
  shift
  if perf_flood_budget_ok "$@"; then
    echo "FAIL: $name should fail" >&2
    exit 1
  fi
}

assert_passes "within latency and drop budgets" 32000 120 50000 0 0 100 200
assert_fails "latency over budget" 50001 120 50000 0 0 100 200
assert_fails "dropped frame over budget" 32000 120 50000 1 0 100 200
assert_fails "insufficient latency samples" 32000 99 50000 0 0 100 200
assert_fails "missing latency sample" "" 120 50000 0 0 100 200
assert_fails "missing successful frame measurements" 32000 120 50000 0 0 100 0

perf_record_pane_shell 100 initial
perf_record_pane_shell 200 flooder
perf_record_pane_shell 300 third
if perf_record_pane_shell 300 quiet; then
  echo "FAIL: a missed split reused an existing pane shell" >&2
  exit 1
fi
perf_record_pane_shell 400 quiet

log="$(mktemp)"
trap 'rm -f "$log"' EXIT
cat >"$log" <<'LOG'
unrelated writer_failed_frames=0
perf rollup writer_failed_frames=1 writer_input_p99_us=90000 input_p99_us=30000
perf rollup writer_failed_frames=0
perf rollup writer_failed_frames=not-a-count
perf rollup writer_metrics_deferred=true writer_failed_frames=0 writer_frames=5
perf rollup writer_metrics_deferred=false writer_failed_frames=1 writer_frames=105
LOG
[ "$(perf_flood_rollup_values "$log" writer_failed_frames)" = "$(printf '1\n0\n0\n1')" ]
[ "$(perf_flood_rollup_values "$log" input_p99_us)" = 30000 ]
[ "$(perf_flood_writer_rollup_values "$log" writer_failed_frames 0)" = 1 ]
drain_offset="$(wc -l <"$log")"
printf '%s\n' 'perf rollup writer_metrics_deferred=true writer_failed_frames=0 writer_frames=0' >>"$log"
[ -z "$(perf_flood_writer_rollup_values "$log" writer_failed_frames "$drain_offset")" ]

meta_root="$PWD/flood fixture ' \$(printf nope)"
mkdir -p "$meta_root"
meta_file="$meta_root/flood file"
meta_progress="$meta_root/progress file"
printf payload >"$meta_file"
cat() {
  [ "$1" = "$meta_file" ]
  return 1
}
eval "$(perf_flood_progress_command "$meta_file" "$meta_progress")"
eval "$(perf_flood_file_command "$meta_file")"
probe_seen="$meta_root/probe-args"
meta_probe="$meta_root/probe \$' file"
python3() {
  printf '%s\n' "$@" >"$probe_seen"
}
eval "$(perf_flood_probe_command "$meta_probe")"
[ "$(sed -n '1p' "$probe_seen")" = -I ]
[ "$(sed -n '2p' "$probe_seen")" = "$meta_probe" ]
[ "$(sed -n '3p' "$probe_seen")" = pane ]
rm -rf "$meta_root"

grep -Fq 'THEGN_SKIP_ONBOARDING=1' "$HERE/../flood.sh"
marker_command="$(perf_quiet_marker_command 0)"
case "$marker_command" in
  *TG-RENDER-0-END*)
    echo 'FAIL: typed marker command contains the rendered reply token' >&2
    exit 1
    ;;
esac

echo "PASS: flood latency and dropped-frame budgets"

test_flood_cleanup_stops_daemon_before_removing_state() (
  PERF_TMP="$(mktemp -d)"
  trap 'rm -rf "$PERF_TMP"' EXIT
  REPO="$PERF_TMP"
  LAUNCHER=123
  PIDFILE="$PERF_TMP/pid"
  TIMEOUT=record_daemon_stop
  BIN_ABS=/fixture/thegn
  cleanup_log="$PERF_TMP/cleanup-order"

  perf_stop_process_group() { printf '%s\n' host >>"$cleanup_log"; }
  perf_cleanup() { printf '%s\n' state >>"$cleanup_log"; }
  # shellcheck disable=SC2329 # Invoked via the TIMEOUT fixture.
  record_daemon_stop() {
    [ "$PWD" = "$REPO" ] && [ "$*" = '30s /fixture/thegn daemon stop' ] || return 1
    printf '%s\n' daemon >>"$cleanup_log"
    return "${daemon_status:-0}"
  }

  (perf_flood_cleanup 0)
  [ "$(cat "$cleanup_log")" = "$(printf 'host\ndaemon\nstate')" ]

  if (
    daemon_status=1
    perf_flood_cleanup 0
  ) 2>/dev/null; then
    echo "FAIL: a leaked flood daemon should fail the run" >&2
    return 1
  fi
  local status=0
  (
    daemon_status=1
    perf_flood_cleanup 42
  ) 2>/dev/null || status=$?
  [ "$status" = 42 ]
)

test_flood_cleanup_stops_daemon_before_removing_state
