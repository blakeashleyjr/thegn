Verdict: partial

## Changes

- `test/gui/test_gui_gates.py`: Bounded recipe extraction at the next unindented recipe header. The checks now assert the `gui-ci` dependency header and its wasm type-check, GUI dependency-policy, and Windows-check invocations. Clippy checks the GUI workspace command. The Windows check requires the actual workspace MSVC compile command and fails when target std is missing. GPU checks require the executable adapter environment export and both offscreen and CPU-comparison Cargo invocations.
- `openspec/changes/add-native-client/specs/architecture-gates/spec.md`: Added the aggregate GUI gate contract, including Linux lavapipe, fail-closed adapter requirement, CPU pixel comparison, wasm type-check without the size budget, dependency policy, and MSVC compile coverage.
- `openspec/changes/add-native-client/tasks.md`: Aligned G4a with THE-3233's gate scope and kept its VM acceptance evidence pending.
- `.lane/commit-msg.txt`: Wrote a fix-pass commit message.

## Tests added

- `test_gui_ci_runs_every_gate`: proves the aggregate prerequisite list and each command invocation are present in the bounded recipe.
- `test_gui_ci_skips_wasm_size_budget`: proves the gate selects only the `--no-build` wasm type-check path.
- `test_gui_clippy_denies_warnings`: proves clippy runs for the GUI workspace with all targets and features and denies warnings.
- `test_windows_check_targets_msvc_and_fails_when_missing`: proves the actual GUI workspace MSVC check runs and missing target std exits with failure.
- `test_gpu_test_icd_follows_host_arch`: proves the lavapipe ICD path uses host architecture.
- `test_gpu_test_requires_adapter_and_runs_pixel_comparisons`: proves the script executes the required-adapter export and both GPU comparison test commands.

No Python tests were run, per the no-test/build instruction.

## Ratchets

Ran the requested `justfile` ratchet extraction command. It printed many existing errors across unrelated files, including tracked files matching ignore rules and stale entries in API-bypass, frontend-git, gui-direct-io, gui-route-literal, and cli-direct-connect ratchets. No ratchet allowlists were changed. The command ended with `ratchets-done`; per the lane instruction, its exit status is not reliable.

## Uncertainty and pending evidence

- `test/gui/test_gui_gates.py`: The revised regular expressions and assertions were inspected but not executed because tests are prohibited in this lane. Their runtime behavior therefore remains unverified.
- `just gui-ci` on the Linux VM, deliberate shader break, missing-adapter failure, and deliberate Unix-only Windows compile failure remain unverified; these require the prohibited or externally provisioned VM acceptance runs.
- No Rust code was changed, so there are no Rust compile signatures or call sites to reconcile.

## Deliberately not done

- Did not mark G4a complete or record VM acceptance evidence, because those acceptance checks have not passed here.
- Did not change ratchet allowlists in response to unrelated existing failures.
- Did not run builds, tests, cargo, just, nix, or rustc commands.
