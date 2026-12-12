#!/usr/bin/env bash
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PERF_DIR="$(cd "$HERE/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin"

cat >"$tmp/bin/thegn" <<'EOF'
#!/usr/bin/env bash
printf 'thegn 0.1.0-alpha.1\n'
EOF
cat >"$tmp/bin/hyperfine" <<'EOF'
#!/usr/bin/env bash
if [ "${1:-}" = --help ]; then
  printf '%s\n' '--runs --export-json'
  exit 0
fi
exit 7
EOF
chmod +x "$tmp/bin/thegn" "$tmp/bin/hyperfine"

set +e
PATH="$tmp/bin:$PATH" "$PERF_DIR/claim-run.sh" "$tmp/bin/thegn" "$tmp/out" \
  >"$tmp/stdout" 2>"$tmp/stderr"
status=$?
set -e
[ "$status" -eq 7 ] || {
  echo "expected the cold-launch failure status 7, got $status" >&2
  exit 1
}
python3 - "$tmp/out/manifest.json" "$tmp/out/summary.md" <<'PY'
import json
import sys
from pathlib import Path

manifest = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
summary = Path(sys.argv[2]).read_text(encoding="utf-8")
assert manifest["run_status"] == "failed"
assert manifest["failed_stage"] == "launch-cold"
assert manifest["exit_code"] == 7
assert "launch-cold.log" in manifest["artifacts_written_before_failure"]
assert "Failed stage: `launch-cold`" in summary
PY
