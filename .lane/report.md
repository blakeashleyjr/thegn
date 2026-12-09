# DEPS-LATEST build gate report

## Clippy errors

The supplied gate listed no Clippy errors.

## Failing tests

- `thegn-core::plugin_api_wire::wire_schema_matches_the_committed_snapshot`: the Schemars 1 migration changed the snapshot generator to call `take_definitions(true)`. In 1.x that applies generator transforms to each definition; the old 0.8 `take_definitions()` returned raw definitions. Changed the migrated call to `take_definitions(false)` while retaining explicit draft-07 settings. This preserves the committed wire-schema representation without changing the plugin API version.
- `thegn-svc::control_schema::control_wire_matches_the_committed_snapshot`: same Schemars 1 transform mismatch as the plugin schema. Changed the call to `take_definitions(false)` to match the raw definitions previously emitted by 0.8.
- `thegn-host::static_commands_process::static_output_ignores_missing_malformed_config_and_invalid_overrides`: `config schema` used `schema_for!`, whose Schemars 1 default dialect is 2020-12, while the CLI contract requires draft-07. Switched the config schema output to a draft-07 generator.
- `thegn-host::static_commands_process::static_output_precedes_legacy_migration_and_both_profile_selectors`: same `config schema` dialect mismatch; fixed by generating the CLI schema as draft-07.
- `thegn-host::static_commands_process::unix::static_commands_skip_config_but_configured_commands_refuse_fifo_sources`: same `config schema` dialect mismatch; fixed by generating the CLI schema as draft-07.
- `thegn-job-spec::contract::schemas_and_a_terminal_result_are_available_without_a_daemon`: `job_schema()` and `result_schema()` used Schemars 1's default 2020-12 output, but the published schemas and contract use draft-07 (`definitions` and draft-07 regex placement). Updated both producers to use draft-07 settings.
- `thegn-job-spec::contract::schemas_and_a_terminal_result_are_available_without_a_daemon` (central gate rerun): the schema snapshot produced by Schemars 1 represents each `JobStatus` discriminator with draft-07 `const`, but the contract test only searched for a single-value `enum`; it therefore failed to find the `Rejected` shape and unwrapped `None`. Updated the lookup to match the exact status value through either `const` or a single-value `enum`, preserving the assertion that the fixture corresponds to `Rejected`.

## Earlier lane fixes retained

- `crates/thegn-host/tests/security_e2e.rs` (`needless_bool`): returned the helper's equivalent boolean expression directly.
- `crates/thegn-host/src/automation_runtime.rs` (`map_or_identity`): replaced the identity `map_or` closure with `unwrap_or`.
- `crates/thegn-host/src/monitor/graphs/tests.rs` (`needless_range_loop`): iterated selected output lines with `enumerate().take().skip()` while retaining the row index for raster lookup.
- TOML 1.x `toml::Value` document parsing caused valid config documents to be rejected. Replaced document-level parses with `toml::from_str` in config compatibility, admission and CLI override parsing, config resolution, repo overlays, validation, and LSP overlay detection; updated affected unit-test parser uses. Existing config, admission, store, overlay, startup, and CLI tests cover these regressions.
- `thegn-metrics::sample::tests::reaped_tracked_process_is_pruned_and_its_proc_fd_is_released`: sysinfo 0.40's Linux implementation reads proc metadata without retaining a per-process `/proc/<pid>/stat` descriptor. Updated the test to expect no retained descriptor while preserving its lifecycle assertions.
- `thegn-svc::network_inventory_ratchet_tests::resolved_dependencies_match_reviewed_name_baseline_ratchet`: added newly resolved package names to `test/network-dependency-ratchet.txt`, including the tonic-prost split and transitive packages.

## Unrelated gate output

Cargo reported `thegn-sandbox-proto` as unused in `crates/thegn-core/Cargo.toml`. That dependency is present on `tg/lanes-trial` and was not changed by this lane, so it was left untouched.

## Verification and limits

- `git diff --check` passed.
- Did not run Cargo, Just, Nix, rustc, builds, or tests, as requested.
- The central gate was not rerun. This fix follows the committed generated schema and Schemars 1 draft-07 output, but its build-gate result remains unverified on this machine.
