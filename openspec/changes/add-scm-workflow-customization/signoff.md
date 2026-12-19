# Shared signoff ledger — add-scm-workflow-customization (THE-2459)

Revision inspected: `66c84e53d2` (`v0.1.0-alpha.182`). Review method: source,
spec, help, and test-source inspection only. No test, build, fixture, muse, or
CI command was run in this lane. Test names below identify checked-in coverage;
they do not report passing results. The OpenSpec change remains active and is
not archived.

## Standing decision

The 17 October 2026 THE-133 decision is that driver-governed work requiring
execution defers. THE-226 owns any separately approved isolated execution.
Current code reflects that boundary: `configured_conflict_drivers` and
`resolve_conflict` in `crates/thegn-host/src/integrate.rs` identify governed
conflicts, and `custom_merge_driver_is_refused_and_never_runs` pins refusal and
non-execution. This ledger updates the change's design and merge-queue spec to
match that behavior; it does not authorize driver execution.

## Previously unchecked implementation tasks

| Task | Current evidence | Qualification |
| --- | --- | --- |
| 1.1 enums | `LandStrategy` and `StructuralDiff` in `crates/thegn-core/src/config.rs`; `config_enum_every_variant_roundtrips_canon_and_aliases` in `config_tests_coverage.rs` | Test source found; not run here. |
| 1.2 merge-queue keys | Config fields/defaults/overlay in `config.rs`; `config_tests.rs` and `config_tests_coverage.rs` | Test source found; not run here. |
| 1.3 git keys | `GitConfig` and `GitOverlay` in `config.rs`; env overlay coverage and `test/env-overlay-ratchet.txt` | Test source found; ratchet run pending below. |
| 1.4 workspace overlay | `Config::repo_git` in `config.rs`; precedence tests in `config_tests.rs` | Test source found; not run here. |
| 1.5 example and env docs | `config/config.toml.example`; overlay completeness coverage and env ratchet | Docs/source present; ratchet run pending below. |
| 2.1 land strategies | Strategy dispatch and replay in `crates/thegn-core/src/fold.rs`; plumbing in `crates/thegn-svc/src/git/plumbing.rs` | Implementation and tests are present; tests not run here. |
| 2.2 message template | Shared template rendering in `agent_task.rs`, fold rendering in `fold.rs`, validation in `config_validate.rs` | Implementation and tests are present; tests not run here. |
| 2.3 strategy tests | `fold.rs` contains strategy, ancestor, message, and conflict replay cases | Test source found; core 95% gate not run here. |
| 4.1 doctor posture | `source_control_report` / `source_control_json` in `crates/thegn-host/src/cmd/doctor.rs`; `source_control_posture_reports_without_panicking` and JSON posture tests | Implementation and test source present; output tests not run here. |
| 8.1 help | `docs/help/merge-queue.md`, `git-and-diffs.md`, and `panel.md`; structural toggle is the modal-local `t` key, not a global action id | Help text is present; the required ratchet script passed. |

The public structural-diff command is `thegn wt diff --structural`;
`thegn diff` remains a hidden legacy spelling in `crates/thegn-host/src/main.rs`.
The public config example and OpenSpec description now use the public spelling.
`land_message_template_renders_vars` in `crates/thegn-core/src/fold.rs` checks
that candidate commit subjects render in history order.

Tasks 3.1–3.4, 6.1–6.3, and 7.1–7.5 were already checked in `tasks.md`.
The signed-fold fixture now exists as
`integrate::tests::signed_fold_has_gpgsig_and_verifies_with_loopback_pinentry`:
it generates a disposable key in a fixture-local GPG home and checks both the
`gpgsig` header and `git verify-commit`. It has not been executed in this lane.
Snapshot GPG override coverage is
`snapshot_worktree_override_gpg_skips_signing_and_cannot_hang`.

## Driver and rerere qualification

- Task 5.1 remains open. The design records that the per-supported-version
  `merge-tree --write-tree` custom-driver fixture audit has not been run, so no
  runtime claim is made about whether Git invokes such drivers.
- Task 5.2 is now scoped to THE-133: batched conflict-attribute inspection and
  refusal without driver execution. The named regression test is
  `custom_merge_driver_is_refused_and_never_runs` in `integrate.rs`.
- Task 5.3 is implemented with a queue-private cache in
  `integrate_rerere.rs`; shared resolutions are imported read-only. Relevant
  tests include `private_rerere_replays_a_trained_resolution`,
  `fold_imports_a_shared_resolution_read_only`,
  `shared_resolution_replaces_a_deferred_private_preimage`, and
  `fold_merge_never_writes_the_shared_rr_cache`. Their execution remains
  unverified here.

The previously proposed driver-execution behavior is removed from the change
specification. It conflicts with THE-133 and would bypass the separately owned
THE-226 approval boundary.

## Remaining qualification gates

- 5.1: run the named Git fixture audit on supported Git versions, then record
  the observed result in the design and config docs.
- 9.1: verify `panel_git__branches` and re-record a muse snapshot only if a
  changed frame invalidates it; not run in this lane.
- 9.2: run `just ci` remotely, including strict OpenSpec validation; forbidden
  in this lane by its no-build/no-test instruction.
- Signing fixture: run
  `signed_fold_has_gpgsig_and_verifies_with_loopback_pinentry` on a host with
  GPG. Its fixture-local identity is disposable. No result is claimed here.
- Listed Rust tests and help/config ratchets: source was inspected, but results
  require the central test lane.

Do not archive until the remaining fixture and final-gate results are recorded.
