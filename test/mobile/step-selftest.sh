#!/usr/bin/env bash
# Hermetic checks for the mobile remote step dispatcher.
set -euo pipefail

repo=$(git rev-parse --show-toplevel)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/thegn-mobile-step.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
fakehome="$tmp/home"
mkdir -p "$fakehome" "$tmp/bin" "$tmp/sdk/platforms/android-36" \
  "$tmp/sdk/build-tools/36.0.0" "$tmp/sdk/ndk/28.2.13676358"
printf 'Pkg.Revision = 28.2.13676358\n' >"$tmp/sdk/ndk/28.2.13676358/source.properties"
export LOG="$tmp/log"

# The shim: drop ssh options, take the first operand as the host and the rest
# as the remote command line, which ssh would hand to the login shell.
cat >"$tmp/ssh" <<'SHIM'
#!/usr/bin/env bash
set -u
control=""
control_path=""
while [ $# -gt 0 ]; do
  case "$1" in
  -o)
    case "$2" in ControlPath=*) control_path=${2#ControlPath=} ;; esac
    shift 2
    ;;
  -F) shift 2 ;;
  -O) control=$2; shift 2 ;;
  -t | -tt) shift ;;
  *) break ;;
  esac
done
if [ -n "$control_path" ] && [ -n "${CONTROL_PATH_LOG:-}" ]; then
  printf '%s\n' "$control_path" >>"$CONTROL_PATH_LOG"
fi
shift # host
[ -n "$control" ] && exit 0
cd "$FAKE_HOME" && exec sh -c "$*"
SHIM
chmod +x "$tmp/ssh"

cat >"$tmp/bin/nix" <<'SH'
#!/usr/bin/env bash
printf 'nix %s\n' "$*" >>"$LOG"
while [ "$#" -gt 0 ] && [ "$1" != --command ]; do shift; done
[ "$#" -gt 0 ] && shift
exec "$@"
SH
cat >"$tmp/bin/rustc" <<'SH'
#!/usr/bin/env bash
printf 'rustc %s\n' "$*" >>"$LOG"
echo 'rustc 1.90.0'
SH
cat >"$tmp/bin/cargo" <<'SH'
#!/usr/bin/env bash
printf 'cargo %s\n' "$*" >>"$LOG"
echo 'cargo-ndk 4.1.2'
SH
cat >"$tmp/bin/cargo-ndk" <<'SH'
#!/usr/bin/env bash
printf 'cargo-ndk %s\n' "$*" >>"$LOG"
echo 'cargo-ndk 4.1.2'
SH
cat >"$tmp/bin/java" <<'SH'
#!/usr/bin/env bash
printf 'java %s\n' "$*" >>"$LOG"
echo 'openjdk version "21.0.1"' >&2
SH
chmod +x "$tmp/bin/"*

fail() {
  echo "mobile-step-selftest: FAIL: $*" >&2
  exit 1
}

run() {
  FAKE_HOME=$fakehome THEGN_REMOTE_SSH="$tmp/ssh" THEGN_REMOTE_DIR=rt THEGN_REMOTE_OS=unix \
    PATH="$tmp/bin:$PATH" ANDROID_HOME="${ANDROID_HOME:-$tmp/sdk}" \
    ANDROID_NDK_ROOT="${ANDROID_NDK_ROOT:-$tmp/sdk/ndk/28.2.13676358}" \
    "$repo/scripts/mobile-remote.sh" "${@:2}" "step=$1"
}

: >"$LOG"
run doctor host=fake >"$tmp/doctor" 2>&1 || fail "doctor failed: $(cat "$tmp/doctor")"
preflight_line=$(grep -n 'preflight ok' "$tmp/doctor" | head -n1 | cut -d: -f1)
rustc_line=$(grep -n '^rustc:' "$tmp/doctor" | head -n1 | cut -d: -f1)
[ -n "$preflight_line" ] && [ -n "$rustc_line" ] && [ "$preflight_line" -lt "$rustc_line" ] || \
  fail "doctor did not preflight before printing versions: $(cat "$tmp/doctor")"
for label in rustc cargo-ndk jdk sdk ndk; do
  grep -q "^$label:" "$tmp/doctor" || fail "doctor omitted $label"
done
grep -q 'rustc 1.90.0' "$tmp/doctor" || fail "doctor did not report fake rustc version"
grep -q 'cargo-ndk 4.1.2' "$tmp/doctor" || fail "doctor did not report fake cargo-ndk version"
grep -q 'openjdk version "21.0.1"' "$tmp/doctor" || fail "doctor did not report fake JDK version"
grep -q 'android-36.*36.0.0' "$tmp/doctor" || fail "doctor did not report fake SDK versions"
grep -q '28.2.13676358' "$tmp/doctor" || fail "doctor did not report fake NDK version"
head -n1 "$LOG" | grep -q '^nix develop .#mobile --command bash mobile/tools/step.sh doctor$' || \
  fail "remote command was not wrapped in nix develop: $(head -n1 "$LOG")"

: >"$LOG"
set +e
ANDROID_NDK_ROOT="$tmp/missing" run doctor host=fake >"$tmp/preflight-fail" 2>&1
rc=$?
set -e
[ "$rc" -eq 1 ] || fail "failing preflight returned $rc"
! grep -Eq '^(rustc|cargo|java) ' "$LOG" || fail "tool ran after failing preflight"

: >"$LOG"
set +e
run nope host=fake >"$tmp/unknown" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ] || fail "unknown step returned $rc"
grep -q 'known: doctor rust-check' "$tmp/unknown" || fail "unknown step omitted known steps"

: >"$LOG"
set +e
run 'Doctor;rm' host=fake >"$tmp/bad-step" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ] && [ ! -s "$LOG" ] || fail "unsafe step was not refused locally"

: >"$LOG"
THEGN_MOBILE_HOST=fake run doctor >"$tmp/env-host" 2>&1 || fail "host environment fallback failed"
set +e
env -u THEGN_MOBILE_HOST FAKE_HOME=$fakehome THEGN_REMOTE_SSH="$tmp/ssh" \
  "$repo/scripts/mobile-remote.sh" step=doctor >"$tmp/no-host" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ] || fail "missing host returned $rc"

: >"$LOG"
run rust-check host=fake Cargo.toml >"$tmp/rust-check" 2>&1 || fail "rust-check failed: $(cat "$tmp/rust-check")"
grep -q '^cargo ndk -t arm64-v8a check --manifest-path Cargo.toml$' "$LOG" || \
  fail "rust-check did not invoke cargo ndk as specified"
set +e
run rust-check host=fake ../x >"$tmp/bad-path" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ] || fail "unsafe rust-check path returned $rc"

: >"$LOG"
THEGN_MOBILE_FETCH=src/mobile/README.md THEGN_REMOTE_FETCH_DIR="$tmp/fetch" \
  run doctor host=fake >"$tmp/fetch-out" 2>&1 || fail "fetch step failed: $(cat "$tmp/fetch-out")"
cmp "$tmp/fetch/README.md" "$repo/mobile/README.md" || fail "fetched README differs from worktree"

echo "mobile-step-selftest: ok"
