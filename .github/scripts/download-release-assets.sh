#!/usr/bin/env bash
# Retry release asset downloads without mixing partial files between attempts.
set -euo pipefail

tag=${1:?usage: download-release-assets.sh <tag> <destination> [gh release download args...]}
destination=${2:?usage: download-release-assets.sh <tag> <destination> [gh release download args...]}
shift 2

parent=$(dirname -- "$destination")
mkdir -p -- "$parent"
tmp_dir=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/release-download.XXXXXX")
trap 'rm -rf -- "$tmp_dir"' EXIT

for attempt in 1 2 3 4 5; do
  stage="$tmp_dir/attempt-$attempt"
  mkdir -p -- "$stage"
  set +e
  gh release download "$tag" --dir "$stage" "$@" >"$tmp_dir/stdout" 2>"$tmp_dir/stderr"
  status=$?
  set -e
  if ((status == 0)); then
    cat "$tmp_dir/stdout"
    cat "$tmp_dir/stderr" >&2
    mkdir -p -- "$destination"
    cp -a -- "$stage/." "$destination/"
    exit 0
  fi
  cat "$tmp_dir/stdout"
  cat "$tmp_dir/stderr" >&2
  if ! grep -Eiq \
    'error connecting|TLS handshake timeout|timed out|timeout|connection reset|connection refused|network is unreachable|HTTP (429|500|502|503|504)|status code (429|500|502|503|504)|rate limit' \
    "$tmp_dir/stderr" || ((attempt == 5)); then
    exit "$status"
  fi
  delay=$((1 << (attempt - 1)))
  echo "release-download: transient GitHub error; retrying in ${delay}s (attempt $((attempt + 1))/5)" >&2
  sleep "$delay"
done
