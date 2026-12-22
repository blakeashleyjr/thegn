#!/usr/bin/env bash
# The browser build's gates: clippy for the wasm32 target, and a size budget on
# the built bundle.
#
#   test/gui/check-wasm.sh            clippy (-D warnings) + build + size budget
#   test/gui/check-wasm.sh --no-build clippy only
#   test/gui/check-wasm.sh --size     build + size budget only
#
# Run it where the nix dev shell is (`nix develop --command test/gui/check-wasm.sh`,
# or on the build box: `target/tools/bx run test/gui/check-wasm.sh`).
#
# The budget (`test/gui/wasm-size-budget.txt`) is the measured size plus 3%, for
# the wasm-opt'd bundle (`web/build.sh` runs wasm-opt when it is on PATH; this
# script fetches binaryen from the repo's nixpkgs pin when it is not, so the
# number measured is always the optimised one). Raise it only on purpose, in a
# commit that says why: the wasm is what a user downloads before the first frame.
#
# wasm-bindgen: the CLI must be exactly the crate's pinned version (0.2.130).
# Taken from $WASM_BINDGEN, else <repo>/target/tools/bin/wasm-bindgen, else
# $HOME/wasm-tools/bin/wasm-bindgen (`cargo install wasm-bindgen-cli --version
# 0.2.130 --locked --root $HOME/wasm-tools`).
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
mode="${1:-all}"
cd "$root/gui"

if [ "$mode" != "--size" ]; then
  echo "== clippy: wasm32-unknown-unknown, thegn-gui lib"
  cargo clippy --target wasm32-unknown-unknown -p thegn-gui --lib -- -D warnings
fi
[ "$mode" = "--no-build" ] && exit 0

if [ -z "${WASM_BINDGEN:-}" ]; then
  for c in "$root/target/tools/bin/wasm-bindgen" "$HOME/wasm-tools/bin/wasm-bindgen"; do
    if [ -x "$c" ]; then
      WASM_BINDGEN="$c"
      break
    fi
  done
fi
[ -n "${WASM_BINDGEN:-}" ] || {
  echo "check-wasm: no wasm-bindgen CLI (see the header of $0)" >&2
  exit 1
}
export WASM_BINDGEN

if ! command -v wasm-opt >/dev/null 2>&1; then
  bin="$(nix build --no-link --print-out-paths --inputs-from "$root" nixpkgs#binaryen | head -n1)"
  export PATH="$bin/bin:$PATH"
fi
echo "== bundle: $(wasm-bindgen --version 2>/dev/null || "$WASM_BINDGEN" --version), $(wasm-opt --version)"
web/build.sh

wasm="web/dist/thegn_gui_bg.wasm"
js="web/dist/thegn_gui.js"
raw="$(stat -c %s "$wasm")"
gz="$(gzip -9 -c "$wasm" | wc -c | tr -d ' ')"
jsraw="$(stat -c %s "$js")"
jsgz="$(gzip -9 -c "$js" | wc -c | tr -d ' ')"
echo "wasm: $raw bytes raw, $gz gzip   js glue: $jsraw raw, $jsgz gzip"

budget="$root/test/gui/wasm-size-budget.txt"
fail=0
check() {
  local name="$1" have="$2" want
  want="$(awk -v n="$name" '$1 == n { print $2 }' "$budget")"
  [ -n "$want" ] || {
    echo "check-wasm: no '$name' budget in $budget" >&2
    fail=1
    return
  }
  if [ "$have" -gt "$want" ]; then
    echo "OVER BUDGET: $name is $have bytes, the budget is $want ($((have - want)) over)" >&2
    fail=1
  else
    echo "ok: $name $have <= $want ($((100 * have / want))% of budget)"
  fi
}
check wasm_raw "$raw"
check wasm_gzip "$gz"
check js_raw "$jsraw"
# The help pages the bundle fetches on demand (see surfaces/help_pages.rs): not
# part of the first load, but unbounded growth would make the first help open slow.
check help_pages_raw "$(stat -c %s web/dist/help-pages.txt)"
exit "$fail"
