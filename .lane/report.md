# THE-2212 build gate report

## Clippy error: `manual_ok_err` in `crates/thegn-metrics/src/sample.rs`

Cause: this lane replaced `System::uptime().ok()` with a manual `match` that maps `Ok` to `Some` and `Err` to `None`. Clippy flags that equivalent code under `-D warnings`.

Fix: restored `System::uptime().ok()`.

## Warning: unused `thegn-sandbox-proto` dependency in `crates/thegn-core/Cargo.toml`

Cause: this warning is present on `tg/lanes-trial`; the lane diff does not touch the manifest.

Fix: none in this lane. Left it unchanged as unrelated to THE-2212.

## Failing tests

The supplied gate output contains no failing tests or panic messages.

## Verification

No build or test commands were run, as instructed. The correction was checked against the reported lint and the current `tg/lanes-trial` source.

## Open questions

None.
