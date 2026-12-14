# Make VPS image baking resumable and leak-safe

## Why

`thegn env image-bake` owns two billable resources: a temporary source VPS and
the snapshot it may produce. The current command verifies several synchronous
steps, but operation intent, stage, and cleanup obligation do not survive a
process restart. A lost provider response or failed deletion can therefore
leave an operator without a stable retry handle, while the generic VPS ledger
does not tell the reaper that a live bake source must be deleted.

## What changes

- Give each bake a durable operation identity, exact provider authority and
  controller ownership, immutable resource generation, reserved spend, and
  append-only stage history before any billable request.
- Reconcile create and snapshot response loss through provider action/request
  identities or generation-bound inventories before deciding to retry.
- Treat source deletion as a durable, non-clearable obligation until a complete
  inventory under the same authority proves that exact source generation is
  absent. Return success only after snapshot publication and source absence
  are both verified.
- Make the reaper resume cleanup-pending bake operations, and expose operation
  status, resume, cancellation, retained snapshots, and unresolved cost.
- Own and bound the local and remote process trees used by bake scripts so no
  provisioning command can continue mutating a source after later stages begin.

## Boundaries and dependencies

This change consumes canonical provider/resource identity from THE-438,
authenticated account/controller ownership from THE-524, and durable atomic
capacity reservations plus ambiguous-create reconciliation from THE-439. It
uses the snapshot transaction and ownership model from THE-442, bounded process
trees from THE-251, immutable base-image identity from THE-156, and the
provisioning closure/generation from THE-525. Those contracts must be available
before the dependent implementation slices are merged. This proposal does not
replace their shared abstractions or claim live provider proof without
credentials and provider-specific acceptance runs.

## Verification

Each implementation slice has deterministic fake-provider or fake-process
acceptance tests in `tasks.md`. The final provider runs inventory resources
before and after forced response loss and deletion retries, proving exactly one
published snapshot and no live source. Existing focused protections include
`bake_outcome_requires_bake_and_cleanup_success`,
`shutdown_poll_requires_an_explicit_stopped_state`,
`snapshot_bind_picks_the_single_new_id_regardless_of_order`,
`snapshot_bind_refuses_two_new_ids`,
`snapshot_bind_create_image_requires_action_and_image`,
`snapshot_bind_action_success_refuses_image_from_another_server`, and
`snapshot_bind_action_status_requires_matching_action_identity`. They do not
prove durable restart recovery, idempotent retries, reaper ownership of active
bake records, process-tree termination, or live-account convergence.
