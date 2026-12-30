# Android packaging

The Android application embeds the Rust `thegn-gui` library with the NDK
activity glue provided by winit. Use `nix develop .#mobile`, which provides the
pinned SDK 36, NDK r28, cargo-ndk, JDK 21 and Gradle, then build from this folder:

```sh
./build.sh
```

The app targets SDK 36, so Android 15 and later draw it edge to edge: its
surface runs under the status bar, the navigation bar and the soft keyboard,
and neither the manifest nor `adjustResize` changes that. The content rectangle
is then the whole window, so the shell reads the system bar, display cutout and
keyboard insets from the decor view's `WindowInsets` and lays out inside them.
Below API 30 it reads the older system window insets, which include the keyboard
because the manifest requests `adjustResize`.

Pinned winit 0.30.13 reports no inset changes. The shell reads them again after
a resize or a keyboard request, when other events wake it, and four times a
second while the soft keyboard may be up, because the user can dismiss it
without an event reaching the app.

None of this has been checked on a device or emulator. To check it, run the app
on an API 36 emulator, open the keyboard in a pane, and confirm that the
masthead is below the status bar and that the prompt and the key row are above
the keyboard. Repeat with the keyboard closed and in landscape.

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
