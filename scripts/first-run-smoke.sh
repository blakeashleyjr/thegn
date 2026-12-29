#!/usr/bin/env bash
# First-run release smoke: start with no user config, Git identity, network or
# tools; show onboarding, quit normally, and constrain all application writes.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=test/lib/pty.sh disable=SC1091
source "$HERE/test/lib/pty.sh"

TG="${1:?usage: first-run-smoke.sh /path/to/thegn}"
TG="$(cd "$(dirname "$TG")" && pwd)/$(basename "$TG")"
[[ $TG == /* ]] || {
  echo "cannot resolve an absolute path for the binary (unreadable working directory?): $TG" >&2; exit 1
}
[[ -x $TG ]] || {
  echo "not executable: $TG" >&2; exit 1
}
command -v script >/dev/null 2>&1 || {
  echo "first-run smoke requires script(1)" >&2; exit 1
}
TIMEOUT="$(pty_timeout_bin)"
[[ -n $TIMEOUT ]] || {
  echo "first-run smoke requires timeout(1) or gtimeout(1)" >&2; exit 1
}

# Keep this path short: macOS daemon socket fallback uses TMPDIR when XDG
# runtime directories are absent from the caller's environment.
ROOT_BASE="${THEGN_FIRST_RUN_ROOT:-/tmp}"
# Resolve symlinks (macOS /tmp is /private/tmp): sandbox-exec matches real paths.
ROOT="$(cd "$(mktemp -d "$ROOT_BASE/tg-XXXXXX")" && pwd -P)"
cleanup() {
  local rc=$?
  rm -rf "$ROOT" 2>/dev/null || true; exit "$rc"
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
if [[ $(uname -s) == Linux ]]; then
  [[ -n ${THEGN_FIRST_RUN_ROOT:-} ]] || {
    echo "Linux first-run smoke requires its read-only release container" >&2; exit 1
  }
  chmod 755 "$ROOT_BASE" "$ROOT"
  chown -R nobody:nogroup "$HOME" "$CONFIG" "$STATE" "$CACHE" "$DATA" "$RUNTIME"
  chmod 500 "$HOME" "$EMPTY_PATH"
  chmod 700 "$CONFIG" "$STATE" "$CACHE" "$DATA" "$RUNTIME"
fi

# PID comparison avoids executable-name assumptions (Darwin may show argv[0]
# as an absolute path). Omit the short-lived snapshot pipeline itself. On the
# native release runner, every other new PID owned by the user thegn runs as
# during the bounded smoke window is treated as run-owned, including
# re-parented descendants. Other users' processes are the runner's own daemons.
# On macOS, take the uid in ps's own format from this shell: nobody is uid -2,
# which `id -u` prints as 4294967294 but ps prints as -2, so comparing the two
# matched no process and hid every leak.
if [[ $(uname -s) == Linux ]]; then RUN_UID="$(id -u nobody)"; else RUN_UID="$(ps -o uid= -p $$ | tr -d ' ')"; fi
snapshot_processes() {
  ps -axo pid=,uid=,comm= | awk -v uid="$RUN_UID" '{ name=$3; sub(".*/", "", name); if ($2 == uid && name != "ps" && name != "awk" && name != "sort") print $1 }' | LC_ALL=C sort -n
}
snapshot_processes >"$ROOT/processes-before"

# Discard inherited config, Git identity, network proxies and test seams. The
# application gets an empty PATH, so git, ssh and agent tools are unavailable.
for var in "${!THEGN_@}"; do unset "$var"; done
unset GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL
unset GIT_CONFIG GIT_CONFIG_PARAMETERS GIT_TEMPLATE_DIR
unset HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY http_proxy https_proxy all_proxy no_proxy
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_COUNT=0
for var in "${!GIT_CONFIG_KEY_@}" "${!GIT_CONFIG_VALUE_@}"; do unset "$var"; done
export HOME XDG_CONFIG_HOME="$CONFIG" XDG_STATE_HOME="$STATE"
export XDG_CACHE_HOME="$CACHE" XDG_DATA_HOME="$DATA" XDG_RUNTIME_DIR="$RUNTIME"
export TMPDIR="$RUNTIME"

printf -v CMD \
  'cd %q; export HOME=%q XDG_CONFIG_HOME=%q XDG_STATE_HOME=%q XDG_CACHE_HOME=%q XDG_DATA_HOME=%q XDG_RUNTIME_DIR=%q TMPDIR=%q PATH=%q GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_COUNT=0; exec %q' \
  "$ROOT" "$HOME" "$CONFIG" "$STATE" "$CACHE" "$DATA" "$RUNTIME" "$RUNTIME" "$EMPTY_PATH" "$TG"

if [[ $(uname -s) == Darwin ]]; then
  command -v sandbox-exec >/dev/null 2>&1 || {
    echo "first-run smoke requires sandbox-exec on macOS" >&2; exit 1
  }
  PROFILE="$ROOT/first-run.sb"
  cat >"$PROFILE" <<EOF
(version 1)
(import "system.sb")
(deny default)
(allow process*)
(allow file-read*)
(allow file-write* (subpath "$CONFIG") (subpath "$STATE") (subpath "$CACHE") (subpath "$DATA") (subpath "$RUNTIME"))
(allow file-write* file-ioctl (regex #"^/dev/tty"))
(deny network*)
EOF
  printf -v CMD 'stty cols 100 rows 30; sandbox-exec -f %q /usr/bin/env -i PATH=%q HOME=%q XDG_CONFIG_HOME=%q XDG_STATE_HOME=%q XDG_CACHE_HOME=%q XDG_DATA_HOME=%q XDG_RUNTIME_DIR=%q TMPDIR=%q GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_COUNT=0 /bin/bash -c %q' \
    "$PROFILE" "$EMPTY_PATH" "$HOME" "$CONFIG" "$STATE" "$CACHE" "$DATA" "$RUNTIME" "$RUNTIME" "$CMD"
elif [[ $(uname -s) == Linux ]]; then
  printf -v CMD 'stty cols 100 rows 30; setpriv --reuid=nobody --regid=nogroup --clear-groups /bin/bash -c %q' "$CMD"
else
  echo "first-run smoke supports Linux and macOS" >&2
  exit 1
fi

echo "first-run release smoke: $TG"
if ! "$TIMEOUT" 30s bash -c 'source "$0"; pty_run_welcome_quit_to "$1" "$2"' \
  "$HERE/test/lib/pty.sh" "$LOG" "$CMD" >/dev/null </dev/null; then
  echo "first-run smoke: binary failed, timed out, or did not complete the quit flow" >&2
  tail -80 "$LOG" >&2 || true
  exit 1
fi

if ! pty_welcome_visible "$LOG"; then
  echo "first-run smoke: clean launch did not show onboarding" >&2
  tail -80 "$LOG" >&2 || true
  exit 1
fi
if ! grep -Fq '__FIRST_RUN_CHILD_EXIT:0' "$LOG"; then
  echo "first-run smoke: PTY wrapper did not record a successful child exit" >&2
  tail -80 "$LOG" >&2 || true
  exit 1
fi
if grep -Eiq 'panicked at|thread .* panicked|fatal runtime error' "$LOG"; then
  echo "first-run smoke: binary produced panic text" >&2
  tail -80 "$LOG" >&2 || true
  exit 1
fi

WRITE_FAILURE=0

# Check surviving PIDs, regardless of command name or current PPID. Preserve
# failure evidence, then reap survivors so a failed smoke cannot leak jobs.
snapshot_processes >"$ROOT/processes-after"
comm -13 "$ROOT/processes-before" "$ROOT/processes-after" >"$ROOT/processes-leaked"
if [[ -s $ROOT/processes-leaked ]]; then
  echo "first-run smoke: run-owned processes survived quit (PIDs follow):" >&2
  while read -r pid; do ps -o pid=,ppid=,command= -p "$pid" >&2 || echo "$pid (exited)" >&2; done <"$ROOT/processes-leaked"
  while read -r pid; do kill -TERM "$pid" 2>/dev/null || true; done <"$ROOT/processes-leaked"
  sleep 0.2
  while read -r pid; do kill -KILL "$pid" 2>/dev/null || true; done <"$ROOT/processes-leaked"
  while read -r pid; do wait "$pid" 2>/dev/null || true; done <"$ROOT/processes-leaked"
  exit 1
fi

# On Linux the container root is read-only; on macOS sandbox-exec denies writes
# outside XDG roots. Also inspect the complete writable fixture tree so writes
# into its non-XDG children (including nested paths) fail the smoke.
while IFS= read -r path; do
  case "$path" in
  "$HOME" | "$CONFIG" | "$CONFIG"/* | "$STATE" | "$STATE"/* | "$CACHE" | "$CACHE"/* | "$DATA" | "$DATA"/* | "$RUNTIME" | "$RUNTIME"/* | "$EMPTY_PATH" | "$LOG" | "$ROOT/processes-before" | "$ROOT/processes-after" | "$ROOT/processes-leaked" | "$ROOT/first-run.sb") ;;
  *)
    echo "first-run smoke: unexpected fixture-root write: $path" >&2
    WRITE_FAILURE=1
    ;;
  esac
done < <(find "$ROOT" -mindepth 1 -print)
if ((WRITE_FAILURE)); then exit 1; fi

echo "first-run release smoke passed"
