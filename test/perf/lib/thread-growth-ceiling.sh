#!/usr/bin/env bash

perf_thread_growth_ceiling() { # scenario, explicit override (0/1), fixed default
  local scenario="$1" explicit="$2" default="$3" online_cpus
  if [ "$scenario" != soak-daemon ] || [ "$explicit" = 1 ]; then
    printf '%s' "$default"
    return
  fi
  online_cpus="$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)"
  case "$online_cpus" in
  '' | *[!0-9]* | 0) online_cpus=1 ;;
  esac
  printf '%s' "$online_cpus"
}
