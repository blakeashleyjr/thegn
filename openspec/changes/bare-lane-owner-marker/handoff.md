# THE-2599 handoff

## Review decisions

- The current integration base already contains the marker reader and
  whole-lane reclaimer. This slice binds marker identity to the worktree store:
  `worktree_id` must equal its absolute `creator_path` and that path must still
  be registered. A registered creator path that still exists is retained; an
  unregistered or mismatched marker is reported as unknown and never trusted.
- Repository search found no production creator for
  `target/lanes/<lane>`; references are limited to inventory/reclamation,
  documentation, and tests. The unrelated task-runner target is
  `target/thegn`, so it is not repurposed as a build lane. Marker production is
  still open until an actual lane creation call site is identified.
- A marker with an empty worktree ID is not ownership evidence. The verifier
  retains that lane, with a regression test in
  `crates/thegn-host/src/cmd/disk.rs`.
- The rebuild-cost measurement step remains documented as a manual operator
  step in `docs/cli.md` and `docs/help/cli.md`.

## Verification

- Current base checked first: `tg/b310-polish` resolves to `eb18fa18d7d31975e278dbc96c32920a8f428893`; the issue branch had no commits ahead of it.
- `git diff --check`: passed. `rustfmt --edition 2024 crates/thegn-host/src/cmd/disk.rs`: passed.
- Mac bridge `cargo check -p thegn-host`, `cargo clippy -p thegn-host --all-targets -- -D warnings`, and the targeted `cargo nextest` filters were attempted. They stopped before shipping the worktree because SSH rejects `/home/blake/.ssh/config` (mode `777`). A private temporary SSH config avoided that mode error, but `ws-mac-1` could not resolve. No Cargo command was run locally; compile, clippy and test results remain unverified.
- Changed verifier and tests: `crates/thegn-host/src/cmd/disk.rs`.
- Mac bridge formatting, clippy and targeted tests: blocked before the bridge
  could ship the base. The configured SSH config was rejected for permissions;
  a temporary secure config then failed to resolve `ws-mac-1`. No Cargo command
  was run locally.
- Review commit: blocked because the shared Git metadata is read-only
  (`fatal: Unable to create .../.git/worktrees/b334-the-2599/index.lock`). The
  review changes remain uncommitted in this worktree.
- `just agent-context THE-2599`: reported the change outside its active
  inventory and directed the caller to Linear. Linear lookup failed because
  the thegn daemon is unavailable.
- AgentMemory is not exposed in this session. The decision and verification
  evidence are retained in this handoff.

## Remaining work

- Add a production marker writer to the lane creator, including accurate
  creation and last-used timestamps.
- After a real reclaim, record reclaimed bytes and the next comparable build's
  duration in the issue handoff.
- Re-run the Mac bridge gates once `ws-mac-1` is resolvable and SSH configuration
  is repaired.

Base commit: `58cfb657700299b2711337cb7449f6921f82e65b`.
