#!/usr/bin/env bash
# Hermetic self-test for scripts/test-remote.sh (`just test-remote-selftest`).
#
# No network and no real ssh: THEGN_REMOTE_SSH points at a shim that runs the
# "remote" command locally, in a throwaway HOME. That still exercises every
# step the runner owns — packing, the remote-dir layout, the snapshot commit,
# exit-status propagation and cleanup — which are the parts that break
# silently. What it cannot check is a real sshd or a real Windows shell; those
# need `just test-remote` against a real host.
set -euo pipefail

repo=$(git rev-parse --show-toplevel)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/thegn-remote-selftest.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
fakehome="$tmp/home"
mkdir -p "$fakehome"
mkdir -p "$tmp/bin"
cat >"$tmp/bin/df" <<'DF'
#!/usr/bin/env bash
if [ "${REMOTE_DF_KIB:-41943040}" = unreadable ]; then
  exit 1
fi
available=${REMOTE_DF_KIB:-41943040}
[ "$available" != malformed ] || available=not-a-number
printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/test 90000000 1 %s 1%% /\n' "$available"
DF
chmod +x "$tmp/bin/df"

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

fail() {
  echo "remote-runner-selftest: FAIL: $*" >&2
  exit 1
}

run() {
  PATH="$tmp/bin:$PATH" FAKE_HOME=$fakehome CONTROL_PATH_LOG="$tmp/control-paths" SSH_DEST_LOG="$tmp/ssh-destinations" \
    THEGN_REMOTE_SSH="$tmp/ssh" THEGN_REMOTE_DIR=rt \
    "$repo/scripts/test-remote.sh" host=fake
}

# 1. the gate runs in a synced snapshot and its exit status comes back.
set +e
# shellcheck disable=SC2016 # expanded by the remote shell, not here
THEGN_REMOTE_CMD='test -f Cargo.toml && test ! -e target && git log --oneline -1 | grep -q "test-remote snapshot" && echo "TARGET=$CARGO_TARGET_DIR" && echo "SOURCE_COMMIT=$THEGN_SOURCE_COMMIT" && echo "SOURCE_MODIFIED=$THEGN_SOURCE_MODIFIED" && exit 7' \
  run >"$tmp/out1" 2>&1
rc=$?
set -e
[ "$rc" -eq 7 ] || {
  cat "$tmp/out1" >&2
  fail "expected the remote gate's exit 7, got $rc"
}
grep -q "TARGET=$fakehome/rt/target" "$tmp/out1" || fail "CARGO_TARGET_DIR was not <remote-dir>/target"
expected_source_commit=$(git -C "$repo" rev-parse HEAD)
expected_source_modified=false
if [ -n "$(git -C "$repo" status --porcelain --untracked-files=all)" ]; then expected_source_modified=true; fi
grep -q "SOURCE_COMMIT=$expected_source_commit" "$tmp/out1" || fail "original source revision was lost in the snapshot"
grep -q "SOURCE_MODIFIED=$expected_source_modified" "$tmp/out1" || fail "source modification marker was lost"
control_path=$(head -n 1 "$tmp/control-paths")
[ "${control_path#/tmp/tgr.}" != "$control_path" ] || fail "control socket did not use the short /tmp directory"
[ "${#control_path}" -lt 104 ] || fail "control socket path exceeds the Unix socket path limit"
[ -d "$fakehome/rt" ] || fail "remote dir missing after a default run"
[ ! -e "$fakehome/rt/src" ] || fail "remote src/ not cleaned up"
[ ! -e "$fakehome/rt/run.sh" ] || fail "remote run.sh not cleaned up"

# 2. A passing, argument-free gate succeeds without a TTY (the normal
# self-test invocation) under the system Bash, including macOS Bash 3.2.
THEGN_REMOTE_CMD='exit 0' run >"$tmp/out2" 2>&1 || fail "a passing gate did not exit 0"
grep -q '^fake$' "$tmp/ssh-destinations" || fail "SSH host was not passed as a destination"

