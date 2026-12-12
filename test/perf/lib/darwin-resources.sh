#!/usr/bin/env bash
# Darwin thread and descriptor readers for the idle benchmark.
# The parser functions accept captured command output so their format checks do
# not depend on running macOS in the test environment.

perf_darwin_thread_count_from_output() { # pid, ps -M -o pid= output -> live threads
  local pid="$1"
  awk -v pid="$pid" '
    NF {
      if (NF != 1 || $1 !~ /^[0-9]+$/ || $1 != pid) exit 1
      count++
    }
    END {
      if (!count) exit 1
      print count
    }'
}

perf_darwin_fd_count_from_output() { # pid, lsof -nP -p output -> open descriptors
  local pid="$1"
  awk -v pid="$pid" '
    NR == 1 {
      if ($1 != "COMMAND" || $2 != "PID" || $3 != "USER" || $4 != "FD") exit 1
      header = 1
      next
    }
    NF {
      if ($2 !~ /^[0-9]+$/ || $2 != pid || NF < 4) exit 1
      count++
    }
    END {
      if (!header || count < 1) exit 1
      print count
    }'
}

perf_darwin_process_resources() { # pid -> "thread_count fd_count" or failure
  local pid="$1" threads fds
  threads="$(/bin/ps -M -o pid= -p "$pid" 2>/dev/null | perf_darwin_thread_count_from_output "$pid")" || return 1
  fds="$(/usr/sbin/lsof -nP -p "$pid" 2>/dev/null | perf_darwin_fd_count_from_output "$pid")" || return 1
  printf '%s %s\n' "$threads" "$fds"
}

perf_darwin_resource_sample_until() { # pid, monotonic deadline, output file
  local pid="$1" deadline="$2" out="$3" now value remaining samples=0
  : >"$out"
  while :; do
    now="$(perf_monotonic_seconds)"
    awk -v now="$now" -v deadline="$deadline" 'BEGIN { exit !(now < deadline) }' || break
    value="$(perf_darwin_process_resources "$pid")" || return 1
    printf '%s\n' "$value" | awk 'NF != 2 || $1 !~ /^[0-9]+$/ || $2 !~ /^[0-9]+$/ || $1 < 1 || $2 < 1 { exit 1 }' || return 1
    printf '%s\n' "$value" >>"$out"
    samples=$((samples + 1))
    now="$(perf_monotonic_seconds)"
    remaining="$(awk -v now="$now" -v deadline="$deadline" 'BEGIN { left=deadline-now; print (left < 1 ? (left > 0 ? left : 0) : 1) }')"
    [ "$remaining" = 0 ] && break
    sleep "$remaining"
  done
  [ "$samples" -gt 0 ]
}

perf_darwin_resource_peaks() { # snapshot file -> "thread_peak fd_peak"
  awk '
    NF {
      if (NF != 2 || $1 !~ /^[0-9]+$/ || $2 !~ /^[0-9]+$/ || $1 < 1 || $2 < 1) exit 1
      if ($1 > threads) threads = $1
      if ($2 > fds) fds = $2
      samples++
    }
    END {
      if (!samples) exit 1
      printf "%d %d\n", threads, fds
    }' "$1"
}

perf_check_darwin_resource_ceilings() { # owner, thread peak, fd start/end/peak, limits
  local owner="$1" thread_peak="$2" fd_start="$3" fd_end="$4" fd_peak="$5"
  local thread_ceiling="$6" fd_growth_ceiling="$7" fd_peak_ceiling="$8" failed=0 growth
  growth=$((fd_end - fd_start))
  if [ "$thread_peak" -gt "$thread_ceiling" ]; then
    echo "FAIL: Darwin $owner thread peak=$thread_peak exceeds ceiling=$thread_ceiling" >&2
    failed=1
  fi
  if [ "$growth" -gt "$fd_growth_ceiling" ]; then
    echo "FAIL: Darwin $owner fd growth=$growth exceeds ceiling=$fd_growth_ceiling" >&2
    failed=1
  fi
  if [ "$fd_peak" -gt "$fd_peak_ceiling" ]; then
    echo "FAIL: Darwin $owner fd peak=$fd_peak exceeds ceiling=$fd_peak_ceiling" >&2
    failed=1
  fi
  [ "$failed" = 0 ] || return 2
}
