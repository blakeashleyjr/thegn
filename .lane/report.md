# THE-2910 build gate repair

## Clippy errors

The supplied gate output lists no Clippy diagnostics.

## Failing test

- `thegn-host::bin/thegn sprites_reaper::tests::reaper_inventory_cases_are_table_driven` failed at the post-pass inventory assertion for `sx-gone`. This case is intentionally absent from the initial complete listing and is forgotten as an orphan, so it should remain absent. The assertion incorrectly expected every non-destroyed case to remain listed. Changed the expected post-pass inventory state to `listed && !expected_destroyed`. The reaper behavior is consistent with `classify`'s `ForgetOrphan` path. Fix is in `crates/thegn-host/src/sprites_reaper.rs`; regression test: `reaper_inventory_cases_are_table_driven`.

## Panic

For `sx-gone`, the panic reported `left: false` and `right: true` at the inventory assertion. This corresponds to actual absence versus the test's incorrect expected presence.

## Verification and uncertainty

- Did not run cargo, just, nix, rustc, builds, or tests, as requested.
- The provided gate output contains no Clippy errors. No other failures were supplied.
- The corrected expected value follows from the fixture (`listed: false`) and the assertion's existing destroyed-case behavior. The gate could not be rerun locally by instruction.
