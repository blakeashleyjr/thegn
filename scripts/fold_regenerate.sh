#!/usr/bin/env bash
# Rebuild the generated files a merge-queue fold conflicted on (THE-4527).
#
# This is the thegn repo's `[merge_queue] regenerate_command`. The fold runs it
# in its throwaway merge worktree with THEGN_REGENERATE_PATHS set to the
# conflicted repo-relative paths, one per line. The paths come from the trusted
# `regenerate_paths` config, so a name that contains a newline is not handled.
#
# The control snapshot route compiles thegn-svc. Configure it only on a host
# where heavy work is allowed, with a warm CARGO_TARGET_DIR (inherited, never
# set here). Any failure, or the fold's 600 s command deadline, sends the branch
# to the usual conflict handling, so failing here is safe.
set -euo pipefail

paths="${THEGN_REGENERATE_PATHS:-}"
if [ -z "$paths" ]; then
  echo "fold_regenerate: THEGN_REGENERATE_PATHS is empty; run this as the merge queue's regenerate_command" >&2
  exit 2
fi

# Check the whole set before running anything: one unknown path runs nothing.
manifests=()
config=0
snapshot=0
while IFS= read -r path; do
  case "$path" in
  "") ;;
  Cargo.lock | */Cargo.lock) manifests+=("$(dirname "$path")/Cargo.toml") ;;
  config/config.toml.example) config=1 ;;
  docs/api/control-v1.json) snapshot=1 ;;
  *)
    echo "fold_regenerate: no regenerator for $path" >&2
    exit 3
    ;;
  esac
done <<<"$paths"

# Lockfiles first: the snapshot build is --locked. --offline because a sealed
# gate has no network.
for manifest in ${manifests[@]+"${manifests[@]}"}; do
  cargo update --workspace --offline --manifest-path "$manifest"
done
if [ "$config" = 1 ]; then
  python3 -B scripts/gen_config_example.py
fi
if [ "$snapshot" = 1 ]; then
  THEGN_UPDATE_SNAPSHOTS=1 cargo test --locked -p thegn-svc --test control_schema \
    control_wire_matches_the_committed_snapshot
fi
