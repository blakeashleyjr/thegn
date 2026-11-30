# THE-2772 handoff

## Delivered slice

- Added durable `landed`, `superseded`, and `keep` dispatch dispositions. `keep`
  holds its worktree during cleanup and prune; the other two close the dispatch
  lane lifecycle.
- Worktree prune now accounts for dispatch holds during inventory and rechecks
  the hold immediately before removal. The existing opt-in `--cherry` classifier
  remains the patch-equivalence path.
- Fixed unknown-status reconciliation so it cannot overwrite any of the newly
  recognized terminal statuses. Added a regression test for both checked update
  and compare-and-set paths.
- Updated the state-db and agent OpenSpec requirements and registered the slice
  in delivery inventory.

## Remaining

- Handoff files remain checkout-local; moving them to a managed external store
  is outside this slice.
- Automatic close after a retention window, integration receipts on source
  lanes, routine stale-lane reporting, and orchestrator-owned lane commits are
  still open.
- The tracker handoff could not be updated because the thegn daemon is not
  reachable. No AgentMemory write tool is available in this session.

## Validation

- `rustfmt --edition 2024 crates/thegn-core/src/db_dispatch.rs` — passed.
- `git diff --check` and JSON parsing of both delivery files — passed.
- Mac bridge `cargo check`, `cargo clippy`, and targeted `cargo nextest` for
  `thegn-core` and `thegn-host` could not start: SSH rejected
  `/home/blake/.ssh/config` ownership/permissions while shipping the base commit.
  No local Cargo, just, or Nix build was run.
- Git could not create the requested review commit because the worktree's
  common Git directory is read-only (`index.lock`: read-only file system).

Source paths: `crates/thegn-core/src/issue.rs`,
`crates/thegn-core/src/db_dispatch.rs`,
`crates/thegn-host/src/cmd/wt_prune.rs`,
`openspec/specs/state-db/spec.md`, and `openspec/specs/agent/spec.md`.
Reviewed base: `58cfb657700299b2711337cb7449f6921f82e65b`.
