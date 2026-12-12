# THE-2599 handoff

## Review decisions

- THE-2599C adds the production marker writer to shared per-worktree Cargo
  target preparation in `crates/thegn-host/src/build_cache.rs`. The target
  directory is created before its path is returned, and the marker is atomically
  written with the canonical worktree path as both `creator_path` and
  `worktree_id`. A mismatched or unreadable marker is preserved and warned
  about; disk inventory retains the lane without treating it as verified.
- `crates/thegn-host/src/cmd/disk.rs` tests that shared target preparation
  writes a readable marker and lane inventory recognizes the still-live owner.

- The current integration base already contains the marker reader and
  whole-lane reclaimer. This slice binds marker identity to the worktree store:
  `worktree_id` must equal its absolute `creator_path` and that path must still
  be registered. A registered creator path that still exists is retained; an
  unregistered or mismatched marker is reported as unknown and never trusted.
- The earlier conclusion that no production creator existed is superseded:
  shared per-worktree target preparation is the production creation path for
  bare target lanes. The task-runner target at `target/thegn` remains unrelated.
- A marker with an empty worktree ID is not ownership evidence. The verifier
  retains that lane, with a regression test in
  `crates/thegn-host/src/cmd/disk.rs`.
- The rebuild-cost measurement step remains documented as a manual operator
  step in `docs/cli.md` and `docs/help/cli.md`.

## Verification

- Original verifier review base: `eb18fa18d7d31975e278dbc96c32920a8f428893`;
  verifier commit: `cb01d7a4a99cf0d60d690659ea448a7915a8694f`. THE-2599C
  implementation is in `crates/thegn-host/src/build_cache.rs` and its
  regression test is in `crates/thegn-host/src/cmd/disk.rs`.
- Verifier and regression tests are in `crates/thegn-host/src/cmd/disk.rs`;
  coverage includes registered live owners, unregistered stale markers, and
  mismatched forged markers.
- `git diff --check` and `rustfmt --edition 2024
crates/thegn-host/src/cmd/disk.rs` passed on the implementation commit.
- Mac bridge `cargo check -p thegn-core`, `cargo check -p thegn-host`, clippy
  for both crates, and the targeted host nextest could not ship because SSH
  rejected `~/.ssh/config` permissions. No Cargo command was run locally.
  Compile, clippy and targeted test results remain unverified until the bridge
  SSH configuration is usable. `rustfmt --edition 2024 --check` for the
  affected Rust files and `git diff --check` pass.
- `just agent-context THE-2599`: reported the change outside its active
  inventory and directed the caller to Linear. Linear lookup failed because
  the thegn daemon is unavailable.
- AgentMemory is not exposed in this session. The decision and verification
  evidence are retained in this handoff.

## Remaining work

- After a real reclaim, record reclaimed bytes and the next comparable build's
  duration in the issue handoff.
- Re-run Mac bridge check, clippy and targeted tests once SSH configuration is
  usable.

Base commit: `58cfb657700299b2711337cb7449f6921f82e65b`.
