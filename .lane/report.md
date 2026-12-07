Verdict: partial

## Changes

- `crates/thegn-host/src/cmd/fleet_lanes.rs`: Status now uses `Db::open_read_only_current`, returns an empty report when the DB is absent, queries and sanitizes the latest dispatch note for linked lanes, budgets the human row columns with grapheme-aware clipping, and supports `--watch` by printing refreshed snapshots when durable rows change.
- `crates/thegn-core/src/lane_status.rs`: Counts lifecycle states through an exhaustive `LaneState` match so new persisted states require a deliberate count update.
- `crates/thegn-host/src/cmd/job_failures.rs` and `crates/thegn-host/src/cmd/mod.rs`: Added a pure bounded parser for nextest failures, clippy errors, and panic lines, with control stripping.
- `crates/thegn-svc/tests/common/sprites_mock_support.rs`: Removed the no-op `TcpStream::flush` block.
- `docs/cli.md`: Added a dedicated lane status section documenting `--watch` and schema 1 keys.
- `openspec/changes/fleet-lane-status/tasks.md`: Split pure log parsing from THE-2966 job-ID wiring, recorded watch mode, and kept control/MCP and unavailable projections open.

## Tests added or updated

- `status_reads_on_disk_rows_across_queues_and_omits_unavailable_projections`: Exercises the read-only report query over six persisted states in two queues; checks full and filtered counts/rows and omitted projection keys.
- `missing_read_only_database_stays_absent`: Checks the read-only opener returns no DB and does not create the missing file.
- `status_includes_a_sanitized_bounded_note_only_for_linked_rows`: Checks linked notes are control-stripped and capped, while unlinked rows omit the preview.
- `human_status_lines_stay_within_120_columns_for_long_ids_and_notes`: Checks later columns survive oversized issue/model values and repeated emoji presentation sequences remain within 120 columns.
- `watch_snapshot_changes_when_durable_lane_rows_change`: Checks a new durable lane changes the watch snapshot while a timestamp-only change does not.
- `fleet_lanes_cli_parses_add_list_and_show_forms`: Extended to accept `status --watch`.
- `parses_nextest_failure_names_and_clippy_errors`, `parses_first_panic_line_and_strips_controls`, and `caps_parser_output`: Cover nextest names, clippy/panic diagnostics, terminal-control stripping, and bounded output.

No build or test command was run, per the lane brief. The required lint ratchet command printed no `ERROR` lines. `rustfmt` completed and `git diff --check` was clean.

## Compile and correctness uncertainty

- Compilation and tests remain unverified by instruction. In `crates/thegn-host/src/cmd/fleet_lanes.rs`, the new test fixture uses `rusqlite::Connection::execute` with tuple parameters and then reopens the file with `Db::open_read_only_current_at`; these signatures and existing exports were inspected, but the compiler has not checked the combined test code.
- In `crates/thegn-host/src/cmd/fleet_lanes.rs`, the watch loop blocks the CLI thread with a one-second sleep and exits through normal process interruption. The intended behavior is a durable-row refresh; interactive Ctrl-C behavior was not run here.
- In `crates/thegn-host/src/cmd/job_failures.rs`, nextest parsing assumes the `FAIL [...] (n/n) test_name` text layout and clippy parsing emits matching `error` lines rather than multi-line blocks. The inline fixtures cover the intended shapes, but no external log fixtures or test run verified other formatter versions.
- The per-worktree handoff directory printed by `just agent-context` is under `/home/blake/.local/state/thegn`, which is read-only in this environment, so I could not write the handoff note there. No AgentMemory write tool is available in this session.

## Deliberately not completed

- `api call lanes.status`, MCP `lanes_status`, capability registration, and the Lead/worker authorization tests remain open. They require adding a route through the control capability catalog and its HTTP/MCP dispatch paths; no control surface was changed in this fix pass.
- `job failures ID` is not wired to persisted job state because the issue identifies THE-2966 as the source dependency. The pure parser is implemented and tracked separately from that wiring.
- Pipeline board verdict/verification columns and builder/gate projections remain open because their data-source dependencies are not present in this slice.
