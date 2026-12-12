#!/usr/bin/env bash
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=test/perf/lib/idle-cpu.sh disable=SC1091
source "$HERE/lib/idle-cpu.sh"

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
  if perf_darwin_top_cores 123 <<'TOP'; then
PID %CPU
123 0.0

PID %CPU
456 0.0
TOP
    echo 'idle-cpu-selftest: accepted a sample without the target PID' >&2
    return 1
  fi
}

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
  mkdir -p "$tmp/test/perf" "$tmp/target/release" "$tmp/crates" "$tmp/apps"
  printf '#!/bin/sh\n' >"$tmp/target/release/thegn"
  chmod +x "$tmp/target/release/thegn"
  cat >"$tmp/test/perf/cpu-sample.sh" <<'STUB'
set -euo pipefail
[ "$#" = 13 ]
[[ "$1" == --bin && "$2" == target/release/thegn ]]
[[ "$3" == --scenario && "$4" == idle ]]
[[ "$5" == --settle-ms && "$6" == 8000 ]]
[[ "$7" == --window-ms && "$8" == 300000 ]]
[ "$9" = --json ]
[[ "${10}" == --worktrees && "${11}" == 8 ]]
[[ "${12}" == --rss-ceiling && "${13}" == 131072 ]]
printf '{"window_ms":300000}\n'
exit "${STUB_EXIT:-0}"
STUB
  json="$(just --justfile "$root/justfile" --working-directory "$tmp" _perf-guard 2>"$tmp/guard.log")"
  [ -z "$json" ]
  grep -q 'profile=release' "$tmp/guard.log"
  # Exercise the recipe body with the stub and skip the release build.
  json="$(just --justfile "$root/justfile" --working-directory "$tmp" --no-deps bench-idle-5m 8 131072)"
  [ "$json" = '{"window_ms":300000}' ]
  json="$(STUB_EXIT=2 just --justfile "$root/justfile" --working-directory "$tmp" \
    --no-deps bench-idle-5m 8 131072 2>"$tmp/ceiling.log")" || status=$?
  [ "$status" = 2 ]
  [ "$json" = '{"window_ms":300000}' ]
)

darwin_top_uses_second_target_sample
darwin_top_rejects_missing_second_target_sample
idle_cpu_busy_process_exits_2
idle_recipe_keeps_release_window_and_stdout
