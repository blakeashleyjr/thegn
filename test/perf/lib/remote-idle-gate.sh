#!/usr/bin/env bash

# perf_remote_idle_gate <trace-status> <spawn-count> <wake-rate> <wake-ceiling> <fixture-state>
perf_remote_idle_gate() {
  local trace_status="$1" spawn_count="$2" wake_rate="$3" wake_ceiling="$4" fixture_state="$5"
  local failed=0
  if [ "$fixture_state" != ready ]; then
    echo "FAIL: remote-idle fixture component state is $fixture_state, expected ready" >&2
    failed=1
  fi
  if [ "$trace_status" != measured ] || ! [[ "$spawn_count" =~ ^[0-9]+$ ]]; then
    echo "FAIL: remote-idle spawn trace is unavailable (status=$trace_status count=$spawn_count)" >&2
    failed=1
  elif [ "$spawn_count" -ne 0 ]; then
    echo "FAIL: remote-idle counted $spawn_count process spawns in the measured window" >&2
    failed=1
  fi
  if ! [[ "$wake_rate" =~ ^[0-9]+([.][0-9]+)?$ ]] || ! [[ "$wake_ceiling" =~ ^[0-9]+([.][0-9]+)?$ ]]; then
    echo "FAIL: remote-idle wake sample is unavailable (rate=$wake_rate ceiling=$wake_ceiling)" >&2
    failed=1
  elif awk -v rate="$wake_rate" -v ceiling="$wake_ceiling" 'BEGIN { exit !(rate > ceiling) }'; then
    echo "FAIL: remote-idle wake rate $wake_rate exceeds ceiling $wake_ceiling" >&2
    failed=1
  fi
  [ "$failed" -eq 0 ]
}
