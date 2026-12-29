# Tasks

Upstream contracts are prerequisites, not duplicated implementations:
THE-438 (canonical identities), THE-524 (authenticated provider/controller
ownership), THE-439 (atomic spend reservation and create reconciliation),
THE-442 (snapshot transaction ownership), THE-251 (bounded process trees),
THE-156 (immutable base image), and THE-525 (provisioning closure generation).
Each numbered slice is independently mergeable after its listed dependency and
should stay within a few hundred changed lines including focused tests.

## 1. Durable operation journal

- [ ] 1.1 Add the versioned operation record and atomic create/read/transition
      APIs, scoped to canonical authority, account, controller, operation
      generation, source generation, image/spec digest, closure, and reservation.
      Reject corrupt records, conflicting claims, invalid transitions, and stale
      generations without provider effects.
- [ ] 1.2 Add journal tests: `operation_intent_is_durable_before_provider_effect`,
      `operation_transition_rejects_stale_generation`,
      `operation_store_corruption_quarantines_without_mutation`,
      `operation_claim_serializes_concurrent_resumes`, and
      `operation_record_round_trips_after_restart`.

## 2. Create request reconciliation

- [ ] 2.1 Adapt the provider create path to use the reserved generation,
      idempotency/request identity, explicit bake-source role, and immutable
      vendor id. Persist intent before POST and reconcile accepted/lost, malformed,
      or ambiguous responses before any retry.
- [ ] 2.2 Add fake-provider tests: `create_rejected_is_terminal_without_source`,
      `create_accepted_lost_response_reconciles_same_source`,
      `create_malformed_response_reconciles_before_retry`,
      `create_response_loss_never_sends_second_post`, and
      `ready_wait_failure_leaves_cleanup_obligation`.

## 3. Resumable stage driver and CLI operation handle

- [ ] 3.1 Move create, readiness, script, shutdown, snapshot, and cleanup
      orchestration behind a stage driver that loads/claims a journal generation.
      Add `image-bake status`, `resume`, and `cancel` by stable operation id; retain
      both primary and cleanup errors in structured status output.
- [ ] 3.2 Add fake-driver tests: crash/restart at each stage resumes the same
      generation; `script_nonzero_preserves_primary_and_cleanup_errors`,
      `script_timeout_enters_cleanup`, `script_cancel_enters_cleanup`, and
      `resume_never_recreates_an_existing_source`.

## 4. Owned process-tree execution

- [ ] 4.1 Integrate the THE-251 bounded local and remote process-tree interface
      into the script stage. Keep the operation in `scripts-running` until the
      process tree is confirmed stopped; gate poweroff, snapshot, and deletion on
      that proof.
- [ ] 4.2 Add fake process tests: `timeout_kills_entire_owned_tree`,
      `cancel_waits_for_tree_exit_before_poweroff`,
      `lost_remote_control_keeps_cleanup_pending`, and
      `script_exit_is_persisted_before_next_stage`.

## 5. Snapshot action and publication proof

- [ ] 5.1 Make each provider snapshot action resumable: durably record request
      identity/action id, reconcile response loss, and verify exact source/spec,
      terminal readiness, and unique immutable output before publication. For
      providers without retrievable action identity, require complete,
      generation-bound before/after inventory. Keep ambiguous output unpublished.
- [ ] 5.2 Add deterministic tests: `malformed_shutdown_poll_stays_pending`,
      `still_running_source_cannot_snapshot`,
      `snapshot_accepted_lost_response_reconciles_without_second_request`,
      `snapshot_reordered_preexisting_or_concurrent_ids_are_not_published`,
      `snapshot_delayed_readiness_resumes_same_action`,
      `action_success_missing_image_stays_pending`, and
      `snapshot_failure_retains_source_cleanup_obligation`.

## 6. Verified deletion and reaper integration

- [ ] 6.1 Make deletion retry operation-owned source generations and clear the
      obligation only after complete inventory under the bound authority proves
      absence. Run operation reconciliation before generic VPS reaper decisions;
      an incomplete bake with a live `creating` or `ready` row must be retried,
      while foreign or ambiguous ownership is quarantined.
