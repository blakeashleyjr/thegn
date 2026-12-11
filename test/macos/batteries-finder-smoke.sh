#!/usr/bin/env bash
# Exercise the generated Finder app's terminal -> bundled launch.sh path.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
if [[ "$(uname -s)" != Darwin ]]; then
  echo "batteries-finder-smoke: requires macOS" >&2
  exit 2
fi

tmp="$(mktemp -d "${TMPDIR:-/tmp}/thegn-batteries-finder.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
export HOME="$tmp/home"
export SHELL=/bin/bash
mkdir -p "$HOME" "$tmp/bin" "$tmp/apps"

cat >"$tmp/bin/thegn" <<'EOF'
#!/usr/bin/env bash
if [[ ${1-} == --version ]]; then
  echo 'thegn 1.2.3'
  exit 0
fi
printf '%s\n' "${THEGN_ALACRITTY_CONFIG-}" >"$THEGN_SMOKE_RESULT"
EOF
chmod 0755 "$tmp/bin/thegn"

cat >"$tmp/bin/alacritty" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$@" >"$THEGN_SMOKE_ARGS"
while (($#)); do
  if [[ $1 == -e ]]; then
    shift
    exec "$@"
  fi
  shift
done
echo 'alacritty smoke shim did not receive -e' >&2
exit 1
EOF
chmod 0755 "$tmp/bin/alacritty"

config="$tmp/config/alacritty.toml"
mkdir -p "$(dirname "$config")"
printf '[font]\n' >"$config"
result="$tmp/launch-result"
args="$tmp/terminal-args"
app="$tmp/apps/thegn.app"

"$root/packaging/macos/make-app.sh" \
  --bin "$tmp/bin/thegn" \
  --dest "$tmp/apps" \
  --terminal "$tmp/bin/alacritty" \
  --alacritty-config "$config" \
  --env "THEGN_SMOKE_RESULT=$result" \
  --env "THEGN_SMOKE_ARGS=$args"

"$app/Contents/MacOS/thegn"
[[ -f $result ]] || { echo 'bundled launch.sh did not execute thegn' >&2; exit 1; }
[[ $(<"$result") == "$config" ]] || {
  echo "bundled launch did not pass the configured Alacritty profile: $(<"$result")" >&2
  exit 1
}
grep -Fq "$app/Contents/Resources/launch.sh" "$args" || {
  echo 'generated terminal command did not use the app bundle Resources/launch.sh' >&2
  exit 1
}
grep -Fxq "$config" "$args" || {
  echo 'generated terminal command did not receive the configured profile' >&2
  exit 1
}

# The launcher's bundled environment file is a required component. Removing it
# must fail closed through the same generated app entry point.
rm "$app/Contents/Resources/env"
if "$app/Contents/MacOS/thegn" >"$tmp/missing-component.log" 2>&1; then
  echo 'Finder launcher succeeded with its required environment component missing' >&2
  exit 1
fi
if ! grep -Fq 'launcher environment file missing' "$tmp/missing-component.log"; then
  cat "$tmp/missing-component.log" >&2
  echo 'missing-component failure did not identify the absent bundled environment file' >&2
  exit 1
fi

echo 'batteries-finder-smoke: bundled launch path and missing-component case passed'
