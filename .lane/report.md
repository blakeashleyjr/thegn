Verdict: partial

## Changes

- `justfile`: added `gui-clippy`, `gui-ci`, and `_gui-check-windows`. Added the
  GUI gate static test recipe to `_test-shell`.
- `test/gui/gpu-test.sh`: fail outside Linux and choose the lavapipe ICD using
  `uname -m`.
- `flake.nix`: added the Windows MSVC standard library target for the GUI
  compile check.
- `gui/TESTING.md`: documented the aggregate gate, the G8a wasm size-budget
  boundary, Linux-only GPU execution, and architecture-specific ICD names.
- `test/gui/test_gui_gates.py`: added hermetic checks for gate composition,
  clippy flags, fail-closed MSVC target detection, and the architecture-aware
  lavapipe path.

## Tests

Added these tests; they were not run because this lane forbids test commands:

- `test_gui_ci_runs_every_gate`: checks all requested recipes and commands are
  part of `gui-ci`.
- `test_gui_ci_skips_wasm_size_budget`: checks the gate uses only
  `check-wasm.sh --no-build`.
- `test_gui_clippy_denies_warnings`: checks all-target/all-feature clippy and
  denied warnings.
- `test_windows_check_targets_msvc_and_fails_when_missing`: checks the MSVC
  target and that missing rust-std exits with failure.
- `test_gpu_test_icd_follows_host_arch`: catches the x86_64-only ICD regression
  and checks required-adapter mode remains enabled.

`git diff --check` passed. The required ratchet command completed, but reported
numerous existing violations across unrelated files (ignored results, database
opens, stale API-bypass/frontend-Git/GUI ratchets, and others). None of the
reported paths are changed by this issue; I did not alter unrelated files or
widen any allowlist.

## Unverified points

- `justfile`: `cargo clippy --all-features` may expose existing lint failures;
  it was not run.
- `flake.nix` / `justfile`: the Linux-hosted MSVC target check may fail in a
  dependency build script such as `ring` because no MSVC C toolchain is present.
  This lane could not determine whether that risk materializes.
- The required Linux VM acceptance runs (aggregate gate, deliberate shader
  break, missing adapter, and deliberate Unix-only call) were not performed.

## Not done

- No OpenSpec change: this issue adds developer tooling and does not change
  product behavior.
- Did not run Linux VM acceptance checks or cargo tests/builds, as explicitly
  forbidden by the lane instructions.
- Did not create an issue handoff via `just agent-context THE-3233`, because the
  lane instructions prohibit running `just` commands other than the specified
  ratchet command.
