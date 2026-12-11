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
LOG
[ "$(perf_flood_rollup_values "$log" writer_failed_frames)" = "$(printf '1\n0')" ]
[ "$(perf_flood_rollup_values "$log" input_p99_us)" = 30000 ]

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
