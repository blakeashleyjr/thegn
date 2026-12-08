# THE-2931 gate fixes

## Clippy

- No clippy errors were reported by the central gate.

## Failing tests

- `handlers::pane_zoom::tests::pane_zoom_toggle_frame` — Cause: the test registered `Ctrl+Alt z`, but `parse_chord` accepts modifiers as whitespace-separated tokens (for example, `Ctrl Alt z`) and treated `ctrl+alt` as an unknown key name. Fix: use `Ctrl Alt z`; this preserves the intended Ctrl+Alt+z dispatch assertion.
- `handlers::switch::tests::tab_keys_switch_and_frame_updates` — Cause: `cycle_tab` reaches `persist_active_focus`, which calls `tokio::task::spawn_blocking`; the synchronous `#[test]` had no Tokio reactor. Fix: run this test with `#[tokio::test]` so the production switch and persistence path execute in a runtime.

## Verification and uncertainty

- `git diff --check` passed.
- No build, test, or Rust command was run on this machine, as requested. The fixes are based on the gate panic messages and the current source, including the integration branch's `persist_active_focus` implementation.
- No remaining uncertainty identified.
