#!/usr/bin/env bash
# macOS process resource readers used by the long-run perf soak.

perf_macos_fd_count() { # $1 = pid -> open numeric descriptors
  local pid="${1:-}" output count
  [[ "$pid" =~ ^[0-9]+$ ]] || return 1
  output="$(lsof -nP -Ff -p "$pid" 2>/dev/null)" || return 1
  count="$(printf '%s\n' "$output" | awk -v pid="$pid" '
    /^p[0-9]+$/ { target = substr($0, 2) == pid }
    target && /^f[0-9]+([[:alpha:]]*)?$/ { count++ }
    END { if (target && count > 0) print count; else exit 1 }
  ')" || return 1
  printf '%s' "$count"
}

perf_macos_thread_count() { # $1 = pid -> live threads, including the main thread
  local pid="${1:-}" output count
  [[ "$pid" =~ ^[0-9]+$ ]] || return 1
  output="$(ps -M -o pid= -p "$pid" 2>/dev/null)" || return 1
  count="$(printf '%s\n' "$output" | awk -v pid="$pid" '
    NF && $1 == pid { count++ }
    END { if (count > 0) print count; else exit 1 }
  ')" || return 1
  printf '%s' "$count"
}

perf_macos_wait_thread_count_stable() { # $1=pid, $2=equal samples, $3=max samples, $4=interval
  local pid="$1" required="$2" limit="$3" interval="$4" previous="" value="" equal=0 i
  for ((i = 0; i < limit; i++)); do
    value="$(perf_macos_thread_count "$pid")" || return 1
    if [ "$value" = "$previous" ]; then
      equal=$((equal + 1))
      [ "$equal" -ge "$required" ] && return 0
    else
      equal=1
      previous="$value"
    fi
    sleep "$interval"
  done
  return 1
}

perf_ceiling_exceeded() { # observed ceiling -> 0 exceeded, 1 within, 2 invalid input
  local observed="${1:-}" ceiling="${2:-}"
  [[ "$observed" =~ ^-?[0-9]+$ && "$ceiling" =~ ^[0-9]+$ ]] || return 2
  awk -v observed="$observed" -v ceiling="$ceiling" \
    'BEGIN { exit !(observed + 0 > ceiling + 0) }'
}
