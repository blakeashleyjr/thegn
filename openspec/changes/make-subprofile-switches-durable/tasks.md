# Tasks — durable subprofile storage and transactional switching

Implementation is split into independently mergeable slices. Keep each slice
to a few hundred lines of production code and focused tests; if a platform
adapter exceeds that size, split by platform while preserving the same
fail-closed interface. Do not begin storage-opening work until THE-444 supplies
the canonical profile-root capability.

## 0. Prerequisite: canonical profile root (THE-444)

- [ ] 0.1 Land THE-444's canonical profile identity and verified storage-root
      capability. Record the API and platform guarantees consumed by this
      change before starting Slice 1.
- **Acceptance tests:** THE-444's profile-root tests prove two profiles resolve
  to disjoint roots, aliases cannot select another profile, and invalid or
  replaced roots fail closed. This change remains blocked at storage work until
  those tests pass.

## 1. Secure storage capability and no-follow open

- [ ] 1.1 Add a narrow subprofile storage capability that accepts the verified
      profile root and opaque child IDs, walks/opens without following links,
      checks owner and type/mode, and pins the database object before SQLite
      access. Do not change switch semantics in this slice.
- [ ] 1.2 Add per-platform adapters or explicit unsupported-platform errors;
      document any SQLite handle limitation rather than falling back to a
      check-then-open path.
- **Acceptance tests:** `secure_root_rejects_symlink_ancestor_and_leaf`,
  `secure_root_rejects_replaced_ancestor_and_database`,
  `secure_root_rejects_wrong_owner_type_and_mode`, and
  `secure_root_keeps_two_profiles_and_subsystems_disjoint` exercise the
  supported platform primitives. Include a deterministic race/barrier test
  between resolution and open. Unsupported platforms assert an explicit
  refusal.

## 2. Owner manifest and generation identity

- [ ] 2.1 Define and validate the versioned manifest binding canonical profile,
      subsystem, subprofile, schema, generation, database object, and lifecycle
      state. Write it through the secure storage capability.
- [ ] 2.2 Serialize concurrent first claims for one identity and reject a
      mismatched, corrupt, missing-required, or unsupported-version manifest.
      Preserve existing NFC identity and name-validation behavior.
- **Acceptance tests:** `manifest_binds_all_canonical_owners_and_generation`,
  `manifest_rejects_profile_subsystem_schema_or_object_mismatch`,
  `concurrent_claim_creates_one_owner`, and
  `identity_matrix_covers_aliases_profiles_subsystems_unicode_empty_and_limits`
  cover collision cases, including separators, punctuation/case, Unicode
  normalization, empty/overlong names, two profiles, two subsystems, and
  legacy filename aliases.

## 3. Durable switch intent, commit, and restart reconciliation

- [ ] 3.1 Add a versioned transition journal with old/prospective generation,
      exact owned resource IDs, and one durable commit decision. Serialize
      concurrent switchers and make intent/commit writes crash-recoverable.
- [ ] 3.2 Reconcile journal and manifests at startup: pre-commit records restore
      the old binding; committed records restore the new binding and preserve
      old draining ownership. Corrupt or contradictory state fails closed.
- **Acceptance tests:** `switch_recovery_before_commit_keeps_old_generation`,
  `switch_recovery_after_commit_restores_new_and_old_ownership`,
  `concurrent_switchers_have_one_commit_order`, and crash-injection tests at
  every intent/commit durability boundary prove there is no ambiguous active
  generation.

## 4. Typed transition, truthful status, and idempotent drain

- [ ] 4.1 Replace the in-memory-only transition result with a typed result that
      carries exact generation and resource ownership on preparation failure,
      commit, and partial cleanup. Preserve the current prepare-before-commit
      property.
- [ ] 4.2 Add persisted `preparing`, `active`, `draining`, and `failed` status;
      make teardown idempotent and generation-specific. Keep old DB and pane
      IDs owned until cleanup succeeds.
- **Acceptance tests:** barriers at prepare, commit, cancel, join, pane reap,
  and close prove pre-commit failure leaves the old binding wholly active and
  post-commit cleanup failure reports the new active generation plus exact old
  ownership. `status_never_names_closed_storage_active` and
  `teardown_retries_only_its_generation` verify status and idempotency.

## 5. Fence generation-bound work

- [ ] 5.1 Introduce an immutable generation capability for pane/task admission
      and checked storage operations. Reject stale admissions and writes after
      fencing; allow only recorded cleanup on a draining generation.
- [ ] 5.2 Bind pane events, background results, credentials, attachments, and
      caches to the capability through shared subsystem interfaces. Keep
      blocking I/O off the host event loop and add no polling.
- **Acceptance tests:** `pane_exit_is_owned_by_exactly_one_generation`,
  `background_result_is_rejected_after_switch`,
  `storage_write_is_rejected_after_fence`, and
  `credential_attachment_and_cache_access_require_generation` exercise each
  boundary immediately before and after commit. Race barriers prove one
  generation accepts each event or mutation.

## 6. Safe legacy claim and migration

- [ ] 6.1 Add an explicit legacy claim record bound to the canonical owner;
      retain fail-closed refusal when there is no unique claim. Never infer the
      claimant from a slug or display name.
- [ ] 6.2 Migrate under the identity lock using the secure-open and manifest
      APIs. Keep the source intact until the destination generation and
      migration commit are durable; resume or refuse safely after interruption.
- **Acceptance tests:** `legacy_alias_collision_refuses_claim`,
  `legacy_unique_claim_migrates_without_source_loss`,
  `legacy_migration_recovers_at_each_crash_boundary`, and
  `legacy_claim_cannot_cross_profile_or_subsystem` prove collision refusal,
  no cross-binding, and recoverability.

## 7. Consumer adoption and bypass prevention

- [ ] 7.1 Make the subprofile consumer interface require the canonical storage
      capability, generation-bound operations, and typed transition/drain
      results. Keep the stub as a contract test, not an alternate storage path.
- [ ] 7.2 When Comms exists, route its databases, credentials, attachments,
      periodic workers, pane events, and caches through this interface. Do not
      ship Comms subprofile switching against the legacy stub contract.
- **Acceptance tests:** `subprofile_consumer_cannot_open_unowned_database` and
  `comms_uses_only_canonical_generation_boundary` (when Comms is present)
  prove there is no consumer path around identity or transition enforcement.
  Until Comms exists, the latter is an explicit integration dependency, not a
  fabricated stub test.

## 8. Validate and document

- [ ] 8.1 Run focused filesystem, journal crash-recovery, transition, and
      generation-fencing tests on each supported platform, plus the repository
      merge gates.
- [ ] 8.2 Update user-facing help only if a recovery or operator-resolution
      action becomes user visible; document platform dependencies and safe
      repair steps.
- **Acceptance tests:** all platform-specific filesystem and crash-recovery
  acceptance suites pass on each supported OS; repository merge gates pass.
  Any new user-visible recovery instruction has a help-page coverage check;
  otherwise no help surface or help ratchet changes.
