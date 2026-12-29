#!/usr/bin/env bash
# Ship this worktree and run one mobile tooling step on a unix ssh host.
set -euo pipefail

usage() {
  echo "usage: scripts/mobile-remote.sh [host=<ssh-host>] step=<step> [args...]" >&2
  exit 2
}

repo=$(git rev-parse --show-toplevel)
host=""
step=""
step_args=()
step_arg_count=0
for arg in "$@"; do
  case "$arg" in
  host=*) host=${arg#host=} ;;
  step=*) step=${arg#step=} ;;
  *)
    step_args+=("$arg")
    step_arg_count=$((step_arg_count + 1))
    ;;
  esac
done
host=${host:-${THEGN_MOBILE_HOST:-}}
[ -n "$host" ] && [ -n "$step" ] || usage
case "$host" in
-*)
  echo "mobile-remote: host must be an SSH destination, not an option: '$host'" >&2; exit 2
  ;;
esac

case "$step" in
'' | *[!a-z0-9-]*)
  echo "mobile-remote: step must contain only [a-z0-9-], got '$step'" >&2
  exit 2
  ;;
esac

validate_path() {
  local value=$1 part
  case "$value" in
  '' | *[!A-Za-z0-9._/-]*) return 1 ;;
  /*) return 1 ;;
  esac
  IFS=/ read -r -a parts <<<"$value"
  for part in "${parts[@]}"; do
    case "$part" in . | ..) return 1 ;; esac
  done
}

args=""
if [ "$step_arg_count" -gt 0 ]; then
  for arg in "${step_args[@]}"; do
    if ! validate_path "$arg"; then
      echo "mobile-remote: step arguments must be relative paths with characters [A-Za-z0-9._/-], got '$arg'" >&2
      exit 2
    fi
    args+=" $arg"
  done
fi
export THEGN_REMOTE_CMD="nix develop .#mobile --command bash mobile/tools/step.sh $step$args"
export THEGN_REMOTE_OS=${THEGN_REMOTE_OS:-unix}
if [ -n "${THEGN_MOBILE_FETCH:-}" ]; then
  export THEGN_REMOTE_FETCH=$THEGN_MOBILE_FETCH
  export THEGN_REMOTE_FETCH_DIR=${THEGN_REMOTE_FETCH_DIR:-$repo/target/mobile}
fi

exec "$repo/scripts/test-remote.sh" "$host"
