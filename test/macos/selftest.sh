#!/usr/bin/env bash
# Hermetic checks for evidence classification and privacy; no macOS runtime calls.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=test/macos/lib.sh
# shellcheck disable=SC1091 # the checked-out library path is explicit
. "$root/test/macos/lib.sh"

fail() {
  echo "macos-ondevice-selftest: FAIL: $*" >&2
  exit 1
}

python3 - "$root/test/macos/apple-container-list-probe.py" <<'PY'
import importlib.util
import sys

spec = importlib.util.spec_from_file_location("apple_list_probe", sys.argv[1])
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)

marker = "mixedCaseMarker"
fixtures = [
    (
        '[{"Name":"/thegn-run-label","Config":{"Labels":{"thegn.spike":"mixedCaseMarker"}}}]',
        (True, True, True),
    ),
    (
        '{"containers":[{"names":["thegn-run-label"],"labels":["thegn.spike=mixedCaseMarker"]}]}',
        (True, True, True),
    ),
    (
        '[{"Name":"thegn-run-label-extra","Labels":{"thegn.spike":"mixedCaseMarker"}}]',
        (True, False, False),
    ),
    (
        '[{"Name":"thegn-run-label","Labels":{"thegn.spike":"other"}},'
        '{"Name":"another-container","Labels":{"thegn.spike":"mixedCaseMarker"}}]',
        (True, True, False),
    ),
    ("not json", (False, False, False)),
]
for payload, expected in fixtures:
    actual = probe.proof_flags(payload, "thegn-run-label", marker)
    if actual != expected:
        raise SystemExit("apple list parser fixture mismatch: %r != %r" % (actual, expected))
PY

resource_id="$(printf '%s' 's05xlAQhI' | macos_ws05_resource_id)"
[ "$resource_id" = s05xlaqhi ] || fail "mixed-case resource suffix was not normalized: $resource_id"
case "$resource_id" in *[!a-z0-9]* | "") fail "resource id is not portable lowercase: $resource_id" ;; esac

expect_contains() {
  case "$1" in *"$2"*) ;; *) fail "expected '$1' to contain '$2'" ;; esac
}

expect_contains "$(macos_ws05_network_verdict 0 0 connected expected 0 connected 0 denied 0 denied none)" "verified:"
expect_contains "$(macos_ws05_network_verdict 0 0 connected expected 0 connected 0 connected 0 denied none)" "not isolated:"
expect_contains "$(macos_ws05_network_verdict 0 0 connected expected 0 connected 124 timeout 0 timeout none)" "inconclusive:"
expect_contains "$(macos_ws05_network_verdict 125 125 missing none 125 missing 125 missing 125 missing none)" "inconclusive:"
expect_contains "$(macos_ws05_network_verdict 0 255 missing none 0 connected 255 missing 255 missing 255 missing none)" "inconclusive:"
expect_contains "$(macos_ws05_nproc_verdict 0 64 0 200 'uid=501')" "effective:"
expect_contains "$(macos_ws05_nproc_verdict 0 64 1 '' 'uid=501')" "inconclusive: unrestricted control failed"
expect_contains "$(macos_ws05_nproc_verdict 0 64 0 64 'uid=501')" "accepted but not shown effective"

# Seatbelt attack rows: a deny is evidence only when the unsandboxed control worked.
[ "$(macos_sb_control_verdict 0 1)" = pass ] || fail "control ok + sandbox denied must pass"
[ "$(macos_sb_control_verdict 0 0)" = fail ] || fail "control ok + sandbox allowed must fail"
[ "$(macos_sb_control_verdict 1 1)" = inconclusive ] || fail "failed control must be inconclusive"
[ "$(macos_sb_control_verdict -1 1)" = inconclusive ] || fail "skipped control must be inconclusive"
[ "$(macos_sb_control_verdict 0 124)" = inconclusive ] || fail "sandbox timeout must be inconclusive"
[ "$(macos_sb_control_verdict 0 -1)" = inconclusive ] || fail "skipped sandbox row must be inconclusive"
[ "$(macos_sb_attack_verdict 0 1 yes yes)" = pass ] || fail "launched profile plus classified denial must pass"
[ "$(macos_sb_attack_verdict 0 1 no yes)" = inconclusive ] || fail "rejected profile must be inconclusive"
[ "$(macos_sb_attack_verdict 0 127 no no)" = inconclusive ] || fail "command-not-run failure must be inconclusive"
[ "$(macos_sb_attack_verdict 0 124 yes yes)" = inconclusive ] || fail "sandbox timeout must be inconclusive"
[ "$(macos_sb_attack_verdict -1 1 yes yes)" = inconclusive ] || fail "missing prerequisite must be inconclusive"
[ "$(macos_sb_attack_verdict 1 1 yes yes)" = inconclusive ] || fail "failed control must be inconclusive"
[ "$(macos_sb_attack_verdict 0 1 yes no)" = inconclusive ] || fail "unclassified failure must be inconclusive"
[ "$(sc_classify_rc rcnz 124)" = fail ] || fail "rcnz timeout must not pass"
[ "$(sc_classify_rc rcnz 127)" = pass ] || fail "rcnz genuine nonzero must pass runner expectation"
argv_json="$(sc_argv_json 'quote"here' 'slash\here' $'line1\nline2')"
python3 -c 'import json,sys; assert json.loads(sys.argv[1]) == sys.argv[2:]' "$argv_json" 'quote"here' 'slash\here' $'line1\nline2' || fail "argv JSON must round-trip quotes, backslashes and newlines"
matcher_tmp="$(mktemp "${TMPDIR:-/tmp}/thegn-log-match.XXXXXX")"
printf 'Filtering the log data using: eventMessage CONTAINS "thegn-probe-tag"\n' >"$matcher_tmp"
[ "$(python3 "$root/scripts/spikes/log-match.py" compact thegn-probe-tag "$matcher_tmp" yes)" = 0 ] || fail "predicate header alone must not count as an event"
printf '{"process":"unrelated","eventMessage":"ordinary activity"}\n' >"$matcher_tmp"
[ "$(python3 "$root/scripts/spikes/log-match.py" ndjson thegn-probe-tag "$matcher_tmp" yes)" = 0 ] || fail "unrelated process event must not count"
printf '{"process":"sandbox-exec","eventMessage":"thegn-probe-tag denied"}\n' >"$matcher_tmp"
[ "$(python3 "$root/scripts/spikes/log-match.py" ndjson thegn-probe-tag "$matcher_tmp" yes)" = 1 ] || fail "tagged event must count after successful launch"
[ "$(python3 "$root/scripts/spikes/log-match.py" ndjson thegn-probe-tag "$matcher_tmp" no)" = 0 ] || fail "unsuccessful sandbox launch must not count an event"
rm -f "$matcher_tmp"

