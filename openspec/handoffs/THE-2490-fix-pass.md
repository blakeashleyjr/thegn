# THE-2490 fix-pass handoff

The checkout-hook fixture change from source commit `d007c2abbb` was removed in this pass. It cleared inherited `GIT_CONFIG_*` variables without evidence connecting them to the reproduced Darwin identity failure. The fixture continues to use an isolated `HOME`, private global config, real Git operations, and branch-hook refusal assertions.

The lane base already contains source commit `65846f8461` (`crates/thegn-proc/src/unix.rs`), which fixes macOS process-group drain detection using libproc member states while preserving bounded cleanup and fail-closed handling. Regression coverage includes `empty_group_after_leader_exit_is_drained_on_every_unix_target` and `darwin_group_state_ignores_zombie_leader_but_keeps_live_members` in `crates/thegn-proc/src/unix.rs`; the real repository identity path also has `inspect_registered_returns_exact_common_admin_and_branch_identity` in `crates/thegn-core/src/worktree.rs`.

The requested hash-verified native B192 checkout-hook fixture result remains pending. The native checks listed in `openspec/changes/fix-macos-process-group-drain/tasks.md` remain unchecked. Static ratchets passed in this lane; no build or test commands were run.

The prescribed per-worktree state handoff directory was `/home/blake/.local/state/thegn/worktrees/5872439f07ecba67310d9c702cabcce5e64becfc74b281576c075f822a330ceb/pipeline/THE-2490/`. Creating it failed because the state filesystem is read-only; this checked-in handoff is the fallback.
