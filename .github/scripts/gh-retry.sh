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
    explicit_method=false
    request_data=false
    api_args=("$@")
    for ((index = 0; index < ${#api_args[@]}; index++)); do
      arg=${api_args[index]}
      case "$arg" in
        --method|-X)
          ((index + 1 < ${#api_args[@]})) || { echo "gh-retry.sh requires a method after $arg" >&2; exit 2; }
          method=${api_args[index + 1]}
          explicit_method=true
          ((index += 1))
          ;;
        --method=*) method=${arg#*=}; explicit_method=true ;;
        -X?*) method=${arg#-X}; explicit_method=true ;;
        --field|-f|--raw-field|-F|--input)
          request_data=true
          (($# >= 2)) || { echo "gh-retry.sh requires a value after $arg" >&2; exit 2; }
          ((index += 1))
          ;;
        --field=*|--raw-field=*|--input=*|-f?*|-F?*) request_data=true ;;
        *) ;;
      esac
    done
    method=${method^^}
    [[ $method == GET && ( $explicit_method == true || $request_data == false ) ]] || {
      echo "gh-retry.sh only accepts idempotent GET requests" >&2
      exit 2
    }
    ;;
  "release view"|"run view") ;;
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
