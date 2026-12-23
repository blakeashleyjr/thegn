#!/usr/bin/env bash
# Run the renderer's GPU tests for real, on lavapipe (Mesa's software Vulkan),
# on Linux only (x86_64 or aarch64):
# no GPU, no sudo, no system change. Run it where the nix dev shell is
# (`nix develop --command test/gui/gpu-test.sh`, or on the build box:
# `target/tools/bx run test/gui/gpu-test.sh`).
#
#   test/gui/gpu-test.sh            offscreen GPU tests + GPU-vs-CPU comparisons
#   test/gui/gpu-test.sh -- <args>  extra args after `--` go to every test binary
#
# THEGN_GFX_REQUIRE_ADAPTER=1 is set, so a missing adapter FAILS instead of
# printing SKIPPED and passing: a green run means the shaders ran.
#
# Why mesa and the loader come from the repo's own nixpkgs pin (`--inputs-from`):
# the test binaries link the pinned glibc; a mesa built against a newer glibc
# (e.g. `nixpkgs#mesa` from the registry) cannot be loaded into them
# ("version `GLIBC_2.44' not found (required by libLLVM...)").
#
# The Vulkan environment is set only for this script's commands, never exported
# to the caller's shell.
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$root"
[ "$(uname -s)" = Linux ] || {
  echo "gpu-test: Linux only (lavapipe)" >&2
  exit 1
}

mesa="$(nix build --no-link --print-out-paths --inputs-from "$root" nixpkgs#mesa | head -n1)"
loader="$(nix build --no-link --print-out-paths --inputs-from "$root" nixpkgs#vulkan-loader | head -n1)"
icd="$mesa/share/vulkan/icd.d/lvp_icd.$(uname -m).json"
[ -f "$icd" ] || {
  echo "no lavapipe ICD at $icd" >&2
  exit 1
}

export VK_ICD_FILENAMES="$icd"
export VK_DRIVER_FILES="$icd"
export LD_LIBRARY_PATH="$loader/lib:$mesa/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export THEGN_GFX_REQUIRE_ADAPTER=1
export WGPU_BACKEND=vulkan
# Mesa's llvmpipe/lavapipe threads: leave cores for the rest of the box.
export LP_NUM_THREADS="${LP_NUM_THREADS:-4}"

cd gui
extra=()
if [ "${1:-}" = "--" ]; then
  shift
  extra=("$@")
fi

echo "== lavapipe: $icd"
cargo test -p thegn-gfx --features cpu --test offscreen --test gpu_vs_cpu -- --nocapture --test-threads=1 "${extra[@]}"
cargo test -p thegn-gui --test gpu_vs_cpu -- --nocapture --test-threads=1 "${extra[@]}"
