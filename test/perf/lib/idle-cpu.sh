#!/usr/bin/env bash
# Process CPU samplers and the fixed idle ceiling, shared with the self-test.

# shellcheck disable=SC2034 # consumed by the harness and the self-test
PERF_IDLE_CPU_CEILING=0.12

perf_proc_jiffies() { # $1 = pid -> utime + stime
  # The process name can contain spaces and parentheses. Split after the last ') '.
  local ticks root="${PERF_PROC_ROOT:-/proc}"
  ticks="$(awk '{ s=$0; sub(/^.*\) /,"",s); split(s,a," "); if (a[12] ~ /^[0-9]+$/ && a[13] ~ /^[0-9]+$/) print a[12]+a[13] }' "$root/$1/stat" 2>/dev/null)" || return 1
  case "$ticks" in
  '' | *[!0-9]*) return 1 ;;
  esac
  printf '%s' "$ticks"
}

perf_stop_isolated_daemon() { # binary, launcher pid; stops and reaps this run's daemon
  local bin="$1" launcher="$2"
  "$bin" daemon stop >/dev/null 2>&1 || kill "$launcher" 2>/dev/null || true
  wait "$launcher" 2>/dev/null || true
}

perf_proc_cores() { # start ticks, end ticks, ticks per second, window seconds
  LC_ALL=C awk -v start="$1" -v end="$2" -v hz="$3" -v seconds="$4" \
    'BEGIN { printf "%.4f", (end - start) / (hz * seconds) }'
}

perf_darwin_top_cores() { # $1 = pid, reads two top samples on stdin
  LC_ALL=C awk -v pid="$1" '
    $1 == "PID" && $2 == "%CPU" { sample++; next }
    sample <= 2 {
      row_pid = $1
      sub(/[*-]$/, "", row_pid)
      if (row_pid == pid && $2 ~ /^[0-9]+([.][0-9]+)?$/) {
        rows[sample]++
        if (sample == 2) cpu = $2
      }
    }
    END {
      if (sample != 2 || rows[1] != 1 || rows[2] != 1) exit 1
      printf "%.4f", cpu / 100
    }'
}

perf_darwin_cores() { # pid and top interval in whole seconds
  # Use the BSD top explicitly. A Nix profile can shadow it with a Linux build.
  LC_ALL=C /usr/bin/top -l 2 -s "$2" -pid "$1" -stats pid,cpu |
    perf_darwin_top_cores "$1"
}

perf_check_idle_cpu() { # measured cores and ceiling cores -> exit 2 if exceeded
  if LC_ALL=C awk -v measured="$1" -v ceiling="$2" 'BEGIN { exit !(measured > ceiling) }'; then
    echo "FAIL: idle cores_total=$1 exceeds ceiling=$2 cores" >&2
    return 2
  fi
}

perf_idle_result_status() { # scenario, build, cores, ceiling, sample error -> 0/1/2
  local scenario="$1" build="$2" cores="$3" ceiling="$4" sample_error="$5"
  if [ -n "$sample_error" ]; then
    echo "FAIL: required benchmark sample unavailable: $sample_error" >&2
    return 1
  fi
  if { [ "$scenario" = idle ] || [ "$scenario" = idle-remote ]; } && [ "$build" != debug ] && [ "$cores" != null ]; then
    perf_check_idle_cpu "$cores" "$ceiling"
  fi
}

perf_emit_result() { # one JSON result line, shared with production-path fixtures
  printf '%s\n' "$1"
}

perf_result_with_sample_error() { # result JSON and comma-separated error codes
  if [ -n "$2" ]; then
    printf '%s' "${1%\}} ,\"sample_error\":\"$2\"}"
  else
    printf '%s' "$1"
  fi
}

perf_live_pane_input_ready() { # expected printable chars, forwarded printable chars
  [ "$1" -eq 0 ] || [ "$2" -ge "$1" ]
}
