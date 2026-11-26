#!/usr/bin/env bash
# Run the native thegn GUI by hand, on a machine with a display. Not a test and
# not run by CI: it opens a window. The OWNER runs it.
#
#   test/gui/run-local.sh demo                    fake worktrees + scripted output, no daemon
#   test/gui/run-local.sh local [-- gui args]     the daemon on THIS machine (its control socket)
#   test/gui/run-local.sh remote HOST [SOCKET]    the daemon on HOST, over an ssh socket forward
#
# Which binary runs, first match wins:
#   $THEGN_GUI                 an explicit path (e.g. a store path copied from the build box)
#   `thegn-gui` on PATH        a `nix profile install`ed / home-manager-installed one
#   `nix run .#thegn-gui`      from this checkout. NOTE: this COMPILES locally if the
#                              package is not already in your store or a binary cache.
#                              Pull the box's build instead (see gui/README.md,
#                              "Install / run on NixOS") and set THEGN_GUI or install it.
#
# Environment worth knowing (all optional):
#   RUST_LOG=info              logs the chosen GPU adapter and backend (set below)
#   WGPU_BACKEND=vulkan|gl     force a backend
#   THEGN_GUI_STATS=1          frame-time summary every 240 frames
#   THEGN_GUI_ALLOW_SOFTWARE=1 allow a software rasteriser (lavapipe) if there is no GPU
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
export RUST_LOG="${RUST_LOG:-info}"

gui() {
  if [ -n "${THEGN_GUI:-}" ]; then
    exec "$THEGN_GUI" "$@"
  elif command -v thegn-gui >/dev/null 2>&1; then
    exec thegn-gui "$@"
  else
    cd "$root"
    exec nix run .#thegn-gui -- "$@"
  fi
}

usage() {
  sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'
  exit 2
}

mode="${1:-}"
[ -n "$mode" ] || usage
shift

case "$mode" in
demo)
  # No daemon, no sockets: proves the window, the GPU path, fonts and input.
  gui --demo "$@"
  ;;
local)
  # Connects to the control socket of the thegn running on this machine:
  # $THEGN_CONTROL_SOCKET, else the single $XDG_RUNTIME_DIR/thegn/*/daemon.sock.
  # Sessions you did not open from the GUI attach read-only (observer);
  # Ctrl+Shift+I makes one interactive. Pass `--socket PATH` after `--` when
  # several instances run.
  [ "${1:-}" = "--" ] && shift
  gui "$@"
  ;;
remote)
  # The native client speaks to a unix socket only (`thegn serve`'s HTTP/WebSocket
  # endpoint is what the BROWSER client uses; see gui/README.md, "Browser"). To
  # reach a daemon on another machine, forward its socket with ssh. OpenSSH
  # forwards unix sockets natively, and the peer is your own ssh process, so the
  # client's "socket owned by you" trust check passes.
  host="${1:?usage: run-local.sh remote HOST [REMOTE_SOCKET]}"
  shift
  remote_sock="${1:-}"
  [ -z "$remote_sock" ] || shift
  if [ -z "$remote_sock" ]; then
    # The only daemon.sock under the remote user's runtime dir.
    # shellcheck disable=SC2016  # expanded on the remote side
    remote_sock="$(ssh "$host" 'ls "${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"/thegn/*/daemon.sock' | head -n 2)"
    if [ "$(printf '%s\n' "$remote_sock" | wc -l)" -ne 1 ] || [ -z "$remote_sock" ]; then
      echo "run-local.sh: need exactly one remote daemon socket, got:" >&2
      printf '  %s\n' "$remote_sock" >&2
      echo "pass it explicitly: run-local.sh remote $host /run/user/1000/thegn/<scope>/daemon.sock" >&2
      exit 1
    fi
  fi
  dir="$(mktemp -d "${XDG_RUNTIME_DIR:-/tmp}/thegn-fwd.XXXXXX")"
  chmod 700 "$dir"
  local_sock="$dir/daemon.sock"
  ssh -N -o ExitOnForwardFailure=yes -o StreamLocalBindUnlink=yes \
    -L "$local_sock:$remote_sock" "$host" &
  ssh_pid=$!
  trap 'kill "$ssh_pid" 2>/dev/null || true; rm -rf "$dir"' EXIT
  for _ in $(seq 1 50); do
    [ -S "$local_sock" ] && break
    sleep 0.1
  done
  [ -S "$local_sock" ] || {
    echo "run-local.sh: ssh did not create $local_sock" >&2
    exit 1
  }
  # No `exec`: the trap above must run when the window closes.
  (gui --forwarded-socket "$local_sock" "$@")
  ;;
*)
  usage
  ;;
esac
