Verdict: partial

## Changes

- `crates/thegn-core/src/lane_status.rs`: Added pure lane-row aggregation, a version 1 JSON report, lifecycle counts, and optional projection fields that are omitted when source data is unavailable.
- `crates/thegn-core/src/lib.rs`: Exported the new `lane_status` module.
- `crates/thegn-host/src/cmd/fleet_lanes.rs`: Added `fleet lanes status [--queue NAME] [--json]`, report rendering, 120-column line truncation, and CLI/human-width coverage.
- `docs/cli.md` and `docs/help/cli.md`: Documented the command and the versioned, graceful-degradation shape.
- `openspec/changes/fleet-lane-status/proposal.md`, `specs/lanes/spec.md`, and `tasks.md`: Recorded the delivered status slice and remaining stages.
- `delivery/index.json` and `delivery/issues.json`: Registered the active THE-2973 OpenSpec change.
- `crates/thegn-svc/tests/common/sprites_mock_support.rs`: Changed an ignored test-helper flush result to return on disconnect after the required ratchet flagged it.

## Tests added

- `lane_status_counts_states_and_omits_unconfigured_projections`: Covers queued, running, done, failed, rejected, and interrupted counts, plus omission of unavailable runner, verdict, and verifier fields.
- `lane_status_json_shape_is_versioned_and_stable`: Pins the schema version and serialized field shape for an unconfigured lane.
- `human_status_lines_stay_within_120_columns_for_long_ids_and_notes`: Checks rendered lines with long row data and wide Unicode are bounded to 120 display columns.
- `fleet_lanes_cli_parses_add_list_and_show_forms` now also parses the new `status --queue` form.

No build or test command was run, per the lane brief. The required ratchet command completed with no `ERROR` lines. `python3 scripts/delivery_state.py validate` still reports pre-existing archive-window reconciliation errors for other changes; it reported no ordering or THE-2973 registration errors after correction.

## Uncertainty

- Compilation remains unverified by instruction. I inspected the signatures for `Db::lanes`, `thegn_core::util::now_ms`, `cmd::emit_json`, and the public `LaneRow` export. The new host width helper uses the same `UnicodeWidthStr::width(&str)` API used elsewhere in the host, but the Rust compiler has not checked the new call sites.
- Runner-derived fields such as commits ahead, verdict, verification, landed state, and report text cannot be populated from current `LaneRow` data; they are intentionally omitted.

## Deliberately deferred

- The `--watch` option, `api call lanes.status`, MCP `lanes_status`, and worker capability refusal were left for a follow-up because this slice only adds the local durable-row projection.
- `job failures ID` and its log parser were left for the job-state dependency (THE-2966); no job record/log source is present in this worktree.
- Pipeline board verdict/verification columns and builder/gate sections were left for their stated dependencies (THE-2965, THE-2967, THE-2966, THE-2968). The current branch has no lane verdict or verifier projection to display.
