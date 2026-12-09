# MAC-LEAD gate fixes

## Clippy errors

No clippy errors were reported by the supplied integration gate.

## Failing tests

- `thegn-core lead_sandbox::tests::seatbelt_profile_masks_then_reexposes_paths_and_limits_network`: the fixture path `/fixture/alias-mask` does not exist, so its initial `canonicalize()` fallback records a self-alias. The test then appended a second alias to `/fixture/canonical-mask`, but `seatbelt_profile` intentionally takes the first matching alias. Updated the fixture to replace the initial self-alias with the intended canonical spelling. The implementation now receives the lexical/canonical pair that the assertion describes; the existing checks still require both spellings in the rendered profile.
- `thegn-core lead_sandbox::tests::validate_allows_the_notes_dir_and_harness_home_under_a_state_mask` passed in the supplied gate and needed no change.

## Verification and open decisions

- Did not run Cargo, Just, Nix, rustc, builds, or tests, as required for this lane.
- The Lead's `(allow default)` Seatbelt policy leaves login keychain access available for harness sign-in on macOS. This remains an owner decision explicitly called out by the lane spec.
- The supplied failure is addressed in the test fixture; no unresolved implementation question was identified. The central gate should rerun this test after integration.
