#!/usr/bin/env bash
# Resident-set sampling for the perf harness.
#
# Kept in a lib rather than inline in cpu-sample.sh so the parsing can be
# tested without launching thegn: `PERF_PROC_ROOT` points the reader at a
# fixture tree (the same hook test/perf/pause-process-scan.sh uses), and the
# `ps` fallback can be exercised with a stub on PATH.

# Per-process resident memory in KiB, or 0 when it cannot be read.
#
# `/proc/<pid>/status` rather than `/proc/<pid>/statm`: VmRSS is already in KiB,
# so there is no page-size assumption (Linux arm64 kernels may use 16 or 64 KiB
# pages, and booting the same binary on macOS has no procfs at all). A process
# that vanished between enumeration and the read answers 0 rather than an empty
# string, because every caller compares the result numerically and `[ "" -gt 0 ]`
# is a shell error, not a measurement.
proc_rss_kb() { # $1 = pid -> KiB resident
  local pid="${1:-}" kb="" root="${PERF_PROC_ROOT:-/proc}"
  [ -n "$pid" ] || {
    printf '0'
    return 0
  }
  if [ -r "$root/$pid/status" ]; then
    kb="$(awk '/^VmRSS:/ { print $2; exit }' "$root/$pid/status" 2>/dev/null || true)"
  else
    # No procfs (macOS): `ps -o rss=` reports KiB as well.
    kb="$(ps -o rss= -p "$pid" 2>/dev/null | awk 'NF { print $1 + 0; exit }' || true)"
  fi
  # A kernel thread has no VmRSS line and a truncated read has no field at all.
  case "$kb" in
  '' | *[!0-9]*) kb=0 ;;
  esac
  printf '%s' "$kb"
}

perf_rss_peak_kb() { # samples in KiB -> positive peak or JSON null
  local peak=0 sample
  for sample in "$@"; do
    case "$sample" in
    '' | *[!0-9]*) continue ;;
    esac
    if [ "$sample" -gt "$peak" ]; then peak="$sample"; fi
  done
  if [ "$peak" = 0 ]; then
    printf 'null'
  else
    printf '%s' "$peak"
  fi
}

perf_monotonic_seconds() {
  python3 -c 'import time; print("%.9f" % time.monotonic())'
}

# Sample until an absolute monotonic deadline so reader latency does not extend
# the CPU measurement window. Write no value if the reader never yielded RSS.
perf_rss_sample_until() { # pid, monotonic deadline, output file
  local pid="$1" deadline="$2" out="$3" now sampled_at value peak=0 sampled=0 remaining
  while :; do
    now="$(perf_monotonic_seconds)"
    awk -v now="$now" -v deadline="$deadline" 'BEGIN { exit !(now < deadline) }' || break
    value="$(proc_rss_kb "$pid")"
    sampled_at="$(perf_monotonic_seconds)"
    awk -v now="$sampled_at" -v deadline="$deadline" 'BEGIN { exit !(now < deadline) }' || break
    case "$value" in
    '' | *[!0-9]*) ;;
    0) ;;
    *)
      sampled=1
      [ "$value" -le "$peak" ] || peak="$value"
      ;;
    esac
    remaining="$(awk -v now="$sampled_at" -v deadline="$deadline" 'BEGIN { left=deadline-now; print (left < 1 ? (left > 0 ? left : 0) : 1) }')"
    [ "$remaining" = 0 ] && break
    sleep "$remaining"
  done
  [ "$sampled" = 1 ] || return 1
  printf '%s\n' "$peak" >"$out"
}

perf_check_rss_ceiling() { # metric name, measured KiB (or null), ceiling KiB
  if [ "$2" = null ]; then
    echo "FAIL: $1 could not be measured" >&2
    return 1
  fi
  if LC_ALL=C awk -v measured="$2" -v ceiling="$3" 'BEGIN { exit !(measured > ceiling) }'; then
    echo "FAIL: $1=$2 exceeds ceiling=$3 KiB" >&2
    return 2
  fi
}
