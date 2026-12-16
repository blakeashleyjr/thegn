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

startup_bin="$TMP/startup-bin"
mkdir -p "$startup_bin"
cat >"$startup_bin/thegn" <<'STUB'
#!/usr/bin/env bash
case "$*" in
"daemon")
  printf '%s\n' "$$" >"$STUB_DAEMON_PID_FILE"
  printf '%s\n' "${THEGN_DIR%/*}" >"$STUB_SCRATCH_FILE"
  sleep 30 &
  child_pid=$!
  trap 'kill "$child_pid" 2>/dev/null || true; wait "$child_pid" 2>/dev/null || true' EXIT TERM INT
  wait "$child_pid"
  ;;
"daemon stop") exit 0 ;;
"session list --json")
  if [ -n "${STUB_EFFECTIVE_BUDGET_FILE:-}" ]; then
    printf '%s' "$RP_SELF_TEST_EFFECTIVE_STARTUP_TIMEOUT_SECONDS" >"$STUB_EFFECTIVE_BUDGET_FILE"
  fi
  if [ "${STUB_SESSION_MODE:-ready-after}" = stall ]; then
    printf '%s\n' "$$" >"$STUB_PROBE_PID_FILE"
    exec sleep 10
  fi
  probes=0
  [ ! -f "$STUB_PROBE_COUNT_FILE" ] || read -r probes <"$STUB_PROBE_COUNT_FILE"
  probes=$((probes + 1))
  printf '%s\n' "$probes" >"$STUB_PROBE_COUNT_FILE"
  [ "$probes" -lt "${STUB_READY_AFTER_PROBES:-31}" ] && exit 1
  printf '%s\n' '[]'
  ;;
esac
exit 0
STUB
chmod +x "$startup_bin/thegn"

run_startup_self_test() {
  label="$1"
  shift
  startup_start="$(python3 -I -c 'import time; print(time.monotonic())')"
  set +e
  env -u RP_SELF_TEST_STARTUP_TIMEOUT_SECONDS \
    THEGN_BIN="$startup_bin/thegn" \
    STUB_DAEMON_PID_FILE="$TMP/$label.daemon-pid" \
    STUB_SCRATCH_FILE="$TMP/$label.scratch" \
    STUB_PROBE_PID_FILE="$TMP/$label.probe-pid" \
    STUB_PROBE_COUNT_FILE="$TMP/$label.probe-count" \
    STUB_EFFECTIVE_BUDGET_FILE="$TMP/$label.effective-budget" \
    RP_SELF_TEST_STARTUP_ONLY=1 "$@" bash "$SCRIPT" --self-test \
    >"$TMP/$label.out" 2>&1
  STARTUP_SELF_TEST_RC=$?
  set -e
  STARTUP_SELF_TEST_ELAPSED="$(STARTUP_START="$startup_start" python3 -I -c 'import os, time; print(time.monotonic() - float(os.environ["STARTUP_START"]))')"
}

run_startup_self_test default-startup-budget \
  STUB_SESSION_MODE=ready-after STUB_READY_AFTER_PROBES=1
[ "$STARTUP_SELF_TEST_RC" -eq 0 ]
[ "$(cat "$TMP/default-startup-budget.effective-budget")" = 300 ]

run_startup_self_test ready-after-old-cutoff \
  RP_SELF_TEST_STARTUP_TIMEOUT_SECONDS=3 RP_SELF_TEST_RETRY_INTERVAL_SECONDS=0.01 \
  STUB_SESSION_MODE=ready-after STUB_READY_AFTER_PROBES=31
[ "$STARTUP_SELF_TEST_RC" -eq 0 ]
[ "$(cat "$TMP/ready-after-old-cutoff.probe-count")" -eq 31 ]
scratch_path="$(cat "$TMP/ready-after-old-cutoff.scratch")"
[ ! -e "$scratch_path" ]
daemon_pid="$(cat "$TMP/ready-after-old-cutoff.daemon-pid")"
! kill -0 "$daemon_pid" 2>/dev/null

run_startup_self_test never-ready \
  RP_SELF_TEST_STARTUP_TIMEOUT_SECONDS=0.25 RP_SELF_TEST_RETRY_INTERVAL_SECONDS=0.05 \
  STUB_SESSION_MODE=stall
[ "$STARTUP_SELF_TEST_RC" -eq 1 ]
grep -Fq 'self-test: daemon did not answer session list within 0.25 s' "$TMP/never-ready.out"
! grep -Fq 'unbound variable' "$TMP/never-ready.out"
python3 -I - "$STARTUP_SELF_TEST_ELAPSED" <<'PY'
import sys

if float(sys.argv[1]) >= 5:
    raise SystemExit("stalled session list exceeded the shared startup deadline")
PY
probe_pid="$(cat "$TMP/never-ready.probe-pid")"
! kill -0 "$probe_pid" 2>/dev/null
scratch_path="$(cat "$TMP/never-ready.scratch")"
[ ! -e "$scratch_path" ]
daemon_pid="$(cat "$TMP/never-ready.daemon-pid")"
! kill -0 "$daemon_pid" 2>/dev/null

# THE-3115: a THEGN_BIN that does not exist fails at once and names the path,
# instead of retrying FileNotFoundError until the startup deadline.
missing_bin="$TMP/no-such-dir/thegn"
run_missing_bin_self_test() {
  label="$1" bin="$2"
  startup_start="$(python3 -I -c 'import time; print(time.monotonic())')"
  set +e
  env THEGN_BIN="$bin" RP_SELF_TEST_STARTUP_TIMEOUT_SECONDS=20 \
    RP_SELF_TEST_RETRY_INTERVAL_SECONDS=0.05 bash "$SCRIPT" --self-test \
    >"$TMP/$label.out" 2>&1
  STARTUP_SELF_TEST_RC=$?
  set -e
  STARTUP_SELF_TEST_ELAPSED="$(STARTUP_START="$startup_start" python3 -I -c 'import os, time; print(time.monotonic() - float(os.environ["STARTUP_START"]))')"
  [ "$STARTUP_SELF_TEST_RC" -ne 0 ]
  grep -Fq "$bin" "$TMP/$label.out"
  # `! grep` would not trip `set -e`; fail explicitly.
  if grep -Fq 'daemon did not answer session list' "$TMP/$label.out"; then
    echo "$label: self-test waited for the daemon instead of naming the binary" >&2
    exit 1
  fi
  python3 -I - "$STARTUP_SELF_TEST_ELAPSED" <<'PY'
import sys

if float(sys.argv[1]) >= 5:
    raise SystemExit("a missing thegn binary waited for the startup deadline")
PY
}
run_missing_bin_self_test missing-bin "$missing_bin"
grep -Fq "self-test: thegn binary not found or not executable: $missing_bin" "$TMP/missing-bin.out"

# A file that passes the executable check but cannot be exec'd (its
# interpreter is missing) is caught by the startup probe, not the deadline.
broken_bin="$TMP/broken-bin/thegn"
mkdir -p "${broken_bin%/*}"
printf '#!%s\n' "$TMP/no-such-interpreter" >"$broken_bin"
chmod +x "$broken_bin"
run_missing_bin_self_test broken-bin "$broken_bin"
grep -Fq "self-test: cannot run $broken_bin" "$TMP/broken-bin.out"

echo "remote-parity-startup-test: PASS"
