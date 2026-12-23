#!/bin/sh
# thegn-debug: run this checkout's DEBUG build with throwaway state, config and
# app home under target/thegn-debug. Never touches an installed instance: a
# debug build refuses their state roots, and `thegn` on PATH stays stable.
set -eu

if [ -n "${THEGN_DEBUG_BIN:-}" ]; then
  bin=$THEGN_DEBUG_BIN
else
  checkout=$(git rev-parse --show-toplevel 2>/dev/null || pwd -P)
  bin="${CARGO_TARGET_DIR:-$checkout/target}/debug/thegn"
fi
if [ ! -x "$bin" ]; then
  echo "thegn-debug: $bin is missing; build it with 'just build'" >&2
  exit 1
fi
root="$(cd "$(dirname "$bin")/.." && pwd -P)/thegn-debug"
mkdir -p "$root/state" "$root/config" "$root/home"

# Scrub the calling pane's identity, as scripts/devel-launch.sh does.
unset THEGN_SESSION_ID THEGN_CONTROL_SOCKET THEGN_CONTROL_ADDR THEGN_CONTROL_TOKEN \
  THEGN_WORKTREE THEGN_BRANCH THEGN_WORKSPACE THEGN_REPO_ROOT \
  THEGN_SANDBOX THEGN_SANDBOX_NETWORK THEGN_SANDBOX_ENABLED THEGN_FORKED_FROM THEGN_FORK_SCROLLBACK \
  THEGN_ROUTE_TOKEN THEGN_ROUTE_ORIGIN THEGN_PROMPT THEGN_EVENT THEGN_BIN THEGN_DEVEL_BIN \
  THEGN_PROFILE THEGN_DEFAULT_STATE_HOME THEGN_INSTANCE_SELECTED THEGN_CHANNEL XDG_CONFIG_HOME
export XDG_STATE_HOME="$root/state" THEGN_CONFIG_DIR="$root/config" THEGN_DIR="$root/home" THEGN_NO_MIGRATE=1
exec "$bin" "$@"
