#!/usr/bin/env bash
# Run the nix-built NATIVE client (`.#thegn-gui`) in a real window with no
# display hardware, and screenshot it: a headless sway (pixman renderer) as the
# Wayland compositor, Mesa's lavapipe (software Vulkan) as the GPU, grim to
# capture. Nothing needs sudo or touches the host's session.
#
#   test/gui/headless-native.sh [BINARY] [OUT_DIR] [-- gui args]
#
#   BINARY   default: $(nix build .#thegn-gui --print-out-paths)/bin/thegn-gui
#   OUT_DIR  default: target/gui-shots/native  (gets native-demo.png and run.log)
#   gui args default: --demo
#
# Exit status: 0 only if the process stayed up for the whole run AND a non-empty
# screenshot was taken AND the log shows a chosen GPU adapter. Run it where nix
# is (the build box: `LANE=p target/tools/bx run test/gui/headless-native.sh`).
#
# Mesa, sway and grim come from `nixpkgs-gui`, the SAME nixpkgs the GUI is
# built from: lavapipe is dlopened into the GUI process, so it must be built
# against a glibc no newer than the GUI's (see nix/thegn-gui.nix, and the
# "GLIBC_2.44 not found" trap in test/gui/gpu-test.sh).
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$root"

bin="${1:-}"
out="${2:-target/gui-shots/native}"
shift $(($# > 2 ? 2 : $#)) || true
[ "${1:-}" = "--" ] && shift
gui_args=("$@")
[ ${#gui_args[@]} -gt 0 ] || gui_args=(--demo)
if [ -z "$bin" ]; then
  bin="$(nix build --no-link --print-out-paths .#thegn-gui | head -n1)/bin/thegn-gui"
fi
[ -x "$bin" ] || {
  echo "no executable at $bin" >&2
  exit 1
}

pin() { nix build --no-link --print-out-paths --inputs-from "$root" "nixpkgs-gui#$1" | head -n1; }
mesa="$(pin mesa)"
# sway-unwrapped: the `sway` wrapper insists on dbus-run-session, which a bare box lacks.
sway="$(pin sway-unwrapped)"
grim="$(pin grim)"
icd="$(find "$mesa/share/vulkan/icd.d" -maxdepth 1 -type f -name 'lvp_icd.*.json' -print -quit)"
[ -n "$icd" ] && [ -f "$icd" ] || {
  echo "no lavapipe ICD under $mesa/share/vulkan/icd.d" >&2
  exit 1
}

mkdir -p "$out"
out="$(cd "$out" && pwd)"
rt="$(mktemp -d /tmp/thegn-headless.XXXXXX)"
chmod 700 "$rt"
cleanup() {
  [ -z "${gui_pid:-}" ] || kill "$gui_pid" 2>/dev/null || true
  [ -z "${sway_pid:-}" ] || kill "$sway_pid" 2>/dev/null || true
  rm -rf "$rt"
}
trap cleanup EXIT

export XDG_RUNTIME_DIR="$rt"
# Never let a caller's compositor socket redirect this private session.
unset SWAYSOCK I3SOCK
export HOME="$rt/home" XDG_CONFIG_HOME="$rt/config" XDG_STATE_HOME="$rt/state"
mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_STATE_HOME"
echo "== compositor: headless sway ($sway), no dbus"
WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 \
  "$sway/bin/sway" --unsupported-gpu -c /dev/null >"$out/sway.log" 2>&1 &
sway_pid=$!
for _ in $(seq 1 100); do
  sock="$(find "$rt" -maxdepth 1 -name 'wayland-*' ! -name '*.lock' | head -n1)"
  sway_sock="$(find "$rt" -maxdepth 1 -type s -name 'sway-ipc.*.sock' -print -quit)"
  [ -n "$sock" ] && [ -n "$sway_sock" ] && break
  sleep 0.1
done
[ -n "${sock:-}" ] || {
  echo "sway never opened a socket; see $out/sway.log" >&2
  exit 1
}
[ -n "${sway_sock:-}" ] || {
  echo "sway never opened a private IPC socket; see $out/sway.log" >&2
  exit 1
}
export SWAYSOCK="$sway_sock"
export WAYLAND_DISPLAY
WAYLAND_DISPLAY="$(basename "$sock")"

echo "== gui: $bin ${gui_args[*]}"
echo "== gpu: lavapipe ($icd)"
env VK_ICD_FILENAMES="$icd" VK_DRIVER_FILES="$icd" WGPU_BACKEND=vulkan \
  THEGN_GUI_ALLOW_SOFTWARE=1 THEGN_GUI_STATS=1 RUST_LOG=info LP_NUM_THREADS=4 \
  "$bin" "${gui_args[@]}" >"$out/run.log" 2>&1 &
gui_pid=$!

# Wait for the first presented frame to be visible (the window exists and has
# content), then give animations a moment to settle.
sleep 8
kill -0 "$gui_pid" 2>/dev/null || {
  echo "thegn-gui exited early:" >&2
  tail -n 30 "$out/run.log" >&2
  exit 1
}
"$grim/bin/grim" "$out/native-demo.png"
[ -s "$out/native-demo.png" ] || {
  echo "empty screenshot" >&2
  exit 1
}
sleep 2
kill -0 "$gui_pid" 2>/dev/null || {
  echo "thegn-gui died after the screenshot" >&2
  exit 1
}

grep -qiE 'adapter|backend|llvmpipe|lavapipe' "$out/run.log" ||
  {
    echo "no adapter line in $out/run.log" >&2
    exit 1
  }

# Close the window through the compositor so winit receives a normal close
# request and the GUI can persist its geometry before the trap tears down sway.
"$sway/bin/swaymsg" '[app_id="thegn-gui"] kill' >"$out/close.log"
for _ in $(seq 1 50); do
  kill -0 "$gui_pid" 2>/dev/null || break
  ps -o stat= -p "$gui_pid" | grep -q '^[[:space:]]*Z' && break
  sleep 0.1
done
if kill -0 "$gui_pid" 2>/dev/null && ! ps -o stat= -p "$gui_pid" | grep -q '^[[:space:]]*Z'; then
  echo "thegn-gui did not exit after the compositor close request" >&2
  exit 1
fi
wait "$gui_pid" || {
  echo "thegn-gui failed during normal close" >&2
  exit 1
}
gui_pid=""
[ -s "$XDG_STATE_HOME/thegn/gui-window.json" ] || {
  echo "GUI did not persist window geometry under isolated XDG_STATE_HOME" >&2
  exit 1
}

echo "== ok: $out/native-demo.png ($(stat -c %s "$out/native-demo.png") bytes)"
echo "== ok: isolated window state: $XDG_STATE_HOME/thegn/gui-window.json"
grep -iE 'adapter|backend|present|software' "$out/run.log" | head -n 10
