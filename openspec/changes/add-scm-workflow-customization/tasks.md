# Tasks — SCM workflow customization

Testing ground rules for the whole change (from repo memory, they bite):
every git fixture passes `-c commit.gpgsign=false` (a global `gpgsign=true`
otherwise hangs tests at a pinentry) — **and** the signing feature itself must
additionally be verified with signing ON via a loopback-pinentry throwaway key
in the smoke/e2e tier, or the feature ships tested only in its disabled state.
Run tests with `cargo nextest run -p <crate> <filter>`, never bare
`cargo test`; keep full-workspace gates for the end.

## 1. Config (thegn-core)

- [x] 1.1 `config_enum!` `LandStrategy` (`merge`/`squash`/`rebase|linear`) and
      `StructuralDiff` (`off`/`auto`/`difft`); round-trip tests extend the
      existing config-enum table.
- [x] 1.2 New `[merge_queue]` keys: `land_strategy`, `land_message` (template),
      `sign_commits`, `rerere` — added to `MergeQueueConfig`, its `Default`,
      and `MergeQueueOverlay` (exhaustive destructure keeps the compiler
      honest).
- [x] 1.3 New `[git]` keys: `structural_diff`, `auto_fetch_colocated`
      (default false).
- [x] 1.4 `GitOverlay` + `[project.<slug>.git]` and `Config::repo_git(root)`,
      mirroring `repo_merge_queue`; `workspace` is a serde alias. Unit tests
      cover precedence.
- [x] 1.5 Document every key in `config/config.toml.example`, including the
      `[[tools]] diff`-seed interaction note. The structural-diff key has an
      env knob; other new workflow keys are pinned in
      `test/env-overlay-ratchet.txt` rather than each having a knob.

## 2. Land strategy (thegn-core fold + thegn-svc plumbing)

- [x] 2.1 `fold::fold` takes a strategy; squash = single-parent `commit_tree`;
      rebase = per-commit `merge-tree --merge-base` replay via a new
      `PlumbingOps` method; conflicts under any strategy defer identically.
- [x] 2.2 `land_message` template rendered by the `agent_task` brace-var
      engine (`{branch}`, `{target}`, `{subjects}`); validated in
      `config_validate` beside the queue prompts.
- [ ] 2.3 Core tests cover strategy selection and replay-stops-on-conflict;
      `fold.rs` creates merge/squash commits. The already-merged ancestor skip
      is in host integration (`integrate.rs`), and
      `attempt_land_is_uptodate_for_an_already_merged_branch` covers only the
      default strategy. Follow-up: add host fixture coverage for ancestor
      no-op under each landing strategy. Candidate-history evidence includes
      `squash_strategy_lands_one_single_parent_commit` and
      `rebase_strategy_replays_commits_linearly_preserving_author` in addition
      to `land_message_template_renders_vars`; all are source-inspected, with
      execution pending.

## 3. Signing (thegn-svc / thegn-host)

- [x] 3.1 `snapshot_worktree` gains `gpg_args(override_gpg)` (bug fix,
      independent of the new keys).
- [x] 3.2 `commit_tree` grows a `sign: bool` (⇒ `-S`) wired from
      `[merge_queue] sign_commits`; its dedicated background runner writes and
      closes the message pipe, removes terminal/askpass/display prompt
      surfaces, kills/reaps Git on its commit-only deadline, and kills the
      isolated process group on Unix. Bounded regular-file output capture never
      waits for pipe handles retained by a forked signer/hook descendant.
- [x] 3.3 Signing failure classifies as infrastructure error in
      `attempt_land` — drain stops with reason, branch never blamed, agent
      never woken; table-test the classification.
- [ ] 3.4 The loopback-pinentry GPG fixture asserts a signed fold has a
      `gpgsig` header and passes `git verify-commit`, but qualification is
      pending until those assertions run. It can return early when GPG is
      absent or when `history_supported_or_refused` declines on Windows.
      Follow-up: execute in the permitted qualification lane on a host with
      GPG and supported Git history fixtures, and record that the assertions
      were reached. Disabled-signing fixtures stay the default elsewhere.

## 4. doctor posture (thegn-host)

- [ ] 4.1 Workflow posture section: git version vs the `merge-tree
--write-tree` floor (≥ 2.38), jj colocation per workspace, declared
      `merge.<name>.driver` definitions, signing readiness (only probed when
      `sign_commits` on); current repo only. This differs from the accepted
      scope, which requires a `.gitattributes` `check-attr` sample and jj
      colocation for every workspace. `source_control_posture_reports_without_panicking`
      checks JSON shape and invokes the human report without asserting its
      output. Follow-up: reconcile the probe scope and add scoped human-text
      and JSON posture assertions; runtime results pending.

