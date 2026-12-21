# iOS packaging

Build on an Apple Silicon Mac with Xcode, XcodeGen, Rust targets
`aarch64-apple-ios` and `aarch64-apple-ios-sim`:

```sh
./build.sh
```

The script builds the Rust library as static archives for device and the Apple
Silicon simulator, packages those slices in an XCFramework, and asks XcodeGen
to create the Xcode project. The app plist supplies executable and build-version
metadata, and the static XCFramework is linked without being embedded as a
dynamic framework. Header staging is isolated from the Rust archives. The
script honors `CARGO_TARGET_DIR` when copying Cargo artifacts. The packaging
path intentionally does not select the desktop binary.
The `main.m` entry point calls winit's exported `start_winit_app` after UIKit
starts the process. iOS safe-area dimensions come from winit's client area.
The initial native app entry point starts the demo; pairing and secure
credential storage remain outstanding.
