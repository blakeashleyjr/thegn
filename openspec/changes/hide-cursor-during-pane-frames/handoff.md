# THE-2787 handoff

## Decision

Reviewed baseline: `origin/main` at `f6728200`. Current worktree HEAD before
this change: `75055b3f5fe9afaefc1e324a952ed34be65ece17`. The THE-2780 cursor-position fix is already on the baseline:
`crates/thegn-host/src/run.rs` uses `snapshot_cursor()` in both the full and
incremental render paths, and
`crates/thegn-host/src/emulator.rs::snapshot_cursor_belongs_to_the_snapshotted_grid`
covers that behavior. It does not capture inner cursor visibility or hide the
host cursor during frame bytes, so THE-2787 was not already done.

Implementation paths: `crates/thegn-host/src/emulator.rs`,
`crates/thegn-host/src/run.rs`, and `crates/thegn-host/src/wire.rs`.

The implementation adds snapshot-consistent DEC cursor visibility and starts
each emitted frame with host cursor hide (`?25l`). Existing final cursor
resolution emits its final position and visibility after painting. Explicit
input-field cursor claims still win.

## Verification

- `cargo fmt --all -- --check` — passed.
- `git diff --check` — passed.
- `rustfmt --edition 2024 --check` on the touched Rust files — passed.
- `python3 scripts/delivery_state.py validate` — passed after registering this
  change with the existing untracked-issue rationale; Linear was unavailable to
  confirm the issue's project mapping.
- `just openspec-validate` — this change passed; the repository-wide run had 12
  failures in unrelated existing specs and changes.
- Focused `cargo nextest` initially failed before compile because the configured
  `sccache` executable is denied by the sandbox.
- `RUSTC_WRAPPER= XDG_RUNTIME_DIR=/tmp TMPDIR=/tmp just quick thegn-host` got
  through Rust dependency checking, then failed in the bundled `whisper-rs-sys`
  build: bindgen could not find `stdio.h` and its CMake build invoked the denied
  `sccache` executable.
- `nix develop -c just quick thegn-host` could not start because Nix could not
  open its fetcher lock under the read-only home cache.
- A focused `cargo nextest run -p thegn-host --no-default-features
frame_keeps_host_cursor_hidden_until_final_cursor_position` began rebuilding
  dependencies but produced no test result in the sandbox. The regression test
  remains unverified here.

## Open questions

- Linear issue details could not be read because the thegn daemon was not
  reachable; `just agent-context THE-2787` also reports that the issue is
  outside the reviewed active inventory.
- AgentMemory is not exposed in this session, so no memory entry or commit
  citation could be recorded yet.

## THE-2780 follow-up (alpha.150 base)

`origin/main` is at alpha.150 (`b88bde2bb8`). The alpha.141 to alpha.143
diff contains no changes to `crates/thegn-host/src/run.rs`, `wire.rs`, or
`emulator.rs`; the later cursor restoration is in `f3dc9b499e` (THE-2787),
which snapshots pane DECTCEM visibility and emits the host hide before each
frame. The host already positions the cursor from the same snapshot used for
the pane cells, then emits the final visibility after the content.

This follow-up factors the final host cursor changes into
`crates/thegn-host/src/wire.rs::cursor_changes` and adds rendered-byte tests
for a visible pane cursor, a DECTCEM-hidden pane cursor, no focused pane, and
DECSCUSR shape/blink preservation. The emulator latches the active shape with
the grid snapshot, and the host uses it only when the resolved caret belongs to
the pane. Caret resolution reports ownership explicitly so a chrome claim at
the same coordinates as the pane caret still receives the default chrome
cursor style. The rendering OpenSpec records final frame ordering, visibility,
and shape behavior.

## Review verification

- `rustfmt --edition 2024` and `git diff --check` — passed.
- Strict OpenSpec validation of `rendering` and
  `hide-cursor-during-pane-frames`, plus delivery-state validation — passed.
- Workspace `just openspec-validate` — 218 passed, 19 unrelated existing
  failures.
- Mac bridge `cargo check`, clippy, and targeted nextest — blocked before
  shipping the worktree: SSH rejects `/home/blake/.ssh/config` permissions.
  None of these commands reached the Mac build host.
- The requested review commit could not be created because the shared Git
  metadata is read-only (`fatal: Unable to create .../.git/worktrees/b334-the-2780/index.lock`).
- Linear issue lookup failed because the local thegn daemon is unavailable.
  AgentMemory is not exposed in this session, so its commit/source citation
  could not be written.
