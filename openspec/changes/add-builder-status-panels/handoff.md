# THE-2758 handoff

## Delivered slice

Added Hosts panel render coverage for builder image state, capacity sample,
running and queued job counts, sample age, and heartbeat age at Half and Full
widths. The renderer places job counts on their own `jobs` row. Detail values
wrap at word or middle-dot boundaries so they do not split in the middle of a
word. Kept the Half-width omission check for builders without headroom while
retaining the independently available heartbeat age.

## Decision

Kept this change to the self-contained Hosts panel display slice. The remaining
scope requires wiring builder polling into the shared panel model, adding the
status-bar summary and Environments rows, and emitting notifications when a
builder transitions down or recovers.

## Verification

- `rustfmt --edition 2024 --check` on both changed Rust files — passed.
- `git diff --check` — passed.
- Review follow-up: the Half and Full width regression also asserts the disk
  capacity value survives wrapping.
- `RUSTC_WRAPPER= cargo nextest run -p thegn-host
  builder_status_renders_at_half_and_full_width --offline` — could not complete:
  `whisper-rs-sys` could not find `stdio.h`, and the CMake build's `sccache`
  invocation reported `Operation not permitted`; the test executable did not run.
- `RUSTC_WRAPPER= cargo nextest run -p thegn-host --no-default-features
  builder_status_renders_at_half_and_full_width --offline` — compiled the host
  crate, but the test build remained silent for several minutes and was stopped
  before the test executable ran.
- `nix develop --command just quick thegn-host` — blocked because Nix could not
  create its fetcher lock outside the writable worktree.
- `python3 scripts/delivery_state.py validate` — blocked by the unrelated
  active OpenSpec change `share-issue-feed-across-repo-worktrees` missing from
  the delivery index.
- AgentMemory shared service at `localhost:3111` — unavailable; no memory write
  was possible in this session.

## Open work

- Add builder status to the status bar and System ▸ Environments rows.
- Add down and recovered transition notifications.
- Re-run the focused tests and `just quick thegn-host` in `nix develop` when the
  native build dependencies and Nix lock location are available.

## Follow-up

- Issue: THE-2758B.
- Source: `crates/thegn-host/src/panel/sections/hosts.rs` and
  `crates/thegn-host/src/panel/sections/mod.rs`.
- Base revision: `1b912790704e6ce744f3981ab1afdb325e44505e`.

## Source

- Baseline source commit: `d192001a23` (`style: treefmt the merged lane code`).
- Render tests: `crates/thegn-host/src/panel/sections/hosts.rs`.
- Progress checklist: `openspec/changes/add-builder-status-panels/tasks.md`.
