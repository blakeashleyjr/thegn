# THE-2796 handoff

- Base `origin/main` checked at `f6728200f2590cba98feee5c3c72ab0c8dedf121`;
  `crates/thegn-host/src/cmd/env_status.rs:115-125` only handled provider
  placements, and `fleet_read::gather_where` only inventories API providers.
- Added the shared bounded SSH probe in `crates/thegn-host/src/ssh_probe.rs`.
  `env status` reports host, reachability, DB-recorded remote path, dtach and
  mosh-server availability. `fleet list` and the control report include SSH
  worktrees with host and reachability.
- Review fixes: `fleet list --env` now filters SSH rows by the selected env;
  the human SSH table sanitizes worktree and host values. The new
  `fake_ssh_probe_facts_reach_env_status_report` test carries fake probe facts
  through the status report. Fleet fake-runner coverage is
  `render_list_includes_ssh_worktrees_with_host_and_reachability`.
- Probe/render tests also include `one_fake_ssh_probe_reports_env_status_facts_and_path`,
  `one_fake_ssh_probe_reports_fleet_reachability_and_unknown_tools_on_failure`,
  and `report_lines_show_ssh_host_path_and_tool_availability`.
- `rustfmt` and `git diff --check` completed. The Mac bridge check, clippy,
  and nextest commands each stopped before compilation because the bridge could
  not push the base commit (`Please make sure you have the correct access
  rights and the repository exists`). No local Cargo command was run.
- The OpenSpec change and delivery index remain active because last-attach time
  is not persisted by the current worktree or attach records. Persisting and
  reporting that timestamp remains open.
