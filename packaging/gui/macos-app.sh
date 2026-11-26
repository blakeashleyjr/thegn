#!/usr/bin/env bash
# Stage an already-built native GUI binary as a hermetic local macOS .app.
# This script does not build the GUI, sign, notarize, install, or publish it.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
binary=""
version=""
dest=""

usage() {
  cat >&2 <<'USAGE'
usage: macos-app.sh --binary PATH --version VERSION --dest APP_PATH

Stages the bundle at APP_PATH (for example /Applications/thegn-gui.app).
VERSION must be numeric dotted (for example 1.2.3). The destination must not
already exist. The app bundle is unsigned and local.
USAGE
}

while (($#)); do
  case "$1" in
  --binary)
    binary="${2-}"
    shift
    ;;
  --version)
    version="${2-}"
    shift
    ;;
  --dest)
    dest="${2-}"
    shift
    ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    echo "macos-app.sh: unknown argument: $1" >&2
    usage
    exit 2
    ;;
  esac
  shift
done

[[ "$(uname -s)" == Darwin ]] || {
  echo "macos-app.sh: macOS host required" >&2
  exit 1
}
[[ -n $binary && -f $binary && -x $binary ]] || {
  echo "macos-app.sh: --binary must name an executable file" >&2
  exit 2
}
[[ $version =~ ^[0-9]+(\.[0-9]+){1,2}$ ]] || {
  echo "macos-app.sh: --version must be numeric dotted" >&2
  exit 2
}
[[ -n $dest ]] || {
  echo "macos-app.sh: --dest is required" >&2
  exit 2
}

binary="$(cd "$(dirname "$binary")" && pwd)/$(basename "$binary")"
mkdir -p "$(dirname "$dest")"
dest="$(cd "$(dirname "$dest")" && pwd)/$(basename "$dest")"
[[ ! -e $dest && ! -L $dest ]] || {
  echo "macos-app.sh: destination already exists: $dest" >&2
  exit 1
}

# Build beside the final bundle so the final rename is atomic on this volume.
stage="$(mktemp -d "$(dirname "$dest")/.thegn-gui-app.XXXXXXXX")"
cleanup() { [[ -z ${stage:-} ]] || rm -rf -- "$stage"; }
trap cleanup EXIT
app="$stage/thegn-gui.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
install -m 0755 "$binary" "$app/Contents/MacOS/thegn-gui"
install -m 0644 "$root/packaging/macos/thegn.icns" "$app/Contents/Resources/thegn-gui.icns"
cat >"$app/Contents/Resources/README.txt" <<'RESOURCES'
thegn-gui app resources

The desktop executable embeds its DejaVu fonts, help pages, and renderer
shaders at build time. It does not resolve them from the current directory or
from paths beside the executable. The icon is the only runtime bundle resource.
RESOURCES
cat >"$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>thegn-gui</string>
  <key>CFBundleDisplayName</key><string>thegn-gui</string>
  <key>CFBundleExecutable</key><string>thegn-gui</string>
  <key>CFBundleIdentifier</key><string>com.github.blakeashleyjr.thegn-gui</string>
  <key>CFBundleIconFile</key><string>thegn-gui</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
printf 'APPL????' >"$app/Contents/PkgInfo"
/usr/bin/plutil -lint "$app/Contents/Info.plist"
# `mv` treats an existing directory as a container and can publish inside it.
# Darwin's RENAME_EXCL makes the final exact-path rename fail atomically when
# another invocation has already published the destination.
rename_helper="$stage/rename-excl"
xcrun --sdk macosx clang -O2 -o "$rename_helper" "$here/rename-excl.c"
"$rename_helper" "$app" "$dest"
rm -rf -- "$stage"
stage=""
echo "staged $dest"
