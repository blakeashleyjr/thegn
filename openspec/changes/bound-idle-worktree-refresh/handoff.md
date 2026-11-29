# THE-2778 handoff

## Finding

The base branch already has THE-2773's worktree scope and TTL policy. The
remaining count-dependent cost was that one hydration could submit every stale
or uncached path in that scope. `partition_glyph_paths` filtered by cache age,
but imposed no per-hydration admission bound.

## Change

Hydration now admits at most two glyph scans per pass and places a needed active
worktree scan first. Other eligible rows remain served from their cached glyphs
and become candidates on later hydrations as selected rows refresh their cache
timestamps.

## Validation

- Added `hydrate_tuning::tests::glyph_scan_budget_is_fixed_and_keeps_the_active_row` with 1,000 candidates.
- `cargo fmt --all` applied formatting.
- Review confirmed the admission bound is applied after TTL partitioning and
  before jobs are submitted to the scan pool. The 1,000-path unit test checks
  the fixed budget and active-row priority.
- `cargo fmt --all -- --check` and `git diff --check` pass.
- The focused no-default-features host test timed out after 90 seconds. Cargo
  printed only `Compiling thegn-host`; it produced no test or compiler result.
- `just bench-idle-many-worktrees` could not start its release build because
  `sccache rustc -vV` failed with `Operation not permitted`.
- Retrying through `nix develop --offline` could not open the Nix fetcher lock
  because the filesystem is read-only.

## Remaining

Run the focused host test and `just bench-idle-many-worktrees` in an environment
with a writable Nix cache and working Rust compiler wrapper. Confirm the
sampled CPU cores stay below the harness's 0.12 ceiling at 1,000 worktrees.