# 2a. Deterministic disk probes cover exact-floor admission and below-floor refusal.
REMOTE_DF_KIB=41943040 THEGN_REMOTE_CMD='exit 0' run >"$tmp/out-at-floor" 2>&1 || \
  fail "an at-floor gate did not exit 0"
REMOTE_DF_KIB=419430400 THEGN_REMOTE_MIN_FREE_GIB=040 THEGN_REMOTE_CMD='exit 0' run \
  >"$tmp/out-leading-zero" 2>&1 || fail "decimal leading-zero floor was not normalized"
set +e
REMOTE_DF_KIB=41943039 THEGN_REMOTE_CMD="touch '$fakehome/gate-ran'" run >"$tmp/out-space" 2>&1
rc=$?
set -e
[ "$rc" -eq 1 ] || fail "low-space preflight returned $rc instead of 1"
grep -q 'refusing heavy run' "$tmp/out-space" || fail "low-space refusal was not explained"
[ ! -e "$fakehome/gate-ran" ] || fail "gate ran despite low-space refusal"
set +e
REMOTE_DF_KIB=unreadable THEGN_REMOTE_CMD="touch '$fakehome/gate-ran'" run >"$tmp/out-unreadable" 2>&1
rc=$?
set -e
[ "$rc" -eq 1 ] || fail "unreadable disk probe returned $rc instead of 1"
[ ! -e "$fakehome/gate-ran" ] || fail "gate ran after an unreadable disk probe"
set +e
REMOTE_DF_KIB=malformed THEGN_REMOTE_CMD="touch '$fakehome/gate-ran'" run >"$tmp/out-malformed" 2>&1
rc=$?
set -e
[ "$rc" -eq 1 ] || fail "malformed disk probe returned $rc instead of 1"
[ ! -e "$fakehome/gate-ran" ] || fail "gate ran after a malformed disk probe"

# An SSH destination is passed as data and cannot inject text into the generated gate.
metachar_host='fake$(touch injected)'
REMOTE_DF_KIB=41943040 THEGN_REMOTE_CMD='exit 0' \
  PATH="$tmp/bin:$PATH" FAKE_HOME=$fakehome THEGN_REMOTE_SSH="$tmp/ssh" \
  THEGN_REMOTE_OS=unix THEGN_REMOTE_DIR=rt \
  "$repo/scripts/test-remote.sh" "$metachar_host" >"$tmp/out-metachar" 2>&1 || \
  fail "metacharacter destination changed the generated gate"
[ ! -e "$fakehome/injected" ] || fail "destination text executed remotely"

# Option-shaped host values must be rejected before SSH sees any invocation.
: >"$tmp/ssh-destinations"
set +e
FAKE_HOME=$fakehome SSH_DEST_LOG="$tmp/ssh-destinations" THEGN_REMOTE_SSH="$tmp/ssh" \
  THEGN_REMOTE_OS=unix "$repo/scripts/test-remote.sh" '-oProxyCommand=touch' >"$tmp/out-host" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ] && [ ! -s "$tmp/ssh-destinations" ] || fail "option-shaped host reached SSH"

# Exercise the just wrapper through the same ssh shim. Command substitution in
# a supplied host must remain literal all the way to ssh, and option-shaped
# hosts must still be declined by test-remote.sh.
host_literal='fake$(touch '
host_literal+="$tmp/host-expanded)"
set +e
FAKE_HOME=$fakehome CONTROL_PATH_LOG="$tmp/control-paths" SSH_DEST_LOG="$tmp/ssh-destinations" \
  THEGN_REMOTE_SSH="$tmp/ssh" THEGN_REMOTE_OS=unix THEGN_REMOTE_DIR=rt \
  just --justfile "$repo/justfile" macos-ondevice-remote "host=$host_literal" >"$tmp/out-wrapper" 2>&1
