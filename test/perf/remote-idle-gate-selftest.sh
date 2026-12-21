#!/usr/bin/env bash
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=test/perf/lib/remote-idle-gate.sh disable=SC1091
source "$HERE/lib/remote-idle-gate.sh"

perf_remote_idle_gate measured 0 19.5 20 ready >/dev/null 2>&1
if perf_remote_idle_gate measured 1 19.5 20 ready >/dev/null 2>&1; then
  echo 'FAIL: remote-idle gate accepted an in-window spawn' >&2
  exit 1
fi
if perf_remote_idle_gate measured 0 20.1 20 ready >/dev/null 2>&1; then
  echo 'FAIL: remote-idle gate accepted a wake rate above the ceiling' >&2
  exit 1
fi
if perf_remote_idle_gate measured 0 19.5 20 skipped >/dev/null 2>&1; then
  echo 'FAIL: remote-idle gate accepted a skipped fixture component' >&2
  exit 1
fi
echo 'remote-idle gate self-test: ready, spawn, wake and skipped-fixture cases passed'
