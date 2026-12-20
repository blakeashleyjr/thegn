#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "usage: $0 <registry/repository> <release-tag> <artifact-directory> [--dry-run]" >&2
  exit 2
}

[ "$#" -eq 3 ] || [ "$#" -eq 4 ] || usage
registry="$1"
tag="$2"
artifact_dir="$3"
dry_run="${4:-}"
[ -z "$dry_run" ] || [ "$dry_run" = --dry-run ] || usage
[[ "$registry" =~ ^[A-Za-z0-9][A-Za-z0-9._:/-]*$ ]] || usage
[[ "$tag" =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z]+(\.[0-9A-Za-z]+)*)?$ ]] || usage

manifest="$artifact_dir/manifest.json"
[ -f "$manifest" ] || { echo "missing release image manifest: $manifest" >&2; exit 1; }
IFS=$'\t' read -r release_tag image_tag commit digest archive_name < <(python3 - "$manifest" <<'PY'
import json, pathlib, sys
record = json.loads(pathlib.Path(sys.argv[1]).read_text())
values = []
for key in ("release_tag", "image_tag", "commit", "sha256", "archive"):
    value = record.get(key)
    if not isinstance(value, str):
        raise SystemExit(f"invalid server image manifest field: {key}")
    values.append(value)
print("\t".join(values))
PY
)
[ -n "$release_tag" ] && [ -n "$image_tag" ] && [ -n "$archive_name" ] || {
  echo "invalid server image manifest" >&2
  exit 1
}
[ "$release_tag" = "$tag" ] || { echo "artifact tag does not match requested release tag" >&2; exit 1; }
[ "v$image_tag" = "$tag" ] || { echo "artifact image version does not match release tag" >&2; exit 1; }
[[ "$commit" =~ ^[a-f0-9]{40}$ ]] || { echo "invalid admitted commit in manifest" >&2; exit 1; }
[[ "$digest" =~ ^[a-f0-9]{64}$ ]] || { echo "invalid archive digest in manifest" >&2; exit 1; }
[[ "$archive_name" =~ ^thegn-server-v[0-9A-Za-z.+-]+\.tar\.gz$ ]] || usage
archive="$artifact_dir/$archive_name"
[ -f "$archive" ] || { echo "missing server image archive: $archive" >&2; exit 1; }
actual_digest="$(sha256sum "$archive" | awk '{print $1}')"
[ "$actual_digest" = "$digest" ] || { echo "server image archive digest mismatch" >&2; exit 1; }

source_ref="thegn-server:$image_tag"
target_ref="$registry:$tag"
podman load --input "$archive"
podman tag "$source_ref" "$target_ref"
if [ "$dry_run" = --dry-run ]; then
  echo "dry run: loaded $source_ref and tagged $target_ref from admitted commit $commit"
else
  podman push "$target_ref"
  echo "pushed $target_ref from admitted commit $commit"
fi
