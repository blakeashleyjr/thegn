# Ignore Thegn metadata when pruning worktrees

Linear: THE-2783

## Why

Merged worktrees can contain only untracked `.thegn/` state created by Thegn.
Treating that state as user work prevents safe pruning and causes stale
worktrees to accumulate.

## What Changes

- `thegn wt prune --merged` treats untracked files under the worktree's root
  `.thegn/` directory as clean.
- Modified or staged files, and untracked files outside `.thegn/`, continue to
  prevent removal; a refusal identifies a dirty path.

## Impact

- No flags, configuration, or persisted state change.
- The existing clean-worktree guard remains in force for all user changes.
