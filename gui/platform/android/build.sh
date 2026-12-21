#!/usr/bin/env bash
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
gui_root="$(cd "$here/../.." && pwd)"
mkdir -p "$here/app/src/main/jniLibs/arm64-v8a"
cargo ndk -t arm64-v8a -o "$here/app/src/main/jniLibs" rustc \
  --manifest-path "$gui_root/thegn-gui/Cargo.toml" --lib --release \
  --crate-type cdylib
gradle -p "$here" assembleDebug
