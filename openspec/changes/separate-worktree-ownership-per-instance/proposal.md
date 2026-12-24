# Separate the worktree store and ownership per instance

Linear: THE-4036

## Why

Stable and dev can open the same repositories. With a shared worktree store and
branch prefix, reconcile and prune in one instance could remove or adopt the
other's worktrees and delete their branches.

## What Changes

- Record the creating instance in each linked worktree's Git admin directory.
- Prune, removal, landed cleanup and discovery leave another instance's
  worktrees and branches alone and report the owner.
- Refuse a config whose `worktrees_dir` is the other instance's store.
- Default the dev instance's `branch_prefix` to `tgd/`.
- Add `thegn wt claim` to stamp existing rows and to hand a worktree over.

## Non-goals

- Moving existing worktrees between stores.
- Recording owners on remote hosts or in provider sandboxes.
