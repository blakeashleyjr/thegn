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
- The focused host test did not complete: the default-feature build failed in
  `whisper-rs-sys` because `stdio.h` is unavailable outside the Nix dev shell.
  Retrying without default features stalled after starting `thegn-host`; no
  test result was obtained.
- `nix develop --offline --command just quick thegn-host` could not connect to
  the Nix daemon (`/nix/var/nix/daemon-socket/socket`: operation not permitted).
- `just bench-idle-many-worktrees` remains unverified; it requires the release
  build produced by `just release` inside the dev shell.

## Remaining

Run the focused host test and `just bench-idle-many-worktrees` in a machine with
the Nix daemon and development toolchain available. Confirm the sampled CPU
cores stay below the harness's 0.12 ceiling at 1,000 worktrees.