## 5. Merge drivers + rerere (thegn-host integrate)

- [ ] 5.1 Fixture-audit: does `merge-tree --write-tree` run a custom
      `merge=` driver on supported git versions? Record the answer in this
      change's design and the config docs. Execution evidence remains pending.
- [x] 5.2 Under the 17 October 2026 THE-133 decision, batch `check-attr merge`
      off-loop and defer driver-governed conflicts without executing the
      driver. Isolated execution belongs to THE-226. Regression coverage:
      `custom_merge_driver_is_refused_and_never_runs`.
- [x] 5.3 `[merge_queue] rerere` uses a queue-private cache, imports shared
      resolutions read-only, replays private training across drains, and gates
      a resolved fold. Fixtures include `private_rerere_replays_a_trained_resolution`,
      `fold_imports_a_shared_resolution_read_only`, and
      `shared_resolution_replaces_a_deferred_private_preimage`. Follow-up:
      add and qualify a fixture proving a rerere-resolved fold passes its gate
      before landing (no such fixture was found in the current tests), and run
      `gc_continues_after_oldest_removal_failure_and_ignores_stray_files`;
      results pending.

## 6. jj coexistence (thegn-host)

- [x] 6.1 `.jj/` detection cached alongside the glyph scan (no subprocess);
      sidebar badge glyph via `caps::active_glyphs()` + a
      `[ui] sidebar_show_*` toggle.
      Evidence: `jj::is_colocated` runs on the hydration thread's glyph scan
      (`hydrate.rs::collect_sidebar_status`); `glyph_refresh.rs` memoizes the
      bit per repo root for loop-side seeding. The marker uses
      `caps::active_glyphs().jj` and `[ui] sidebar_show_jj` (`config_ui.rs`);
      `sidebar_view::tests::jj_marker_is_caps_routed_and_toggleable` pins it.
- [x] 6.2 Staging/commit surfaces show a colocated-repo notice; detached HEAD
      in a colocated repo renders as the working copy, not an error state.
- [x] 6.3 `auto_fetch` skips colocated repos unless `auto_fetch_colocated`;
      unit-test the skip decision as pure logic.
- [x] 6.4 doctor line (folds into 4.1).

## 7. Structural diff (thegn-core + thegn-host)

- [x] 7.1 Pure SGR-subset → styled-cell-run parser in `thegn-core` (new
      module; substrate-free; fixture-driven tests from recorded difft
      output; unknown escapes stripped). 95% gate applies.
      Evidence: `thegn_core::ansi_cells` (`crates/thegn-core/src/ansi_cells.rs`
      and its tests).
- [x] 7.2 `difft` is registered as a resolvable tool in host `known()`; Probe
      in doctor. It resolves from `[managed_tools.difft] path` then PATH.
      Managed acquisition is unavailable until the reviewed release pin is
      supplied; THE-182 owns that restriction. Follow-up: add a reviewed pin
      and qualify managed acquisition if that remains an acceptance.
- [x] 7.3 DiffView modal structural route: off-loop subprocess with width /
      `--color always` / `--background` from theme / byte+graph limits /
      timeout; fallback to internal unified with a notice on tool failure.
      Toggle is the modal-local `t` key, with no global action id.
- [x] 7.4 `thegn wt diff --structural` (flag on the public verb; catalog row
      unchanged).
      Evidence: `cmd/diff.rs` `--structural` flag.
- [x] 7.5 Guard test: stageable-diff call sites still pin `SANITIZED_DIFF`
      (`--no-ext-diff`) regardless of `structural_diff`.

## 8. Help + docs

- [x] 8.1 `docs/help/` page updates describe the new keys' behaviour and the
      modal-local `t` structural toggle (there is no global action id); help
      and prose ratchets cover the pages. Keybindings/config reference pages
      regenerate, never hand-edited.

## 9. Validation (once, at the end — not per-edit)

- [ ] 9.1 Re-record any muse snapshot a changed frame invalidates (expected:
      none — no default-config frame changes; verify `panel_git__branches`).
- [ ] 9.2 Run `just ci` (includes `openspec validate --all --strict`).
      Qualification lane follow-up: run the Rust help/prose and config/env
      completeness ratchets, including `action_docs_ratchet`,
      `claimed_actions_are_mentioned_in_the_page_body`, and
      `every_shallow_key_has_an_env_knob_or_is_pinned`.
