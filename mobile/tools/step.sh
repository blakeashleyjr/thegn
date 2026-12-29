#!/usr/bin/env bash
# Shared entry point for remote Android build and verification steps.
set -euo pipefail

KNOWN_STEPS="doctor rust-check rust-test apk-debug"
# Later issues add spike-apk, ffi-check and apk-release.

usage() {
  echo "usage: mobile/tools/step.sh <step> [args...]" >&2
  exit 2
}

[ $# -ge 1 ] || usage
step=$1
shift
case "$step" in
'' | *[!a-z0-9-]*)
  echo "step.sh: invalid step '$step'" >&2
  exit 2
  ;;
esac
case " $KNOWN_STEPS " in
*" $step "*) ;;
*)
  echo "step.sh: unknown step '$step'; known: $KNOWN_STEPS" >&2
  exit 2
  ;;
esac

validate_path() {
  local value=$1 part
  case "$value" in
  '' | *[!A-Za-z0-9._/-]* | /*) return 1 ;;
  esac
  IFS=/ read -r -a parts <<<"$value"
  for part in "${parts[@]}"; do
    case "$part" in . | ..) return 1 ;; esac
  done
}

doctor() {
  local rustc_version cargo_ndk_version jdk_version sdk_version ndk_version
  local -a platforms build_tools
  shopt -s nullglob
  platforms=("$ANDROID_HOME"/platforms/*)
  build_tools=("$ANDROID_HOME"/build-tools/*)
  rustc_version=$(rustc --version) || rustc_version=""
  cargo_ndk_version=$(cargo ndk --version) || cargo_ndk_version=""
  jdk_version=$(java -version 2>&1 | head -n 1) || jdk_version=""
  sdk_version="$(printf '%s\n' "${platforms[@]##*/}" "${build_tools[@]##*/}" | sed '/^$/d' | paste -sd ', ' -)"
  ndk_version=$(sed -n 's/^Pkg.Revision[[:space:]]*=[[:space:]]*//p' "$ANDROID_NDK_ROOT/source.properties" | head -n 1)
  if [ -z "$rustc_version" ] || [ -z "$cargo_ndk_version" ] || [ -z "$jdk_version" ] ||
    [ -z "$sdk_version" ] || [ -z "$ndk_version" ]; then
    echo "step.sh: doctor could not read every tool version" >&2
    exit 1
  fi
  printf 'rustc: %s\ncargo-ndk: %s\njdk: %s\nsdk: %s\nndk: %s\n' \
    "$rustc_version" "$cargo_ndk_version" "$jdk_version" "$sdk_version" "$ndk_version"
}

"$(dirname "$0")/bootstrap.sh" --check
eval "$("$(dirname "$0")/bootstrap.sh" --print-env)"
case "$step" in
doctor)
  [ $# -eq 0 ] || usage
  doctor
  ;;
rust-check)
  [ $# -eq 1 ] || usage
  if ! validate_path "$1"; then
    echo "step.sh: rust-check manifest path must be a relative path without '.' or '..' segments" >&2
    exit 2
  fi
  [ -f "$1" ] || {
    echo "step.sh: manifest not found: $1" >&2; exit 1
  }
  exec cargo ndk -t arm64-v8a check --manifest-path "$1"
  ;;
rust-test)
  # Host target: arm64 Android binaries cannot run on the build machine.
  [ $# -eq 1 ] || usage
  if ! validate_path "$1"; then
    echo "step.sh: rust-test manifest path must be a relative path without '.' or '..' segments" >&2
    exit 2
  fi
  [ -f "$1" ] || {
    echo "step.sh: manifest not found: $1" >&2; exit 1
  }
  exec cargo test --manifest-path "$1"
  ;;
apk-debug)
  [ $# -eq 0 ] || usage
  command -v gradle >/dev/null 2>&1 || {
    echo "step.sh: apk-debug needs gradle on PATH" >&2
    exit 1
  }
  exec bash gui/platform/android/build.sh
  ;;
esac
