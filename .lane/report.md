# DEPS-LATEST build gate report

## Clippy errors

- `crates/thegn-host/tests/security_e2e.rs` (`needless_bool`): returned the helper's equivalent boolean expression directly.
- `crates/thegn-host/src/automation_runtime.rs` (`map_or_identity`): replaced the identity `map_or` closure with `unwrap_or`.
- `crates/thegn-host/src/monitor/graphs/tests.rs` (`needless_range_loop`): iterated the selected output lines with `enumerate().take().skip()` while retaining the row index for raster lookup.

## TOML-related failing tests

The broad config, config-admission, config-store, and config-backed CLI failures shared one cause: TOML 1.x `toml::Value`'s `FromStr` parses a single value, while these call sites supplied a whole document. The parser therefore rejected valid config documents before validation/composition, cascading into defaults, missing overlays, and `ParseInvalid` outcomes. Replaced document-level `Value` parses with `toml::from_str` in `config_compat`, admission and CLI override parsing, config resolution, repo overlays, validation, and LSP overlay detection. Updated the document parser uses in the affected unit tests too. Existing failing tests provide regression coverage; none were deleted or weakened.

This accounts for the supplied failures across `config`, `config_admission`, `config_admission_store`, `config_automations`, `config_calendar`, `config_compat`, `config_diagnostics`, `config_duration`, `config_repo`, `config_resolve`, `config_validate`, `config_starter`, `hm_module_drift`, `config_health`, config startup/capture, doctor/config commands, and other config-backed integration tests.

## Other failing tests

- `thegn-metrics::sample::tests::reaped_tracked_process_is_pruned_and_its_proc_fd_is_released`: sysinfo 0.40's Linux implementation reads proc metadata without retaining a per-process `/proc/<pid>/stat` descriptor. Updated the test to expect no retained descriptor while preserving its assertions that the process is initially tracked, disappears after reaping, and has no descriptor afterward.
- `thegn-svc::network_inventory_ratchet_tests::resolved_dependencies_match_reviewed_name_baseline_ratchet`: reviewed and added the newly resolved package names to `test/network-dependency-ratchet.txt` (including the tonic-prost split and transitive packages).
- `thegn-core::plugin_api_wire::wire_schema_matches_the_committed_snapshot` and `thegn-svc::control_schema::control_wire_matches_the_committed_snapshot`: these schema snapshot failures are listed in the gate output, but the supplied panic excerpt does not include their generated/expected diff. I did not regenerate either snapshot because the user explicitly prohibited running tests/builds and the generated contents cannot be established from the abbreviated failure text. These remain the main uncertainty for the central gate.

## Other gate output

- Cargo reported `thegn-sandbox-proto` as unused in `crates/thegn-core/Cargo.toml`. The dependency is present on `tg/lanes-trial` and was not changed by this lane, so I left this unrelated warning alone.
- `thegn info` and `thegn env show` could not complete because the local thegn configuration reports stored hosts unavailable; this did not affect read/edit/commit work.

## Checks and limits

- `git diff --check` passed after the edits.
- Did not run Cargo, Just, Nix, rustc, builds, or tests, as requested.
- The central gate was not rerun. The two schema snapshot diffs remain unverified as noted above.