rc=$?
set -e
[ ! -e "$tmp/host-expanded" ] || fail "remote recipe expanded command substitution in its host"
grep -Fqx "$host_literal" "$tmp/ssh-destinations" || fail "remote recipe did not pass the host as one literal argument"

: >"$tmp/ssh-destinations"
set +e
FAKE_HOME=$fakehome CONTROL_PATH_LOG="$tmp/control-paths" SSH_DEST_LOG="$tmp/ssh-destinations" \
  THEGN_REMOTE_SSH="$tmp/ssh" THEGN_REMOTE_OS=unix THEGN_REMOTE_DIR=rt \
  just --justfile "$repo/justfile" macos-ondevice-remote 'host=-oProxyCommand=touch' >"$tmp/out-wrapper-option" 2>&1
rc=$?
set -e
[ "$rc" -eq 2 ] && [ ! -s "$tmp/ssh-destinations" ] ||
  fail "option-shaped host passed through the remote recipe"

# 3. THEGN_REMOTE_CLEAN=1 removes the whole remote dir, target/ included.
mkdir -p "$fakehome/rt/target"
THEGN_REMOTE_CLEAN=1 THEGN_REMOTE_CMD='exit 0' run >"$tmp/out3" 2>&1 || fail "clean run failed"
[ ! -e "$fakehome/rt" ] || fail "THEGN_REMOTE_CLEAN=1 left the remote dir"

# 4. an unsafe remote dir is refused before anything is shipped.
for bad_dir in 'a b;rm' / /Users ../outside a/../outside a/./b; do
  set +e
  FAKE_HOME=$fakehome THEGN_REMOTE_SSH="$tmp/ssh" THEGN_REMOTE_DIR="$bad_dir" THEGN_REMOTE_OS=unix \
    "$repo/scripts/test-remote.sh" fake >"$tmp/out4" 2>&1
  rc=$?
  set -e
  [ "$rc" -eq 2 ] || fail "unsafe THEGN_REMOTE_DIR '$bad_dir' was not refused (rc=$rc)"
done
for bad_fetch in ../x /etc/passwd 'a b'; do
  set +e
  FAKE_HOME=$fakehome THEGN_REMOTE_SSH="$tmp/ssh" THEGN_REMOTE_DIR=rt THEGN_REMOTE_FETCH="$bad_fetch" \
    THEGN_REMOTE_OS=unix "$repo/scripts/test-remote.sh" fake >"$tmp/out-fetch-bad" 2>&1
  rc=$?
  set -e
  [ "$rc" -eq 2 ] || fail "unsafe THEGN_REMOTE_FETCH '$bad_fetch' was not refused (rc=$rc)"
done

# 6. a successful gate can fetch a named file before remote src/ is cleaned.
THEGN_REMOTE_CMD='echo hi > fetched.txt' THEGN_REMOTE_FETCH=src/fetched.txt \
  THEGN_REMOTE_FETCH_DIR="$tmp/fetch" run >"$tmp/out-fetch" 2>&1 || fail "fetch run failed"
[ "$(cat "$tmp/fetch/fetched.txt")" = hi ] || fail "fetched file contents differ"

# The former predictable part name cannot redirect a transfer through a symlink.
mkdir -p "$tmp/fetch-part"
printf 'keep\n' >"$tmp/fetch-part/sentinel"
ln -s "$tmp/fetch-part/sentinel" "$tmp/fetch-part/.fetched.txt.part"
THEGN_REMOTE_CMD='echo replacement > fetched.txt' THEGN_REMOTE_FETCH=src/fetched.txt \
  THEGN_REMOTE_FETCH_DIR="$tmp/fetch-part" run >"$tmp/out-fetch-part" 2>&1 ||
  fail "fetch with a colliding part symlink failed"
[ "$(cat "$tmp/fetch-part/sentinel")" = keep ] || fail "part symlink target was overwritten"
[ "$(cat "$tmp/fetch-part/fetched.txt")" = replacement ] ||
  fail "fetch did not publish the requested destination"

