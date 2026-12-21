# Tasks — canonical diagnostic and hook evidence

Each numbered implementation slice is independently mergeable, stays within a
few hundred changed lines, and adds its acceptance tests in the same slice.
Slices 1–8 are ordered by dependency. Do not combine adjacent slices merely to
reduce review count.

## Baseline protections already delivered on main

The following narrower protections and regressions are already in the reviewed
history at `06688a48d7`; do not reimplement them as part of the remaining
slices:

- [x] Full native-path log tags with bounded display labels and
      `wt_slug_binds_complete_path_with_bounded_display_label`.
- [x] Existing symlink aliases resolve to the same path tag with
      `wt_slug_resolves_existing_symlink_aliases`.
- [x] Deep worktree strings produce a bounded hook directory component with
      `hook_log_directory_component_is_bounded_for_deep_worktree_strings`.
- [x] Initial hook reservations retry an exclusive-create collision; covered
      by `hook_log_allocation_retries_files_created_by_another_process`.
- [x] Directory-relative pruning skips a slug replaced with a symlink; covered
      by `prune_logs_does_not_follow_a_slug_swapped_for_a_symlink`.

These are delivered implementation-and-regression pairs, not completion of the
canonical identity, three-mode projection, run-manifest, pinned-finalization,
or concurrent-retention acceptance criteria below. The local commits
`ba2f1d65ba` and `bf2f81c337` are outside the reviewed history and are not
counted here.

## 1. Typed evidence scope and versioned codec

- [ ] Add the process-global, repository, exact-worktree-generation, and
      unknown/legacy scope types with a diagnostic-envelope version distinct
      from the identity digest version.
- [ ] Add bounded label handling and full-width ID serialization; labels never
      participate in equality or parsing.
- [ ] Add codec tests for all variants, malformed metadata, unsupported
      versions, and legacy rows mapping to unknown.
- [ ] Name the focused tests `evidence_scope_codec_round_trips_full_identity`,
      `evidence_scope_codec_marks_legacy_unknown`, and
      `evidence_scope_codec_rejects_unsupported_version`.
- [ ] Acceptance: round-trip preserves every identity byte and generation;
      legacy evidence cannot be classified as current scope.

## 2. Canonical worktree resolver and attribution seam

- [ ] Resolve repository ID, worktree ID, and generation from registered Git
      inspection and THE-516 identity primitives. Add only the minimal typed
      accessor/constructor missing for supported detached or attached states.
- [ ] Replace string/path identity at the log attribution seam with an
      immutable typed scope prepared off the compositor path.
- [ ] Cover two repos with the same basename, path and symlink aliases,
      punctuation/case/Unicode, invalid native bytes, replaced generations,
      unsupported identity, and synthetic digest/display collisions.
- [ ] Add `worktree_evidence_identity_resolves_path_aliases`,
      `worktree_evidence_identity_separates_repository_and_generation`, and
      `worktree_evidence_identity_fails_closed_for_unresolved_paths`.
- [ ] Acceptance: aliases resolve to the same canonical scope; different repo
      or generation values never compare equal; unresolved values are unknown.

## 3. Versioned text/JSON log and ring propagation

- [ ] Write the typed envelope into text metadata and structured JSON fields;
      preserve the user message body without identity-token stripping.
- [ ] Carry typed scope through crash-ring capture and its snapshot/format path.
- [ ] Update parsers and crash evidence consumers to preserve version, IDs,
      generation, and unknown classification.
- [ ] Add `log_text_json_and_ring_round_trip_evidence_scope` and
      `identity_like_message_text_is_preserved`.
- [ ] Acceptance: text, JSON, and ring tests round-trip all identity fields;
      malformed/legacy records stay visibly unknown and message text containing
      `wt=`, `run=`, or similar text is not reinterpreted.

## 4. Pure three-mode Logs projection

- [ ] Replace binary/path-tag filtering with explicit this-worktree, this-repo,
      and all scope modes over the typed envelope.
- [ ] Define fail-closed active-identity behavior and visible classification
      for process-global and unknown/legacy rows.
