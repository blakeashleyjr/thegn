# Android packaging

The Android application embeds the Rust `thegn-gui` library with the NDK
activity glue provided by winit. Use `nix develop .#mobile`, which provides the
pinned SDK 36, NDK r28, cargo-ndk, JDK 21 and Gradle, then build from this folder:

```sh
./build.sh
```

The APK carries `gui/THIRD_PARTY_NOTICES.md` as the asset
`THIRD_PARTY_NOTICES.md`, and the build fails if that file is missing. Regenerate
it with `just third-party-notices` after changing `gui/Cargo.lock`.

The app targets SDK 36, so Android 15 and later draw it edge to edge: its
surface runs under the status bar, the navigation bar and the soft keyboard,
and neither the manifest nor `adjustResize` changes that. The content rectangle
is then the whole window, so the shell takes the system bar, display cutout and
keyboard insets from `WindowInsets` and lays out inside them.
Below API 30 it takes the older system window insets, which include the keyboard
because the manifest requests `adjustResize`.

Pinned winit 0.30.13 reports no inset changes, and Android reports them to views
only. `ThegnActivity`, a small `NativeActivity` subclass and the app's only Java
code, listens on the decor view and passes the four numbers to the Rust library.
Each change wakes the event loop, so nothing polls for it.

When the keyboard leaves too little height for the chrome and one terminal row,
as it can in landscape, the shell shows only the focused pane and the key row
until the keyboard closes.

None of this has been checked on a device or emulator. To check it, run the app
on an API 36 emulator, open the keyboard in a pane, and confirm that the
masthead is below the status bar and that the prompt and the key row are above
the keyboard. Dismiss the keyboard with the back gesture and confirm that the
pane grows back without another touch. Repeat in landscape, where only the
prompt and the key row have to stay visible.

The initial build is a demo shell; pairing and secure credential storage are
separate outstanding work.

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
