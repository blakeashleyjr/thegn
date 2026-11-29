# THE-2758 handoff

## Delivered slice

Added Hosts panel render coverage for builder image state, the latest headroom
and running-job line, sample age, and heartbeat age at Half and Full widths.
Added a Half-width omission check for builders without headroom while retaining
the independently available heartbeat age. The existing panel snapshot and
detail rendering provide these fields; this slice adds the missing width
coverage.

## Decision

Kept this change to the self-contained Hosts panel verification slice. The
remaining scope requires wiring builder polling into the shared panel model,
adding the status-bar summary and Environments rows, and emitting notifications
when a builder transitions down or recovers.

## Verification

- `cargo fmt --all -- --check` — passed.
- `git diff --check` — passed.
- Focused `RUSTC_WRAPPER= cargo nextest run -p thegn-host
  builder_status_renders_at_half_and_full_width` — could not complete:
  `whisper-rs-sys` needs the unavailable C header `stdio.h`; its CMake build
  also reports `sccache: Operation not permitted`.
- `nix develop --command just quick thegn-host` — could not start because Nix
  could not create its fetcher lock outside the writable worktree.

## Open work

- Add builder status to the status bar and System ▸ Environments rows.
- Add down and recovered transition notifications.
- Re-run the focused tests and `just quick thegn-host` in `nix develop` when the
  native build dependencies and Nix lock location are available.

## Source

- Baseline source commit: `d192001a23` (`style: treefmt the merged lane code`).
- Render tests: `crates/thegn-host/src/panel/sections/hosts.rs`.
- Progress checklist: `openspec/changes/add-builder-status-panels/tasks.md`.
