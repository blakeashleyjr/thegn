---
id: stop-owned-work
title: Stop owned work
parent: workflows
order: 22
---

# Stop owned work

`thegn stop --project <slug> --dry-run` or `thegn stop --worktree <path>
--dry-run` prints the durable dispatch and lane records associated with the
target. Add `--json` for a machine-readable plan.

Current dispatch and lane rows do not retain a verifiable process start
identity. The command labels those records as refused and does not signal a
process. It never selects work by process name, cwd, or command arguments.

See [the CLI contract](../cli.md) for the command syntax and current limits.
