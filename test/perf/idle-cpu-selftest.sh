#!/usr/bin/env bash
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=test/perf/lib/idle-cpu.sh disable=SC1091
source "$HERE/lib/idle-cpu.sh"
# shellcheck source=test/perf/lib/darwin-resources.sh disable=SC1091
source "$HERE/lib/darwin-resources.sh"

darwin_top_uses_second_target_sample() {
  local cores
  cores="$(
    perf_darwin_top_cores 123 <<'TOP'
Processes: 1 total
 PID %CPU
 123 99.9

Processes: 1 total
 PID %CPU
 123 2.1
TOP
  )"
  [ "$cores" = 0.0210 ]
}

darwin_top_rejects_missing_second_target_sample() {
  if perf_darwin_top_cores 123 <<'TOP'
PID %CPU
123 0.0

PID %CPU
456 0.0
TOP
  then
    echo 'idle-cpu-selftest: accepted a sample without the target PID' >&2
    return 1
  fi
}

darwin_top_accepts_pid_suffixes() {
  local cores
  cores="$(perf_darwin_top_cores 123 <<'TOP'
PID %CPU
123* 87.0

PID %CPU
123- 2.1
TOP
  )"
  [ "$cores" = 0.0210 ]
}

darwin_top_rejects_target_missing_from_first_sample() {
  if perf_darwin_top_cores 123 <<'TOP'
PID %CPU
456 0.0

PID %CPU
123* 0.0
TOP
  then
    echo 'idle-cpu-selftest: accepted target without a first-sample reading' >&2
    return 1
  fi
}

darwin_resource_parsers_read_captured_healthy_samples() {
  local fixtures thread_count fd_count peaks
  fixtures="$HERE/lib/fixtures"
  thread_count="$(perf_darwin_thread_count_from_output 1234 <"$fixtures/darwin-threads-healthy.txt")"
  fd_count="$(perf_darwin_fd_count_from_output 1234 <"$fixtures/darwin-lsof-healthy.txt")"
  peaks="$(perf_darwin_resource_peaks "$fixtures/darwin-resources-window.txt")"
  [ "$thread_count" = 3 ] && [ "$fd_count" = 1 ] && [ "$peaks" = '3 118 5 119 5 120' ]
}

darwin_resource_json_uses_captured_window_boundaries() {
  local host daemon resources result
  host="$(perf_darwin_resource_peaks "$HERE/lib/fixtures/darwin-resources-window.txt")"
  daemon="$(perf_darwin_resource_peaks "$HERE/lib/fixtures/darwin-resources-overrun.txt")"
  read -r ht0 hf0 ht1 hf1 htp hfp <<<"$host"
  read -r dt0 df0 dt1 df1 dtp dfp <<<"$daemon"
  host="$(perf_darwin_resource_owner_json "$ht0" "$hf0" "$ht1" "$hf1" "$htp" "$hfp")"
  daemon="$(perf_darwin_resource_owner_json "$dt0" "$df0" "$dt1" "$df1" "$dtp" "$dfp")"
  resources="$(perf_darwin_resources_json "$host" "$daemon" 64 8 256)"
  result="$(perf_result_with_sample_error "{\"darwin_resources\":$resources}" "")"
  printf '%s\n' "$result" | python3 -c 'import json,sys; lines=sys.stdin.read().splitlines(); assert len(lines)==1; d=json.loads(lines[0])["darwin_resources"]; assert d["host"]["threads"] == {"start":3,"end":5,"peak":5}; assert d["host"]["fds"] == {"start":118,"end":119,"peak":120}; assert d["daemon"]["threads"] == {"start":65,"end":64,"peak":65}; assert d["daemon"]["fds"] == {"start":120,"end":257,"peak":257}; assert d["ceilings"] == {"thread_peak":64,"fd_growth":8,"fd_peak":256}'
}

idle_result_status_preserves_missingness_and_cpu_gate() {
  local status=0
  perf_idle_result_status idle release 0.20 0.12 host_rss_window_sample_missing 2>/dev/null || status=$?
  [ "$status" = 1 ] || return 1
  status=0
  perf_idle_result_status idle release 0.20 0.12 '' 2>/dev/null || status=$?
  [ "$status" = 2 ] || return 1
  perf_idle_result_status idle release 0.04 0.12 ''
}

