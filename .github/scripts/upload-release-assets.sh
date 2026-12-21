#!/usr/bin/env bash
set -euo pipefail

if (($# < 1)); then
  echo "usage: upload-release-assets.sh <asset>..." >&2
  exit 2
fi

tag="${TAG:?TAG is required}"
repository="${GH_REPO:-${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}}"
python="${PYTHON:-python3}"
export GH_TOKEN="${GH_TOKEN:-${GITHUB_TOKEN:?GITHUB_TOKEN is required}}"

"$python" packaging/release.py require-draft \
  --is-draft "$(bash .github/scripts/gh-retry.sh gh release view "$tag" --json isDraft --jq .isDraft)"
# Resolve the ID through `gh release view`, never the by-tag REST endpoint: it
# returns 404 for a draft, and this helper only ever uploads to a draft
# (the alpha.120 release run 45238710959 failed here).
release_id="$(bash .github/scripts/gh-retry.sh gh release view "$tag" --json databaseId --jq .databaseId)"
[[ $release_id =~ ^[0-9]+$ ]] || {
  echo "::error::could not resolve the draft release ID"
  exit 1
}
asset_inventory="$(mktemp "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/release-assets.XXXXXX.json")"
trap 'rm -f -- "$asset_inventory"' EXIT
bash .github/scripts/gh-retry.sh gh api --paginate --slurp \
  "repos/$repository/releases/$release_id/assets?per_page=100" >"$asset_inventory"

plan_args=(plan-upload --assets-json "$asset_inventory")
for asset in "$@"; do
  plan_args+=(--asset "$asset")
done
plan="$("$python" packaging/release.py "${plan_args[@]}")"
mapfile -t upload_assets < <(jq -r '.[]' <<<"$plan")
if ((${#upload_assets[@]})); then
  # Replacement is intentionally omitted; a same-name race fails closed.
  gh release upload "$tag" "${upload_assets[@]}"
else
  echo "::notice::all requested release assets already match their SHA-256 digests"
fi
