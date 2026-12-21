#!/usr/bin/env bash
# Fail closed unless GitHub confirms the release is published.
set -euo pipefail

tag=${1:?usage: require-published-release.sh <tag>}
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
if ! state=$(bash "$script_dir/gh-retry.sh" gh release view "$tag" --json isDraft --jq .isDraft); then
  echo "::error::Could not confirm the release is published; refusing external download." >&2
  exit 1
fi
if [[ $state != false ]]; then
  echo "::error::Release is not confirmed published; refusing external download." >&2
  exit 1
fi
