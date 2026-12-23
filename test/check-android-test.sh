#!/usr/bin/env bash
# Regression check: outside nix develop, check-android must skip before rustc.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
just_bin="$(command -v just)"
original_path="$PATH"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/bin"
cat >"$tmp/bin/rustc" <<'STUB'
#!/usr/bin/env bash
touch "$CHECK_ANDROID_RUSTC_CALLED"
exit 97
STUB
chmod +x "$tmp/bin/rustc"

if output="$(env -u IN_NIX_SHELL CHECK_ANDROID_RUSTC_CALLED="$tmp/rustc-called" \
  PATH="$tmp/bin:$original_path" "$just_bin" --justfile "$ROOT/justfile" check-android 2>&1)"; then
  :
else
  printf '%s\n' "$output" >&2
  echo "check-android failed outside nix develop" >&2
  exit 1
fi
if [[ $output != *"check-android: SKIP outside 'nix develop'"* ]]; then
  printf '%s\n' "$output" >&2
  echo "check-android did not print the outside-shell SKIP" >&2
  exit 1
fi
if [[ -e "$tmp/rustc-called" ]]; then
  echo "check-android probed rustc before skipping outside nix develop" >&2
  exit 1
fi
echo "check-android-test: ok"
