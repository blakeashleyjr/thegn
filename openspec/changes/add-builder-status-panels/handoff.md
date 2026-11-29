# THE-2758 handoff

## Delivered slice

Added Hosts panel render coverage for builder image state, the latest headroom
and running-job line, sample age, and heartbeat age at Half and Full widths.
Added a Half-width omission check for builders without headroom or heartbeat
data. The existing panel snapshot and detail rendering provide these fields;
this slice adds the missing width coverage.

## Decision

Kept this change to the self-contained Hosts panel verification slice. The
remaining scope requires wiring builder polling into the shared panel model,
adding the status-bar summary and Environments rows, and emitting notifications
when a builder transitions down or recovers.

## Verification

- `cargo fmt --all -- --check` — passed.
- `git diff --check` — passed.
- Focused `cargo nextest run -p thegn-host ...` — could not complete. The
  sandbox blocks `sccache`; disabling the Rust wrapper allowed Rust dependency
  compilation to proceed, then `whisper-rs-sys` failed because the isolated
  shell has no C standard headers.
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