darwin_resource_parsers_reject_disappearance_and_malformed_data() {
  local fixtures status=0
  fixtures="$HERE/lib/fixtures"
  perf_darwin_thread_count_from_output 1234 <"$fixtures/darwin-threads-malformed.txt" >/dev/null 2>&1 || status=$?
  [ "$status" != 0 ] || return 1
  status=0
  perf_darwin_fd_count_from_output 1234 <"$fixtures/darwin-lsof-disappeared.txt" >/dev/null 2>&1 || status=$?
  [ "$status" != 0 ] || return 1
  status=0
  perf_darwin_thread_count_from_output 1234 </dev/null >/dev/null 2>&1 || status=$?
  [ "$status" != 0 ] || return 1
  status=0
  perf_darwin_fd_count_from_output 1234 <"$fixtures/darwin-lsof-malformed.txt" >/dev/null 2>&1 || status=$?
  [ "$status" != 0 ] || return 1
  status=0
  perf_darwin_fd_count_from_output 1234 <"$fixtures/darwin-lsof-incomplete.txt" >/dev/null 2>&1 || status=$?
  [ "$status" != 0 ]
}

darwin_resource_peak_overrun_exits_2() {
  local status=0 peaks threads fds owner
  peaks="$(perf_darwin_resource_peaks "$HERE/lib/fixtures/darwin-resources-overrun.txt")"
  read -r _ _ _ _ threads fds <<<"$peaks"
  for owner in host_thread host_fd_growth host_fd_peak; do
    status=0
    case "$owner" in
    host_thread) perf_check_darwin_resource_ceilings host "$threads" 120 120 120 64 8 256 2>/dev/null || status=$? ;;
    host_fd_growth) perf_check_darwin_resource_ceilings host 5 120 129 129 64 8 256 2>/dev/null || status=$? ;;
    host_fd_peak) perf_check_darwin_resource_ceilings host 5 120 120 "$fds" 64 8 256 2>/dev/null || status=$? ;;
    esac
    [ "$status" = 2 ] || return 1
  done
}

darwin_delayed_reader_rejects_post_deadline_sample() {
  local tmp start deadline status=0 sampler result
  tmp="$(mktemp -d)"
  start="$(perf_monotonic_seconds)"
  deadline="$(awk -v start="$start" 'BEGIN { printf "%.9f", start+0.15 }')"
  perf_darwin_process_resources() {
    sleep 0.2
    printf '3 10'
  }
  perf_darwin_resource_sample_until 1234 "$deadline" "$tmp/samples" &
  sampler=$!
  wait "$sampler" || status=$?
  [ "$status" != 0 ] && [ ! -s "$tmp/samples" ]
  result=$?
  rm -rf "$tmp"
  return "$result"
}

linux_cpu_counter_rejects_missing_endpoint() {
  local status=0 root
  root="$(mktemp -d)"
  PERF_PROC_ROOT="$root" perf_proc_jiffies 123 >/dev/null 2>&1 || status=$?
  rm -rf "$root"
  [ "$status" != 0 ]
}

rss_window_does_not_take_delayed_samples_past_deadline() {
  local tmp start deadline sampler status=0
  tmp="$(mktemp -d)"
  start="$(perf_monotonic_seconds)"
  deadline="$(awk -v start="$start" 'BEGIN { printf "%.9f", start+0.25 }')"
  proc_rss_kb() {
    printf 'sample\n' >>"$tmp/calls"
    sleep 0.3
    printf '321'
  }
  perf_rss_sample_until 123 "$deadline" "$tmp/peak" &
  sampler=$!
  wait "$sampler" || status=$?
  [ "$status" != 0 ]
  [ ! -e "$tmp/peak" ]
  [ "$(wc -l <"$tmp/calls" | tr -d ' ')" = 1 ]
  rm -rf "$tmp"
}

darwin_missing_end_sample_reaps_isolated_daemon() (
  local tmp pid cores=""
  tmp="$(mktemp -d)"
  printf '#!/bin/sh\nexit 1\n' >"$tmp/bin"
  chmod +x "$tmp/bin"
  sleep 30 &
  pid=$!
  if [ -z "$cores" ]; then
    perf_stop_isolated_daemon "$tmp/bin" "$pid"
  fi
  if kill -0 "$pid" 2>/dev/null; then
    echo 'idle-cpu-selftest: isolated daemon launcher survived cleanup' >&2
    return 1
  fi
  rm -rf "$tmp"
)

