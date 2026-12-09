# GIX-091 central gate follow-up

## Fixes

- `crates/thegn-core/src/config_compat.rs`, `config_validate.rs`, `config_repo.rs`, `config_admission.rs`, `config_resolve.rs`, `lsp_registry.rs`, and `config_admission_tests.rs`: TOML 1.2 changed `toml::Value`'s `FromStr` implementation to use `ValueDeserializer::parse`, which accepts a single TOML value. These call sites parse complete TOML documents, so `body.parse::<toml::Value>()` rejected valid table documents. Switched document parsing to `toml::from_str::<toml::Value>(...)`, which uses the document deserializer. Updated all affected document-parse test helpers. The serializer buffer migration remains unchanged.
- `crates/thegn-host/tests/security_e2e.rs`: simplified the boolean guard flagged by `clippy::needless_bool`; prerequisite/skip behavior is unchanged.
- `crates/thegn-host/src/automation_runtime.rs`: replaced identity `map_or` with `unwrap_or`, preserving the default tuple for a missing session.
- `crates/thegn-host/src/monitor/graphs/tests.rs`: iterates the requested slice with `enumerate` to satisfy `clippy::needless_range_loop`; the same row indices and bounds checking are preserved.

## Gate diagnostics assessed

- The three Clippy errors above were fixed.
- The many reported core config, repo overlay, LSP registry, and admission test failures share the whole-document `Value::FromStr` misuse described above; no assertions or tests were weakened or removed.
- `thegn-sandbox-proto` is reported as an unused dependency by Cargo. It was left unchanged because `crates/thegn-core/tests/crate_boundaries.rs` explicitly asserts this dependency as a crate-boundary contract.
- The supplied failure excerpt ends during `config_admission_store::tests::admission_hash_change_requires_readmit`; the same normalization failure accounts for the subsequent admission-store tests listed in the excerpt. No unrelated failures could be isolated from the supplied output.

## GIX API migration mapping

The lane's earlier GIX-091 changes remain as recorded below:

- `crates/thegn-svc/src/git/native_diff/filter_route.rs`: gix 0.84 `Prepare` infallibly converted to `std::process::Command`; gix 0.91 requires `Command::try_from(prepare)`. The new preparation error is mapped into the existing `io::Error` return type.
- `crates/thegn-svc/src/git/native_diff.rs`: gix 0.91 config sections return owned `BString`; select `&gix::bstr::BStr` explicitly for `Boolean::try_from`.
- `crates/thegn-svc/src/git/native_diff.rs`: `Repository::merge_base()` changed from a not-found error to `Option<Id>`; convert `None` to an error before detaching the ID, preserving prior failure behavior.
- `crates/thegn-svc/src/git/native_diff.rs`: filter routing returns `anyhow::Result`, while gix resource setup returns `gix::Result`; keep the filter route in its own `path_operation` boundary and handle its result at the gix resource boundary.
- `crates/thegn-core/src/config_admission_tests.rs`: schemars 1.x `schema_for!` returns `Schema`; use `RootSchema::for_type` where the validator requires the compatibility root schema.

## Verification and open questions

- No `cargo`, `just`, `nix`, `rustc`, build, or test command was run, as required.
- `git diff --check` passed before report generation.
- The parser fix is based on the locally installed TOML 1.2 source: `Value::from_str` delegates to `ValueDeserializer::parse`, while `toml::from_str` delegates to the document `Deserializer::parse`. The central gate should confirm the full failure set is resolved.
- No gix feature or dependency version was changed.
