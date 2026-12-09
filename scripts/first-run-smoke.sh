#!/usr/bin/env bash
# First-run release smoke: start with no user config or Git identity, show the
# welcome tour, dismiss it, and prove HOME and the process table are clean.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=test/lib/pty.sh disable=SC1091
source "$HERE/test/lib/pty.sh"

TG="${1:?usage: first-run-smoke.sh /path/to/thegn}"
TG="$(cd "$(dirname "$TG")" && pwd)/$(basename "$TG")"
[[ -x $TG ]] || {
  echo "not executable: $TG" >&2
  exit 1
}
command -v script >/dev/null 2>&1 || {
  echo "first-run smoke requires script(1)" >&2
  exit 1
}
TIMEOUT="$(pty_timeout_bin)"
[[ -n $TIMEOUT ]] || {
  echo "first-run smoke requires timeout(1) or gtimeout(1)" >&2
  exit 1
}

ROOT="$(mktemp -d)"
cleanup() {
  local rc=$?
  rm -rf "$ROOT" 2>/dev/null || true
  exit "$rc"
}
trap cleanup EXIT

HOME="$ROOT/home"
CONFIG="$ROOT/xdg-config"
STATE="$ROOT/xdg-state"
CACHE="$ROOT/xdg-cache"
DATA="$ROOT/xdg-data"
RUNTIME="$ROOT/xdg-runtime"
EMPTY_PATH="$ROOT/empty-path"
LOG="$ROOT/terminal.log"
mkdir -p "$HOME" "$CONFIG" "$STATE" "$CACHE" "$DATA" "$RUNTIME" "$EMPTY_PATH"
chmod 700 "$RUNTIME"

find "$HOME" -mindepth 1 -print | LC_ALL=C sort >"$ROOT/home-before"
binary_name="$(basename "$TG")"
ps -axo pid=,comm= | awk -v name="$binary_name" '$2 == name { print }' >"$ROOT/processes-before"

# Discard inherited config, Git identity, network proxy and thegn test seams.
# The launched binary sees an empty PATH, so git, gh, ssh and agent tools are
# all unavailable. The Linux release gate additionally runs this in a network
# isolated container.
for var in "${!THEGN_@}"; do
  unset "$var"
done
unset GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL
unset GIT_CONFIG GIT_CONFIG_PARAMETERS GIT_TEMPLATE_DIR
unset HTTP_PROXY HTTPS_PROXY ALL_PROXY http_proxy https_proxy all_proxy
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_COUNT=0
for var in "${!GIT_CONFIG_KEY_@}" "${!GIT_CONFIG_VALUE_@}"; do
  unset "$var"
done
export HOME XDG_CONFIG_HOME="$CONFIG" XDG_STATE_HOME="$STATE"
export XDG_CACHE_HOME="$CACHE" XDG_DATA_HOME="$DATA" XDG_RUNTIME_DIR="$RUNTIME"
export THEGN_SANDBOX_BACKEND=none

printf -v CMD \
  'stty cols 100 rows 30; cd %q; export HOME=%q XDG_CONFIG_HOME=%q XDG_STATE_HOME=%q XDG_CACHE_HOME=%q XDG_DATA_HOME=%q XDG_RUNTIME_DIR=%q PATH=%q THEGN_SANDBOX_BACKEND=none GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_COUNT=0; exec %q' \
  "$ROOT" "$HOME" "$CONFIG" "$STATE" "$CACHE" "$DATA" "$RUNTIME" "$EMPTY_PATH" "$TG"

echo "first-run release smoke: $TG"
if ! "$TIMEOUT" 20s bash -c 'source "$0"; input=$(printf '\''\033'\''); pty_run_input_to "$1" "$2" "$input"' \
  "$HERE/test/lib/pty.sh" "$LOG" "$CMD" >/dev/null </dev/null; then
  echo "first-run smoke: binary failed, timed out, or did not quit after Escape" >&2
  tail -80 "$LOG" >&2 || true
  exit 1
fi

if ! grep -Fq 'thegn welcome tour' "$LOG"; then
  echo "first-run smoke: clean launch did not show onboarding" >&2
  tail -80 "$LOG" >&2 || true
  exit 1
fi
if grep -Eiq 'panicked at|thread .* panicked|fatal runtime error' "$LOG"; then
  echo "first-run smoke: binary produced panic text" >&2
  tail -80 "$LOG" >&2 || true
  exit 1
fi

find "$HOME" -mindepth 1 -print | LC_ALL=C sort >"$ROOT/home-after"
if ! diff -u "$ROOT/home-before" "$ROOT/home-after"; then
  echo "first-run smoke: writes escaped the XDG directories into HOME" >&2
  exit 1
fi

ps -axo pid=,comm= | awk -v name="$binary_name" '$2 == name { print }' >"$ROOT/processes-after"
if ! diff -u "$ROOT/processes-before" "$ROOT/processes-after"; then
  echo "first-run smoke: process list changed; release binary survived quit" >&2
  exit 1
fi

for path in "$ROOT"/* "$ROOT"/.[!.]* "$ROOT"/..?*; do
  [[ -e $path || -L $path ]] && basename "$path"
done | LC_ALL=C sort >"$ROOT/root-after"
if ! diff -u <(printf '%s\n' empty-path home home-after home-before processes-after processes-before root-after terminal.log xdg-cache xdg-config xdg-data xdg-runtime xdg-state | LC_ALL=C sort) "$ROOT/root-after"; then
  echo "first-run smoke: wrote outside HOME and the isolated XDG directories" >&2
  exit 1
fi

echo "first-run release smoke passed"