- [ ] Add pure projection tests for every scope kind, same-label collisions,
      generations, repo-wide rows, and unknown rows.
- [ ] Add `logs_projection_separates_worktree_repo_and_all_modes` and
      `logs_projection_fails_closed_without_active_identity`.
- [ ] Acceptance: no row from worktree B enters worktree A's projection;
      repo mode includes only its repository plus global rows; all mode includes
      every row with its truthful classification.

## 5. Unified Logs UI surfaces and provenance

- [ ] Route row rendering, counts, error counts, cursor/drilldown, copy, and
      export through one projection result.
- [ ] Render bounded labels plus scope category; include full canonical IDs or
      explicit unknown/legacy classification in copied/exported rows.
- [ ] Add focused host panel tests for all three labels and actions, including
      errors and same-display-label worktrees.
- [ ] Add `logs_render_copy_export_counts_and_drilldown_share_projection`.
- [ ] Acceptance: every UI surface selects the same rows and copied/exported
      evidence cannot masquerade as current worktree output.

## 6. Hook manifest binds one unique run to canonical scope

- [ ] Add the versioned hook manifest with random run ID, event, canonical
      scope, start/end times, final outcome, exit status, elapsed time, and
      output truncation/redaction markers.
- [ ] Make legacy hook files parse as unknown/legacy and ineligible for
      provenance gates; keep hook execution outcome independent from persistence
      errors.
- [ ] Add manifest, legacy, spawn-failure, and output-bound tests.
- [ ] Add `hook_manifest_binds_run_event_scope_times_and_outcome`,
      `legacy_hook_artifact_is_ambiguous`, and
      `hook_run_id_entropy_failure_is_a_persistence_error`.
- [ ] Prove random-source failure is surfaced as a persistence error and never
      falls back to a predictable run identifier.
- [ ] Acceptance: every newly finalized artifact has one parseable, complete
      run manifest; failures to resolve identity or persist are surfaced without
      assigning a guessed worktree.

## 7. Exclusive pinned-directory allocation and atomic finalization

- [ ] Allocate fixed-bound run-ID filenames with exclusive creation under an
      owner-only opened directory; remove numeric max-index identity allocation.
- [ ] Keep reservation, output write, finalization, and reads relative to held
      no-follow directory handles; incomplete artifacts are not accepted as
      completed evidence.
- [ ] Add a real two-child-process same-event concurrency test, deep/overlong
      path test, symlink substitution test, permission test, and synthetic
      filename-collision test.
- [ ] Add `hook_log_two_processes_create_separate_complete_artifacts` and
      `hook_artifact_paths_are_bounded_and_no_follow`.
- [ ] Acceptance: concurrent processes create separate complete artifacts with
      no overwrite/interleaving; unsafe or unsupported filesystem operations
      return a surfaced typed persistence error.

## 8. Pinned retention and compatibility proof

- [ ] Apply count, age, per-file, and aggregate-byte bounds to new and legacy
      artifacts using pinned no-follow directory operations.
- [ ] Protect active reservations and test concurrent prune/allocation,
      symlink/hard-link entries, malformed names, and legacy ambiguity.
- [ ] Add `hook_retention_enforces_count_age_and_byte_caps` and
      `hook_prune_skips_active_and_unsafe_entries`.
- [ ] Acceptance: retained files stay within configured hard bounds and
      pruning cannot follow or remove an out-of-directory target.

## 9. Integration and gates

- [ ] Verify support-bundle export retains typed provenance and redaction; add
      an integration test that parses an exported scoped row and hook manifest.
- [ ] Add `diagnostics_bundle_preserves_scope_and_hook_manifest`.
- [ ] Verify no Git/filesystem identity resolution or hook/log persistence runs
      on the compositor path; add or update a static/event-loop regression check
      where the existing test seam supports it.
- [ ] Run focused core/host tests, merge gates, and lint ratchets in the
      implementation lane. Record platform limitations and remaining THE-119
      collector dependency in its handoff.
- [ ] Acceptance: all in-repository evidence surfaces preserve exact identity;
      the external Muse collector is explicitly marked outstanding until its
      separate delivery proves it copies retained files before cleanup.
