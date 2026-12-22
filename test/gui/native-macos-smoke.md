# THE-2496 native Mac interaction smoke

Run this owner-operated harness on **the managed Mac builder (Apple silicon)**. It qualifies the native window and interaction path; THE-2527 owns visual/pixel qualification and THE-2487 owns the terminal workflow suite.

## Build the exact source on the Mac builder

Set `SDKROOT` from Apple's installed system SDK so native probes and GUI build scripts use the host SDK. Keep the build directory and evidence path on the Mac when the lead's queue uses a temporary checkout.

```sh
export SDKROOT="$(xcrun --sdk macosx --show-sdk-path)"
build_dir="${THEGN_2496_BUILD_DIR:-$PWD/target/the-2496}"
cargo build --locked --target-dir "$build_dir" -p thegn-host --bin thegn
cargo build --locked --target-dir "$build_dir" --manifest-path gui/Cargo.toml \
  -p thegn-gui --bin thegn-gui --features a11y
file "$build_dir/debug/"{thegn,thegn-gui}
shasum -a 256 "$build_dir/debug/"{thegn,thegn-gui}
codesign -dv --verbose=2 "$build_dir/debug/thegn-gui"
```

Record `git rev-parse HEAD`, clean status, binary hashes, macOS version/build, `uname -m`, `sysctl -n hw.model`, signing status, and the GUI log's selected GPU/backend. The `a11y` feature is required for the native AccessKit adapter.

## Start the isolated smoke

```sh
THEGN_BIN="$build_dir/debug/thegn" \
THEGN_GUI="$build_dir/debug/thegn-gui" \
  test/gui/native-macos-smoke.sh
# Also exercise the explicit evidence-directory form. Choose a fresh path.
THEGN_BIN="$build_dir/debug/thegn" \
THEGN_GUI="$build_dir/debug/thegn-gui" \
  test/gui/native-macos-smoke.sh "$HOME/.cache/thegn-remote/thegn/artifacts/THE-2496/explicit-$(date -u +%Y%m%dT%H%M%SZ)/evidence"
```

The launcher uses a short private 0700 directory under `/tmp` for explicit Unix daemon and relay-control sockets. By default, durable evidence goes under `$HOME/.cache/thegn-remote/thegn/artifacts/THE-2496/<timestamp-pid>/evidence`; pass an explicit evidence directory to override this. Keep that directory outside any temporary checkout. It runs the Unix-only `thegn daemon --socket …` in the foreground; no loopback HTTP server or free-port readiness probe is involved. A same-user Unix relay gives the GUI a separate socket path so the GUI connection can be interrupted while the daemon and PTY remain alive. The launcher owns and reaps the GUI, relay and daemon. Screenshots stay under the evidence directory's `screenshots/` child.

The daemon and TUI run from a disposable Git repository/workspace with private HOME and XDG directories. It includes a committed README and `src/native-smoke.txt`, then creates a registered Thegn worktree for sidebar tree/selection checks. Before the fixture is opened, the launcher records `hello` and verifies that the explicitly selected daemon has an empty session roster. In the second terminal, source the printed `$E/native-env.sh`; use `thegn_smoke …` for all thegn commands. That wrapper clears inherited `THEGN_*`, Git identity and agent variables, fixes the private configuration and changes to the disposable workspace. Do not run raw `thegn` commands for this smoke.

Before opening the GUI, the launcher independently tests relay lifecycle and fixture continuity. It pauses one accepted connection after the upstream socket is registered (and requires an explicit `registered=1` status) but before connect, then requires stop to acknowledge, close that client, remove the GUI socket pathname, and make a new connect fail specifically with `ENOENT`. It sends a marker directly to the still-live daemon while the relay is stopped and requires the fixture-specific `NATIVE_SMOKE_INPUT:` response in a decoded snapshot, then repeats the pathname and `ENOENT` checks after that offline input has been consumed. After restoring the same socket path, it sends a real HTTP `POST /v1/sessions/{id}/input` through that socket, checks the HTTP response, confirms the fixture-specific reply, and stops the established bridge with EOF. It verifies pathname removal and `ENOENT` again after this stop. It then restarts the relay one final time and sends another fixture-specific input through the exposed socket; only a successful response and fixture reply allow the GUI to launch. `relay-reconnect.json` is written even when a check fails and retains each observed socket path, pathname state, connect error and failure reason. Any failed preflight aborts the desktop run.

## Interaction checklist and evidence

Set `E` to the printed evidence directory. The capture helper writes screenshots and checksums to the same directory created by the launcher:

```sh
E=/path/printed/by/the/harness
test/gui/native-macos-capture.sh "$E" initial-pane
```

