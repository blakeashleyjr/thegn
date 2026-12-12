#!/usr/bin/env bash
# Wait for a pane command's file side effect before sending the next command.
perf_wait_for_file_match() { # actual path, expected path, attempts, interval seconds
  local actual="$1" expected="$2" attempts="$3" interval="$4" attempt
  for ((attempt = 0; attempt < attempts; attempt++)); do
    [ -f "$actual" ] && cmp -s "$actual" "$expected" && return 0
    sleep "$interval"
  done
  [ -f "$actual" ] && cmp -s "$actual" "$expected"
}
