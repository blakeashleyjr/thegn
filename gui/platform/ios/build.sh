#!/usr/bin/env bash
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
gui_root="$(cd "$here/../.." && pwd)"
rust_dir="$here/Rust"
headers_dir="$rust_dir/Headers"
target_dir="${CARGO_TARGET_DIR:-$gui_root/target}"
mkdir -p "$headers_dir"

for target in aarch64-apple-ios aarch64-apple-ios-sim; do
  cargo rustc --manifest-path "$gui_root/thegn-gui/Cargo.toml" --lib \
    --crate-type staticlib --target "$target" --release
done

cp "$target_dir/aarch64-apple-ios/release/libthegn_gui.a" "$rust_dir/libthegn_gui_device.a"
cp "$target_dir/aarch64-apple-ios-sim/release/libthegn_gui.a" "$rust_dir/libthegn_gui_sim_arm64.a"
cat > "$rust_dir/winit.h" <<'EOF'
void start_winit_app(void);
EOF
cp "$rust_dir/winit.h" "$headers_dir/winit.h"
rm -rf "$rust_dir/Thegn.xcframework"
xcodebuild -create-xcframework \
  -library "$rust_dir/libthegn_gui_device.a" -headers "$headers_dir" \
  -library "$rust_dir/libthegn_gui_sim_arm64.a" -headers "$headers_dir" \
  -output "$rust_dir/Thegn.xcframework"
xcodegen generate --spec "$here/project.yml"
xcodebuild -project "$here/Thegn.xcodeproj" -scheme Thegn \
  -derivedDataPath "$here/build" -sdk iphonesimulator -configuration Debug build
