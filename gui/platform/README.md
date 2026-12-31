# Native mobile shells

The mobile targets reuse `thegn-gui`'s winit shell and renderer. Both start in
demo mode until a native pairing flow is available. `thegn-gui` handles mobile
touch input with the same recognizer as the browser: taps, long-press context
menus, one- and two-finger scrollback, long-press then drag to select text,
dragging a divider or a scrollbar, pinch zoom, and the
Esc/Ctrl/Tab/arrow/Paste accessory row.
Gesture thresholds are logical pixels, scaled by the window's scale factor.

On Android, copy and paste use the system `ClipboardManager` through JNI, on the
`thegn-gui-clip` worker so a slow content provider does not stop the event loop.
This has not been run on an emulator or device yet. iOS has no clipboard bridge:
copy and paste there answer "clipboard unavailable".

The application handler releases its window and GPU state on mobile suspend,
creates a fresh surface on resume, and asks the retained control client to
refresh its topics. A reconnecting client resubscribes with fresh snapshots.
The iOS client area is winit's safe area. Android draws the app edge to edge,
under the system bars and the soft keyboard; the activity reports their insets
and the layout stays inside them (see [`android/README.md`](android/README.md)).
Confirm the exact inset behavior on the supported emulator and device profiles
during the M6 smoke run.

- Android: see [`android/README.md`](android/README.md).
- iOS: see [`ios/README.md`](ios/README.md).

Pairing, persistent credentials, and live-daemon packaging are still pending.
The initial native app entry points intentionally run the demo and do not claim
the M6 pairing smoke test is complete.
