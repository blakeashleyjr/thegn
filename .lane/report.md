# GIX-091 central gate follow-up

## Gate diagnostics and fixes

- **`thegn-core::plugin_api_wire::wire_schema_matches_the_committed_snapshot`**: the Schemars 1 migration generated Draft 7 schemas with its new Draft 7 transforms enabled, changing schema nodes relative to the committed wire snapshot. Kept the Draft 7 reference layout but cleared those transforms in the snapshot generator, preserving the historical wire schema representation.
- **`thegn-svc::control_schema::control_wire_matches_the_committed_snapshot`**: same Schemars transform drift as the plugin snapshot. Applied the same generator settings so this snapshot still tracks the existing wire representation.
- **Three `thegn-host::static_commands_process` failures** (`static_output_ignores_missing_malformed_config_and_invalid_overrides`, `static_output_precedes_legacy_migration_and_both_profile_selectors`, and `unix::static_commands_skip_config_but_configured_commands_refuse_fifo_sources`): `config schema` used `schema_for!`, whose Schemars 1 default is Draft 2020-12. The config command's documented/public dialect is Draft 7, so it now generates the root schema with `SchemaSettings::draft07()`.
- **`thegn-job-spec::contract::schemas_and_a_terminal_result_are_available_without_a_daemon`**: `job_schema()` and `result_schema()` used `schema_for!`, which moved reusable schemas under `$defs` and omitted the expected Draft 7 layout. Both now generate with Draft 7 settings, preserving the contract's `definitions/Digest/hash/pattern` location and published schema dialect.
- **`thegn-svc::network_inventory_ratchet_tests::resolved_dependencies_match_reviewed_name_baseline_ratchet`**: the gix 0.91 lockfile adds `gix-encoding`, `gix-macros`, `gix-note`, `gix-parallel`, `gix-zlib`, and `sha1dc`. Added those reviewed names to `test/network-dependency-ratchet.txt`; no lockfile or manifest changes were made. A read-only name comparison found no lockfile names missing from the baseline. Existing stale baseline entries were left untouched.
- **Clippy**: the supplied gate output listed no Clippy errors.

## Files changed for this follow-up

- `crates/thegn-core/tests/plugin_api_wire.rs`: retain Draft 7 while disabling the newly introduced transforms for snapshot compatibility.
- `crates/thegn-svc/tests/control_schema.rs`: same snapshot compatibility settings.
- `crates/thegn-host/src/cmd/config.rs`: explicitly generate the config command's Draft 7 root schema.
- `crates/thegn-job-spec/src/lib.rs`: explicitly generate Draft 7 job and result schemas.
- `test/network-dependency-ratchet.txt`: add the six reviewed package names reported by the gate.

## GIX 0.84 -> 0.91 API migration mapping

Previously implemented in this lane:

- `crates/thegn-svc/src/git/native_diff/filter_route.rs`: `Prepare` infallible conversion to `Command` -> `Command::try_from(prepare)`; map its error to the existing `io::Error` result.
- `crates/thegn-svc/src/git/native_diff.rs`: config-section values returned as owned `BString` -> explicitly borrow as `&gix::bstr::BStr` for `Boolean::try_from`.
- `crates/thegn-svc/src/git/native_diff.rs`: `Repository::merge_base()` not-found error -> `Option<Id>`; convert `None` into the prior error path before detaching the ID.
- `crates/thegn-svc/src/git/native_diff.rs`: filter route returns `anyhow::Result`, resource setup returns `gix::Result` -> preserve the existing path-operation boundary and map at the resource boundary.
- `crates/thegn-core/src/config_admission_tests.rs`: Schemars 0.8 `schema_for!` root type -> Schemars 1 `Schema`; use the compatibility `RootSchema::for_type` where the validator needs root-schema fields.

No gix feature or dependency version was changed by this follow-up.

## Verification and open question

- Did not run `cargo`, `just`, `nix`, `rustc`, a build, or a test, as requested.
- `git diff --check` passed. The lockfile-to-ratchet name comparison reported no missing names.
- The schema changes follow Schemars 1.2.3's local source: its default is Draft 2020-12, and Draft 7 settings enable transforms by default. The central gate must confirm that clearing transforms reproduces both committed wire snapshots and that the explicit Draft 7 generators match the published job schema; this could not be executed on this machine.
