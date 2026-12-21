#!/usr/bin/env bash
# Regression coverage for the first-run release smoke harness itself.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ -n ${THEGN_FIRST_RUN_ROOT:-} ]]; then
  TMP="$(mktemp -d "$THEGN_FIRST_RUN_ROOT/tests-XXXXXX")"
else
  TMP="$(mktemp -d /tmp/tg-smoke-test-XXXXXX)"
fi
chmod 755 "$TMP"
cleanup() { rm -rf "$TMP" 2>/dev/null || true; }
trap cleanup EXIT

make_fixture() {
  local target="$1" behavior="$2"
  cat >"$target" <<EOF
#!/bin/bash
/bin/stty raw -echo
printf 'thegn welcome tour\\n'
# Read raw bytes: bash's read -N maps CR to LF on a terminal.
keys=\$(/bin/dd bs=1 count=3 2>/dev/null | /usr/bin/od -An -tx1 | /usr/bin/tr -d ' \\n')
[[ \$keys == 1b110d ]] || exit 7
$behavior
EOF
  chmod +x "$target"
}

expect_pass() {
  local target="$1" output="$TMP/pass.out"
  if ! bash "$HERE/scripts/first-run-smoke.sh" "$target" >"$output" 2>&1; then
    cat "$output" >&2
    echo "controlled quit fixture should pass" >&2
    exit 1
  fi
}

expect_fail_for() {
  local target="$1" reason="$2" output="$TMP/fail.out"
  if bash "$HERE/scripts/first-run-smoke.sh" "$target" >"$output" 2>&1; then
    echo "fixture unexpectedly passed: $reason" >&2
    exit 1
  fi
  if ! grep -Eq "$reason" "$output"; then
    cat "$output" >&2
    echo "fixture failed for the wrong reason; expected: $reason" >&2
    exit 1
  fi
}

make_fixture "$TMP/thegn" ':'
expect_pass "$TMP/thegn"

make_fixture "$TMP/thegn-write" 'printf x > "$PWD/empty-path/git" || exit 8'
expect_fail_for "$TMP/thegn-write" 'write outside XDG directories|Permission denied|Operation not permitted'

# script(1) hangs up its session on exit. Detach with setsid where it exists;
# macOS has none, so ignore SIGHUP before forking (nohup races the hangup).
make_fixture "$TMP/thegn-child" 'if [[ -x /usr/bin/setsid ]]; then /usr/bin/setsid -f /bin/sleep 60 >/dev/null 2>&1 </dev/null; else trap "" HUP; /bin/sleep 60 >/dev/null 2>&1 </dev/null & fi'
expect_fail_for "$TMP/thegn-child" 'run-owned processes survived quit'

echo "first-run smoke harness tests passed"