Record per-step PASS/FAIL/BLOCKED in `$E/outcomes.md` and capture each checkpoint.

1. **Open, split and focus.** Confirm `NATIVE_SMOKE_READY`. Capture `initial-pane`; use Ctrl+Shift+E to split right and capture `split-open`. Click each intended pane, then use Ctrl+Shift+Space followed by an arrow to move focus, since Option+Arrow yields in interactive panes. Capture both focus states and inspect pane text and focus labels in Accessibility Inspector while both panes are still visible. Verify unique replies go only to the selected pane. Immediately select the new shell, then close it with Ctrl+Shift+W and confirm the original fixture remains interactive.
2. **Keyboard and clipboard.** Type `keyboard-marker-2496`, Return; confirm the matching `NATIVE_SMOKE_INPUT` reply. Use `printf paste-marker-2496 | pbcopy`, focus the fixture, Cmd+V and Return; confirm its matching reply. Capture after each marker.
3. **Resize.** With the pane layout fixed, send `__SIZE__` and save `stty size`; record `thegn_smoke api call sessions.list` as `sessions-before-resize.json`. Resize the GUI window, send `__SIZE__` again and save `stty size`; record `sessions-after-resize.json`. Compare both PTY sizes and daemon roster geometry. Capture `resized-window`.
4. **Sidebar tree and selection.** Expand the disposable repository and select its registered `native-smoke-selection` worktree row. Confirm that the worktree row is selected and that the right panel shows the matching worktree context. Capture the tree and selected worktree. The current sidebar model has repo, worktree, folder and session rows; it does not expose file rows, so do not report README or source-file selection here.
5. **TUI synchronization.** Launch the TUI by running `thegn_smoke` with no arguments from the sourced environment. Attempt a TUI split and check whether it appears in the GUI. Record daemon roster visibility separately from layout/focus. Shared layout is an outstanding dependency in `add-runtime-session-split`; report the cross-client result as BLOCKED if it remains absent. Shared focus is evaluated only with explicit follow enabled.
6. **Reconnect without killing the fixture.** Keep the GUI open. In the second terminal, run `"$THEGN_SMOKE_RELAY" stop` and confirm it reports `stopped`; capture `disconnected`. Then send input directly to the still-running Unix daemon:

   ```sh
   session="$(sed -n 's/^session=//p' "$E/fixture.txt")"
   marker="$(printf '__DISCONNECTED_MARKER__\n' | base64 | tr -d '\n')"
   thegn_smoke api call sessions.input --params "{\"s\":\"$session\",\"b64\":\"$marker\"}"
   for _ in $(seq 1 50); do
     thegn_smoke api call sessions.snapshot --params "{\"s\":\"$session\"}" >"$E/snapshot-disconnected.json"
     python3 - "$E/snapshot-disconnected.json" "$E/snapshot-disconnected.ansi" <<'PY'
   import base64, json, sys
   doc = json.load(open(sys.argv[1]))
   doc = doc.get("data", doc)
   open(sys.argv[2], "wb").write(base64.b64decode(doc["ansi_b64"]))
   PY
     if grep -a -q NATIVE_SMOKE_DISCONNECTED_MARKER "$E/snapshot-disconnected.ansi"; then break; fi
     sleep 0.1
   done
   grep -a -q NATIVE_SMOKE_DISCONNECTED_MARKER "$E/snapshot-disconnected.ansi" || {
     echo 'fixture did not consume disconnected marker' >&2; exit 1;
   }
   ```

   Restore the same relay path with `"$THEGN_SMOKE_RELAY" start`; capture `reconnected`. Confirm the GUI shows the same session, the disconnected marker, and accepts one post-reconnect input with a unique reply. Do not stop or restart the daemon.

7. **Accessibility.** In Accessibility Inspector, select the GUI process and inspect window, tabs, pane/splitter, focused pane, status and controls. Check names/roles and focus/label updates after split/focus/close. Perform a short VoiceOver pass with Cmd+F5 and capture Inspector evidence. Inspect terminal text before and after moving focus; the current adapter may expose only the focused pane's log, leaving sibling text absent from the required tree. Record a confirmed product gap if observed. THE-2538 owns the multi-pane accessibility scene projection; report projection gaps there while retaining the desktop observation here.

The capture helper records UTC time, dimensions and SHA-256. It captures the active desktop, so bring the target GUI or Inspector forward and use a clean desktop for evidence.

## Known acceptance dependency

The GUI uses `LocalAuthority` for its split tree while the daemon publishes a flat PTY registry. The required shared session model and layout protocol are tracked in `openspec/changes/add-runtime-session-split/`; this harness can establish GUI behavior, daemon roster visibility and the attempted TUI-to-GUI split propagation, but cannot claim shared layout/focus without that dependency.
