# THE-2066 build gate report

## Clippy

The supplied gate output contains no clippy diagnostics.

## Failing test

`thegn-svc::sprites_mock::ensure_executable_pushes_once_then_idempotent` failed while preserving the previous bridge executable because `run_exec` received an exec stream that ended without an exit status.

This failure is unrelated to this lane's changes. `git diff tg/lanes-trial...HEAD` contains only OpenSpec documentation edits; the failing test, `SpritesProvider::ensure_executable`, and the shared Sprites mock exec handler are already present with the same contents on `tg/lanes-trial`. The gate error points to an exec-stream/exit-status mismatch in that existing test path. I did not change the test or provider because this lane did not introduce the behavior. The exact stream-level cause remains unverified because running tests and builds was explicitly prohibited.

## Verification limits

No `cargo`, `just`, `nix`, `rustc`, build, or test command was run, as requested. The local `thegn info` command could not complete because stored hosts are unavailable; this did not affect the read-only source comparison.
