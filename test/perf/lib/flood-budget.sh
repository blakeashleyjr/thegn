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
  printf 'echo "TG-QUIET-%s">>"$HOME/quiet.log"; printf "%%s" "TG-RENDER-"%s"-END"\r' \
    "$index" "$index"
}

perf_flood_file_command() {
  printf 'while :; do cat %q; done' "$1"
}

perf_flood_progress_command() {
  printf 'while cat %q; do printf . >>%q; done' "$1" "$2"
}

perf_flood_probe_command() {
  printf 'python3 -I %q pane' "$1"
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

perf_flood_writer_rollup_values() { # log path, field name, first line to include
  awk -v field="$2" -v after="$3" '/perf rollup/ && NR > after {
    deferred = ""
    value = ""
    for (i = 1; i <= NF; i++) {
      if ($i ~ /^writer_metrics_deferred=(true|false)$/) {
        deferred = $i
        sub(/^writer_metrics_deferred=/, "", deferred)
      }
      if ($i ~ ("^" field "=[0-9]+$")) {
        value = $i
        sub(/^[^=]*=/, "", value)
      }
    }
    if (deferred == "false" && value != "") print value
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
