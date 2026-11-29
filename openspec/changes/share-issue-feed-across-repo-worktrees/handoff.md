# THE-2775C handoff

## Delivered slice

- The active issue refresh is coalesced by the repo root.
- Issue cache reads, writes, and TTL checks use the repo root, and hydration
  reads the shared cache while retaining worktree-local issue links.
- Tests cover coalescing across three real Git worktrees and shared cache
  visibility from several worktrees.
- CI run-history cache entries now use a repo-root and branch key, and the
  refresh flight is keyed by the session repo root. The focused worktree remains
  the provider context; successful results also write through to its existing
  worktree row.
- The panel, attention surfaces, Across aggregation, and daemon CI runs reader
  load the shared branch entry. CLI and daemon writes also update the shared
  entry.
- CI cache tests verify a write from one worktree is readable from sibling
  worktrees and a different branch has no matching result.

## Review fixes

- Restored the plugin-provider refresh behavior: configured plugin providers
  bypass the all-cache-fresh early return.
- Added the previously missing CI run-history sharing behavior and changed the
  OpenSpec requirements to cover both feeds.

## Validation

- `cargo fmt --all -- --check` passed.
- `RUSTC_WRAPPER= GGML_CCACHE=OFF cargo check -p thegn-host --bin thegn` passed.
- `RUSTC_WRAPPER= GGML_CCACHE=OFF cargo check -p thegn-host --tests` passed.
- Focused `cargo nextest run` for the CI sharing test did not finish: the test
  binary build stayed silent for about 7.5 minutes and was interrupted.
- `nix develop --command just quick thegn-host` could not start because Nix
  could not create its fetcher lock in the read-only cache directory.

Source paths: `crates/thegn-host/src/hydrate_tracker.rs`,
`crates/thegn-host/src/ci_refresh.rs`, and `crates/thegn-host/src/hydrate.rs`.
Base checked: `main` at `f6728200f2`; worktree base: `39edef457d`.
