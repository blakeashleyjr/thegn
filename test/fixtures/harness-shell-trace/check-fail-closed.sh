#!/usr/bin/env bash
# Regression: hook dependency failures must block a local marker command.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd -P)
for point in event delegate receipt; do
  OUT=${OUT:-$(mktemp -d)} HOOK_MODE=route HOOK_FAIL_AT="$point" \
    "$here/run-claude.sh" failure
done