idle_cpu_busy_process_exits_2() (
  local wait_seconds=2 start end hz cores status=0
  python3 -c 'while True: pass' &
  busy_pid=$!
  trap 'kill "$busy_pid" 2>/dev/null || true; wait "$busy_pid" 2>/dev/null || true' EXIT

  case "$(uname -s)" in
  Linux)
    hz="$(getconf CLK_TCK)"
    start="$(perf_proc_jiffies "$busy_pid")"
    sleep "$wait_seconds"
    end="$(perf_proc_jiffies "$busy_pid")"
    cores="$(perf_proc_cores "$start" "$end" "$hz" "$wait_seconds")"
    ;;
  Darwin)
    cores="$(perf_darwin_cores "$busy_pid" "$wait_seconds")"
    ;;
  *)
    echo 'idle-cpu-selftest: requires Linux or macOS' >&2
    return 1
    ;;
  esac
  perf_check_idle_cpu "$cores" "$PERF_IDLE_CPU_CEILING" 2>/dev/null || status=$?
  if [ "$status" != 2 ]; then
    echo "idle-cpu-selftest: busy process measured $cores cores, wanted exit 2, got $status" >&2
    return 1
  fi
  perf_check_idle_cpu "$PERF_IDLE_CPU_CEILING" "$PERF_IDLE_CPU_CEILING"
  printf 'idle-cpu-selftest: busy process hit the production ceiling (%s cores)\n' "$cores"
)

idle_recipe_keeps_release_window_and_stdout() (
  local root tmp json status=0
  root="$(cd "$HERE/../.." && pwd)"
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  mkdir -p "$tmp/test/perf/lib/fixtures" "$tmp/target/release" "$tmp/crates" "$tmp/apps"
  cp "$HERE/lib/idle-cpu.sh" "$tmp/test/perf/idle-cpu.sh"
  cp "$HERE/lib/darwin-resources.sh" "$tmp/test/perf/darwin-resources.sh"
  cp "$HERE/lib/fixtures/darwin-resources-window.txt" "$tmp/test/perf/lib/fixtures/host.txt"
  cp "$HERE/lib/fixtures/darwin-resources-window.txt" "$tmp/test/perf/lib/fixtures/daemon.txt"
  printf '#!/bin/sh\n' >"$tmp/target/release/thegn"
  chmod +x "$tmp/target/release/thegn"
  cat >"$tmp/test/perf/cpu-sample.sh" <<'STUB'
set -euo pipefail
source "$(dirname "$0")/idle-cpu.sh"
source "$(dirname "$0")/darwin-resources.sh"
[ "$#" = 17 ]
[[ "$1" == --bin && "$2" == target/release/thegn ]]
[[ "$3" == --scenario && "$4" == idle ]]
[[ "$5" == --sample-daemon ]]
[[ "$6" == --darwin-resources ]]
[[ "$7" == --settle-ms && "$8" == 8000 ]]
[[ "$9" == --window-ms && "${10}" == 300000 ]]
[[ "${11}" == --ceiling && "${12}" == 0.12 ]]
[[ "${13}" = --json ]]
[[ "${14}" == --worktrees && "${15}" == 8 ]]
[[ "${16}" == --rss-ceiling && "${17}" == 131072 ]]
cpu="${CPU_RESULT:-0.04}"
host_values="$(perf_darwin_resource_peaks "$(dirname "$0")/lib/fixtures/host.txt")"
read -r ht0 hf0 ht1 hf1 htp hfp <<<"$host_values"
daemon_values="$(perf_darwin_resource_peaks "$(dirname "$0")/lib/fixtures/daemon.txt")"
read -r dt0 df0 dt1 df1 dtp dfp <<<"$daemon_values"
host_json="$(perf_darwin_resource_owner_json "$ht0" "$hf0" "$ht1" "$hf1" "$htp" "$hfp")"
daemon_json="$(perf_darwin_resource_owner_json "$dt0" "$df0" "$dt1" "$df1" "$dtp" "$dfp")"
resources="$(perf_darwin_resources_json "$host_json" "$daemon_json" 64 8 256)"
result="{\"worktrees\":8,\"window_ms\":300000,\"cores_total\":$cpu,\"rss_host_kb\":123456,\"rss_daemon_kb\":12345,\"darwin_resources\":$resources}"
perf_emit_result "$result"
status=0
perf_idle_result_status idle release "$cpu" 0.12 '' || status=$?
exit "$status"
STUB
  json="$(just --justfile "$root/justfile" --working-directory "$tmp" _perf-guard 2>"$tmp/guard.log")"
  [ -z "$json" ]
  grep -q 'profile=release' "$tmp/guard.log"
  grep -Fq 'perf_idle_result_status "$SCENARIO" "$BUILD" "$CORES_TOTAL" "$CEILING" "$SAMPLE_ERROR"' "$HERE/cpu-sample.sh"
  # Exercise the recipe body with the stub and skip the release build.
  json="$(just --justfile "$root/justfile" --working-directory "$tmp" --no-deps bench-idle-5m 8 131072)"
  printf '%s\n' "$json" | python3 -c 'import json,sys; lines=sys.stdin.read().splitlines(); assert len(lines)==1; d=json.loads(lines[0]); r=d["darwin_resources"]; assert (d["worktrees"],d["window_ms"],d["cores_total"],d["rss_host_kb"],d["rss_daemon_kb"]) == (8,300000,0.04,123456,12345); assert r["host"]["threads"] == {"start":3,"end":5,"peak":5}; assert r["host"]["fds"] == {"start":118,"end":119,"peak":120}; assert r["daemon"]["threads"] == {"start":3,"end":5,"peak":5}; assert r["daemon"]["fds"] == {"start":118,"end":119,"peak":120}; assert r["ceilings"] == {"thread_peak":64,"fd_growth":8,"fd_peak":256}'
  status=0
  json="$(CPU_RESULT=0.2 just --justfile "$root/justfile" --working-directory "$tmp" \
    --no-deps bench-idle-5m 8 131072 2>"$tmp/ceiling.log")" || status=$?
  [ "$status" = 2 ]
  printf '%s\n' "$json" | python3 -c 'import json,sys; lines=sys.stdin.read().splitlines(); assert len(lines)==1; d=json.loads(lines[0]); assert (d["worktrees"],d["window_ms"],d["cores_total"],d["rss_host_kb"],d["rss_daemon_kb"]) == (8,300000,0.2,123456,12345)'
)