- [ ] 6.2 Add tests: `delete_failure_keeps_operation_and_reservation`,
      `absence_requires_complete_inventory_for_exact_generation`,
      `live_creating_bake_is_reaped`, `live_ready_cleanup_pending_bake_is_reaped`,
      `unknown_inventory_does_not_clear_cleanup`, and
      `foreign_account_or_controller_is_never_deleted`.

## 7. Cost, doctor, and operator views

- [ ] 7.1 Add a shared structured view for incomplete bakes, retained snapshots,
      active/unresolved cost, last primary/cleanup errors, and next retry; expose it
      through CLI status and doctor/UI without inferring ownership from names.
- [ ] 7.2 Add serialization and presentation tests:
      `incomplete_bake_reports_reserved_source_cost`,
      `status_shows_both_errors_and_next_retry`,
      `doctor_lists_cleanup_pending_operation`, and
      `retained_snapshots_keep_ownership_and_cost`.

## 8. End-to-end fault matrix and provider evidence

- [ ] 8.1 Add deterministic fake scenarios for every stage crash, restart,
      retry, timeout, cancellation, ambiguous response, store failure, concurrent
      resume, and provider/account/controller collision. Assert one intended
      snapshot or an explicit failed operation, and zero live sources after
      successful cleanup; assert no duplicate create/snapshot after ambiguity.
- [ ] 8.2 Run native/live Hetzner and DigitalOcean inventory-before/after
      drills with forced response loss and delete retry. Record zero leaked
      sources and exactly one expected snapshot. Keep the gate open where provider
      credentials or a provider API cannot support a required proof; do not mark
      live coverage complete based on mocks.

## Residual review findings and required evidence

These are acceptance criteria, not evidence of completed behavior. Keep them
unchecked until the named test or live-provider proof exists. Implementation
of the durable path is blocked on THE-438 (canonical authority/resource
identity), THE-524 (authenticated account/controller ownership), and THE-439
(atomic spend reservation and ambiguous-create reconciliation). Snapshot
proof also depends on THE-442; process termination proof depends on THE-251.

- Create outcomes: add `create_rejected_is_terminal_without_source`,
  `create_accepted_lost_response_reconciles_same_generation`,
  `create_malformed_response_reconciles_before_retry`, and
  `ready_wait_failure_keeps_cleanup_pending`; assert no second POST after any
  uncertain response.
- Cleanup ownership: add `same_named_replacement_is_never_deleted`,
  `account_or_controller_collision_is_quarantined`,
  `missing_or_unreadable_operation_state_keeps_reservation`,
  `disk_full_before_provider_effect_sends_no_request`, and
  `delete_failure_retries_until_exact_generation_absent`.
- Reaper arbitration: add `abandoned_creating_bake_is_taken_over`,
  `abandoned_ready_cleanup_pending_bake_is_taken_over`,
  `active_bake_claim_is_not_reaped`, and
  `resume_racing_cleanup_has_one_owner`.
- Snapshot attribution: add
  `single_concurrent_image_does_not_prove_bake_output`,
  `delayed_snapshot_readiness_keeps_same_action`,
  `successful_action_without_image_stays_pending`,
  `snapshot_failure_preserves_cleanup_obligation`, and
  `accepted_lost_snapshot_response_never_sends_second_request`. If a provider
  cannot prove operation-specific output identity, publication remains
  pending under THE-442 and provider capability follow-up.
- Process and operator surfaces: add
  `timeout_and_cancel_wait_for_owned_descendants`,
  `primary_and_delete_errors_are_both_persisted`, and
  `unavailable_inventory_keeps_source_cost_visible`; remote process proof
  remains a THE-251 integration dependency.
- Live provider proof remains open in THE-526 until native Hetzner and
  DigitalOcean drills inventory before and after forced ambiguity and delete
  retries, showing zero source instances and exactly the intended snapshot.
  Hetzner live proof is also a dependency of THE-142. Mocks do not close either
  gate.
