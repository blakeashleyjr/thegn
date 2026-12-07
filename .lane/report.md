Verdict: partial

## Changes

- `crates/thegn-host/tests/pty_keys_frame.rs`: removed all four ineffective Clippy expectations and cleanup `eprintln!`/blocking `wait()` calls. Added a child guard immediately after spawn, bounded child polling and reader teardown, and cancellable PTY reads. The child now gets an explicit environment allowlist with `NEXTEST` preserved, English locale pinned, onboarding skipped, and pane-daemon startup disabled. Frame assertions check masthead and sidebar regions; palette open/close uses the overlay prompt; help retries F1 until the lowercase title and F1 badge appear in the header. Removed the redundant inner Unix gate.
- `crates/thegn-host/Cargo.toml` and `crates/thegn-host/src/lib.rs`: added a small library entry point that exposes the existing production `emulator.rs` to integration tests while leaving the binary's application module tree private.
- `crates/thegn-host/src/emulator.rs`: replaced intra-doc links to private items with plain code text, and changed a binary-only compositor link to plain code text so the module also documents cleanly in the library target.
- `.lane/commit-msg.txt`: recorded the fix-pass Conventional Commit message.

## Tests added or updated

- `pty_first_frame_has_masthead_and_sidebar`: waits for the first frame to contain the masthead in the top rows and `WORKSPACES` in the left sidebar region.
- `pty_palette_open_then_esc_closes`: checks the palette's `type to search` marker appears and disappears after Escape while the sidebar stays visible.
- `pty_help_key_shows_help`: retries F1 while the async registry becomes available, then requires the lowercase `help` title and F1 badge together in the overlay header and checks the sidebar remains visible.
- `pty_quit_asks_confirm`: checks Ctrl+Q displays the quit confirmation.

## Verification and uncertainty

- Did not run builds or tests, per the lane instruction.
- `git diff --check` passed, and the PTY test file is 369 lines.
- Ran the requested lint ratchet script. It emitted one `ERROR` for `crates/thegn-svc/tests/common/sprites_mock_support.rs` (`let _ = stream.flush()`); that file is unchanged in this worktree and the finding is outside THE-2930's scope, so I did not edit it or widen an allowlist. This baseline finding is why the verdict is `partial`.
- Source-checked the portable-pty `MasterPty::as_raw_fd`, `Child::try_wait`, `ChildKiller::kill`, and the production `AlacrittyEmulator::new` and `PaneEmulator::grid_snapshot` signatures. The remaining compile uncertainty is the unbuilt new library target and Cargo's integration-test linkage to its normalized crate name `thegn_host`; the library includes only the host emulator module and its existing chrome-text dependency.
- Help readiness is inferred by retrying F1 until the rendered overlay header is observed, because the private async registry readiness state is not exposed to an integration test.

## Deliberately not done

- Did not edit unrelated `sprites_mock_support.rs` for its pre-existing ignored-result ratchet violation.
- Did not update OpenSpec or user help because this fix pass changes only test isolation and coverage, not product behavior.
- Did not run any build or test command.