idle_fixture_checks_a_live_pane_after_sidebar_adoption() {
  local sidebar_worktrees=9
  grep -q 'if \[ "$SCENARIO" = idle \]' "$HERE/cpu-sample.sh"
  grep -q 'WORKLOAD=1' "$HERE/cpu-sample.sh"
  if perf_live_pane_input_ready 3 0; then
    echo "idle-cpu-selftest: sidebar adoption ($sidebar_worktrees rows) counted as a live pane" >&2
    return 1
  fi
  perf_live_pane_input_ready 3 3
}

missing_window_samples_keep_one_failed_json_result() {
  local result
  result="$(perf_result_with_sample_error '{"scenario":"idle","cores_total":null,"rss_host_kb":null}' \
    'darwin_cpu_end_sample_missing,host_rss_window_sample_missing')"
  [ "$result" = '{"scenario":"idle","cores_total":null,"rss_host_kb":null} ,"sample_error":"darwin_cpu_end_sample_missing,host_rss_window_sample_missing"}' ]
  printf '%s\n' "$result" | python3 -c 'import json,sys; lines=sys.stdin.read().splitlines(); assert len(lines)==1; d=json.loads(lines[0]); assert d["cores_total"] is None and d["rss_host_kb"] is None and d["sample_error"].startswith("darwin_cpu_end_sample_missing")'
}

darwin_top_uses_second_target_sample
darwin_top_rejects_missing_second_target_sample
idle_cpu_busy_process_exits_2
idle_recipe_keeps_release_window_and_stdout
idle_fixture_checks_a_live_pane_after_sidebar_adoption
darwin_top_accepts_pid_suffixes
darwin_top_rejects_target_missing_from_first_sample
darwin_resource_parsers_read_captured_healthy_samples
darwin_resource_json_uses_captured_window_boundaries
idle_result_status_preserves_missingness_and_cpu_gate
darwin_resource_parsers_reject_disappearance_and_malformed_data
darwin_resource_peak_overrun_exits_2
darwin_delayed_reader_rejects_post_deadline_sample
linux_cpu_counter_rejects_missing_endpoint
rss_window_does_not_take_delayed_samples_past_deadline
darwin_missing_end_sample_reaps_isolated_daemon
missing_window_samples_keep_one_failed_json_result
