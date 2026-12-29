#!/usr/bin/env bash
# Hermetic checks for the mobile remote step dispatcher.
set -euo pipefail

repo=$(git rev-parse --show-toplevel)
unset ANDROID_SDK_ROOT ANDROID_NDK_HOME
tmp=$(mktemp -d "${TMPDIR:-/tmp}/thegn-mobile-step.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
fakehome="$tmp/home"
mkdir -p "$fakehome" "$tmp/bin" "$tmp/sdk/platforms/android-36" \
  "$tmp/sdk/build-tools/36.0.0" "$tmp/sdk/ndk/28.2.13676358"
printf 'Pkg.Revision = 28.2.13676358\n' >"$tmp/sdk/ndk/28.2.13676358/source.properties"
export LOG="$tmp/log"
export SSH_DEST_LOG="$tmp/ssh-destinations"
export MOBILE_ORDER_LOG="$tmp/mobile-order"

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
[ -n "${SSH_DEST_LOG:-}" ] && printf '%s\n' "$1" >>"$SSH_DEST_LOG"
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
printf 'probe rustc\n' >>"$MOBILE_ORDER_LOG"
echo 'rustc 1.90.0'
SH
cat >"$tmp/bin/cargo" <<'SH'
#!/usr/bin/env bash
printf 'cargo %s\n' "$*" >>"$LOG"
printf 'probe cargo-ndk-version\n' >>"$MOBILE_ORDER_LOG"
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
printf 'probe java\n' >>"$MOBILE_ORDER_LOG"
echo 'openjdk version "21.0.1"' >&2
SH
cat >"$tmp/bin/gradle" <<'SH'
#!/usr/bin/env bash
printf 'gradle %s\n' "$*" >>"$LOG"
# `gradle -p <project> assembleDebug`: the shipped build.sh checks for the APK.
if [ "${1:-}" = -p ] && [ "${3:-}" = assembleDebug ]; then
  mkdir -p "$2/app/build/outputs/apk/debug"
  : >"$2/app/build/outputs/apk/debug/app-debug.apk"
fi
SH
chmod +x "$tmp/bin/"*

fail() {
  echo "mobile-step-selftest: FAIL: $*" >&2
  exit 1
}

run() {
  FAKE_HOME=$fakehome THEGN_MOBILE_ORDER_LOG="$MOBILE_ORDER_LOG" \
    THEGN_REMOTE_SSH="$tmp/ssh" THEGN_REMOTE_DIR=rt THEGN_REMOTE_OS=unix \
    PATH="$tmp/bin:$PATH" ANDROID_HOME="${ANDROID_HOME:-$tmp/sdk}" \
    ANDROID_NDK_ROOT="${ANDROID_NDK_ROOT:-$tmp/sdk/ndk/28.2.13676358}" \
    "$repo/scripts/mobile-remote.sh" "${@:2}" "step=$1"
}

: >"$LOG"
: >"$MOBILE_ORDER_LOG"
run doctor host=fake >"$tmp/doctor" 2>&1 || fail "doctor failed: $(cat "$tmp/doctor")"
check_line=$(grep -n 'bootstrap.sh: check ok' "$tmp/doctor" | head -n1 | cut -d: -f1)
env_line=$(grep -n 'bootstrap.sh: print-env' "$tmp/doctor" | head -n1 | cut -d: -f1)
rustc_line=$(grep -n '^rustc:' "$tmp/doctor" | head -n1 | cut -d: -f1)
[ -n "$check_line" ] && [ -n "$env_line" ] && [ -n "$rustc_line" ] &&
  [ "$check_line" -lt "$env_line" ] && [ "$env_line" -lt "$rustc_line" ] ||
  fail "doctor did not check, print env, then report versions: $(cat "$tmp/doctor")"
expected_order=$(printf 'bootstrap --check\nbootstrap --print-env\nexport ANDROID_HOME=%s/sdk\nexport ANDROID_NDK_ROOT=%s/sdk/ndk/28.2.13676358\nprobe rustc\nprobe cargo-ndk-version\nprobe java' "$tmp" "$tmp")
[ "$(cat "$MOBILE_ORDER_LOG")" = "$expected_order" ] ||
  fail "bootstrap and version probe order differed: $(cat "$MOBILE_ORDER_LOG")"
for label in rustc cargo-ndk jdk sdk ndk; do
  grep -q "^$label:" "$tmp/doctor" || fail "doctor omitted $label"
done
grep -q 'rustc 1.90.0' "$tmp/doctor" || fail "doctor did not report fake rustc version"
grep -q 'cargo-ndk 4.1.2' "$tmp/doctor" || fail "doctor did not report fake cargo-ndk version"
grep -q 'openjdk version "21.0.1"' "$tmp/doctor" || fail "doctor did not report fake JDK version"
grep -q 'android-36.*36.0.0' "$tmp/doctor" || fail "doctor did not report fake SDK versions"
grep -q '28.2.13676358' "$tmp/doctor" || fail "doctor did not report fake NDK version"
head -n1 "$LOG" | grep -q '^nix develop .#mobile --command bash mobile/tools/step.sh doctor$' ||
  fail "remote command was not wrapped in nix develop: $(head -n1 "$LOG")"
grep -q '^fake$' "$SSH_DEST_LOG" || fail "SSH host was not passed as a destination"

: >"$LOG"
: >"$MOBILE_ORDER_LOG"
set +e
ANDROID_NDK_ROOT="$tmp/missing" run doctor host=fake >"$tmp/preflight-fail" 2>&1
rc=$?
set -e
[ "$rc" -eq 1 ] || fail "failing preflight returned $rc"
! grep -q 'bootstrap.sh: print-env' "$tmp/preflight-fail" || fail "print-env ran after failed check"
! grep -Eq '^(rustc|cargo|java) ' "$LOG" || fail "tool ran after failing check"
[ "$(cat "$MOBILE_ORDER_LOG")" = 'bootstrap --check' ] ||
  fail "failed bootstrap check did not stop before env evaluation and probes"

: >"$LOG"
set +e
run nope host=fake >"$tmp/unknown" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ] || fail "unknown step returned $rc"
grep -q 'known: doctor rust-check rust-test apk-debug' "$tmp/unknown" ||
  fail "unknown step omitted known steps"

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

