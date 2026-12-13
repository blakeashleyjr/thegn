# THE-3117-S2 gate follow-up

## Gate findings

- **Clippy:** no diagnostics were listed for `cargo clippy --locked --workspace --all-targets -- -D warnings` (Rust 1.97).
- **`thegn-host::bin/thegn command_intent::tests::every_configured_top_level_variant_parses_without_static_authority`:** the test treated a bare MCP `--scopes read` flag as sufficient to choose read-only startup intent without resolving the configured scope ceiling. Changed the config-free classifier to conservatively keep every `mcp serve` command configured; the config-aware classifier still chooses read-only only after resolving the effective grant. The test now covers that distinction and keeps the read-only/write refusal expectations on the config-aware path.
- **`thegn-svc git::panel_reads::tests::panel_hunks_preserve_timeout_and_cancellation_outcomes`:** this test and `crates/thegn-svc/src/git/panel_reads.rs` are unchanged by this lane. The supplied failure is outside THE-3117-S2's diff, so it was left for its owning change.
- **Stack overflow / SIGABRT:** the supplied output does not identify the test or stack frame that overflowed. No attribution to this lane is supported by the log; this remains open pending a rerun with the failing process identified.
- **New smoke failures:** none were listed.

## Verification limits

No cargo, just, nix, rustc, build, or test command was run, as instructed. The code and test changes were reviewed from source only; the central gate has not been rerun after this fix.

## Open questions

- The stack-overflow report needs a test name or backtrace to determine ownership.
- The unrelated panel timeout failure remains unresolved in this lane.
