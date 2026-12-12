#!/usr/bin/env bash
# Darwin thread and descriptor readers for the idle benchmark.
# The parser functions accept captured command output so their format checks do
# not depend on running macOS in the test environment.

perf_darwin_thread_count_from_output() { # pid, ps -M -o pid= output -> live threads
  local pid="$1"
  awk -v pid="$pid" '
    NF {
      # -M installs its thread columns and -o pid= appends a final PID field.
      if ($1 == "PID") next
      if (NF < 2 || $NF !~ /^[0-9]+$/ || $NF != pid) exit 1
      count++
    }
    END {
      if (!count) exit 1
      print count
    }'
}

perf_darwin_fd_count_from_output() { # pid, lsof -Fpcuf output -> numbered descriptors
  local pid="$1"
  awk -v pid="$pid" '
    /^p[0-9]+$/ { current_pid = substr($0, 2); if (current_pid != pid) exit 1; header = 1; next }
    /^c[^[:space:]]/ { if (!header) exit 1; got_command = 1; next }
    /^u[0-9]+$/ { if (!header) exit 1; got_user = 1; next }
    /^f/ {
      if (!header || current_pid != pid || !got_command || !got_user) exit 1
      fd = substr($0, 2)
      if (fd ~ /^[0-9]+[A-Za-z]*$/) count++
      else if (fd != "cwd" && fd != "txt" && fd != "rtd" && fd != "mem" &&
        fd != "ctty" && fd != "DEL" && fd != "err" && fd != "ltx" &&
        fd != "mmap" && fd != "fp." && fd != "NOFD" &&
        fd !~ /^L[0-9]+$/ && fd !~ /^M[[:xdigit:]][[:xdigit:]]$/ && fd !~ /^jld$/) exit 1
      next
    }
    NF { exit 1 }
    END {
      if (!header || count < 1) exit 1
      print count
    }'
}

perf_darwin_process_resources() { # pid -> "thread_count fd_count" or failure
  local pid="$1" threads fds
  threads="$(python3 -c 'import subprocess,sys; print(subprocess.run(["/bin/ps","-M","-o","pid=","-p",sys.argv[1]],capture_output=True,text=True,timeout=5,check=True).stdout,end="")' "$pid" 2>/dev/null | perf_darwin_thread_count_from_output "$pid")" || return 1
  fds="$(python3 -c 'import subprocess,sys; print(subprocess.run(["/usr/sbin/lsof","-l","-nP","-Fpcuf","-p",sys.argv[1]],capture_output=True,text=True,timeout=5,check=True).stdout,end="")' "$pid" 2>/dev/null | perf_darwin_fd_count_from_output "$pid")" || return 1
  printf '%s %s\n' "$threads" "$fds"
}

perf_darwin_resource_sample_until() { # pid, monotonic deadline, output file
  local pid="$1" deadline="$2" out="$3" now completed value remaining samples=0
  : >"$out"
  while :; do
    now="$(perf_monotonic_seconds)"
    awk -v now="$now" -v deadline="$deadline" 'BEGIN { exit !(now < deadline) }' || break
    value="$(perf_darwin_process_resources "$pid")" || return 1
    completed="$(perf_monotonic_seconds)"
    awk -v now="$completed" -v deadline="$deadline" 'BEGIN { exit !(now < deadline) }' || break
    printf '%s\n' "$value" | awk 'NF != 2 || $1 !~ /^[0-9]+$/ || $2 !~ /^[0-9]+$/ || $1 < 1 || $2 < 1 { exit 1 }' || return 1
    printf '%s\n' "$value" >>"$out"
    samples=$((samples + 1))
    now="$completed"
    remaining="$(awk -v now="$now" -v deadline="$deadline" 'BEGIN { left=deadline-now; print (left < 1 ? (left > 0 ? left : 0) : 1) }')"
    [ "$remaining" = 0 ] && break
    sleep "$remaining"
  done
  [ "$samples" -gt 0 ]
}

perf_darwin_resource_peaks() { # snapshot file -> start/end/peak pairs for threads and descriptors
  awk '
    NF {
      if (NF != 2 || $1 !~ /^[0-9]+$/ || $2 !~ /^[0-9]+$/ || $1 < 1 || $2 < 1) exit 1
      if (!samples) { thread_start = $1; fd_start = $2 }
      thread_end = $1
      fd_end = $2
      if ($1 > threads) threads = $1
      if ($2 > fds) fds = $2
      samples++
    }
    END {
      if (!samples) exit 1
      printf "%d %d %d %d %d %d\n", thread_start, fd_start, thread_end, fd_end, threads, fds
    }' "$1"
}

perf_darwin_resource_owner_json() { # thread/fd start, end, peak values -> JSON owner object
  printf '{"threads":{"start":%s,"end":%s,"peak":%s},"fds":{"start":%s,"end":%s,"peak":%s}' \
    "$1" "$3" "$5" "$2" "$4" "$6"
}

perf_darwin_resources_json() { # host object, daemon object or null, ceilings -> JSON resources object
  local host="$1" daemon="$2" thread_ceiling="$3" fd_growth="$4" fd_peak="$5"
  printf '{"host":%s' "$host"
  if [ "$daemon" != null ]; then printf ',"daemon":%s' "$daemon"; fi
  printf ',"ceilings":{"thread_peak":%s,"fd_growth":%s,"fd_peak":%s}}\n' \
    "$thread_ceiling" "$fd_growth" "$fd_peak"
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
