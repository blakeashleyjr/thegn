#!/usr/bin/env bash
# Stop a web-client demo that serve-demo.sh could not clean up after (SIGKILL,
# or a process-group kill that left the daemon, which detaches into its own
# session, and the static server running).
#
#   test/native-client-demo/stop-demo.sh [STATE_DIR]
#
# STATE_DIR defaults to the one serve-demo.sh recorded for this user. It stops
# the daemon gracefully with the demo's own XDG_* environment, kills the
# recorded pids only if they still look like what was started (a recycled pid
# is left alone), and deletes the state directory. Safe to run twice.
set -euo pipefail

pointer="${XDG_RUNTIME_DIR:-/tmp}/thegn-webdemo-$(id -u).root"
root="${1:-}"
if [ -z "$root" ]; then
  [ -f "$pointer" ] || {
    echo "stop-demo: no recorded demo ($pointer); pass the state dir" >&2
    exit 0
  }
  root="$(cat "$pointer")"
fi
# Only ever delete a directory this tooling created.
case "$root" in
/tmp/thegn-webdemo.*) ;;
*)
  echo "stop-demo: refusing $root (not a /tmp/thegn-webdemo.* directory)" >&2
  exit 1
  ;;
esac
[ -d "$root" ] || {
  echo "stop-demo: $root is already gone"
  rm -f "$pointer"
  exit 0
}

# The state file is data, not shell: read only the keys we know.
envval() { sed -n "s/^$1=//p" "$root/stop.env" 2>/dev/null | head -n 1 || true; }
thegn="$(envval THEGN)"
if [ -n "$thegn" ] && [ -x "$thegn" ]; then
  XDG_STATE_HOME="$(envval XDG_STATE_HOME)" XDG_RUNTIME_DIR="$(envval XDG_RUNTIME_DIR)" \
    XDG_CONFIG_HOME="$(envval XDG_CONFIG_HOME)" XDG_DATA_HOME="$(envval XDG_DATA_HOME)" \
    XDG_CACHE_HOME="$(envval XDG_CACHE_HOME)" "$thegn" daemon stop >/dev/null 2>&1 || true
fi

# Does <pid> still run what <role> started?
still_ours() {
  local pid="$1" role="$2" cmd
  [ -r "/proc/$pid/cmdline" ] || return 1
  cmd="$(tr '\0' ' ' <"/proc/$pid/cmdline")"
  case "$role" in
  serve) [[ $cmd == *" serve "* ]] ;;
  static) [[ $cmd == *"http.server"* ]] ;;
  *) return 1 ;;
  esac
}
if [ -f "$root/pids" ]; then
  while read -r role pid; do
    [ -n "${pid:-}" ] || continue
    if still_ours "$pid" "$role"; then
      echo "stop-demo: stopping $role ($pid)"
      kill "$pid" 2>/dev/null || true
    fi
  done <"$root/pids"
fi

rm -rf "$root"
rm -f "$pointer"
echo "stop-demo: removed $root"
