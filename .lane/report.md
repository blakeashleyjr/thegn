# THE-2843-S1-S1-S1 build gate report

## Clippy: E0282 / E0283 in `stage_land.rs:443`

Cause: the new `spawn_blocking` closure in `gather_unattended` used `db_open_db()?` but left its `Result` error type implicit. Several `From<anyhow::Error>` implementations were possible, so Rust could not infer the closure's error type at its final `Ok`.

Fix: annotate the closure return type as `anyhow::Result<_>`. This fixes both diagnostics while retaining the existing error propagation.

## New smoke failure

The smoke harness reported the same E0282/E0283 inference failure above; it is a duplicate report of the same compile error. Fixed by the same annotation.

## Other findings

- The gate output lists no failing tests.
- The `thegn-core` manifest's unused `thegn-sandbox-proto` dependency warning is outside this lane's changes and is unrelated to the reported compile error; it was left unchanged.
- No build or test commands were run, as requested. `git diff --check` passed.
- No unresolved questions.
