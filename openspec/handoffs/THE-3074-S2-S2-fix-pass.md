# THE-3074-S2-S2 fix-pass handoff

Base delivered commit: `eed0a279ec` (`feat(hibernate): persist typed live-pane suspension records`). This fix pass is uncommitted for primary review.

## Decisions

- Provider snapshot deletion is fenced by `record_kind='snapshot'`, so delayed cleanup by path cannot remove a later pane record.
- The v139 migration propagates each required column addition and verifies the complete pane identity projection. The v139 fast-open check performs the same verification before accepting the database.
- Offline forget counts and deletes snapshot and pane records by the existing repository path or registered worktree ownership criteria.
- The hibernation OpenSpec now records migration failure, cleanup isolation, and offline forget behavior.

## Verification

- Added regressions for snapshot deletion preserving a pane record, real v138-to-v139 file reopen preserving a provider snapshot, rejection of an incomplete v139 schema on reopen, and offline forget retaining a sibling pane record while deleting the owned pane record.
- The required ratchet script completed with `ratchets-done` and no `ERROR` lines.
- `git diff --check` passed.
- No build or test commands were run, as required by the lane brief.
- AgentMemory entry `mem_mxs0ddeb_0d2834cc1ce1` was saved with `project=thegn`; it cites the delivered commit and all changed source paths.

## Open issue

`python3 scripts/delivery_state.py context THE-3074` identified the designated handoff directory as `/home/blake/.local/state/thegn/worktrees/a42f78a474ac7d2e223e016da4f9bffccaf2644170b1a3f106948ef7eac8e676/pipeline/THE-3074/`. Creating that directory failed because `/home/blake/.local/state/thegn/worktrees` is mounted read-only. This checked-in handoff is the fallback; the requested per-worktree handoff could not be written in this environment.

Source paths: `crates/thegn-core/src/db.rs`, `crates/thegn-core/src/db_hibernate.rs`, `crates/thegn-core/src/db_migrate.rs`, `crates/thegn-core/src/db_workspace_forget.rs`, `crates/thegn-core/src/db_workspace_forget_tests.rs`, and `openspec/specs/hibernation/spec.md`.
