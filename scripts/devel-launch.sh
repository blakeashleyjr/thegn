#!/bin/sh
set -eu
# Dev panes find the dev `thegn` first on PATH (login shells that reset PATH still need $THEGN_BIN; `thegn doctor` names a mismatch).

checkout=$(cd "$(dirname "$0")/.." && pwd -P)
home=$(getent passwd "$(id -u)" 2>/dev/null | cut -d: -f6 || true)
[ -n "$home" ] || home="$HOME"

layout="$checkout/instance-layout.txt"
layout_path() { awk -F= -v key="$1" '$1 == key {print $2; exit}' "$layout"; }
root="$home/$(layout_path dev_root)"
state="$home/$(layout_path dev_state)"
run="$root/run"
cfg="$home/$(layout_path dev_config)"
bin="${THEGN_DEVEL_BIN:-$home/$(layout_path dev_binary)}"
bindir=$(dirname "$bin")
pane_vars="THEGN_SESSION_ID THEGN_CONTROL_SOCKET THEGN_WORKTREE THEGN_BRANCH THEGN_WORKSPACE THEGN_REPO_ROOT THEGN_SANDBOX THEGN_SANDBOX_NETWORK THEGN_SANDBOX_ENABLED THEGN_FORKED_FROM THEGN_FORK_SCROLLBACK THEGN_ROUTE_TOKEN THEGN_ROUTE_ORIGIN THEGN_PROMPT THEGN_EVENT THEGN_BIN"

dev_path() { # the dev binary's dir first on PATH, once
  case ":${PATH:-}:" in
  ":$bindir:"*) printf '%s' "${PATH:-}" ;;
  *) printf '%s' "$bindir${PATH:+:$PATH}" ;;
  esac
}

host_session_env() {
  real_run=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
  [ "$real_run" = "$run" ] && real_run="/run/user/$(id -u)"

  _devel_wayland_rewritten=
  _devel_dbus_rewritten=
  if [ -n "${WAYLAND_DISPLAY:-}" ] && [ "${WAYLAND_DISPLAY#/}" = "$WAYLAND_DISPLAY" ]; then
    WAYLAND_DISPLAY="$real_run/$WAYLAND_DISPLAY"
    export WAYLAND_DISPLAY
    _devel_wayland_rewritten=1
  fi
  if [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ] && [ -S "$real_run/bus" ]; then
    DBUS_SESSION_BUS_ADDRESS="unix:path=$real_run/bus"
    export DBUS_SESSION_BUS_ADDRESS
    _devel_dbus_rewritten=1
  fi
}

print_env() {
  host_session_env
  printf 'unset %s\n' "$pane_vars"
  printf "export %s='%s'\n" XDG_STATE_HOME "$state"
  printf "export %s='%s'\n" XDG_RUNTIME_DIR "$real_run"
  printf "export %s='%s'\n" THEGN_DIR "$root/home"
  printf "export %s='%s'\n" THEGN_CONFIG_DIR "$cfg"
  printf "export %s='%s'\n" THEGN_NO_MIGRATE 1
  printf "export %s='%s'\n" THEGN_CHANNEL dev
  printf "export %s='%s'\n" PATH "$(dev_path)"
  # THEGN_BIN is for scripts (the dev binary's absolute path); thegn itself does not read it.
  printf "export %s='%s'\n" THEGN_BIN "$bin"
  if [ -n "$_devel_wayland_rewritten" ]; then
    printf "export %s='%s'\n" WAYLAND_DISPLAY "$WAYLAND_DISPLAY"
  fi
  if [ -n "$_devel_dbus_rewritten" ]; then
    printf "export %s='%s'\n" DBUS_SESSION_BUS_ADDRESS "$DBUS_SESSION_BUS_ADDRESS"
  fi
}

desktop_entry() {
  case "$checkout" in
  *[!A-Za-z0-9/._-]*)
    echo "devel-launch: checkout path contains characters that cannot be represented in a desktop Exec line: $checkout" >&2
    exit 2
    ;;
  esac
  printf '%s\n' \
    '[Desktop Entry]' \
    'Type=Application' \
    'Version=1.0' \
    'Name=thegn (dev)' \
    'GenericName=Git Worktree IDE (dev build)' \
    "Comment=thegn dev instance built from $checkout" \
    "Exec=$checkout/scripts/devel-launch.sh --standalone" \
    "TryExec=$checkout/scripts/devel-launch.sh" \
    'Terminal=false' \
    'Icon=thegn' \
    'Categories=Development;' \
    'StartupWMClass=thegn-dev' \
    'X-Thegn-Dev=true'
  echo '# save with: just devel-desktop > ~/.local/share/applications/thegn-dev.desktop' >&2
}

standalone() {
  if ! command -v alacritty >/dev/null 2>&1; then
    echo "devel-launch: alacritty not found; run 'just devel' in a terminal instead" >&2
    exit 127
  fi
  exec alacritty \
    --class thegn-dev \
    --title "thegn (dev)" \
    --config-file "$checkout/config/alacritty.toml" \
    -e "$checkout/scripts/devel-launch.sh"
}

check_launch() {
  if [ ! -x "$bin" ]; then
    echo "devel-launch: $bin is missing; build it with 'just live' (release) or 'just devel' (debug)" >&2
    exit 1
  fi
  seed_config
}

