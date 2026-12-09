# GIX-091 central gate follow-up

## Fixes in this commit

- `crates/thegn-svc/src/git/native_diff/filter_route.rs`: gix 0.91's `gix::command::Prepare` no longer converts infallibly into `std::process::Command`. Use `Command::try_from(prepare)` and map the gix preparation error into `io::Error`, which is the existing command-factory error type.
- `crates/thegn-svc/src/git/native_diff.rs`: gix 0.91 config sections return an owned `BString`; its `.as_ref()` is ambiguous for `Boolean::try_from`. Select `&gix::bstr::BStr` explicitly, matching the `TryFrom<&BStr>` implementation.
- `crates/thegn-svc/src/git/native_diff.rs`: gix 0.84 `Repository::merge_base()` returned `Id` or a not-found error, while 0.91 returns `Option<Id>`. Convert `None` into an error with context before detaching the ID, preserving the old failure behavior.
- `crates/thegn-svc/src/git/native_diff.rs`: the filter route returns `anyhow::Result`, while gix resource setup returns `gix::Result`; the old `?` crossed incompatible error types. Run routing in its own `path_operation` boundary, then handle the result in the gix resource setup boundary.
- `crates/thegn-core/src/config_admission_tests.rs`: the schemars refresh changed `schema_for!` to return `schemars::Schema`, but this validator accepts the project's compatibility `RootSchema`. Generate that root schema with `RootSchema::for_type`.

## Reported diagnostics left unchanged

These diagnostics are outside the GIX-091 call-site changes and the named files have no source diff against `tg/lanes-trial`:

- `crates/thegn-core/tests/ci_runbook_drift.rs:260,275`: clippy considers the `u32::try_from` calls redundant for the current tree-sitter index type.
- `crates/thegn-core/src/custom_cmd/command_tests.rs:1`: unused glob import.
- `crates/thegn-svc/src/inbox/imap.rs:421`: deprecated rustls ring `default_provider` call.
- `crates/thegn-svc/src/forge/native.rs:1123`, `issue/http.rs:282`, `lsp/mod.rs:1904,2657`, and `plugin/session/admission.rs:171`: deprecated atomic `fetch_update` calls.

The `lsp/mod.rs` diff in this lane only changes digest formatting for the digest dependency migration; it does not touch the reported atomic call sites. The central-gate output also reports `thegn-sandbox-proto` as an unused dependency; this is a Cargo warning, not one of the listed compilation errors. The Git hook installation/refusal messages are hook configuration output, not Rust diagnostics.

## Verification and open questions

- No cargo, just, nix, rustc, build, or test command was run, as required. There were no failing test names or panic messages in the supplied gate output.
- `git diff --check` passed.
- The changed gix signatures were checked in the locally installed gix 0.91 and gix-command 0.12.2 sources. I cannot confirm the edits compile without the prohibited build gate; the central VM should verify them.
- No gix feature was added and no intended diff, filter, or error-classification behavior was changed.
