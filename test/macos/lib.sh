#!/usr/bin/env bash
# Shared macOS on-device evidence helpers. Bash 3.2 compatible.
set -euo pipefail

MACOS_TEST_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# The spike scripts and the permanent runner share one evidence contract.
# shellcheck source=scripts/spikes/lib.sh
# shellcheck disable=SC1091 # source path is resolved from the checkout root
. "$MACOS_TEST_ROOT/scripts/spikes/lib.sh"
# shellcheck source=scripts/spikes/lib-cases.sh
# shellcheck disable=SC1091 # source path is resolved from the checkout root
. "$MACOS_TEST_ROOT/scripts/spikes/lib-cases.sh"

# Convert the random suffix returned by mktemp into a portable Apple resource
# component. The source remains the collision-safe private directory name;
# lowercasing handles mktemp's mixed-case alphabet without dropping entropy.
macos_ws05_resource_id() {
  LC_ALL=C tr '[:upper:]' '[:lower:]' | LC_ALL=C tr -cd 'a-z0-9'
}

# The older spike helpers also serve unrelated procedures and stay Python-free.
# Override redaction only in this Mac case library, where Python is already a
# declared prerequisite and host addresses/image refs must be hidden.
sp_redact() {
  python3 -c '
import os, re, sys
text = sys.stdin.read()
home = os.environ.get("HOME", "")
user = os.environ.get("SP_REDACT_USER") or os.environ.get("USER", "")
host = os.environ.get("SP_REDACT_HOST", "")
values = [
    (home, "<HOME>"),
    (f"/Users/{user}", "/Users/<USER>"),
    (f"/home/{user}", "/home/<USER>"),
    (os.environ.get("SP_REDACT_EXTRA_1", ""), "<LOCAL>"),
    (os.environ.get("SP_REDACT_EXTRA_2", ""), "<LOCAL>"),
]
for value, replacement in sorted(values, key=lambda pair: len(pair[0]), reverse=True):
    if value:
        text = text.replace(value, replacement)
for value, replacement in ((user, "<USER>"), (host, "<HOST>")):
    if value:
        text = re.sub(r"(?<![A-Za-z0-9_.-])" + re.escape(value) + r"(?![A-Za-z0-9_.-])", replacement, text)
sys.stdout.write(text)
'
}

# macos_sb_control_verdict CONTROL_RC SANDBOX_RC -> pass | fail | inconclusive
# A Seatbelt denial counts only when the same command succeeded unsandboxed:
# a dead listener, a stale tty node or a missing file must not read as a deny.
# -1 (skipped) or 124 (timed out) on either side is never a verdict.
macos_sb_control_verdict() {
  local control="$1" sandboxed="$2"
  if [ "$control" != 0 ] || [ "$sandboxed" = -1 ] || [ "$sandboxed" = 124 ]; then
    printf '%s\n' inconclusive
  elif [ "$sandboxed" = 0 ]; then
    printf '%s\n' fail
  else
    printf '%s\n' pass
  fi
}

# macos_sb_attack_verdict CONTROL_RC SANDBOX_RC LAUNCH_MARKER DENIAL_MARKER
# A non-zero exit proves nothing without a launched profile and classified deny.
macos_sb_attack_verdict() {
  local control="$1" sandboxed="$2" launched="$3" denied="$4"
  if [ "$control" != 0 ] || [ "$sandboxed" = -1 ] || [ "$sandboxed" = 124 ] ||
    [ "$launched" != yes ]; then
    printf '%s\n' inconclusive
  elif [ "$sandboxed" = 0 ]; then
    printf '%s\n' fail
  elif [ "$denied" = yes ]; then
    printf '%s\n' pass
  else
    printf '%s\n' inconclusive
  fi
}

macos_ws05_network_verdict() {
  local network_rc="$1" host_rc="$2" host_kind="$3" host_body="$4"
  local internet_control_rc="$5" internet_control_kind="$6"
  local internet_rc="$7" internet_kind="$8" internal_host_rc="$9"
  local internal_host_kind="${10}" internal_host_body="${11}"

  if [ "$network_rc" -eq 0 ] && [ "$host_rc" -eq 0 ] &&
    [ "$host_kind" = connected ] && [ "$host_body" = expected ] &&
    [ "$internet_control_rc" -eq 0 ] &&
    { [ "$internet_control_kind" = connected ] || [ "$internet_control_kind" = reachable ]; } &&
    [ "$internet_rc" -eq 0 ] && [ "$internet_kind" = denied ] &&
    [ "$internal_host_rc" -eq 0 ] && [ "$internal_host_kind" = denied ]; then
    printf '%s\n' "verified: ordinary network reached both controls; internal network returned explicit network-denied errors for internet and host"
  elif [ "$internet_kind" = connected ] || [ "$internet_kind" = reachable ] || [ "$internal_host_body" = expected ]; then
    printf '%s\n' "not isolated: internal network reached an external or host control"
  else
    printf '%s\n' "inconclusive: network setup, positive controls, or internal denial could not be verified; inspect per-case rows"
  fi
}

macos_ws05_nproc_verdict() {
  python3 - "$1" "$2" "$3" "$4" "$5" <<'PY'
import sys

limited_rc, limited_count, control_rc, control_count, user = sys.argv[1:]
try:
    limited_rc = int(limited_rc)
    control_rc = int(control_rc)
    limited_count = int(limited_count)
    control_count = int(control_count)
except ValueError:
    print("inconclusive: bounded nproc or unrestricted control did not report a process count")
    raise SystemExit(0)
if control_rc != 0:
    print("inconclusive: unrestricted control failed; nproc effect cannot be compared")
elif limited_rc != 0:
    print("inconclusive: limited invocation failed before nproc effect could be classified")
elif limited_count <= 70 and limited_count < control_count:
    print(f"effective: nproc invocation accepted and stopped at {limited_count}; unrestricted control reached {control_count}; user={user}")
else:
    print(f"accepted but not shown effective: limited={limited_count}, unrestricted={control_count}, user={user}")
PY
}

macos_ws05_podman_no_machine_state() {
  python3 - "$1" "$2" <<'PY'
import json, sys

path, rc = sys.argv[1:]
if int(rc) != 0:
    print("pending: Podman machine list failed")
    raise SystemExit(0)
try:
    with open(path, encoding="utf-8") as capture:
        machines = json.load(capture)
except (OSError, UnicodeError, json.JSONDecodeError):
    print("inconclusive: Podman machine list was not valid JSON")
    raise SystemExit(0)
if isinstance(machines, list) and not machines:
    print("verified-no-machine")
else:
    print("pending: Podman reports a configured machine; capture no-machine state on an owner-controlled Mac")
PY
}