# The dev instance reads the shared ~/.config/thegn/config.toml and layers
# $cfg/overlay.toml (instance keys only) over it. An old full dev config.toml is
# migrated once: it is kept as config.toml.pre-overlay and only its top-level
# worktrees_dir is carried into the overlay.
write_overlay() {
  tmp="$cfg/.overlay.toml.seed"
  {
    printf '# DEV instance overlay, written %s by scripts/devel-launch.sh.\n' "$(date -u +%Y-%m-%d)"
    printf '# Instance keys only; everything else comes from the shared %s.\n' "$home/.config/thegn/config.toml"
    printf '\n[serve]\nbind = "127.0.0.1:5381"\n\n[model_proxy]\nlisten = "127.0.0.1:8384"\n'
    if [ -n "$carried" ]; then printf '\n%s\n' "$carried"; fi
  } >"$tmp" || {
    rm -f "$tmp"
    exit 1
  }
  chmod 600 "$tmp" && mv -f "$tmp" "$cfg/overlay.toml"
}

seed_config() {
  [ -f "$cfg/overlay.toml" ] && return 0
  if ! mkdir -p -m 700 "$cfg" 2>/dev/null; then
    echo "devel-launch: cannot create $cfg" >&2
    exit 1
  fi
  carried=
  old="$cfg/config.toml"
  if [ -f "$old" ]; then
    # a top-level worktrees_dir (before the first table header) is an instance key
    carried=$(awk '/^[ \t]*\[/ {exit} /^[ \t]*worktrees_dir[ \t]*=/ {print}' "$old")
    mv -f "$old" "$cfg/config.toml.pre-overlay"
    echo "devel-launch: migrated $old to an overlay; the old file is kept as $cfg/config.toml.pre-overlay" >&2
    echo "devel-launch: dropped (now read from the shared config): every key except [serve] bind, [model_proxy] listen and worktrees_dir" >&2
    echo "devel-launch: review with: diff $cfg/config.toml.pre-overlay $home/.config/thegn/config.toml" >&2
  fi
  write_overlay
  echo "devel-launch: wrote $cfg/overlay.toml (instance keys only); shared config is $home/.config/thegn/config.toml" >&2
}

launch() {
  check_launch
  host_session_env
  pidfile="$run/thegn.pid"
  mkdir -p "$state" "$run" "$root/home"
  # shellcheck source=test/lib/instance.sh disable=SC1091 # resolved at run time from the checkout
  . "$checkout/test/lib/instance.sh"
  INST_STATE="$state" inst_restart "$pidfile" $$ || exit 1
  set --
  for pane_var in $pane_vars; do
    set -- "$@" -u "$pane_var"
  done
  set -- "$@" \
    "THEGN_ALACRITTY_CONFIG=$checkout/config/alacritty.toml" \
    "XDG_STATE_HOME=$state" \
    "XDG_RUNTIME_DIR=$real_run" \
    "THEGN_DIR=$root/home" \
    "THEGN_CONFIG_DIR=$cfg" \
    "THEGN_NO_MIGRATE=1" \
    "THEGN_CHANNEL=dev" \
    "PATH=$(dev_path)"
  if [ "${WAYLAND_DISPLAY+x}" = x ]; then
    set -- "$@" "WAYLAND_DISPLAY=$WAYLAND_DISPLAY"
  fi
  if [ "${DBUS_SESSION_BUS_ADDRESS+x}" = x ]; then
    set -- "$@" "DBUS_SESSION_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS"
  fi
  exec env "$@" "$bin"
}

daemon() {
  check_launch
  host_session_env
  mkdir -p "$state" "$run" "$root/home"
  set --
  for pane_var in $pane_vars; do
    set -- "$@" -u "$pane_var"
  done
  set -- "$@" \
    "THEGN_ALACRITTY_CONFIG=$checkout/config/alacritty.toml" \
    "XDG_STATE_HOME=$state" \
    "XDG_RUNTIME_DIR=$real_run" \
    "THEGN_DIR=$root/home" \
    "THEGN_CONFIG_DIR=$cfg" \
    "THEGN_NO_MIGRATE=1" \
    "THEGN_CHANNEL=dev" \
    "PATH=$(dev_path)"
  if [ "${WAYLAND_DISPLAY+x}" = x ]; then
    set -- "$@" "WAYLAND_DISPLAY=$WAYLAND_DISPLAY"
  fi
  if [ "${DBUS_SESSION_BUS_ADDRESS+x}" = x ]; then
    set -- "$@" "DBUS_SESSION_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS"
  fi
  if command -v setsid >/dev/null 2>&1; then
    setsid -f env "$@" "$bin" daemon >"$root/daemon.out" 2>&1 </dev/null
  else
    nohup env "$@" "$bin" daemon >"$root/daemon.out" 2>&1 </dev/null &
  fi
  echo "devel-launch: dev daemon started; log $root/daemon.out" >&2
}

case "${1-}" in
--print-env)
  [ "$#" -eq 1 ] || {
    echo "devel-launch: --print-env takes no arguments" >&2
    exit 2
  }
  print_env
  ;;
--desktop-entry)
  [ "$#" -eq 1 ] || {
    echo "devel-launch: --desktop-entry takes no arguments" >&2
    exit 2
  }
  desktop_entry
  ;;
--standalone)
  [ "$#" -eq 1 ] || {
    echo "devel-launch: --standalone takes no arguments" >&2
    exit 2
  }
  standalone
  ;;
--daemon)
  [ "$#" -eq 1 ] || {
    echo "devel-launch: --daemon takes no arguments" >&2
    exit 2
  }
  daemon
  ;;
'')
  launch
  ;;
*)
  echo "devel-launch: unknown argument: $1" >&2
  exit 2
  ;;
esac
