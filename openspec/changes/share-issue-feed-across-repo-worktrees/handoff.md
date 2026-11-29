# THE-2775C handoff

## Delivered slice

- The active issue refresh is coalesced by the repo root.
- Issue cache reads, writes, and TTL checks use the repo root, and hydration
  reads the shared cache while retaining worktree-local issue links.
- Tests cover coalescing across three real Git worktrees and shared cache
  visibility from several worktrees.

## Remaining

- Share CI run history under a `(repo root, branch)` key. Current CI cache rows
  remain worktree-keyed; keep different branches isolated.
- Validate the complete THE-2775C behavior after the CI slice is implemented.

## Validation

- `cargo fmt --all -- --check` passed.
- `RUSTC_WRAPPER= GGML_CCACHE=OFF cargo check -p thegn-host --tests` passed.
- Focused `cargo nextest run` did not complete in this sandbox. The first
  attempt failed because the environment lacked the C header `stdio.h`; with
  `GGML_CCACHE=OFF`, the test target began compiling but was stopped after the
  linker produced no output for several minutes.
- `nix develop --command just quick thegn-host` could not start because Nix
  could not create its fetcher lock in the read-only cache directory.

Source path: `crates/thegn-host/src/hydrate_tracker.rs` and
`crates/thegn-host/src/hydrate.rs`. Base observed: `main` at
`f6728200f2`; worktree started from `39edef457d`.