# Run only the non-Darwin guard here. A Darwin self-test must never launch the
# live Seatbelt spike, which creates preferences and listeners.
case "$(uname -s)" in
Darwin) ;;
*)
  never="${TMPDIR:-/tmp}/thegn-sb-never-$$"
  if out="$(bash "$root/test/macos/cases/seatbelt-primitives.sh" "$never" 2>&1)"; then
    fail "seatbelt-primitives ran on a non-Darwin host"
  fi
  expect_contains "$out" "macOS only"
  [ ! -e "$never" ] || fail "seatbelt-primitives created its outdir off macOS"
  ;;
esac

export SP_REDACT_USER=alice SP_REDACT_HOST=alice-mac SP_REDACT_EXTRA_1=10.2.3.4 SP_REDACT_EXTRA_2=private/image
redacted="$(printf '%s' '/Users/alice on alice-mac 10.2.3.4 private/image' | sp_redact)"
case "$redacted" in
*alice* | *10.2.3.4* | *private/image*) fail "metadata redaction left a private value: $redacted" ;;
esac
expect_contains "$redacted" "<USER>"
expect_contains "$redacted" "<HOST>"

tmp="$(mktemp -d "${TMPDIR:-/tmp}/thegn-macos-selftest.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
mkdir -m 700 "$tmp/WS05-P0-01"
printf 'preserve me\n' >"$tmp/WS05-P0-01.evidence.jsonl"
if bash -c '. "$1"; sc_init WS05-P0-01 "$2"' bash "$root/test/macos/lib.sh" "$tmp" >/dev/null 2>&1; then
  fail "evidence initializer overwrote an existing run"
fi
[ "$(cat "$tmp/WS05-P0-01.evidence.jsonl")" = "preserve me" ] || fail "existing evidence changed"

# Exercise the shared case runner with one failing command and one absent
# executable. Neither result should abort the remaining evidence capture.
cat >"$tmp/tricky-output.sh" <<'SH'
#!/usr/bin/env bash
printf 'quote=" slash=\\\\ tab=\\t newline=\\n control=\\001\n'
exit 7
SH
chmod +x "$tmp/tricky-output.sh"
mkdir -m 700 "$tmp/SELFTEST"
bash -c '
  . "$1"
  export THEGN_SOURCE_COMMIT=0123456789abcdef0123456789abcdef01234567 THEGN_SOURCE_MODIFIED=true
  sc_init SELFTEST "$2"
  sc_case failing-command any "$3" "arg with spaces" '\''"quote" and \\\\slash'\'' $'\''tab\tand\nline'\''
  SC_NEEDS=thegn-selftest-command-that-is-not-installed sc_case missing-command any true
' bash "$root/test/macos/lib.sh" "$tmp" "$tmp/tricky-output.sh" || fail "case runner stopped on a recorded failure"
python3 - "$tmp/SELFTEST.evidence.jsonl" <<'PY' || fail "evidence JSONL failed round-trip validation"
import json, sys

with open(sys.argv[1], encoding="utf-8") as evidence:
    rows = [json.loads(line) for line in evidence]
case = next(row for row in rows if row.get("id") == "failing-command")
assert case["rc"] == 7 and case["verdict"] == "recorded"
assert case["thegn_commit"] == "0123456789abcdef0123456789abcdef01234567"
assert case["source_modified"] is True
assert case["cmd"][1:] == ["arg with spaces", '"quote" and \\\\slash', "tab\tand\nline"]
assert case["stdout_head"] == 'quote=" slash=\\\\ tab=\t newline=\n control=\x01\n'
missing = next(row for row in rows if row.get("id") == "missing-command")
assert missing["verdict"] == "skipped-not-installed"
PY

printf '[]\n' >"$tmp/no-machines.json"
printf '[{"Name":"owner-machine"}]\n' >"$tmp/has-machine.json"
[ "$(macos_ws05_podman_no_machine_state "$tmp/no-machines.json" 0)" = verified-no-machine ] ||
  fail "empty Podman machine list was not verified"
expect_contains "$(macos_ws05_podman_no_machine_state "$tmp/has-machine.json" 0)" "pending:"
expect_contains "$(macos_ws05_podman_no_machine_state "$tmp/no-machines.json" 1)" "pending:"

set +e
diagnostic="$(bash "$root/test/macos/on-device.sh" 2>&1)"
rc=$?
set -e
[ "$rc" -eq 2 ] || fail "Linux no-argument entry returned $rc instead of 2"
[ "$diagnostic" = "macOS only" ] || fail "Linux no-argument diagnostic was '$diagnostic'"

echo "macos-ondevice-selftest: ok (classification, redaction, collision safety)"
