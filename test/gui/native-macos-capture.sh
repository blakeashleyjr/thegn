#!/usr/bin/env bash
# Capture one timestamped screenshot of the active Mac desktop for a smoke step.
# Usage: test/gui/native-macos-capture.sh EVIDENCE_DIR LABEL
set -euo pipefail
out="${1:?usage: native-macos-capture.sh EVIDENCE_DIR LABEL}"
label="${2:?usage: native-macos-capture.sh EVIDENCE_DIR LABEL}"
[[ -d "$out/screenshots" ]] || {
  echo "no screenshots directory in $out" >&2
  exit 2
}
[[ $label =~ ^[a-z0-9][a-z0-9-]{0,47}$ ]] || {
  echo "label must be lowercase letters, digits and dashes" >&2
  exit 2
}
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
image="$out/screenshots/$stamp-$label.png"
screencapture -x "$image"
{
  printf 'captured_utc=%s\n' "$stamp"
  printf 'label=%s\n' "$label"
  printf 'image=%s\n' "$image"
  printf 'sha256=%s\n' "$(shasum -a 256 "$image" | awk '{print $1}')"
  sips -g pixelWidth -g pixelHeight "$image" | tail -n 2
} >"$out/screenshots/$stamp-$label.txt"
printf '%s\n' "$image"
