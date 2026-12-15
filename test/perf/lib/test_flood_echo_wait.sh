#!/usr/bin/env bash
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=test/perf/lib/wait-for-text.sh disable=SC1091
source "$HERE/wait-for-text.sh"
# shellcheck source=test/perf/lib/flood-budget.sh disable=SC1091
source "$HERE/flood-budget.sh"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
export HOME="$tmp"
transcript="$tmp/typescript"
command="$(printf '%b' "$(perf_quiet_marker_command 1)")"
command="${command%$'\r'}"
printf '%s\nTG-RENDER-10-END\n' "$command" >"$transcript"

if perf_wait_for_text "$transcript" 'TG-RENDER-1-END' 1 0; then
  echo "FAIL: command echo or a longer marker satisfied a missing reply" >&2
  exit 1
fi

(
  sleep 0.05
  bash -c "$command" >>"$transcript"
) &
producer=$!
if ! perf_wait_for_text "$transcript" 'TG-RENDER-1-END' 50 0.02; then
  echo "FAIL: the acknowledged command's rendered marker was not found" >&2
  exit 1
fi
wait "$producer"
[ "$(cat "$HOME/quiet.log")" = TG-QUIET-1 ]

echo "PASS: flood requires the rendered reply to the exact marker command"
