#!/usr/bin/env bash
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=/dev/null
source "$HERE/marker-ack.sh"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
printf 'TG-QUIET-0\n' >"$tmp/expected"
(
  sleep 0.02
  cp "$tmp/expected" "$tmp/actual"
) &
writer=$!
perf_wait_for_file_match "$tmp/actual" "$tmp/expected" 20 0.01
wait "$writer"

printf 'TG-QUIET-0\nTG-QUIET-1\n' >"$tmp/actual"
if perf_wait_for_file_match "$tmp/actual" "$tmp/expected" 2 0; then
  echo 'a nonmatching marker file unexpectedly passed acknowledgment' >&2
  exit 1
fi
