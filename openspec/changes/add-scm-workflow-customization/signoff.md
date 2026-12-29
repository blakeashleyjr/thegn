# Shared signoff ledger — add-scm-workflow-customization (THE-2459)

Revision reviewed: `412bd66f5e` (`docs(openspec): qualify SCM workflow customization`).
This fix pass is documentation and delivery bookkeeping only. No Rust source,
Cargo manifest, or test code changed. Source, spec, help, and test-source
inspection was performed; no Rust tests, builds, fixture runs, muse capture, or
CI command ran. The change remains active and must not be archived.

## Standing decisions and implementation history

The 17 October 2026 THE-133 decision is that driver-governed work requiring
execution defers. THE-226 owns any separately approved isolated execution.
`configured_conflict_drivers` and `resolve_conflict` in
`crates/thegn-host/src/integrate.rs`, plus
`custom_merge_driver_is_refused_and_never_runs`, identify and refuse governed
conflicts without executing the driver. The unresolved `merge-tree
--write-tree` fixture audit does not change that refusal boundary.

THE-133/134/136/137 are closed implementation slices and remain historical
evidence in this ledger. THE-2459 owns shared qualification; delivery inventory
ownership now points to THE-2459.

## Evidence ledger

| Area                                           | Source evidence                                                                                                                                                                                                                                                                                    | Qualification status                                                                                                                                                                                                                                                                                                                                                                                                 |
| ---------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Config enums and keys (1.1–1.3)                | `LandStrategy`, `StructuralDiff`, `MergeQueueConfig`, `GitConfig`, and defaults in `crates/thegn-core/src/config.rs`; enum tests in `config_tests_coverage.rs`                                                                                                                                     | Source inspected; Rust tests pending.                                                                                                                                                                                                                                                                                                                                                                                |
| Trusted project overlay (1.4)                  | `Config::repo_git` in `config.rs`; `repo_git_applies_the_workspace_git_overlay_for_that_repo_only` and trusted-overlay selection tests in `config_tests.rs`                                                                                                                                        | Canonical scoped spelling is `[project.<slug>.git]`; `workspace` is a serde alias (`config.rs:5981`). Precedence and refusal tests are source-inspected, not run.                                                                                                                                                                                                                                                    |
| Env overlay (1.5)                              | `structural_diff` has an env knob; `test/env-overlay-ratchet.txt:222,327–339` pins other new workflow keys                                                                                                                                                                                         | Completeness ratchet and associated Rust coverage remain pending.                                                                                                                                                                                                                                                                                                                                                    |
| Landing policy and candidate history (2.1–2.3) | Strategy implementations in `crates/thegn-core/src/fold.rs`; real Git fixtures `squash_strategy_lands_one_single_parent_commit` and `rebase_strategy_replays_commits_linearly_preserving_author` in `crates/thegn-host/src/integrate.rs`; mocked `land_message_template_renders_vars` in `fold.rs` | Source inspected, results pending. `fold.rs` creates merge/squash commits; the ancestor no-op is in host integration (`integrate.rs:2592,3250`). `attempt_land_is_uptodate_for_an_already_merged_branch` checks only the default strategy. Follow-up: host fixture coverage for ancestor no-op under each strategy.                                                                                                  |
| Signed fold (3.4)                              | `signed_fold_has_gpgsig_and_verifies_with_loopback_pinentry` generates a disposable fixture-local identity and asserts `gpgsig` plus `git verify-commit` (`integrate.rs:4642`)                                                                                                                     | Not verified. It returns early when GPG is absent and can also return through `history_supported_or_refused` on Windows (`integrate.rs:3710–3756`). Follow-up: in the permitted qualification lane, use a host with GPG and supported Git history fixture conditions, confirm the assertions were reached, and record the result.                                                                                    |
| Doctor posture (4.1)                           | `source_control_report` and `source_control_json` in `cmd/doctor.rs`; `source_control_posture_reports_without_panicking` at `doctor.rs:11796`                                                                                                                                                      | Requirement is not fully covered. The implementation probes configured `merge.<name>.driver` definitions and current-repository jj colocation; it does not sample `.gitattributes` or enumerate every workspace. The test checks JSON shape and invokes the human report without asserting text output. Follow-up: resolve those scope mismatches and add a scoped text and JSON posture assertion. Results pending. |
| Driver refusal and rerere (5.1–5.3)            | `custom_merge_driver_is_refused_and_never_runs`; `private_rerere_replays_a_trained_resolution`; `fold_imports_a_shared_resolution_read_only`; `shared_resolution_replaces_a_deferred_private_preimage`; `gc_continues_after_oldest_removal_failure_and_ignores_stray_files`                        | Source inspected, all executions pending. Shared imports remain read-only and private training can replay across drains. No existing fixture was found that proves a rerere-resolved fold passes its gate before landing. Follow-up: add and qualify that fixture, and run the named cache-maintenance fixture. Task 5.1's supported-Git-version custom-driver audit is still open.                                  |
| Structural view and CLI (7.2–7.4)              | `cmd/diff.rs:39` forces `Difft` for `--structural`; `structural_diff::run_cli` returns an error on resolved-tool failure (`structural_diff.rs:149`)                                                                                                                                                | Documentation now distinguishes setting, explicit CLI flag, modal fallback, unresolved CLI fallback, and resolved CLI error. Managed acquisition remains unavailable until THE-182 provides a reviewed release pin; override path and PATH remain usable. Managed-acquisition qualification remains a named follow-up if it is still an acceptance.                                                                  |
| Structural docs and env (7.3–8.1)              | `docs/help/git-and-diffs.md`; `test/env-overlay-ratchet.txt`                                                                                                                                                                                                                                       | The modal toggle is local `t`; no global action id exists. The structural key has an env knob, while other workflow keys are pinned in the ratchet. Rust help/prose/config completeness results remain pending.                                                                                                                                                                                                      |

## Ratchet result for this pass

On the worktree based at revision `412bd66f5e`, the requested lane lint script
was extracted from `justfile` and run exactly as specified after this fix
pass. It printed `ratchets-done` and no `ERROR` lines. This result covers that
shell script only; it is not evidence
that the Rust help/prose or config/env completeness ratchets passed.

`python3 scripts/delivery_state.py validate` was also run after correcting the
ownership map. It still fails on repository-wide issues outside this change:
three active changes absent from the index, archive reconciliation deadlines,
and a plugin snapshot mismatch. It reports no remaining ownership error for
this change.

Still pending in the permitted qualification lane are `action_docs_ratchet`,
`claimed_actions_are_mentioned_in_the_page_body`, and
`every_shallow_key_has_an_env_knob_or_is_pinned`, along with the Rust test and
fixture results above. Do not widen allowlists to satisfy them.

## Remaining final gates

- Task 5.1: run the named custom-driver audit on supported Git versions and
  record the observed result in the design and config docs.
- Task 9.1: verify `panel_git__branches` and capture a new muse snapshot only
  if the rendered frame changed.
- Task 9.2: run the permitted full qualification gate, including strict
  OpenSpec validation; record actual output and revision.
- Keep the change active until named fixtures, scoped posture checks, required
  ratchets, and final gates have actual results.