: >"$SSH_DEST_LOG"
set +e
env -u THEGN_MOBILE_HOST FAKE_HOME=$fakehome THEGN_REMOTE_SSH="$tmp/ssh" \
  "$repo/scripts/mobile-remote.sh" host=-oProxyCommand=touch step=doctor >"$tmp/bad-host" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ] && [ ! -s "$SSH_DEST_LOG" ] || fail "option-shaped host reached SSH"

: >"$SSH_DEST_LOG"
set +e
THEGN_MOBILE_HOST=-F/etc/ssh_config FAKE_HOME=$fakehome THEGN_REMOTE_SSH="$tmp/ssh" \
  "$repo/scripts/mobile-remote.sh" step=doctor >"$tmp/bad-env-host" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ] && [ ! -s "$SSH_DEST_LOG" ] || fail "option-shaped environment host reached SSH"

: >"$LOG"
run rust-check host=fake Cargo.toml >"$tmp/rust-check" 2>&1 || fail "rust-check failed: $(cat "$tmp/rust-check")"
grep -q '^cargo ndk -t arm64-v8a check --manifest-path Cargo.toml$' "$LOG" ||
  fail "rust-check did not invoke cargo ndk as specified"
set +e
run rust-check host=fake ../x >"$tmp/bad-path" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ] || fail "unsafe rust-check path returned $rc"

: >"$LOG"
run rust-test host=fake Cargo.toml >"$tmp/rust-test" 2>&1 || fail "rust-test failed: $(cat "$tmp/rust-test")"
grep -q '^cargo test --manifest-path Cargo.toml$' "$LOG" ||
  fail "rust-test did not invoke cargo test as specified"
set +e
run rust-test host=fake ../x >"$tmp/bad-test-path" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ] || fail "unsafe rust-test path returned $rc"

: >"$LOG"
run apk-debug host=fake >"$tmp/apk-debug" 2>&1 ||
  fail "apk-debug failed: $(cat "$tmp/apk-debug")"
