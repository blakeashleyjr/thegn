#!/usr/bin/env bash
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=/dev/null
source "$HERE/thread-stability.sh"

counts_file="$(mktemp)"
trap 'rm -f "$counts_file" "$counts_file.next"' EXIT
printf '4\n6\n6\n6\n' >"$counts_file"
proc_threads() {
  local count
  count="$(head -n 1 "$counts_file")"
  tail -n +2 "$counts_file" >"$counts_file.next"
  mv "$counts_file.next" "$counts_file"
  printf '%s' "$count"
}

perf_wait_thread_count_stable 123 3 5 0
[ ! -s "$counts_file" ] || {
  echo 'expected the stability check to consume four samples after a thread-count change' >&2
  exit 1
}

printf '1\n2\n3\n' >"$counts_file"
if perf_wait_thread_count_stable 123 3 3 0; then
  echo 'unstable thread count unexpectedly passed the settle check' >&2
  exit 1
fi
[ ! -s "$counts_file" ] || {
  echo 'expected the stability wait to stop at its sample bound' >&2
  exit 1
}
