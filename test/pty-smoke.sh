#!/usr/bin/env bash
# test/pty-smoke.sh — launch the interactive compositor inside a real PTY and
# require it to reach the first diff-flushed frame without panicking. This covers
# the termwiz/openpty path that ordinary non-PTY CLI smoke tests cannot touch.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=test/lib/pty.sh disable=SC1091
source "$HERE/lib/pty.sh"
# shellcheck source=test/lib/podman_pause.sh disable=SC1091
source "$HERE/lib/podman_pause.sh"

TG="${1:-${CARGO_TARGET_DIR:-$(cd -P "$HERE/.." && pwd -P)/target}/debug/thegn}"
TG="$(cd -P "$(dirname "$TG")" && pwd -P)/$(basename "$TG")"
[[ -x $TG ]] || {
  echo "not executable: $TG (run: cargo build)" >&2
  exit 1
}

command -v script >/dev/null 2>&1 || {
  echo "skip PTY smoke: script(1) not found"
  exit 0
}
# GNU coreutils on Linux, `gtimeout` where Homebrew/nix coreutils is installed;
# stock macOS has neither, and a hung compositor must not hang the suite.
TIMEOUT="$(pty_timeout_bin)"
[[ -n $TIMEOUT ]] || {
  echo "skip PTY smoke: no timeout(1)/gtimeout(1) — install coreutils"
  exit 0
}

TMP="$(mktemp -d)"
# Best-effort teardown preserving the real exit status — see the same guard in
# test/smoke.sh: a container backend can leave storage under $TMP that this
# user cannot unlink, and cleanup must never decide the verdict.
cleanup() {
  local rc=$?
  local run_dir
  # Reap before removal so an interrupted run also leaves no podman pause.
  for run_dir in "$TMP"/*/run; do
    [[ -d $run_dir ]] && podman_pause_reap "$run_dir"
  done
  rm -rf "$TMP" 2>/dev/null || true
  exit "$rc"
}
trap cleanup EXIT

# A live thegn exports config overlays, including database migration authority.
# This fixture owns its state and must not inherit another executable's policy.
for var in "${!THEGN_@}"; do
  unset "$var"
done
# THE-870: with the default (enabled, auto) sandbox the startup orphan GC
# probes `podman version`, which leaves a rootless `pause` process per private
# XDG_RUNTIME_DIR. This harness never needs a container runtime.
export THEGN_SANDBOX_BACKEND=none

fail=0
ok() { printf '  \033[32mok\033[0m   %s\n' "$1"; }
bad() {
  printf '  \033[31mFAIL\033[0m %s\n' "$1"
  fail=1
}

run_case() {
  local name="$1" cols="$2" rows="$3"
  local root="$TMP/$name"
  local home="$root/home"
  local config="$root/config"
  local state="$root/state"
  local runtime="$root/run"
  local log="$root/typescript"
  mkdir -p "$home" "$config" "$state" "$runtime"
  chmod 700 "$runtime"

  local cmd
  printf -v cmd \
    'stty cols %q rows %q; env HOME=%q XDG_CONFIG_HOME=%q XDG_STATE_HOME=%q XDG_RUNTIME_DIR=%q THEGN_BENCH_FIRST_FRAME_EXIT=1 %q' \
    "$cols" "$rows" "$home" "$config" "$state" "$runtime" "$TG"

  # `script`'s CLI differs between util-linux and BSD — see test/lib/pty.sh.
  # Single quotes are deliberate: $0/$1/$2 are the INNER bash's positionals,
  # bound by the three arguments below, not this shell's.
  # shellcheck disable=SC2016
  if "$TIMEOUT" 20s bash -c 'source "$0"; pty_run_to "$1" "$2"' \
    "$HERE/lib/pty.sh" "$log" "$cmd" >/dev/null </dev/null; then
    if grep -Eiq 'panicked at|thread .* panicked|fatal runtime error' "$log"; then
      bad "PTY launch $name (${cols}x${rows}) produced panic text"
      tail -80 "$log" || true
    else
      ok "PTY launch reaches first frame: $name (${cols}x${rows})"
    fi
  else
    bad "PTY launch exits non-zero or times out: $name (${cols}x${rows})"
    tail -80 "$log" || true
  fi

  # THE-870: a launch must not leave a podman pause process behind.
  local leaked
  leaked="$(podman_pause_pids_for "$runtime" | wc -l)"
  leaked="${leaked//[[:space:]]/}"
  if [[ $leaked -ne 0 ]]; then
    bad "PTY launch $name leaked $leaked podman pause process(es)"
  fi
  podman_pause_reap "$runtime"
}

echo "thegn PTY smoke test"
run_case normal 100 30
run_case short 40 8
"$HERE/pty-sidebar-batches.sh" "$TG"

echo
if [[ $fail -eq 0 ]]; then
  printf '\033[32mall PTY smoke checks passed\033[0m\n'
else
  printf '\033[31mPTY smoke test FAILED\033[0m\n'
  exit 1
fi
