#!/usr/bin/env bash
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=/dev/null
source "$HERE/thread-growth-ceiling.sh"
# shellcheck source=/dev/null
source "$HERE/wait-for-text.sh"

# shellcheck disable=SC2329 # invoked by perf_thread_growth_ceiling
getconf() { printf '8\n'; }
[ "$(perf_thread_growth_ceiling soak-daemon 0 2)" = 8 ]
[ "$(perf_thread_growth_ceiling soak-daemon 1 3)" = 3 ]
[ "$(perf_thread_growth_ceiling idle 0 2)" = 2 ]
# shellcheck disable=SC2329
getconf() { printf 'unavailable\n'; }
[ "$(perf_thread_growth_ceiling soak-daemon 0 2)" = 1 ]

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
(
  sleep 0.25
  printf 'rendered TG-QUIET-6\n' >"$tmp/typescript"
) &
writer=$!
perf_wait_for_text "$tmp/typescript" 'TG-QUIET-' 10 0.1
wait "$writer"
if perf_wait_for_text "$tmp/typescript" 'missing-marker' 2 0.01; then
  echo 'missing PTY text unexpectedly passed' >&2
  exit 1
fi

echo 'perf harness host assumptions: ok'
