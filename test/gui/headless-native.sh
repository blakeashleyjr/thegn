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
# THEGN_GUI_DRIVE names a program to run while the window is up, instead of
# waiting for the remote-view receipt. It types with $THEGN_GUI_WTYPE, a virtual
# keyboard on the private compositor; if it fails, so does this script.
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
if [ -n "$bin" ]; then
  case "$bin" in
  /*) ;;
  *) bin="$root/$bin" ;;
  esac
fi
case "$out" in
/*) ;;
*) out="$root/$out" ;;
esac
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
if [ -n "${THEGN_GUI_PACKAGE_ROOT:-}" ]; then
  package_root="$(readlink -f "$THEGN_GUI_PACKAGE_ROOT")"
  desktop="$package_root/share/applications/thegn-gui.desktop"
  icon="$package_root/share/icons/hicolor/scalable/apps/thegn-gui.svg"
  [ "$(readlink -f "$bin")" = "$package_root/bin/thegn-gui" ] || {
    echo "GUI executable is not the packaged entry point under $package_root" >&2
    exit 1
  }
  [ -s "$desktop" ] && [ -s "$icon" ] || {
    echo "packaged desktop entry or icon is missing under $package_root" >&2
    exit 1
  }
  grep -Fqx 'Exec=thegn-gui %U' "$desktop"
  grep -Fqx 'Icon=thegn-gui' "$desktop"
  grep -Fqx 'StartupWMClass=thegn-gui' "$desktop"
  echo "== package: $package_root"
  echo "== assets: $desktop; $icon"
  echo "== revision: $(git -C "$root" rev-parse HEAD)"
  echo "== guest: $(uname -srm)"
fi

pin() { nix build --no-link --print-out-paths --inputs-from "$root" "nixpkgs-gui#$1" | head -n1; }
mesa="$(pin mesa)"
# sway-unwrapped: the `sway` wrapper insists on dbus-run-session, which a bare box lacks.
sway="$(pin sway-unwrapped)"
grim="$(pin grim)"
if [ -n "${THEGN_GUI_DRIVE:-}" ]; then
  # Here and not at its use: nix leaves a database in the cache directory, which
  # by then is the client profile's.
  THEGN_GUI_WTYPE="$(pin wtype)/bin/wtype"
  export THEGN_GUI_WTYPE
fi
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
  [ -z "${keyboard_pid:-}" ] || kill "$keyboard_pid" 2>/dev/null || true
  [ -z "${gui_pid:-}" ] || kill "$gui_pid" 2>/dev/null || true
  [ -z "${sway_pid:-}" ] || kill "$sway_pid" 2>/dev/null || true
  rm -rf "$rt"
}
trap cleanup EXIT

inherited_profile="HOME=${HOME:-<unset>} CONFIG=${XDG_CONFIG_HOME:-<unset>} STATE=${XDG_STATE_HOME:-<unset>} DATA=${XDG_DATA_HOME:-<unset>} CACHE=${XDG_CACHE_HOME:-<unset>} RUNTIME=${XDG_RUNTIME_DIR:-<unset>}"
echo "== inherited profile overrides: $inherited_profile"
export XDG_RUNTIME_DIR="$rt"
# Never let a caller's compositor socket redirect this private session.
unset SWAYSOCK I3SOCK
export HOME="${THEGN_CLIENT_HOME:-$rt/home}"
export XDG_CONFIG_HOME="${THEGN_CLIENT_CONFIG_HOME:-$rt/config}"
export XDG_STATE_HOME="${THEGN_CLIENT_STATE_HOME:-$rt/state}"
export XDG_DATA_HOME="${THEGN_CLIENT_DATA_HOME:-$rt/data}"
export XDG_CACHE_HOME="${THEGN_CLIENT_CACHE_HOME:-$rt/cache}"
mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_STATE_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME"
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

launch_bin="$bin"
if [ -n "${THEGN_GUI_PACKAGE_ROOT:-}" ]; then
  launch_bin=thegn-gui
fi
echo "== gui: $launch_bin ${gui_args[*]}"
echo "== gpu: lavapipe ($icd)"
env --chdir="${THEGN_CLIENT_PROFILE_ROOT:-$rt}" \
  VK_ICD_FILENAMES="$icd" VK_DRIVER_FILES="$icd" WGPU_BACKEND=vulkan \
  THEGN_GUI_ALLOW_SOFTWARE=1 THEGN_GUI_STATS=1 RUST_LOG=info LP_NUM_THREADS=4 \
  "$launch_bin" "${gui_args[@]}" >"$out/run.log" 2>&1 &
gui_pid=$!

# Check the environment of the process that owns the presented window, rather
# than inferring isolation from the launcher's environment. Inherited XDG
# overrides are deliberately replaced by this private profile.
python3 - "$gui_pid" "$rt" "${THEGN_GUI_PACKAGE_ROOT:-}" "${THEGN_CLIENT_PROFILE_ROOT:-}" <<'PY'
import pathlib, sys
import os
import time
pid, root, package_root, profile_root = sys.argv[1:]
# The launcher exports a private profile (default under the runtime root, or the
# fixture's client profile); the presented process must carry exactly that one,
# and it must stay inside one of those two private roots.
expected = {
    "HOME": os.environ["HOME"],
    "XDG_CONFIG_HOME": os.environ["XDG_CONFIG_HOME"],
    "XDG_STATE_HOME": os.environ["XDG_STATE_HOME"],
    "XDG_DATA_HOME": os.environ["XDG_DATA_HOME"],
    "XDG_CACHE_HOME": os.environ["XDG_CACHE_HOME"],
    "XDG_RUNTIME_DIR": root,
}
private_roots = tuple(r.rstrip("/") + "/" for r in (root, profile_root) if r)
for key, value in expected.items():
    if key != "XDG_RUNTIME_DIR" and not value.startswith(private_roots):
        raise SystemExit(f"{key}={value!r} is outside the private profile roots {private_roots}")
entries = pathlib.Path(f"/proc/{pid}/environ").read_bytes().split(b"\0")
actual = {}
for entry in entries:
    key, sep, value = entry.partition(b"=")
    if sep:
        actual[key.decode(errors="replace")] = value.decode(errors="replace")
for key, value in expected.items():
    if actual.get(key) != value:
        raise SystemExit(f"GUI process {key}={actual.get(key)!r}; expected {value!r}")
if package_root:
    expected_executable = pathlib.Path(package_root, "bin/thegn-gui").resolve()
    # `env --chdir` execs the GUI asynchronously; give it a moment to replace `env`.
    for _ in range(20):
        executable = pathlib.Path(f"/proc/{pid}/exe").resolve()
        if executable == expected_executable:
            break
        time.sleep(0.1)
    if executable != expected_executable:
        raise SystemExit(f"GUI process executable {executable}; expected {expected_executable}")
    print(f"== installed executable: {executable}")
print("== process profile: " + ", ".join(f"{k}={v}" for k, v in expected.items()))
PY

if [ -n "${THEGN_GUI_DRIVE:-}" ]; then
  # The headless seat has no keyboard. Hold one for the whole run: the GUI binds
  # it before the first real key, which a short-lived wtype would outrun.
  "$THEGN_GUI_WTYPE" -k Shift_L -s 1800000 &
  keyboard_pid=$!
  "$THEGN_GUI_DRIVE" || {
    echo "the GUI driver failed; see $out/run.log" >&2
    exit 1
  }
elif [ -n "${THEGN_GUI_RENDER_RECEIPT:-}" ]; then
  # Wait for a presented receipt that proves the remote sidebar, panel and
  # unavailable CI state arrived, with a bounded 30-second deadline.
  python3 "$root/test/gui/remote_view_receipt.py" wait "$THEGN_GUI_RENDER_RECEIPT" 30 || {
    echo "native GUI never presented complete remote view evidence; see $out/run.log" >&2
    exit 1
  }
else
  sleep 8
fi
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
for profile_dir in "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME" "$XDG_RUNTIME_DIR"; do
  if find "$profile_dir" -type f \( -name '*.db' -o -name '*.sqlite' -o -name '*.sqlite3' \) -print -quit | grep -q .; then
    echo "GUI client profile unexpectedly contains a daemon database: $profile_dir" >&2
    exit 1
  fi
done

echo "== ok: $out/native-demo.png ($(stat -c %s "$out/native-demo.png") bytes)"
echo "== ok: isolated window state: $XDG_STATE_HOME/thegn/gui-window.json"
grep -iE 'adapter|backend|present|software' "$out/run.log" | head -n 10
