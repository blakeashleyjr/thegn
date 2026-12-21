#!/usr/bin/env bash
# Preserve the full pre-push test output and name failing nextest cases.
set -uo pipefail

if (($# == 0)); then
  echo "usage: pre-push-test-gate.sh <command> [args...]" >&2
  exit 2
fi

log_dir=${THEGN_GATE_LOG_DIR:-${XDG_STATE_HOME:-${HOME:?HOME is required}/.local/state}/thegn/gates}
mkdir -p -- "$log_dir" || {
  echo "pre-push test gate: cannot create log directory $log_dir" >&2
  exit 2
}
log="$log_dir/release-push-$(date -u +%Y%m%dT%H%M%SZ)-$$.log"

set +e
"$@" 2>&1 | tee "$log"
status=${PIPESTATUS[0]}
set -e

if ((status != 0)); then
  echo "pre-push test gate failed (status $status); full log: $log" >&2
  failed_tests=$(awk '$1 == "FAIL" {print $NF}' "$log" | sort -u)
  if [[ -n $failed_tests ]]; then
    echo "failed tests:" >&2
    while IFS= read -r test_name; do
      echo "  $test_name" >&2
    done <<< "$failed_tests"
  else
    echo "failed test names were not recognized; inspect the full log above" >&2
  fi
fi
exit "$status"
