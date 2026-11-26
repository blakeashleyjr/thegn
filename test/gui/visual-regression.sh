#!/usr/bin/env bash
# Check the native GUI against its existing baselines and retain the results.
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
root="$(cd "$root" && pwd -P)"
head="$(git -C "$root" rev-parse HEAD)"
disposable_root="$root"
operator_dir="$HOME/.cache/thegn-remote/thegn/operator"
if [[ -d "$operator_dir" ]]; then
  operator_dir="$(cd "$operator_dir" && pwd -P)"
  # mac-check.sh removes the whole run directory after executing the gate.
  case "$root" in
    "$operator_dir/"*/src) disposable_root="${root%/src}" ;;
  esac
fi
output_root="${1:-${HOME}/.cache/thegn-remote/thegn/artifacts/gui-visual}"
case "$output_root" in
  /*) ;;
  *) output_root="$PWD/$output_root" ;;
esac
# Resolve the output before checking containment so relative paths and symlinks
# are handled by their actual destination. The receipt itself is not created
# until after this physical-path check.
mkdir -p "$output_root"
output_root="$(cd -P "$output_root" && pwd)"
case "$output_root/" in
  "$disposable_root/"*)
    printf 'GUI visual evidence must be outside the disposable run directory: %s\n' "$output_root" >&2
    exit 2
    ;;
esac
out="$(mktemp -d "$output_root/${head:0:12}.XXXXXX")"
printf 'GUI visual evidence: %s\n' "$out"
printf '%s\n' "$head" >"$out/source-commit"
git -C "$root" status --porcelain >"$out/source-status"
mkdir -p "$out/source-images/app-gpu" "$out/source-images/renderer-gpu" \
  "$out/source-images/app-pixels" "$out/source-images/renderer-pixels"

unset THEGN_GUI_UPDATE_GOLDEN THEGN_GFX_UPDATE_GOLDEN
export THEGN_GFX_REQUIRE_ADAPTER=1
export THEGN_GUI_VISUAL_ARTIFACT_DIR="$out/source-images/app-gpu"
export THEGN_GUI_VISUAL_ARTIFACTS_REQUIRED=1
export THEGN_GUI_GOLDEN_ARTIFACT_DIR="$out/source-images/app-pixels"
export THEGN_GFX_VISUAL_ARTIFACT_DIR="$out/source-images/renderer-gpu"
export THEGN_GFX_GOLDEN_ARTIFACT_DIR="$out/source-images/renderer-pixels"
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
if grep -F 'required visual evidence export failed' \
  "$out/app-pixels.log" "$out/renderer-pixels.log" \
  "$out/renderer-gpu-comparison.log" "$out/app-gpu-comparison.log" \
  >"$out/export-errors.log"; then
  cat "$out/export-errors.log" >>"$out/collection-errors.log"
  failed=1
else
  grep_status=$?
  if ((grep_status > 1)); then
    printf 'could not inspect suite logs for visual evidence export errors (grep exit %s)\n' \
      "$grep_status" >>"$out/collection-errors.log"
    failed=1
  fi
fi
artifact_list="$out/artifact-sources.nul"
if ! find "$out/source-images/app-pixels" "$out/source-images/renderer-pixels" -type f \
  \( -name '*.actual.png' -o -name '*.diff.png' \) -print0 >"$artifact_list"; then
  printf 'could not enumerate CPU pixel mismatch images\n' >>"$out/collection-errors.log"
  failed=1
fi
if ! find "$out/source-images/app-gpu" -type f -name '*.png' -print0 >>"$artifact_list"; then
  printf 'could not enumerate app GPU comparison images\n' >>"$out/collection-errors.log"
  failed=1
fi
if ! find "$out/source-images/renderer-gpu" -type f -name '*.png' -print0 >>"$artifact_list"; then
  printf 'could not enumerate renderer GPU comparison images\n' >>"$out/collection-errors.log"
  failed=1
fi

receipt="$out/artifacts.tsv"
printf 'source\tdestination\tbytes\tsha256\n' >"$receipt"
while IFS= read -r -d '' image; do
  if [[ "$image" == "$out/source-images/app-gpu/"* ]]; then
    relative="gpu-vs-cpu/${image##*/}"
  elif [[ "$image" == "$out/source-images/renderer-gpu/"* ]]; then
    relative="renderer-gpu/${image##*/}"
  elif [[ "$image" == "$out/source-images/app-pixels/"* ]]; then
    relative="app-pixels/${image##*/}"
  elif [[ "$image" == "$out/source-images/renderer-pixels/"* ]]; then
    relative="renderer-pixels/${image##*/}"
  else
    relative="$image"
  fi
  destination="$out/images/$relative"
  if ! mkdir -p "$(dirname "$destination")"; then
    printf 'could not create destination directory for %q\n' "$image" >>"$out/collection-errors.log"
    failed=1
    continue
  fi
  if ! cp "$image" "$destination"; then
    printf 'could not copy %q to %q\n' "$image" "$destination" >>"$out/collection-errors.log"
    failed=1
    continue
  fi
  if ! source_hash="$(shasum -a 256 "$image")" || ! copied_hash="$(shasum -a 256 "$destination")"; then
    printf 'could not fingerprint %q or its retained copy\n' "$image" >>"$out/collection-errors.log"
    failed=1
    continue
  fi
  source_hash="${source_hash%% *}"
  copied_hash="${copied_hash%% *}"
  if [[ "$source_hash" != "$copied_hash" ]]; then
    printf 'copy verification failed for %q\n' "$image" >>"$out/collection-errors.log"
    failed=1
    continue
  fi
  if ! bytes="$(wc -c <"$image" | tr -d '[:space:]')"; then
    printf 'could not count bytes in %q\n' "$image" >>"$out/collection-errors.log"
    failed=1
    continue
  fi
  printf '%s\timages/%s\t%s\t%s\n' "$image" "$relative" "$bytes" "$source_hash" >>"$receipt"
done <"$artifact_list"

if [[ -s "$out/collection-errors.log" ]]; then
  printf 'fail\n' >"$out/collection-status"
  cat "$out/collection-errors.log" >&2
else
  printf 'pass\n' >"$out/collection-status"
fi

cat "$out/results.tsv" || :
printf 'GUI visual evidence: %s\n' "$out" || :
exit "$failed"
