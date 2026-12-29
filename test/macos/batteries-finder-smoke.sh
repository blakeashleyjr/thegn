#!/usr/bin/env bash
# Exercise the generated batteries Finder app's bundled terminal -> launch.sh path.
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
mkdir -p "$HOME" "$tmp/inputs" "$tmp/apps"

cat >"$tmp/inputs/thegn" <<'EOF'
#!/usr/bin/env bash
if [[ ${1-} == --version ]]; then
  echo 'thegn 1.2.3'
  exit 0
fi
printf '%s\n' "$0" "${THEGN_ALACRITTY_CONFIG-}" "${FONTCONFIG_FILE-}" \
  "${THEGN_BATTERIES_FONT_DIR-}" >"$THEGN_SMOKE_RESULT"
EOF
chmod 0755 "$tmp/inputs/thegn"

cat >"$tmp/inputs/alacritty" <<'EOF'
#!/usr/bin/env bash
{
  printf '%s\n' "$0"
  printf '%s\n' "$@"
} >"$THEGN_SMOKE_ARGS"
while (($#)); do
  if [[ $1 == -e ]]; then
    shift
    exec "$@"
  fi
  shift
done
echo 'bundled Alacritty smoke shim did not receive -e' >&2
exit 1
EOF
chmod 0755 "$tmp/inputs/alacritty"
font="$tmp/inputs/FiraCodeNerdFont-Regular.ttf"
printf 'smoke font fixture\n' >"$font"
result="$tmp/launch-result"
args="$tmp/terminal-args"
alert_stub="$tmp/osascript-alert-stub"
alert_log="$tmp/osascript-alerts.log"
app="$tmp/apps/thegn.app"

cat >"$alert_stub" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "${2-}" >>"$THEGN_TEST_ALERT_LOG"
EOF
chmod 0755 "$alert_stub"

"$root/packaging/macos/make-app.sh" \
  --bin "$tmp/inputs/thegn" \
  --dest "$tmp/apps" \
  --batteries \
  --alacritty "$tmp/inputs/alacritty" \
  --font "$font" \
  --env "THEGN_SMOKE_RESULT=$result"

cmp "$tmp/inputs/thegn" "$app/Contents/MacOS/thegn-bin"
cmp "$tmp/inputs/alacritty" "$app/Contents/MacOS/alacritty"
profile="$HOME/Library/Application Support/Thegn/alacritty.toml"
fontconfig="$HOME/Library/Application Support/Thegn/fontconfig.conf"
THEGN_SMOKE_ARGS="$args" "$app/Contents/MacOS/thegn"
[[ -f $result ]] || {
  echo 'bundled launch.sh did not execute bundled thegn' >&2; exit 1
}
[[ "$(sed -n '1p' "$result")" == "$app/Contents/MacOS/thegn-bin" ]] || {
  echo 'launch.sh did not execute the Thegn copy inside the app' >&2
  exit 1
}
[[ "$(sed -n '2p' "$result")" == "$profile" ]] || {
  echo 'batteries launch did not pass its generated user-local profile' >&2
  exit 1
}
[[ "$(sed -n '3p' "$result")" == "$fontconfig" ]] || {
  echo 'batteries launch did not set its generated Fontconfig profile' >&2
  exit 1
}
[[ "$(sed -n '4p' "$result")" == "$app/Contents/Resources/fonts" ]] || {
  echo 'batteries launch did not use the bundled font directory' >&2
  exit 1
}
[[ "$(sed -n '1p' "$args")" == "$app/Contents/MacOS/alacritty" ]] || {
  echo 'Finder entry point did not execute the Alacritty copy inside the app' >&2
  exit 1
}
[[ -f $profile && -w $profile ]] || {
  echo 'generated user-local profile is not writable' >&2
  exit 1
}
grep -Fq "$app/Contents/Resources/launch.sh" "$args" || {
  echo 'bundled terminal command did not use Resources/launch.sh' >&2
  exit 1
}
grep -Fxq "$profile" "$args" || {
  echo 'bundled terminal command did not receive the generated user-local profile' >&2
  exit 1
}

# Missing env is rejected before the Thegn payload runs. Replace the synchronous
# GUI alert only in this generated fixture, as test/make-app.sh does.
common="$app/Contents/Resources/common.sh"
python3 - "$common" "$alert_stub" <<'PY'
import pathlib, sys

path = pathlib.Path(sys.argv[1])
contents = path.read_bytes()
needle = b"/usr/bin/osascript"
if contents.count(needle) != 1:
    raise SystemExit("expected exactly one GUI-alert command in common.sh")
path.write_bytes(contents.replace(needle, sys.argv[2].encode(), 1))
PY
rm "$app/Contents/Resources/env" "$result"
if THEGN_SMOKE_ARGS="$args" THEGN_TEST_ALERT_LOG="$alert_log" \
  "$app/Contents/MacOS/thegn" >"$tmp/missing-component.log" 2>&1; then
  echo 'Finder launcher succeeded with its required environment component missing' >&2
  exit 1
fi
if [[ -e $result ]]; then
  echo 'missing environment file did not prevent the Thegn payload from running' >&2
  exit 1
fi
if ! grep -Fq 'launcher environment file missing' "$tmp/missing-component.log"; then
  cat "$tmp/missing-component.log" >&2
  echo 'missing-component failure did not identify the absent environment file' >&2
  exit 1
fi
if ! grep -Fq 'launcher environment file missing' "$alert_log"; then
  echo 'missing-component failure did not use the headless alert stub' >&2
  exit 1
fi

echo 'batteries-finder-smoke: bundled launch path and missing-component case passed'
