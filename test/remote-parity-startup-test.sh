#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$ROOT/test/remote-parity.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP/bin"

cat >"$TMP/bin/thegn" <<'STUB'
#!/usr/bin/env bash
printf 'thegn %s\n' "$*" >>"$STUB_LOG"
if [ "${STABLE_STUB:-}" = 1 ]; then
  case "$*" in
  "doctor --json")
    printf '%s\n' '{"remote_live":[{"env":"box","token_resolves":true,"provider":"ssh"}]}'
    exit 0
    ;;
  "config get env.box --json")
    printf '%s\n' '{"placement":"ssh","ssh":{"host":"user@example.invalid","transport":"mosh"}}'
    exit 0
    ;;
  "config get daemon.socket") exit 0 ;;
  "env down --force") exit 0 ;;
  esac
fi
exit 97
STUB
cat >"$TMP/bin/curl" <<'STUB'
#!/usr/bin/env bash
printf 'curl %s\n' "$*" >>"$STUB_LOG"
exit 97
STUB
chmod +x "$TMP/bin/thegn" "$TMP/bin/curl"
: >"$TMP/calls.log"

plan="$(THEGN_BIN="$TMP/bin/thegn" bash "$SCRIPT")"
grep -Fq -- "--startup-only" <<<"$plan"
grep -Fq -- "--fill-spare" <<<"$plan"
grep -Fq -- "--tui-probe" <<<"$plan"

set +e
THEGN_BIN="$TMP/bin/thegn" STUB_LOG="$TMP/calls.log" PATH="$TMP/bin:$PATH" \
  bash "$SCRIPT" --startup-only >"$TMP/refused.out" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ]
grep -Fq "refusing: missing --env --i-accept-spend" "$TMP/refused.out"
[ ! -s "$TMP/calls.log" ]

stable_calls="$TMP/stable-calls.log"
: >"$stable_calls"
set +e
THEGN_BIN="$TMP/bin/thegn" STUB_LOG="$stable_calls" STABLE_STUB=1 \
  THEGN_CHANNEL=stable bash "$SCRIPT" --env box --i-accept-spend \
  >"$TMP/stable.out" 2>&1
rc=$?
set -e
[ "$rc" -eq 97 ]
grep -Fq "PROVIDER=ssh" "$TMP/stable.out"
if grep -Fq "THEGN_CHANNEL=dev is required" "$TMP/stable.out"; then exit 1; fi
grep -Fq "thegn env set box" "$stable_calls"

echo "remote-parity-startup-test: PASS"
