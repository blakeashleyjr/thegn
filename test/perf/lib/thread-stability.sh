#!/usr/bin/env bash
# Wait for lazy runtime workers to finish starting before taking a growth baseline.
# proc_threads <pid> must print the current live thread count.
perf_wait_thread_count_stable() { # pid, consecutive equal samples, max samples, interval seconds
  local pid="$1" required="$2" limit="$3" interval="$4"
  local previous=-1 stable=0 count sample
  for ((sample = 0; sample < limit; sample++)); do
    count="$(proc_threads "$pid")"
    if [ "$count" = "$previous" ]; then
      stable=$((stable + 1))
      [ "$stable" -ge "$required" ] && return 0
    else
      previous="$count"
      stable=1
    fi
    sleep "$interval"
  done
  return 1
}
