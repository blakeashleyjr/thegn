# THE-2796 handoff

- Base `origin/main` checked at `f6728200f2590cba98feee5c3c72ab0c8dedf121`;
  `crates/thegn-host/src/cmd/env_status.rs:115-125` only handled provider
  placements, and
  `fleet_read::gather_where` only inventories API providers.
- Added the shared bounded SSH probe in `crates/thegn-host/src/ssh_probe.rs`.
  `env status` reports host, reachability, DB-recorded remote path, dtach and
  mosh-server availability. `fleet list` and the control report include SSH
  worktrees with host and reachability.
- Fake-runner coverage: `one_fake_ssh_probe_reports_env_status_facts_and_path`,
  `one_fake_ssh_probe_reports_fleet_reachability_and_unknown_tools_on_failure`,
  `report_lines_show_ssh_host_path_and_tool_availability`, and
  `render_list_includes_ssh_worktrees_with_host_and_reachability`.
- Checks: `rustfmt` and `git diff --check` completed. Mac bridge check, clippy,
  and nextest each stopped before compilation because it could not push the
  base commit (`Please make sure you have the correct access rights and the
repository exists`). No local Cargo command was run.
- Remaining: persist and report the last attach time; the current worktree
  record and attach flow have no such timestamp.
