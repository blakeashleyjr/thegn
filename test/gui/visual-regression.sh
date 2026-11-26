#!/usr/bin/env bash
# Check the native GUI against its existing baselines and retain the results.
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
head="$(git -C "$root" rev-parse HEAD)"
output_root="${1:-${CARGO_TARGET_DIR:-$root/target}/gui-visual-regression}"
mkdir -p "$output_root"
output_root="$(cd "$output_root" && pwd)"
out="$(mktemp -d "$output_root/${head:0:12}.XXXXXX")"
printf 'GUI visual evidence: %s\n' "$out"
printf '%s\n' "$head" >"$out/source-commit"
git -C "$root" status --porcelain >"$out/source-status"
touch "$out/start"

unset THEGN_GUI_UPDATE_GOLDEN THEGN_GFX_UPDATE_GOLDEN
export THEGN_GFX_REQUIRE_ADAPTER=1
cd "$root/gui"

failed=0
run_suite() {
  local name=$1
  shift
  # Persist the suite's own exit status even if an SSH reader disconnects.
  if "$@" >"$out/$name.log" 2>&1; then
    printf '%s\tpass\n' "$name" >>"$out/results.tsv"
  else
    printf '%s\tfail\n' "$name" >>"$out/results.tsv"
    failed=1
  fi
  cat "$out/$name.log" || :
}

run_suite app-scenes cargo test --locked -p thegn-gui --lib view::tests::golden
run_suite app-pixels cargo test --locked -p thegn-gui --test pixels
run_suite renderer-scenes cargo test --locked -p thegn-gfx --test scene_golden
run_suite renderer-pixels cargo test --locked -p thegn-gfx --features cpu --test golden_png
run_suite offscreen cargo test --locked -p thegn-gfx --test offscreen -- --nocapture
run_suite renderer-gpu-comparison cargo test --locked -p thegn-gfx --features cpu --test gpu_vs_cpu -- --nocapture
run_suite app-gpu-comparison cargo test --locked -p thegn-gui --test gpu_vs_cpu -- --nocapture

cd "$root"
while IFS= read -r -d '' image; do
  destination="$out/images/$image"
  mkdir -p "$(dirname "$destination")"
  cp "$image" "$destination"
done < <(find gui/thegn-gui/tests/golden gui/thegn-gfx/tests/golden -type f \
  -newer "$out/start" \( -name '*.actual.png' -o -name '*.diff.png' \) -print0)

if [[ -d target/gui-shots/gpu-vs-cpu ]]; then
  mkdir -p "$out/images/gpu-vs-cpu"
  find target/gui-shots/gpu-vs-cpu -type f -newer "$out/start" -name '*.png' \
    -exec cp '{}' "$out/images/gpu-vs-cpu/" \;
fi

cat "$out/results.tsv" || :
printf 'GUI visual evidence: %s\n' "$out" || :
exit "$failed"
