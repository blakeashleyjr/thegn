# MCP tool ledger

Generated from `thegn_core::capability::CATALOG`, `SURFACE_GAPS`, `GAP_DISPOSITIONS` and
`thegn_core::mcp::state::MCP_STATE_CAPS` by `just ratchet-update`; do not edit by hand.

Every catalog row whose surface set includes MCP is listed: either served as a `thegn mcp serve`
tool or excluded with a typed disposition (see `surface-gaps.md`). Rows whose surface set omits
MCP (admin, secrets, programs, streams) are not applicable to MCP.

Categories: `read` (observes only), `write` (additive or reversible), `destructive` (can lose work
or interrupt a client). A tool is advertised only when `--scopes` and any required tool-specific
opt-in allow it; discovery carries the category, scope and contract version 2 in each entry's
`_meta`.

Applicable: 62. Tools: 60. Excluded: 2.

| Capability                | Tool                        | Category    | Scope | Status                                                                                      |
| ------------------------- | --------------------------- | ----------- | ----- | ------------------------------------------------------------------------------------------- |
| agent.dispatch            | `agent_dispatch`            | destructive | write | tool                                                                                        |
| agent.sessions            | `agent_sessions`            | read        | read  | tool                                                                                        |
| agents.run                | `agents_run`                | destructive | write | tool                                                                                        |
| approvals.list            | `approvals_list`            | read        | read  | tool                                                                                        |
| approvals.request         | `approvals_request`         | write       | write | tool                                                                                        |
| automations.enable        | `automations_enable`        | write       | write | tool                                                                                        |
| automations.list          | `automations_list`          | read        | read  | tool                                                                                        |
| automations.pause         | `automations_pause`         | write       | write | tool                                                                                        |
| automations.put           | `automations_put`           | destructive | write | tool                                                                                        |
| automations.rm            | `automations_rm`            | destructive | write | tool                                                                                        |
| automations.runs          | `automations_runs`          | read        | read  | tool                                                                                        |
| automations.test          | `automations_test`          | read        | read  | tool                                                                                        |
| calendar.clocks           | `calendar_clocks`           | read        | read  | tool                                                                                        |
| calendar.events           | `calendar_events`           | read        | read  | tool                                                                                        |
| calendar.ingest           | `calendar_ingest`           | destructive | write | tool                                                                                        |
| ci.logs                   | `ci_logs`                   | read        | read  | tool                                                                                        |
| ci.runs                   | `ci_runs`                   | read        | read  | tool                                                                                        |
| dispatches.list           | `dispatches_list`           | read        | read  | tool                                                                                        |
| dispatches.put            | `dispatches_put`            | write       | write | tool                                                                                        |
| dispatches.set_status     | `dispatches_set_status`     | destructive | write | tool                                                                                        |
| editor.open               | `editor_open`               | write       | write | tool                                                                                        |
| env.status                | `env_status`                | read        | read  | tool                                                                                        |
| fleet.list                | `fleet_list`                | read        | read  | tool                                                                                        |
| folders.assign            | `folders_assign`            | write       | git   | tool                                                                                        |
| git.commit                | `git_commit`                | destructive | git   | tool                                                                                        |
| git.stage                 | `git_stage`                 | destructive | git   | tool                                                                                        |
| git.status                | `git_status`                | read        | read  | tool                                                                                        |
| issues.comment            | `issues_comment`            | write       | write | tool                                                                                        |
| issues.get                | `issues_get`                | read        | read  | tool                                                                                        |
| issues.list               | `issues_list`               | read        | read  | tool                                                                                        |
| issues.update             | `issues_update`             | destructive | write | tool                                                                                        |
| leases.list               | `leases_list`               | read        | read  | tool                                                                                        |
| me                        | `me`                        | read        | read  | tool                                                                                        |
| merge.add                 | `merge_add`                 | write       | git   | tool                                                                                        |
| merge.clear               | -                           | -           | -     | excluded (unsafe): Clearing a repository merge queue is an operator recovery action         |
| merge.drain               | `merge_drain`               | destructive | git   | tool                                                                                        |
| merge.list                | `merge_list`                | read        | read  | tool                                                                                        |
| notifications.ack         | `notifications_ack`         | write       | write | tool                                                                                        |
| notifications.list        | `notifications_list`        | read        | read  | tool                                                                                        |
| notify.push               | `notify_push`               | write       | write | tool                                                                                        |
| overview.get              | `overview_get`              | read        | read  | tool                                                                                        |
| pr.status                 | `pr_status`                 | read        | read  | tool                                                                                        |
| preview.fetch             | `preview_fetch`             | read        | read  | tool                                                                                        |
| producers.status          | `producers_status`          | read        | read  | tool                                                                                        |
| semantic.blast_radius     | `semantic_blast_radius`     | read        | read  | tool                                                                                        |
| semantic.map              | `semantic_map`              | read        | read  | tool                                                                                        |
| sessions.detach           | -                           | -           | -     | excluded (unsafe): MCP owns no client id; detaching could interrupt another attached client |
| sessions.fork             | `sessions_fork`             | write       | write | tool                                                                                        |
| sessions.input            | `sessions_input`            | destructive | write | tool                                                                                        |
| sessions.kill             | `sessions_kill`             | destructive | write | tool                                                                                        |
| sessions.list             | `sessions_list`             | read        | read  | tool                                                                                        |
| sessions.open             | `sessions_open`             | destructive | write | tool                                                                                        |
| sessions.resize           | `sessions_resize`           | write       | write | tool                                                                                        |
| sessions.search           | `sessions_search`           | read        | read  | tool                                                                                        |
| sessions.snapshot         | `sessions_snapshot`         | read        | read  | tool                                                                                        |
| sessions.split            | `sessions_split`            | destructive | write | tool                                                                                        |
| sessions.wait             | `sessions_wait`             | read        | read  | tool                                                                                        |
| tools.run                 | `tools_run`                 | destructive | exec  | tool                                                                                        |
| worktrees.create          | `worktrees_create`          | destructive | git   | tool                                                                                        |
| worktrees.list            | `worktrees_list`            | read        | read  | tool                                                                                        |
| worktrees.open            | `worktrees_open`            | write       | write | tool                                                                                        |
| worktrees.sandbox_profile | `worktrees_sandbox_profile` | read        | read  | tool                                                                                        |
