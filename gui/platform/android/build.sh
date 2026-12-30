#!/usr/bin/env bash
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
gui_root="$(cd "$here/../.." && pwd)"
mkdir -p "$here/app/src/main/jniLibs/arm64-v8a"
cargo ndk -t arm64-v8a -o "$here/app/src/main/jniLibs" rustc \
  --manifest-path "$gui_root/thegn-gui/Cargo.toml" --lib --release \
  --crate-type cdylib
gradle -p "$here" assembleDebug
apk="$here/app/build/outputs/apk/debug/app-debug.apk"
[ -f "$apk" ] || {
  echo "build.sh: assembleDebug produced no $apk" >&2; exit 1
}
echo "build.sh: built $apk"
