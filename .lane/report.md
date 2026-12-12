# THE-2248-S1-S1 build gate follow-up

## Gate errors

- `E0594` at `crates/thegn-host/src/daemon/service.rs` in `tombstone_search_and_lookup_stay_inside_the_active_profile`: the test assigned distinct daemon IDs to `profile_a` and `profile_b`, but destructured both fixtures as immutable bindings. Changed both bindings to `mut`, preserving the test setup and its profile-isolation assertions.

## Failing tests

- No runtime test failures were reported. The host test target did not compile because of the error above.

## Verification and open questions

- Did not run Cargo, Just, Nix, rustc, or build/test commands, as requested. The central gate will need to be rerun to verify this compile fix.
- No other uncertainty identified from the supplied gate output.
