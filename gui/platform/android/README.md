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

Each activity gets its own process lifetime. winit 0.30 allows one event loop
per process and drops Android's destroy event, so the shell ends the process
when its activity is destroyed and the next launch starts a new one. The
manifest handles size, density and split-screen changes in place, so those do
not recreate the activity.

The packaging script deliberately selects only the Rust library target. The
desktop binary has no mobile `main`; use `./build.sh` for the supported mobile
package path.
