# Fence merge-queue transitions

## Why

The merge queue now has held-only retry, claimed-row protection, a bounded
event log, and a queue-aware ready-land check. Those guards are implemented
through several APIs, however, and they do not yet form one authoritative
transition contract. In particular, claimed driver writes are fenced by claim
owner and generation but do not compare the prior status and row version; the
control API has no merge-event reader; and operator, CLI, TUI, MCP, and plugin
surfaces do not share a proven typed conflict contract.

Stale or competing writers must not requeue, delete, land, or overwrite a row
whose status, commit identity, or owner changed after the caller read it. The
queue needs one core transition model that every mutation surface uses.

## What changes

- Define a typed merge-queue status and operation model with one documented,
  exhaustive transition table, including `agent_blocked` and unknown persisted
  statuses.
- Make each mutation a transactional compare-and-swap over expected status,
  row version, claim owner/generation where applicable, and candidate/result
  commit identity where applicable.
- Return structured conflicts for stale status/version, claimed ownership,
  unknown state, missing row, and candidate movement; rejected mutations leave
  row data and commit provenance unchanged.
- Preserve the held-only retry policy; explicitly define safe remove and clear
  behavior for claimed and active work.
- Keep queue-aware `merge land` bound to a `ready` row and its expected
  candidate/result commit. Keep raw `thegn land` a distinct manual workflow
  that does not confer queue approval.
- Route CLI, TUI, control API, MCP, and plugin mutations through the shared
  contract, and expose merge-queue events through the control API.
- Audit successful and rejected operator transitions and driver transitions
  with actor, old/new status, row version, and commit identity.
- Cover every status/operation pair and drain races against retry, remove,
  clear, and land.

## Impact

- Affected specs: `merge-queue`, `control-plane`, `plugin-runtime`, and
  `mcp-servers` where mutation capabilities are exposed.
- Likely implementation surfaces: `thegn-core` merge status/store/database,
  the host merge driver and merge operations, CLI/TUI handlers, control API,
  MCP projections, plugin command dispatch, and their tests.
- Existing retry, claim fencing, audit history, and queue-aware landing remain
  foundations; this change closes the remaining contract and concurrency gaps.

## Out of scope

- Changing the merge fold, gate policy, agent policy, or target-ref CAS
  algorithm except where it must carry the queued candidate identity through a
  fenced transition.
- Adding a raw/manual landing path to the queue or treating manual landing as
  queue readiness.
- Removing the bounded audit history or making event retention unbounded.
