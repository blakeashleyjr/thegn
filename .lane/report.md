# DEPS-LATEST build gate report

## Clippy errors

- `crates/thegn-core/tests/ci_runbook_drift.rs` (two `useless_conversion` errors): tree-sitter's `child_count()` indices are already `u32`; removed the redundant conversions before `Node::child`.
- `crates/thegn-svc/src/inbox/imap.rs` (`deprecated`): rustls 0.23.48 deprecated the explicit ring `default_provider()` constructor. Switched to `ClientConfig::builder()`, which selects the ring provider enabled by the workspace's ring-only tokio-rustls feature.
- `crates/thegn-core/src/custom_cmd/command_tests.rs` (`unused_imports`): `super::*` already brings the command exports into scope; removed the duplicate `super::command::*` import.
- `crates/thegn-svc/src/forge/native.rs`, `crates/thegn-svc/src/issue/http.rs`, `crates/thegn-svc/src/lsp/mod.rs` (two sites), and `crates/thegn-svc/src/plugin/session/admission.rs` (`fetch_update` deprecated): renamed these atomic operations to `try_update`, preserving the update closures and memory orderings.
- `crates/thegn-svc/src/git/plumbing.rs` and `crates/thegn-svc/src/sync_journal.rs` (`chunks_exact_to_as_chunks`): used `as_chunks` with the existing fixed sizes. The Git record parser checks divisibility by six first, and digest decoding checks for exactly 64 hexadecimal bytes first, so the remainders are empty.

## Compiler error

- `crates/thegn-core/src/config_admission_tests.rs` (`E0308`): schemars 1.x `schema_for!` returns `schemars::Schema`, while the validator consumes the project's Draft 7 compatibility `RootSchema`. Updated the test to build the host config schema through `schema_compat::RootSchema::for_type`, matching the validator's production schema path.

## Other gate output

- The supplied gate output contained no failing-test panic messages.
- Cargo reported `thegn-sandbox-proto` as an unused dependency in `crates/thegn-core/Cargo.toml`. This was not among the requested errors and is not changed here.

## Checks and uncertainty

- Did not run Cargo, Just, Nix, rustc, builds, or tests, as requested.
- `git diff --check` passed before commit.
- The central gate was not rerun. The TLS builder selects a provider from enabled rustls crate features; the manifest enables tokio-rustls `ring` and excludes `aws-lc` for this path.
