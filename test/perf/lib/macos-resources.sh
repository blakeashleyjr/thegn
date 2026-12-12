#!/usr/bin/env bash
# macOS process resource readers used by the long-run perf soak.

perf_macos_fd_count() { # $1 = pid -> open numeric descriptors
  local pid="${1:-}" output
  [ -n "$pid" ] || return 1
  output="$(lsof -nP -Ff -p "$pid" 2>/dev/null)" || return 1
  printf '%s\n' "$output" | awk '/^f[0-9]+$/ { count++ } END { print count + 0 }'
}

perf_macos_thread_count() { # $1 = pid -> live threads, including the main thread
  local pid="${1:-}" output
  [ -n "$pid" ] || return 1
  output="$(ps -M -o pid= -p "$pid" 2>/dev/null)" || return 1
  [ -n "$output" ] || return 1
  printf '%s\n' "$output" | awk 'NF { count++ } END { print count + 0 }'
}

perf_ceiling_exceeded() { # observed ceiling -> 0 exceeded, 1 within, 2 invalid input
  [[ "${1:-}" =~ ^-?[0-9]+$ && "${2:-}" =~ ^[0-9]+$ ]] || return 2
  (( $1 > $2 ))
}
