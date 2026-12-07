Verdict: partial

## Changes

- `crates/thegn-host/tests/pty_keys_frame.rs`: Added a Unix-only PTY harness that starts the real `thegn` binary in an `IsolatedState`, captures output on a reader thread, sends key bytes, incrementally decodes frames with Alacritty's terminal parser, and bounds frame waits to 10 seconds.
- `.lane/commit-msg.txt`: Added the requested Conventional Commit message and issue reference.

## Tests added

- `pty_first_frame_has_masthead_and_sidebar`: Proves the startup frame contains the `thegn` masthead and `WORKSPACES` sidebar.
- `pty_palette_open_then_esc_closes`: Proves Ctrl+Space opens the command palette and Escape returns to a frame without its `New worktree` entry.
- `pty_help_key_shows_help`: Proves F1 opens the help overlay.
- `pty_quit_asks_confirm`: Proves Ctrl+Q presents the `Quit thegn?` confirmation.

## Verification and uncertainty

- Did not run builds or tests, as required by the lane brief.
- Ran the requested lint ratchets. The new test file passed; the script still reports an existing ignored-result violation in `crates/thegn-svc/tests/common/sprites_mock_support.rs`, outside this issue's scope.
- `git diff --check` passed.
- Could not create the per-worktree handoff note at the path printed by `just agent-context`: the state directory is on a read-only filesystem. No AgentMemory tool is available in this session.
- I could not verify compilation or terminal behavior. In particular, `crates/thegn-host/tests/pty_keys_frame.rs:52-65` constructs a test-local Alacritty terminal parser because `crates/thegn-host/src/main.rs:93` declares the production emulator module privately in a binary-only crate. The parser uses the same `alacritty_terminal` engine, but it does not instantiate the production `crate::emulator::AlacrittyEmulator` type.
- The PTY key encodings at `crates/thegn-host/tests/pty_keys_frame.rs:262`, `:281`, and `:294` assume termwiz maps NUL to Ctrl+Space, `ESC O P` to F1, and `0x11` to Ctrl+Q in the configured xterm terminal. These were source-checked against the keymap but not executed.
- The palette and help frame text checks at `crates/thegn-host/tests/pty_keys_frame.rs:263` and `:282` were not confirmed against a rendered session.

## Deliberate omissions

- Did not edit `crates/thegn-host/src/emulator.rs` or `crates/thegn-core/src/testenv.rs`: the existing isolated-state helpers already provide the needed environment, and exposing the private binary emulator to integration tests would require a library/module-boundary refactor beyond this issue. This is why the verdict is partial.
- Did not update OpenSpec or user help because this adds automated coverage without changing product behavior or user-visible instructions.
- Did not address the unrelated service-test ratchet violation noted above.
