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

Each running shell needs its own process, because winit 0.30 allows one event
loop per process. When Android destroys the activity, the shell stops and
returns so that the destroy can complete; Android may keep the process. If it
then starts another activity in that process, the new entry ends the process
and Android restarts the activity in a new one. `stateNotNeeded` allows that
restart without saved state, and `singleTask` routes a repeated launch to the
running activity. The manifest handles size, density, split-screen, font and
locale changes in place, so those do not recreate the activity.

The restart has not been checked on a device or emulator. To check it, enable
"Don't keep activities" in the developer options, leave and reopen the app five
times, then enter split screen.

The packaging script deliberately selects only the Rust library target. The
desktop binary has no mobile `main`; use `./build.sh` for the supported mobile
package path.
