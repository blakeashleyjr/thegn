#!/usr/bin/env bash
set -euo pipefail

tag="${TAG:?TAG is required}"
repository="${GH_REPO:-${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}}"
confirmation="${CONFIRMATION:?CONFIRMATION is required}"

# Keep the version alphabet byte-wise ASCII, matching release admission.
export LC_ALL=C
tag_pattern='^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)'
tag_pattern+='(-[0-9A-Za-z]+(\.[0-9A-Za-z]+)*)?$'
[[ "$tag" =~ $tag_pattern ]] || {
  echo "::error::invalid release tag"
  exit 2
}
[ "$confirmation" = "RETRACT $tag" ] || {
  echo "::error::confirmation must exactly match RETRACT $tag"
  exit 2
}

release="$(gh release view "$tag" --repo "$repository" --json databaseId,tagName,isDraft)"
release_id="$(jq -r '.databaseId' <<<"$release")"
release_tag="$(jq -r '.tagName' <<<"$release")"
is_draft="$(jq -r '.isDraft' <<<"$release")"
[[ "$release_id" =~ ^[0-9]+$ ]] && [ "$release_tag" = "$tag" ] || {
  echo "::error::release lookup did not return the requested release"
  exit 1
}
[ "$is_draft" = false ] || {
  echo "::error::refusing to retract a draft release"
  exit 1
}

gh api --method DELETE "repos/$repository/releases/$release_id"
echo "Retracted published release $tag (release ID $release_id); the Git tag was retained."
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  {
    echo "## Break-glass release retraction"
    echo
    echo "Retracted published release \`$tag\` (release ID \`$release_id\`)."
    echo "The Git tag was retained."
  } >>"$GITHUB_STEP_SUMMARY"
fi
