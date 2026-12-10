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
case "$*" in
"doctor --json")
  case "${DOCTOR_MODE:-ssh}" in
  missing) printf '%s\n' '{"remote_live":[{"env":"other-box","token_resolves":true,"provider":"ssh"}]}' ;;
  unsupported) printf '%s\n' '{"remote_live":[{"env":"box","token_resolves":true,"provider":"vercel"}]}' ;;
  *) printf '%s\n' '{"remote_live":[{"env":"box","token_resolves":true,"provider":"ssh"}]}' ;;
  esac
  exit 0
  ;;
"config get env.box --json")
  printf '%s\n' '{"placement":"ssh","ssh":{"host":"example-host","transport":"ssh"}}'
  exit 0
  ;;
"config get daemon.socket") exit 0 ;;
"env down --force") exit 0 ;;
esac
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

gate_calls="$TMP/gate-calls.log"
: >"$gate_calls"
set +e
THEGN_BIN="$TMP/bin/thegn" STUB_LOG="$gate_calls" PATH="$TMP/bin:$PATH" \
  bash "$SCRIPT" --env box >"$TMP/gate.out" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ]
grep -Fq "refusing: missing --i-accept-spend" "$TMP/gate.out"
[ ! -s "$gate_calls" ]

missing_calls="$TMP/missing-calls.log"
: >"$missing_calls"
set +e
THEGN_BIN="$TMP/bin/thegn" STUB_LOG="$missing_calls" DOCTOR_MODE=missing \
  THEGN_CHANNEL=stable bash "$SCRIPT" --env box --i-accept-spend \
  >"$TMP/missing.out" 2>&1
rc=$?
set -e
[ "$rc" -eq 1 ]
grep -Fq "FAIL P00: doctor remote_live has no row for env box" "$TMP/missing.out"
[ "$(wc -l <"$missing_calls")" -eq 1 ]

unsupported_calls="$TMP/unsupported-calls.log"
: >"$unsupported_calls"
set +e
THEGN_BIN="$TMP/bin/thegn" STUB_LOG="$unsupported_calls" DOCTOR_MODE=unsupported \
  THEGN_CHANNEL=stable bash "$SCRIPT" --env box --i-accept-spend \
  >"$TMP/unsupported.out" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ]
grep -Fq "PROVIDER=vercel" "$TMP/unsupported.out"
grep -Fq "no headless exec bridge for provider vercel yet" "$TMP/unsupported.out"
[ "$(wc -l <"$unsupported_calls")" -eq 1 ]

ssh_calls="$TMP/ssh-calls.log"
: >"$ssh_calls"
set +e
THEGN_BIN="$TMP/bin/thegn" STUB_LOG="$ssh_calls" PATH="$TMP/bin:$PATH" \
  DOCTOR_MODE=ssh THEGN_CHANNEL=stable bash "$SCRIPT" --env box --i-accept-spend \
  >"$TMP/ssh.out" 2>&1
rc=$?
set -e
[ "$rc" -eq 97 ]
grep -Fq "PASS P00: preflight" "$TMP/ssh.out"
grep -Fq "PROVIDER=ssh" "$TMP/ssh.out"
grep -Fq "thegn config get env.box --json" "$ssh_calls"
grep -Fq "thegn env set box" "$ssh_calls"

grep -Fq 'for _ in $(seq 1 120); do' "$SCRIPT"
grep -Fq 'self_test_cleanup 1' "$SCRIPT"
grep -Fq 'local cleanup_local_session="${local_session:-}"' "$SCRIPT"
grep -Fq 'local cleanup_remote_session="${remote_session:-}"' "$SCRIPT"

echo "remote-parity-startup-test: PASS"
