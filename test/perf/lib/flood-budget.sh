#!/usr/bin/env bash

perf_flood_budget_ok() { # p99_us, samples, latency_budget_us, dropped_frames, drop_budget, min_samples, successful_frames
  local p99_us="$1" samples="$2" latency_budget_us="$3"
  local dropped_frames="$4" drop_budget="$5" min_samples="$6" successful_frames="$7"
  local value

  for value in "$p99_us" "$samples" "$latency_budget_us" "$dropped_frames" "$drop_budget" "$min_samples" "$successful_frames"; do
    [[ $value =~ ^[0-9]+$ ]] || return 1
  done

  [ "$samples" -ge "$min_samples" ] &&
    [ "$p99_us" -le "$latency_budget_us" ] &&
    [ "$dropped_frames" -le "$drop_budget" ] &&
    [ "$successful_frames" -gt 0 ]
}

perf_quiet_marker_command() {
  local index="$1"
  # The command line itself never contains the rendered marker. keys() unescapes
  # the doubled backslash when writing the command to the PTY.
  printf '%s' "echo \"TG-QUIET-$index\">>\"\$HOME/quiet.log\"; printf 'TG-RENDER-%s-END\\\\n' '$index'\r"
}

declare -A PANE_SHELLS=()
perf_record_pane_shell() { # shell PID, pane name
  local shell_pid="$1" pane="$2"
  [[ $shell_pid =~ ^[1-9][0-9]*$ ]] && [ -z "${PANE_SHELLS[$shell_pid]:-}" ] || return 1
  PANE_SHELLS["$shell_pid"]="$pane"
}

perf_flood_rollup_values() { # log path, field name
  awk -v field="$2" '/perf rollup/ {
    for (i = 1; i <= NF; i++) {
      if ($i ~ ("^" field "=[0-9]+([.][0-9]+)?$")) {
        sub(/^[^=]*=/, "", $i)
        print $i
        break
      }
    }
  }' "$1"
}

perf_flood_cleanup() { # original exit status
  local status="$1"
  if [ -n "${LAUNCHER:-}" ]; then
    perf_stop_process_group "$LAUNCHER" "$PIDFILE"
    # Host exit detaches pane sessions. Stop the fixture daemon while its
    # isolated state and socket still exist so the flooder cannot survive.
    if ! (cd "$REPO" && "$TIMEOUT" 30s "$BIN_ABS" daemon stop) >"$PERF_TMP/daemon-stop.log" 2>&1; then
      echo "flood: could not stop the fixture pane daemon" >&2
      cat "$PERF_TMP/daemon-stop.log" >&2
      if [ "$status" = 0 ]; then
        status=1
      fi
    fi
  fi
  perf_cleanup
  exit "$status"
}
