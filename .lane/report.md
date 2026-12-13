# THE-3117-S1 gate repair

## Gate findings

- `provider_workdir.rs`: the new `is_provisioned_locally_read_only` regression assertion was not imported into the test module, so the test target failed name resolution. Added the helper to the module's explicit `super` imports.
- `cmd/list.rs`: `collect_with_db` already receives `db: &Db`; passing `&db` created a needless `&&Db` and failed Clippy with `-D warnings`. Pass `db` directly.
- `test/smoke.sh`: the three v5-to-v6 smoke checks (group migration, page suffix conversion, and removal of `tab_layout`) failed because their fixture triggered migration through `thegn list`. This lane intentionally makes list a read-only state command, so it cannot trigger migrations. Changed the fixture to use `forward stop` with an absent port, which opens the database through a configured command while leaving the fixture's purpose and all three migration assertions intact.

## Other gate output

- `thegn-core` reports `thegn-sandbox-proto` as an unused manifest dependency. This is outside the lane's changes and is unrelated to these failures; left unchanged.
- The gate log also reports sccache terminating compilation with signal 9. No source cause is identified in that message; not reproducible here because build and test commands were explicitly prohibited.

## Verification and uncertainty

- Did not run Cargo, just, Nix, rustc, or any build/test command, as requested. `git diff --check` passed.
- The smoke fixture's new opener was selected by tracing `forward stop` to `Db::open`; the full smoke suite was not run, so its end-to-end behavior remains unverified on this machine.
- Current integration signatures for the reported source lines match this lane's code; no additional integration-only signature adjustment was needed.
