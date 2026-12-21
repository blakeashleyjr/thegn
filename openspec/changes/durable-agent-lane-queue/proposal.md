# Durable agent lane queue

Linear: THE-2963, THE-2967-S1

## Problem

The agent fleet currently depends on shell scripts that maintain a text queue
and infer running work from process names. That state is fragile across daemon
restarts and cannot enforce a durable slot policy.

## Scope in this slice

- Persist lane attempts and lane events in the state database.
- Keep lane lifecycle states, slot admission, and next queued selection in a
  pure core policy module.
- Add `thegn fleet lanes add|list|show` for durable queue administration.
- Make queue insertion idempotent for `(queue, issue, attempt)`.

The runner, start/drain/stop/resize controls, process placement, config, restart,
control API, and MCP tools are later slices of THE-2963.

THE-2967-S1 adds typed-review eligibility and durable exact-head verifier
claims, lease fencing, results, and bounded diagnostic persistence. Running
verification commands and routing failures back to lane workers remain later
slices of THE-2967.

## Requirements

- Lane rows SHALL be durable and retain queue, issue, agent selections,
  worktree/branch, runner identity fields, attempt, brief path, priority, and
  timestamps.
- Lane events SHALL be stored separately from the current lane row.
- Adding an issue SHALL create one queued attempt or return the existing row
  for the same queue, issue, and attempt.
- Lane slot admission SHALL refuse a start when running work meets or exceeds
  the configured capacity. Queued selection SHALL prefer higher priority and
  then the oldest row id.
- `fleet lanes list` and `fleet lanes show` SHALL expose stored rows, with
  stable JSON output when requested.

## Non-goals

- Starting or stopping agent processes, worktree creation, leases, placement,
  doctor reporting, MCP/control routes, feeders, and reviewer tiers.
