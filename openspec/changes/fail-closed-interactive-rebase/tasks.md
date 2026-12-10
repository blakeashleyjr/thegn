# Tasks

## 1. Exact planning observations and range validation

- [ ] 1.1 Use typed bounded Git outcomes for target, parent, range, `HEAD`, and
      status observations; only verified parentlessness selects `--root`.
- [ ] 1.2 Validate the exact ordered range against the approved base and
      `HEAD`; reject missing, extra, duplicate, reordered, ambiguous, and merge
      commits.
- [ ] 1.3 Add `rebase_plan_observation_failures_refuse_launch` and
      `rebase_root_is_selected_only_for_verified_parentless_commit`. Inject
      spawn failure, nonzero exit, timeout, output limit, malformed output,
      missing/ambiguous target, shallow boundary, and true-root observations.
      Prove failures prevent launch and never select `--root` accidentally.
- [ ] 1.4 Add `rebase_plan_must_match_ordered_range_exactly` for omitted, extra,
      duplicate, reordered, and merge commits and mismatched base or `HEAD`.
      Prove the rewrite is refused before todo consumption.

## 2. Transaction and generation fence

- [ ] 2.1 Acquire one THE-372 mutation transaction before planning and retain it
      through staging, Git execution, classification, and cleanup.
- [ ] 2.2 Bind the plan to canonical repository/worktree identity and exact
      target, base, `HEAD`, index, and sequencer generations; revalidate before
      launch and report uncertain state if a post-launch generation changes.
- [ ] 2.3 Add `rebase_plan_holds_one_mutation_transaction` and
      `rebase_generation_change_refuses_or_reports_unknown`. Cover `HEAD`,
      index, sequencer progress, worktree replacement, a second Thegn process,
      and plain Git. Prove stale work is refused or explicitly reported as
      uncertain without dropping a commit or claiming completion.

## 3. Local stable prepared-todo consumption

- [ ] 3.1 Replace delayed pathname copy with a unique exclusive owner-only
      scratch object and fd/handle-safe sequence-editor handoff; bind approved
      bytes to a digest and clean up only the object created by this operation.
- [ ] 3.2 Add `rebase_editor_consumes_approved_scratch_bytes` and local
      scratch overwrite, link/reparse/path/parent-swap, short-write, ENOSPC,
      and owner-death fault tests. Prove Git consumes exactly the approved
      bytes or does not start, and cleanup cannot remove a replacement object.

## 4. Remote and provider handoff boundary

- [ ] 4.1 Implement the same exclusive, no-follow, generation-bound handoff for
      SSH/provider execution, or refuse before mutation when the transport
      cannot guarantee it.
- [ ] 4.2 Add `remote_rebase_handoff_is_pinned_or_refused` plus disconnect,
      timeout, remote path-swap, and provider capability fault tests. Prove no
      rewrite starts when byte identity cannot be guaranteed.

## 5. Lossless todo parsing and serialization

- [ ] 5.1 Preserve unknown commands, comments, whitespace, CRLF, non-UTF-8, and
      untouched bytes; refuse requested edits that cannot round-trip exactly.
- [ ] 5.2 Add `rebase_todo_edit_preserves_unrecognized_bytes` and
      `rebase_todo_edit_refuses_lossy_round_trip` for custom commands,
      comments, CRLF, and non-UTF-8 content.

## 6. Atomic live-todo compare-and-swap

- [ ] 6.1 Atomically compare and replace against exact bytes, file identity,
      and generation. Return a reload error when the live todo advanced.
- [ ] 6.2 Add `live_rebase_todo_cas_rejects_concurrent_change` and
      `live_rebase_todo_cas_rejects_link_swap`. Race `git rebase --edit-todo`,
      an external editor, path swaps, and failed writes. Prove the newer todo
      is never overwritten and failed publication leaves it intact.

## 7. Truthful classification and recovery

- [ ] 7.1 Represent rebase state as `NotRunning`, `Running(status)`, or
      `Unknown(error)`; propagate required marker and conflict-probe failures.
- [ ] 7.2 Include manual inspect/continue/skip/abort guidance for uncertain
      state without issuing recovery commands.
- [ ] 7.3 Add `rebase_classification_preserves_unknown_state` for successful
      completion, conflict, edit/break pause, continue, skip, abort,
      unreadable/missing-versus-absent markers, competing sequencers, failed
      conflict probes, and generation mismatch. Prove unknown is never Done or
      Paused.

## 8. Integration and evidence

- [ ] 8.1 Run the focused service and core regression suites in the approved
      verification environment and record platform coverage and remaining
      provider limitations.
- [ ] 8.2 Reconcile implementation and verification evidence with THE-368 and
      THE-372; leave unresolved platform acceptance cases explicit rather than
      weakening the contract.
