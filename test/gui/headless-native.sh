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
[ -x "$bin" ] || { echo "no executable at $bin" >&2; exit 1; }

pin() { nix build --no-link --print-out-paths --inputs-from "$root" "nixpkgs-gui#$1" | head -n1; }
mesa="$(pin mesa)"
# sway-unwrapped: the `sway` wrapper insists on dbus-run-session, which a bare box lacks.
sway="$(pin sway-unwrapped)"
grim="$(pin grim)"
icd="$mesa/share/vulkan/icd.d/lvp_icd.x86_64.json"
[ -f "$icd" ] || { echo "no lavapipe ICD at $icd" >&2; exit 1; }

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
echo "== compositor: headless sway ($sway), no dbus"
WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 \
  "$sway/bin/sway" --unsupported-gpu -c /dev/null >"$out/sway.log" 2>&1 &
sway_pid=$!
for _ in $(seq 1 100); do
  sock="$(find "$rt" -maxdepth 1 -name 'wayland-*' ! -name '*.lock' | head -n1)"
  [ -n "$sock" ] && break
  sleep 0.1
done
[ -n "${sock:-}" ] || { echo "sway never opened a socket; see $out/sway.log" >&2; exit 1; }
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
[ -s "$out/native-demo.png" ] || { echo "empty screenshot" >&2; exit 1; }
sleep 2
kill -0 "$gui_pid" 2>/dev/null || { echo "thegn-gui died after the screenshot" >&2; exit 1; }

grep -qiE 'adapter|backend|llvmpipe|lavapipe' "$out/run.log" ||
  { echo "no adapter line in $out/run.log" >&2; exit 1; }
echo "== ok: $out/native-demo.png ($(stat -c %s "$out/native-demo.png") bytes)"
grep -iE 'adapter|backend|present|software' "$out/run.log" | head -n 10
