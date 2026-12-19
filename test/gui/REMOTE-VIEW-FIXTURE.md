# Native GUI remote view fixture

`remote-view-fixture.sh` opens the native GUI against a private daemon over
loopback TCP using the normal `--connect` client path. It mints and redeems a
two-minute `read` pairing, stores the resulting bearer token in a mode-0600
temporary file, and revokes it when the fixture exits. The daemon owns a
disposable repository and a dirty worktree. The client gets a separate,
initially empty XDG profile and has no worktree or database of its own. The
script scrubs inherited `THEGN_*`, Git, SSH-agent, and GPG-agent settings, and
uses no user credentials. Pairing codes and tokens are never printed or saved
in the output directory.

Build on the Mac builder, then run from the repository root:

```sh
cargo build --locked -p thegn-host
cargo build --manifest-path gui/Cargo.toml --locked -p thegn-gui
THEGN_BIN=target/debug/thegn THEGN_GUI_BIN=target/debug/thegn-gui \
  test/gui/remote-view-fixture.sh
```

For Linux package acceptance, pass the installed package executable instead
of a debug binary, for example
`THEGN_GUI_BIN=/nix/store/<package>/bin/thegn-gui`. The fixture recognizes
the package root, verifies that executable plus its installed desktop entry
and icon belong to the same output, and records the package path, checkout
revision, and guest platform. Its Linux headless launcher records the GUI
process's actual HOME and all five XDG paths from `/proc`, replaces inherited
profile overrides with a private temporary profile, and verifies that only
the expected GUI window state is written. The GUI must render daemon-owned
worktree content from the fixture's private loopback daemon; the client profile
must remain free of daemon database files.

On macOS the script identifies the GUI's one visible normal window by its
fixture PID and CoreGraphics window number, then asks `screencapture` to capture
that window only. If it cannot verify one unique window or the window capture
fails, it reports `screenshot unavailable` and keeps going with the required
renderer receipt; it never captures the full desktop. On Linux it delegates to
`test/gui/headless-native.sh`, whose private headless compositor contains only
the fixture GUI. The optional screenshot path is `native-demo.png`; the
independent `render-receipt.txt` is required. The receipt is written only after
a native frame is presented and comes from the app-backed accessibility tree
built from that frame's painted hit map. The script requires the selected
`gui-remote` sidebar row, the daemon-owned `REMOTE-NOTE.md` in the Details
panel, and the explicit “Git and review badges: not available on this daemon”
field. It polls for that post-present receipt for up to 30 seconds on macOS
instead of treating a fixed sleep as readiness. The separate client state
directory and whole client profile are checked for database files after
launch.

The GUI receives only the exact supported live-view flags
`--connect <loopback-origin> --token-file <private-read-token> --config
<empty-client-config>`. The redemption response must contain a nonempty string
token and the exact `read` scope. The token is created mode `0600`, never
written to the output directory or logs, removed during cleanup, and its
pairing is revoked before the daemon stops. The fixture uses temporary HOME and
XDG profiles, scrubs inherited provider credential/config variables, and
supplies no provider credentials or write-scoped capability.

Set `KEEP_REMOTE_VIEW_FIXTURE=1` to preserve the isolated daemon profile and
repository for inspection; the read token is still removed and the pairing is
revoked. No test or build is run by the fixture script; the coordinator builds
the binaries on the Mac before running it.