# The step runs the shipped tree's own build.sh, so check what that invoked.
grep -q '^cargo ndk -t arm64-v8a -o .*/gui/platform/android/app/src/main/jniLibs rustc ' "$LOG" ||
  fail "apk-debug did not build the native library"
grep -q '^gradle -p .*/gui/platform/android assembleDebug$' "$LOG" ||
  fail "apk-debug did not run gradle assembleDebug"
grep -q 'build.sh: built .*/app-debug.apk$' "$tmp/apk-debug" ||
  fail "apk-debug did not report the built APK"
set +e
run apk-debug host=fake extra >"$tmp/apk-debug-usage" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ] || fail "apk-debug extra argument returned $rc"

mkdir -p "$tmp/nogradle"
for tool in rustc cargo cargo-ndk java; do
  ln -s "$tmp/bin/$tool" "$tmp/nogradle/$tool"
done
ln -s "$(command -v bash)" "$tmp/nogradle/bash"
ln -s "$(command -v dirname)" "$tmp/nogradle/dirname"
set +e
(cd "$fakehome" && FAKE_HOME=$fakehome THEGN_MOBILE_ORDER_LOG="$MOBILE_ORDER_LOG" \
  PATH="$tmp/nogradle" ANDROID_HOME="$tmp/sdk" \
  ANDROID_NDK_ROOT="$tmp/sdk/ndk/28.2.13676358" \
  "$(command -v bash)" "$repo/mobile/tools/step.sh" apk-debug) >"$tmp/no-gradle" 2>&1
rc=$?
set -e
[ "$rc" -eq 1 ] || fail "apk-debug without gradle returned $rc"
grep -q 'bootstrap.sh: check ok' "$tmp/no-gradle" ||
  fail "apk-debug without gradle did not pass bootstrap check"
grep -q 'apk-debug needs gradle on PATH' "$tmp/no-gradle" ||
  fail "apk-debug without gradle reported the wrong error"

: >"$LOG"
THEGN_MOBILE_FETCH=src/mobile/README.md THEGN_REMOTE_FETCH_DIR="$tmp/fetch" \
  run doctor host=fake >"$tmp/fetch-out" 2>&1 || fail "fetch step failed: $(cat "$tmp/fetch-out")"
cmp "$tmp/fetch/README.md" "$repo/mobile/README.md" || fail "fetched README differs from worktree"

# The default destination is target/mobile in the current checkout.
isolated="$tmp/isolated"
mkdir -p "$isolated/scripts" "$isolated/mobile/tools" "$isolated/mobile"
cp "$repo/scripts/mobile-remote.sh" "$repo/scripts/test-remote.sh" "$isolated/scripts/"
cp "$repo/mobile/tools/step.sh" "$repo/mobile/tools/bootstrap.sh" "$isolated/mobile/tools/"
cp "$repo/mobile/README.md" "$isolated/mobile/README.md"
(cd "$isolated" && git init -q && git add -A &&
  git -c user.name=fixture -c user.email=fixture@example.invalid -c commit.gpgsign=false \
    commit -q -m fixture)
# Run from inside the isolated checkout: the script resolves "the current
# checkout" from the working directory, and running it from the caller's
# repository would write into that repository's target/.
(cd "$isolated" && THEGN_MOBILE_FETCH=src/mobile/README.md FAKE_HOME=$fakehome THEGN_REMOTE_SSH="$tmp/ssh" \
  THEGN_REMOTE_DIR=isolated THEGN_REMOTE_OS=unix PATH="$tmp/bin:$PATH" \
  ANDROID_HOME="$tmp/sdk" ANDROID_NDK_ROOT="$tmp/sdk/ndk/28.2.13676358" \
  "$isolated/scripts/mobile-remote.sh" host=fake step=doctor) >"$tmp/default-fetch" 2>&1 ||
  fail "default fetch destination failed: $(cat "$tmp/default-fetch")"
cmp "$tmp/isolated/target/mobile/README.md" "$repo/mobile/README.md" ||
  fail "default target/mobile fetch differs from worktree"

echo "mobile-step-selftest: ok"
