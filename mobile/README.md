# Android mobile workspace

`mobile/` is the home of the Android app and its M-* programme tooling.
Prepare the Mac with `nix develop .#mobile`; no bootstrap script is needed.
The shell provides the pinned SDK through nixpkgs `androidenv` in `flake.nix`,
plus Gradle for building the debug APK with `just mobile-remote
host=<ssh-host> step=apk-debug`. Fetch it with
`THEGN_MOBILE_FETCH=src/gui/platform/android/app/build/outputs/apk/debug/app-debug.apk`.
The owner accepted Google's Android SDK licence on 2026-12-12.

| Component          | Version                |
| ------------------ | ---------------------- |
| Android platform   | `android-36`           |
| Build tools        | `36.0.0`               |
| NDK                | `28.2.13676358` (r28c) |
| Command-line tools | `19.0`                 |

`aarch64-linux` has no Google NDK host build and is not supported by this shell.
Check the environment with `echo "$ANDROID_HOME" "$ANDROID_NDK_ROOT"`.
Run `just mobile-remote host=<ssh-host> step=doctor` to check the remote shell.
