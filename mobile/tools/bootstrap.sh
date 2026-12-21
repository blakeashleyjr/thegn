#!/usr/bin/env bash
# Validate and expose the mobile shell environment provided by nix develop.
set -euo pipefail

usage() {
  echo "usage: mobile/tools/bootstrap.sh --check|--print-env" >&2
  exit 2
}

[ "$#" -eq 1 ] || usage
if [ -n "${THEGN_MOBILE_ORDER_LOG:-}" ]; then
  printf 'bootstrap %s\n' "$1" >>"$THEGN_MOBILE_ORDER_LOG"
fi
case "$1" in
--check)
  failed=0
  for variable in ANDROID_HOME ANDROID_NDK_ROOT; do
    value=${!variable:-}
    if [ -z "$value" ] || [ ! -d "$value" ]; then
      echo "bootstrap.sh: $variable must name an existing directory" >&2
      failed=1
    fi
  done
  for tool in rustc cargo cargo-ndk java; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      echo "bootstrap.sh: missing $tool on PATH" >&2
      failed=1
    fi
  done
  [ "$failed" -eq 0 ] || exit 1
  echo "bootstrap.sh: check ok"
  ;;
--print-env)
  echo "bootstrap.sh: print-env" >&2
  for variable in ANDROID_HOME ANDROID_SDK_ROOT ANDROID_NDK_ROOT ANDROID_NDK_HOME; do
    if [ "${!variable+x}" = x ]; then
      if [ -n "${THEGN_MOBILE_ORDER_LOG:-}" ]; then
        printf 'export %s=%s\n' "$variable" "${!variable}" >>"$THEGN_MOBILE_ORDER_LOG"
      fi
      printf 'export %s=%q\n' "$variable" "${!variable}"
    fi
  done
  ;;
*) usage ;;
esac
