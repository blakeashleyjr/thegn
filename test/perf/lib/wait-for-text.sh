#!/usr/bin/env bash

perf_wait_for_text() { # file, literal text, attempts, interval seconds
  local file="$1" text="$2" attempts="$3" interval="$4"
  local attempt
  for ((attempt = 0; attempt < attempts; attempt++)); do
    if [ -f "$file" ] && grep -aF -- "$text" "$file" >/dev/null 2>&1; then
      return 0
    fi
    sleep "$interval"
  done
  return 1
}
