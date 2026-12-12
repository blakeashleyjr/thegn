#!/usr/bin/env bash
# Process CPU samplers and the fixed idle ceiling, shared with the self-test.

# shellcheck disable=SC2034 # consumed by the harness and the self-test
PERF_IDLE_CPU_CEILING=0.12

perf_proc_jiffies() { # $1 = pid -> utime + stime
  # The process name can contain spaces and parentheses. Split after the last ') '.
  awk '{ s=$0; sub(/^.*\) /,"",s); split(s,a," "); print a[12]+a[13] }' "/proc/$1/stat" 2>/dev/null || echo 0
}

perf_proc_cores() { # start ticks, end ticks, ticks per second, window seconds
  LC_ALL=C awk -v start="$1" -v end="$2" -v hz="$3" -v seconds="$4" \
    'BEGIN { printf "%.4f", (end - start) / (hz * seconds) }'
}

perf_darwin_top_cores() { # $1 = pid, reads two top samples on stdin
  LC_ALL=C awk -v pid="$1" '
    $1 == "PID" && $2 == "%CPU" { sample++; next }
    sample == 2 && $1 == pid && $2 ~ /^[0-9]+([.][0-9]+)?$/ { cpu = $2; rows++ }
    END {
      if (sample != 2 || rows != 1) exit 1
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
