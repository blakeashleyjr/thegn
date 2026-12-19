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
- [x] 1.4 `GitOverlay` + `[workspace.<slug>.git]` and `Config::repo_git(root)`,
      mirroring `repo_merge_queue`; unit tests for precedence.
- [x] 1.5 Document every key in `config/config.toml.example`, including the
      `[[tools]] diff`-seed interaction note; `THEGN_*` env overrides via the
      existing `env_overlay` completeness test.

## 2. Land strategy (thegn-core fold + thegn-svc plumbing)

- [x] 2.1 `fold::fold` takes a strategy; squash = single-parent `commit_tree`;
      rebase = per-commit `merge-tree --merge-base` replay via a new
      `PlumbingOps` method; conflicts under any strategy defer identically.
- [x] 2.2 `land_message` template rendered by the `agent_task` brace-var
      engine (`{branch}`, `{target}`, `{subjects}`); validated in
      `config_validate` beside the queue prompts.
- [x] 2.3 Pure unit tests in core (95% gate): strategy selection, ancestor
      no-op per strategy, replay-stops-on-conflict; svc plumbing covered by
      fixture repos in svc tests.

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
- [x] 3.4 A real loopback-pinentry GPG fixture proves a signed fold has a
      `gpgsig` header and passes `git verify-commit`; it skips only when the
      `gpg` executable is absent. Disabled-signing fixtures stay the default
      everywhere else.

## 4. doctor posture (thegn-host)

- [x] 4.1 Workflow posture section: git version vs the `merge-tree
--write-tree` floor (≥ 2.38), jj colocation per workspace, declared
      custom merge drivers (`check-attr` sample), signing readiness (only
      probed when `sign_commits` on); `--json` parity.

## 5. Merge drivers + rerere (thegn-host integrate)

- [ ] 5.1 Fixture-audit: does `merge-tree --write-tree` run a custom
      `merge=` driver on supported git versions? Record the answer in this
      change's design and the config docs. Execution evidence remains pending.
- [x] 5.2 Under the 17 October 2026 THE-133 decision, batch `check-attr merge`
      off-loop and defer driver-governed conflicts without executing the
      driver. Isolated execution belongs to THE-226. Regression coverage:
      `custom_merge_driver_is_refused_and_never_runs`.
- [x] 5.3 `[merge_queue] rerere` uses a queue-private cache, imports shared
      resolutions read-only, and still gates a resolved fold. Fixtures:
      `fold_imports_a_shared_resolution_read_only` and
      `shared_resolution_replaces_a_deferred_private_preimage`.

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
- [x] 7.2 `difft` as a managed tool (`Source::GithubRelease`, pinned,
      `path_fallbacks: ["difft"]`) registered in host `known()`; Probe in
      doctor.
      Evidence: `difft` is registered in host `known()` (`managed_tool.rs`)
      and resolves from `[managed_tools.difft] path` then PATH; managed
      downloads are dropped until reviewed SHA-256 pins exist (THE-182 owner
      default).
- [x] 7.3 DiffView modal structural route: off-loop subprocess with width /
      `--color always` / `--background` from theme / byte+graph limits /
      timeout; fallback to internal unified with a notice on any failure.
      Toggle key + new action id.
      Evidence: `actions.rs` structural route and `diff_view.rs`; the toggle
      is the diff modal's local `t` key, with no global action id because it
      only has meaning inside the modal.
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
