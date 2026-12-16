#!/usr/bin/env bash
set -euo pipefail

tag=${TAG:?TAG is required}
export GH_TOKEN="${GH_TOKEN:-${GITHUB_TOKEN:?GITHUB_TOKEN is required}}"
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
retry=(bash "$script_dir/gh-retry.sh")

state=$("${retry[@]}" gh release view "$tag" --json isDraft --jq .isDraft)
case "$state" in
true)
  tmp_dir=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/finalize-release.XXXXXX")
  trap 'rm -rf -- "$tmp_dir"' EXIT
  published=false
  for attempt in 1 2 3 4 5; do
    set +e
    gh release edit "$tag" --draft=false --verify-tag >"$tmp_dir/stdout" 2>"$tmp_dir/stderr"
    edit_status=$?
    set -e
    if ((edit_status == 0)); then
      published=true
    else
      cat "$tmp_dir/stdout"
      cat "$tmp_dir/stderr" >&2
    fi

    state=$("${retry[@]}" gh release view "$tag" --json isDraft --jq .isDraft)
    if [[ $state == false ]]; then
      published=true
      break
    fi
    [[ $state == true ]] || {
      echo "::error::GitHub returned an invalid release draft state"
      exit 1
    }
    if ((edit_status == 0)); then
      break
    fi
    if ! grep -Eiq \
      'error connecting|TLS handshake timeout|timed out|timeout|connection reset|connection refused|network is unreachable|HTTP (429|500|502|503|504)|status code (429|500|502|503|504)|rate limit' \
      "$tmp_dir/stderr" || ((attempt == 5)); then
      exit "$edit_status"
    fi
    delay=$((1 << (attempt - 1)))
    echo "release-finalize: transient GitHub error; retrying in ${delay}s (attempt $((attempt + 1))/5)" >&2
    sleep "$delay"
  done
  [[ $published == true ]] || {
    echo "::error::release publication did not complete"
    exit 1
  }
  state=$("${retry[@]}" gh release view "$tag" --json isDraft --jq .isDraft)
  [[ $state == false ]] || {
    echo "::error::release publication did not complete"
    exit 1
  }
  echo "::notice::published verified release $tag"
  ;;
false)
  echo "::notice::verified release $tag is already published; replay is read-only"
  ;;
*)
  echo "::error::GitHub returned an invalid release draft state"
  exit 1
  ;;
esac
