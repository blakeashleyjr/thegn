#!/usr/bin/env bash
# Retry idempotent GitHub reads when the API or transport is temporarily down.
set -euo pipefail

if (($# < 2)) || [[ $1 != gh ]]; then
  echo "usage: gh-retry.sh gh <read command> [args...]" >&2
  exit 2
fi
shift

case "$1 ${2:-}" in
  "api "*)
    method=GET
    for arg in "$@"; do
      case "$arg" in
        --method|-X) method=explicit ;;
        --method=*) method=${arg#*=} ;;
        -X?*) method=${arg#-X} ;;
        *)
          if [[ $method == explicit ]]; then
            method=$arg
          fi
          ;;
      esac
    done
    method=${method^^}
    [[ $method == GET ]] || {
      echo "gh-retry.sh only accepts idempotent GET requests" >&2
      exit 2
    }
    ;;
  "release view") ;;
  *)
    echo "gh-retry.sh only accepts GitHub read commands" >&2
    exit 2
    ;;
esac

tmp_dir=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/gh-retry.XXXXXX")
trap 'rm -rf -- "$tmp_dir"' EXIT

for attempt in 1 2 3 4 5; do
  set +e
  gh "$@" >"$tmp_dir/stdout" 2>"$tmp_dir/stderr"
  status=$?
  set -e
  if ((status == 0)); then
    cat "$tmp_dir/stdout"
    cat "$tmp_dir/stderr" >&2
    exit 0
  fi

  if ! grep -Eiq \
    'error connecting|TLS handshake timeout|timed out|timeout|connection reset|connection refused|network is unreachable|HTTP (429|500|502|503|504)|status code (429|500|502|503|504)|rate limit' \
    "$tmp_dir/stderr" || ((attempt == 5)); then
    cat "$tmp_dir/stdout"
    cat "$tmp_dir/stderr" >&2
    exit "$status"
  fi

  cat "$tmp_dir/stderr" >&2
  delay=$((1 << (attempt - 1)))
  echo "gh-retry: transient GitHub error; retrying in ${delay}s (attempt $((attempt + 1))/5)" >&2
  sleep "$delay"
done