THEGN_REMOTE_CMD='echo dash > --artifact' THEGN_REMOTE_FETCH=--artifact \
  THEGN_REMOTE_FETCH_DIR="$tmp/fetch-dash" run >"$tmp/out-fetch-dash" 2>&1 ||
  fail "leading-dash filename fetch failed"
[ "$(cat "$tmp/fetch-dash/--artifact")" = dash ] ||
  fail "leading-dash filename was not fetched literally"

# A symlink that escapes the remote root and a non-regular file are not fetchable.
for bad_artifact in symlink directory; do
  if [ "$bad_artifact" = symlink ]; then
    gate='mkdir -p src/mobile && ln -s /etc/passwd src/mobile/escape'
    path=src/mobile/escape
  else
    gate='mkdir -p src/mobile/directory'
    path=src/mobile/directory
  fi
  set +e
  THEGN_REMOTE_CMD="$gate" THEGN_REMOTE_FETCH="$path" \
    THEGN_REMOTE_FETCH_DIR="$tmp/fetch-$bad_artifact" run >"$tmp/out-$bad_artifact" 2>&1
  rc=$?
  set -e
  [ "$rc" -eq 1 ] || fail "$bad_artifact artifact fetch returned $rc"
  if [ "$bad_artifact" = directory ]; then
    grep -q 'fetch path is not a regular file' "$tmp/out-$bad_artifact" ||
      fail "non-regular artifact did not fail regular-file validation"
  fi
  [ ! -e "$tmp/fetch-$bad_artifact/$(basename -- "$path")" ] ||
    fail "$bad_artifact artifact was published"
done

# An existing destination directory must not turn the publish into a nested mv.
mkdir -p "$tmp/fetch-collision/fetched.txt"
set +e
THEGN_REMOTE_CMD='echo hi > fetched.txt' THEGN_REMOTE_FETCH=src/fetched.txt \
  THEGN_REMOTE_FETCH_DIR="$tmp/fetch-collision" run >"$tmp/out-collision" 2>&1
rc=$?
set -e
[ "$rc" -eq 1 ] || fail "destination directory collision returned $rc"
[ ! -e "$tmp/fetch-collision/fetched.txt/fetched.txt" ] ||
  fail "destination collision published inside the directory"

# 7. a failed gate preserves its status and does not fetch anything.
set +e
THEGN_REMOTE_CMD='exit 3' THEGN_REMOTE_FETCH=src/fetched.txt \
  THEGN_REMOTE_FETCH_DIR="$tmp/no-fetch" run >"$tmp/out-no-fetch" 2>&1
rc=$?
set -e
[ "$rc" -eq 3 ] || fail "failed gate returned $rc instead of 3"
[ ! -e "$tmp/no-fetch/fetched.txt" ] || fail "failed gate fetched a file"

# 5. destroy refuses unmarked state and protected roots without deleting them.
mkdir -p "$fakehome/unmarked-state"
set +e
THEGN_WINVM_DIR="$fakehome/unmarked-state" HOME="$fakehome" "$repo/scripts/windows-vm.sh" destroy >"$tmp/out5" 2>&1
rc=$?
set -e
[ "$rc" -ne 0 ] || fail "destroy accepted an unmarked state directory"
mkdir -p "$fakehome/marked-home"
touch "$fakehome/marked-home/windows-11.conf"
set +e
THEGN_WINVM_DIR="$fakehome/marked-home" HOME="$fakehome/marked-home" "$repo/scripts/windows-vm.sh" destroy >"$tmp/out6" 2>&1
rc=$?
set -e
[ "$rc" -ne 0 ] || fail "destroy accepted HOME even with a VM marker"
[ -f "$fakehome/marked-home/windows-11.conf" ] || fail "destroy removed the protected home marker"

echo "remote-runner-selftest: ok ($(grep -o '[0-9]* files' "$tmp/out1"))"
