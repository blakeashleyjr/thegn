#!/usr/bin/env bash
# End-to-end `wt list` latency with a synthetic 1,600-row registry.
#
# The fixture setup is outside the timed interval. The five-second budget is a
# regression ceiling for the list command, not a claim about fixture creation.
#
# Usage: wt-list.sh [--bin PATH]
# Exit status: 0 within budget; 1 harness error or budget exceeded.

set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=test/perf/lib/env.sh disable=SC1091
source "$HERE/lib/env.sh"
# shellcheck source=test/perf/lib/fixture.sh disable=SC1091
source "$HERE/lib/fixture.sh"
# shellcheck source=test/lib/pty.sh disable=SC1091
source "$HERE/../lib/pty.sh"

BIN="${TG_PERF_BIN:-target/release/thegn}"
while [ "$#" -gt 0 ]; do
  case "$1" in
  --bin)
    BIN="$2"
    shift 2
    ;;
  *)
    echo "wt-list: unknown arg: $1" >&2
    exit 1
    ;;
  esac
done

BIN_ABS="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
[ -x "$BIN_ABS" ] || {
  echo "wt-list: binary not executable: $BIN_ABS" >&2
  exit 1
}
perf_make_tmp
perf_sandbox_off_default
perf_trap_cleanup
export THEGN_WORKTREES_DIR="$PERF_TMP/worktrees"
REPO="$(perf_build_fixture 1600 0)"
perf_seed_fixture_registry 1600 "$BIN_ABS" "$REPO"

python3 - "$BIN_ABS" <<'PY'
import json
import subprocess
import sys
import time

started = time.monotonic()
try:
    result = subprocess.run(
        [sys.argv[1], "wt", "list", "--json"],
        check=True,
        capture_output=True,
        text=True,
        timeout=5,
    )
except subprocess.TimeoutExpired:
    print("wt-list: 1,600-row list exceeded the five-second budget", file=sys.stderr)
    raise SystemExit(1)
rows = json.loads(result.stdout)
if len(rows) < 1600:
    print(f"wt-list: expected at least 1,600 rows, received {len(rows)}", file=sys.stderr)
    raise SystemExit(1)
print(json.dumps({"scenario": "wt-list", "rows": len(rows), "elapsed_s": round(time.monotonic() - started, 3)}))
PY
