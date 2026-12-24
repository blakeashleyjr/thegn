# Android packaging

The Android application embeds the Rust `thegn-gui` library with the NDK
activity glue provided by winit. Use `nix develop .#mobile`, which provides the
pinned SDK 36, NDK r28, cargo-ndk, JDK 21 and Gradle, then build from this folder:

```sh
./build.sh
```

The manifest launches `NativeActivity`, keeps the app within the system
content area, and requests `adjustResize` for the soft keyboard. Pinned winit
0.30.13 currently logs Android content-rectangle changes without forwarding
them, so keyboard-visible viewport sizing remains unverified. The initial
build is a demo shell; pairing and secure credential storage are separate
outstanding work.

The packaging script deliberately selects only the Rust library target. The
desktop binary has no mobile `main`; use `./build.sh` for the supported mobile
package path.
