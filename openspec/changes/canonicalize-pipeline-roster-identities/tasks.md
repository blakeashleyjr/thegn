# Tasks

- [ ] **1. Define canonical tracker issue identity and resolver.** Add the
  typed provider/account/key identity and provider-owned alias resolution
  contract. Wire CLI, HTTP/gRPC, MCP, and plugin mutation entry points through
  the shared resolver before they call roster admission. Keep original input
  only as display/audit metadata.
  - Acceptance tests: `issue_identity_aliases_are_equal` proves prefixed,
    unprefixed, case, and provider-supported alias spellings resolve to one
    identity; `issue_identity_keeps_providers_and_accounts_distinct` proves
    equal visible keys from distinct providers/accounts remain distinct;
    `roster_mutation_surfaces_share_issue_resolution` covers each exposed
    mutation surface.

- [ ] **2. Bind roster rows to durable registered worktree identities.** Add
  the typed registration id and ledger lookup for current paths and validated
  aliases. Define move and re-registration continuity rules and pass the
  resolved identity plus registration generation into roster writes.
  - Acceptance tests: `registered_worktree_path_aliases_resolve_to_one_id`
    covers relative/redundant/symlink and platform-specific case/separator
    aliases; `moved_registration_keeps_identity` proves a location update
    retains its id; `ambiguous_reregistration_does_not_merge` proves path
    coincidence cannot transfer authority.

- [ ] **3. Migrate legacy roster identities with explicit ambiguity state.**
  Add an idempotent schema migration that maps only uniquely resolvable issue
  and worktree identities, preserves row/session/status/fence data and
  artifact paths, and quarantines or compatibility-marks unresolved,
  vanished, remote-unregistered, and colliding rows. Provide an auditable
  report and an operator resolution path before a row returns to authority.
  - Acceptance tests: `legacy_identity_migration_preserves_unambiguous_rows`
    verifies canonical mapping and data preservation;
    `legacy_identity_migration_reports_collisions` verifies no silent merge;
    `legacy_identity_migration_is_idempotent` verifies repeated startup does
    not alter the result.

- [ ] **4. Use canonical identities in atomic admission and authority.** Make
  duplicate checks, concurrency limits, chunk-scope sibling selection,
  leases, and worker authority consume the admitted typed ids inside the same
  transaction as row insertion. Refuse unresolved compatibility rows as
  authority or admission inputs.
  - Acceptance tests: `issue_and_worktree_aliases_cannot_duplicate_admission`
    proves aliases cannot create overlapping workers;
    `canonical_sibling_selection_rejects_scope_collision` proves aliases do
    not hide a conflicting chunk sibling;
    `unresolved_legacy_identity_fails_closed` proves compatibility rows grant
    no worker authority.

- [ ] **5. Derive artifact locations from the canonical issue identity.**
  Replace independent provider-prefix stripping with a deterministic,
  collision-free encoding of the complete canonical provider/account/key.
  Keep existing recorded artifact paths valid and ensure new rows use the
  canonical path derivation.
  - Acceptance tests: `artifact_directories_separate_provider_identities`
    proves distinct accepted identities cannot collide;
    `artifact_path_uses_admitted_issue_identity` proves path derivation uses
    the identity admitted for the row; `legacy_artifact_paths_remain_readable`
    proves migration does not move or invalidate existing artifacts.

- [ ] **6. Convert roster consumers, filters, and exit attribution.** Use
  canonical ids for sidebar lanes, badges, attention, automation enrichment,
  dispatch-for-worktree lookups, and API filters. Preserve exact row/session
  exit attribution; make identity-less legacy lookup succeed only for one
  unambiguous row and report otherwise.
  - Acceptance tests: `pipeline_consumers_group_and_lookup_by_canonical_ids`
    covers lane grouping, badges, attention, automation, and worktree lookup;
    `api_filters_match_registered_worktree_identity` covers query surfaces;
    `exit_attribution_uses_exact_session_row` proves aliases cannot redirect
    an exit; `ambiguous_legacy_exit_changes_no_row` proves fail-closed
    attribution.

- [ ] **7. Verify cross-surface alias behavior and migration evidence.** Add
  end-to-end fixtures shared by CLI, HTTP/gRPC, MCP, and plugin pathways,
  including local aliases, remote/vanished registrations, and distinct
  providers. Record platform-specific alias behavior and unresolved external
  dependencies in the issue handoff.
  - Acceptance tests: `pipeline_identity_alias_matrix_across_surfaces` proves
    equivalent aliases converge through all supported surfaces;
    `pipeline_identity_remote_and_vanished_cases_are_auditable` proves absent
    local filesystem state cannot create a new identity or merge rows.
